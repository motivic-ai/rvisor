#![forbid(unsafe_code)]

//! Real-process CLI & lifecycle seam tests for `rvisor-worker-pager`:
//! - Verifies `rvisor-worker-pager` stays alive when spawned with `Stdio::null()` stdin
//!   (regression test for local-stack `ChildGuard::spawn`).
//! - Verifies `--blob-dir` alias, `--addr-file`, `listening=<socket>` stdout readiness,
//!   `--admin-socket` (`PagerAdminClient`), and `--volume-addr` (`SocketVolumeRelayBackend`)
//!   forwarding `RVVM` frames end-to-end across real processes!

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_warden_volume::{
    VOLUME_PROTO_VERSION, VolumeFrameHeader, VolumeMessage, VolumeResponse,
};
use rvisor_worker_pager::{PagerAdminClient, PagerClient, PagerError};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-pager-proc-seam-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn pager_binary_stays_alive_on_null_stdin_and_serves_admin_blobs_and_volume_relay() {
    let tmp = TempDir::new("null-stdin");
    let blob_dir = tmp.path().join("blobs");
    let cache_dir = tmp.path().join("cache");
    let sock_path = tmp.path().join("pager.sock");
    let admin_sock = tmp.path().join("pager-admin.sock");
    let addr_file = tmp.path().join("pager.addr");

    let store = LocalDirStore::open(&blob_dir).unwrap();
    let payload = b"hello from real rvisor-worker-pager process!".repeat(1024);
    let (blob_id, _) = store.put_data(&payload).unwrap();

    // Stand up a tiny real TCP RVVM responder to verify `--volume-addr` forwarding from the
    // real `rvisor-worker-pager` process over TCP.
    let vol_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let vol_addr = vol_listener.local_addr().unwrap();
    let stop_vol = Arc::new(AtomicBool::new(false));
    let stop_vol_bg = Arc::clone(&stop_vol);
    let vol_thread = thread::spawn(move || {
        vol_listener.set_nonblocking(true).unwrap();
        while !stop_vol_bg.load(Ordering::Acquire) {
            match vol_listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    loop {
                        let mut hdr_bytes = [0u8; VolumeFrameHeader::WIRE_LEN];
                        if stream.read_exact(&mut hdr_bytes).is_err() {
                            break;
                        }
                        let hdr = VolumeFrameHeader::decode(&hdr_bytes).unwrap();
                        let mut full = Vec::with_capacity(
                            VolumeFrameHeader::WIRE_LEN + hdr.payload_len as usize,
                        );
                        full.extend_from_slice(&hdr_bytes);
                        full.resize(full.len() + hdr.payload_len as usize, 0);
                        stream
                            .read_exact(&mut full[VolumeFrameHeader::WIRE_LEN..])
                            .unwrap();
                        let (parsed_hdr, msg) = VolumeMessage::decode_frame(&full).unwrap();
                        let reply = match msg {
                            VolumeMessage::Hello { .. } => VolumeMessage::HelloAck {
                                negotiated_version: VOLUME_PROTO_VERSION,
                            },
                            _ => VolumeMessage::Response(Ok(VolumeResponse::Recalls {
                                notices: vec![],
                            })),
                        };
                        let encoded = reply
                            .encode_frame_version(VOLUME_PROTO_VERSION, parsed_hdr.correlation_id)
                            .unwrap();
                        if stream.write_all(&encoded).is_err() {
                            break;
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    // Spawn the real `rvisor-worker-pager` binary with Stdio::null() stdin!
    let bin = env!("CARGO_BIN_EXE_rvisor-worker-pager");
    let mut child = Command::new(bin)
        .args([
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--socket",
            sock_path.to_str().unwrap(),
            "--admin-socket",
            admin_sock.to_str().unwrap(),
            "--addr-file",
            addr_file.to_str().unwrap(),
            "--volume-addr",
            &vol_addr.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rvisor-worker-pager");

    let stdout = child.stdout.take().expect("piped stdout");
    let mut guard = ChildGuard(child);

    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read listening line");
    let announced = line
        .trim()
        .strip_prefix("listening=")
        .expect("stdout must emit listening=<socket>");
    assert_eq!(announced, sock_path.to_str().unwrap());

    // Confirm --addr-file was written atomically and matches the socket path.
    let addr_text = fs::read_to_string(&addr_file).expect("read addr_file");
    assert_eq!(addr_text.trim(), sock_path.to_str().unwrap());

    // Give it 100 ms to ensure it does NOT exit on Stdio::null() stdin!
    thread::sleep(Duration::from_millis(100));
    assert!(
        guard.0.try_wait().unwrap().is_none(),
        "rvisor-worker-pager exited immediately on Stdio::null() stdin"
    );

    // Connect worker admin client, ping, and register sandbox with volume allowlist [42].
    let mut admin = PagerAdminClient::connect(&admin_sock).expect("connect admin socket");
    admin.ping().expect("admin ping");
    let job_id = JobId::new(1, 501);
    admin
        .register_sandbox(job_id, 9, PlacementEpoch(1), &[42])
        .expect("register sandbox");

    // Connect PagerClient over the real process's Unix socket + RingPair!
    let mut client = PagerClient::connect_unix(job_id, &sock_path).expect("connect pager");
    let resolved = client
        .resolve_blob(blob_id, 0, payload.len() as u64)
        .expect("resolve blob");
    let mut got = vec![0u8; payload.len()];
    resolved.file.read_exact_at(&mut got, 0).unwrap();
    assert_eq!(got, payload);

    // Forward an RVVM Hello frame through `--volume-addr` for allowed volume 42.
    let hello_frame = VolumeMessage::Hello {
        min_version: 1,
        max_version: VOLUME_PROTO_VERSION,
    }
    .encode_frame(99)
    .unwrap();
    let reply_bytes = client
        .volume_relay_call(42, 1, &hello_frame)
        .expect("volume relay call for allowed volume 42");
    let (reply_hdr, reply_msg) = VolumeMessage::decode_frame(&reply_bytes).unwrap();
    assert_eq!(reply_hdr.correlation_id, 99);
    assert_eq!(
        reply_msg,
        VolumeMessage::HelloAck {
            negotiated_version: VOLUME_PROTO_VERSION
        }
    );

    // Disallowed volume 77 MUST be rejected as Unauthorized by the pager process.
    let err = client.volume_relay_call(77, 2, &hello_frame).unwrap_err();
    assert!(
        matches!(err, PagerError::Unauthorized(_)),
        "expected Unauthorized for disallowed volume, got {err:?}"
    );

    // Unregister sandbox over admin socket -> further requests fail with Unauthorized.
    admin.unregister_sandbox(job_id).expect("unregister");
    let err_after = client.resolve_blob(blob_id, 0, 16).unwrap_err();
    assert!(
        matches!(err_after, PagerError::Unauthorized(_)),
        "expected Unauthorized after unregister, got {err_after:?}"
    );

    // Verify `--exit-on-stdin-eof` opt-in still exits promptly when stdin is closed.
    let eof_cache = tmp.path().join("eof-cache");
    let t0 = Instant::now();
    let status = Command::new(bin)
        .args([
            "--cache-dir",
            eof_cache.to_str().unwrap(),
            "--exit-on-stdin-eof",
        ])
        .stdin(Stdio::null())
        .status()
        .expect("run --exit-on-stdin-eof");
    assert!(status.success(), "--exit-on-stdin-eof should exit 0");
    assert!(t0.elapsed() < Duration::from_secs(5));

    stop_vol.store(true, Ordering::Release);
    let _ = vol_thread.join();
}
