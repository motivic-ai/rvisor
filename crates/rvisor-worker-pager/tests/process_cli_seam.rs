#![forbid(unsafe_code)]

//! Real-process CLI, admin-socket, and volume-relay security seam tests for `rvisor-worker-pager`:
//! - Verifies `rvisor-worker-pager` stays alive when spawned with `Stdio::null()` stdin.
//! - Verifies `--blob-dir` alias, `--addr-file`, `listening=<socket>` stdout readiness,
//!   `--admin-socket` (`PagerAdminClient`, 0o600 permissions, concurrent admin clients,
//!   rejection of truncated/partial-EOF/oversized lines), and `--volume-addr`
//!   (`SocketVolumeRelayBackend`) forwarding authorized `RVVM` frames while blocking
//!   cross-volume/cross-job/admin/session-spoofing frames!

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_warden_volume::{
    VOLUME_PROTO_VERSION, VolumeFrameHeader, VolumeMessage, VolumeRequest, VolumeRequestEnvelope,
    VolumeResponse,
};
use rvisor_worker_pager::{PagerAdminClient, PagerClient, PagerError};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        // Keep path short so Unix socket paths stay well under macOS's 104-byte `sun_path` cap.
        let path = std::env::temp_dir().join(format!("rvpg-{label}-{}-{n}", std::process::id()));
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

struct ThreadStopGuard {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for ThreadStopGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn pager_binary_stays_alive_on_null_stdin_and_enforces_admin_and_relay_isolation() {
    let tmp = TempDir::new("cli");
    let blob_dir = tmp.path().join("b");
    let cache_dir = tmp.path().join("c");
    let sock_path = tmp.path().join("p.sock");
    let admin_sock = tmp.path().join("a.sock");
    let addr_file = tmp.path().join("p.addr");

    let store = LocalDirStore::open(&blob_dir).unwrap();
    let payload = b"hello from real rvisor-worker-pager process!".repeat(1024);
    let (blob_id, _) = store.put_data(&payload).unwrap();

    // Minimal real TCP RVVM responder with RAII cleanup guard.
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
                        if stream
                            .read_exact(&mut full[VolumeFrameHeader::WIRE_LEN..])
                            .is_err()
                        {
                            break;
                        }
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
    let _vol_guard = ThreadStopGuard {
        stop: stop_vol,
        handle: Some(vol_thread),
    };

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
        .stderr(Stdio::inherit())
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

    // Confirm --addr-file and 0o600 permissions on --admin-socket.
    let addr_text = fs::read_to_string(&addr_file).expect("read addr_file");
    assert_eq!(addr_text.trim(), sock_path.to_str().unwrap());
    let admin_mode = fs::metadata(&admin_sock).unwrap().permissions().mode() & 0o777;
    assert_eq!(admin_mode, 0o600, "admin socket must be chmod 0o600");

    // Confirm process does NOT exit on Stdio::null() stdin.
    thread::sleep(Duration::from_millis(100));
    assert!(
        guard.0.try_wait().unwrap().is_none(),
        "rvisor-worker-pager exited immediately on Stdio::null() stdin"
    );

    // Connect two concurrent persistent admin clients (proving no single-thread starvation).
    let mut admin1 = PagerAdminClient::connect(&admin_sock).expect("connect admin 1");
    let mut admin2 = PagerAdminClient::connect(&admin_sock).expect("connect admin 2");
    admin1.ping().expect("admin 1 ping");
    admin2.ping().expect("admin 2 ping");

    let job_id = JobId::new(1, 501);
    let other_job = JobId::new(1, 50);
    admin1
        .register_sandbox(job_id, 9, PlacementEpoch(1), &[42])
        .expect("register sandbox");
    admin2
        .register_sandbox(other_job, 9, PlacementEpoch(1), &[42])
        .expect("register other_job");

    // Partial-EOF admin line ("UNREGISTER 1 50" with no trailing '\n') MUST NOT execute!
    {
        let mut raw = UnixStream::connect(&admin_sock).unwrap();
        raw.write_all(b"UNREGISTER 1 50").unwrap();
        raw.flush().unwrap();
    }
    // Oversized admin line (> 16 KiB without '\n') MUST return ERR and close without executing!
    {
        let mut raw = UnixStream::connect(&admin_sock).unwrap();
        let huge = format!("REGISTER 1 999 1 1 {}\n", "1,".repeat(10_000));
        let _ = raw.write_all(huge.as_bytes());
        let mut resp = String::new();
        let _ = raw.read_to_string(&mut resp);
        assert!(
            resp.starts_with("ERR "),
            "oversized admin line must return ERR, got {resp:?}"
        );
    }

    // Confirm `other_job` was NOT unregistered by the partial-EOF line!
    let mut other_client = PagerClient::connect_unix(other_job, &sock_path).unwrap();
    other_client.resolve_blob(blob_id, 0, 16).unwrap();

    // Connect PagerClient for `job_id` over the real process's Unix socket + RingPair.
    let mut client = PagerClient::connect_unix(job_id, &sock_path).expect("connect pager");
    let resolved = client
        .resolve_blob(blob_id, 0, payload.len() as u64)
        .expect("resolve blob");
    let mut got = vec![0u8; payload.len()];
    resolved.file.read_exact_at(&mut got, 0).unwrap();
    assert_eq!(got, payload);

    // Allowed Hello frame on volume 42 succeeds.
    let hello_frame = VolumeMessage::Hello {
        min_version: 1,
        max_version: VOLUME_PROTO_VERSION,
    }
    .encode_frame(99)
    .unwrap();
    let reply_bytes = client
        .volume_relay_call(42, 0, &hello_frame)
        .expect("volume relay Hello for allowed volume 42");
    let (reply_hdr, reply_msg) = VolumeMessage::decode_frame(&reply_bytes).unwrap();
    assert_eq!(reply_hdr.correlation_id, 99);
    assert_eq!(
        reply_msg,
        VolumeMessage::HelloAck {
            negotiated_version: VOLUME_PROTO_VERSION
        }
    );

    // Disallowed outer volume 77 MUST be rejected as Unauthorized.
    let err = client.volume_relay_call(77, 0, &hello_frame).unwrap_err();
    assert!(matches!(err, PagerError::Unauthorized(_)));

    // Security regression: sandbox allowed ONLY volume 42 attempting to spoof OpenSession for
    // victim volume 99, victim job_id, or elevated placement_epoch inside outer volume_id=42
    // MUST be rejected with Unauthorized!
    let spoof_vol_frame = VolumeMessage::Request(VolumeRequestEnvelope {
        session_id: 0,
        seq: 1,
        request: VolumeRequest::OpenSession {
            volume_id: 99,
            tenant_id: 0,
            job_id,
            placement_epoch: PlacementEpoch(1),
            client_instance: 0,
            held_leases: vec![],
        },
    })
    .encode_frame(100)
    .unwrap();
    assert!(matches!(
        client.volume_relay_call(42, 1, &spoof_vol_frame),
        Err(PagerError::Unauthorized(_))
    ));

    let spoof_job_frame = VolumeMessage::Request(VolumeRequestEnvelope {
        session_id: 0,
        seq: 2,
        request: VolumeRequest::OpenSession {
            volume_id: 42,
            tenant_id: 0,
            job_id: other_job,
            placement_epoch: PlacementEpoch(1),
            client_instance: 0,
            held_leases: vec![],
        },
    })
    .encode_frame(101)
    .unwrap();
    assert!(matches!(
        client.volume_relay_call(42, 2, &spoof_job_frame),
        Err(PagerError::Unauthorized(_))
    ));

    let spoof_epoch_frame = VolumeMessage::Request(VolumeRequestEnvelope {
        session_id: 0,
        seq: 3,
        request: VolumeRequest::OpenSession {
            volume_id: 42,
            tenant_id: 0,
            job_id,
            placement_epoch: PlacementEpoch(99),
            client_instance: 0,
            held_leases: vec![],
        },
    })
    .encode_frame(102)
    .unwrap();
    assert!(matches!(
        client.volume_relay_call(42, 3, &spoof_epoch_frame),
        Err(PagerError::Unauthorized(_))
    ));

    // Security regression: PollRecalls for another job or unowned session Lookup MUST be rejected!
    let spoof_recalls = VolumeMessage::Request(VolumeRequestEnvelope {
        session_id: 0,
        seq: 4,
        request: VolumeRequest::PollRecalls {
            volume_id: 42,
            job_id: other_job,
        },
    })
    .encode_frame(103)
    .unwrap();
    assert!(matches!(
        client.volume_relay_call(42, 4, &spoof_recalls),
        Err(PagerError::Unauthorized(_))
    ));

    let guessed_session_lookup = VolumeMessage::Request(VolumeRequestEnvelope {
        session_id: 1,
        seq: 5,
        request: VolumeRequest::Lookup {
            parent: 1,
            name: "secret".into(),
        },
    })
    .encode_frame(104)
    .unwrap();
    assert!(matches!(
        client.volume_relay_call(42, 5, &guessed_session_lookup),
        Err(PagerError::Unauthorized(_))
    ));

    // Unregister sandbox over persistent admin1 -> further requests fail with Unauthorized.
    admin1.unregister_sandbox(job_id).expect("unregister");
    let err_after = client.resolve_blob(blob_id, 0, 16).unwrap_err();
    assert!(matches!(err_after, PagerError::Unauthorized(_)));

    // Verify `--exit-on-stdin-eof` opt-in still exits promptly when stdin is closed.
    let eof_cache = tmp.path().join("eof");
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
    assert!(t0.elapsed() < Duration::from_secs(15));
}

#[test]
fn binary_reports_monotonic_version_tag() {
    let bin = env!("CARGO_BIN_EXE_rvisor-worker-pager");
    let expected = format!(
        "rvisor-worker-pager {}\n",
        rvisor_protocol::BINARY_VERSION_TAG
    );
    for flag in ["-V", "--version"] {
        let out = Command::new(bin)
            .arg(flag)
            .stdin(Stdio::null())
            .output()
            .expect("run rvisor-worker-pager version");
        assert!(
            out.status.success(),
            "flag {flag} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
    }
}
