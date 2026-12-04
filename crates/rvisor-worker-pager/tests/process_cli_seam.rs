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
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore, MockS3Server, S3Config, S3Credentials, S3Store};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_warden_volume::{
    VOLUME_PROTO_VERSION, VolumeFrameHeader, VolumeMessage, VolumeRequest, VolumeRequestEnvelope,
    VolumeResponse,
};
use rvisor_worker_pager::{PagerAdminClient, PagerClient, PagerError};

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
    let tmp = tempfile::tempdir().expect("create temp dir");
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

fn connect_admin_until_ready(admin_sock: &Path, child: &mut Child) -> PagerAdminClient {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().expect("poll pager child") {
            panic!("rvisor-worker-pager exited before admin socket became ready: {status}");
        }
        match PagerAdminClient::connect(admin_sock) {
            Ok(mut client) => {
                client.ping().expect("admin PING must succeed");
                return client;
            }
            Err(_) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => {
                panic!(
                    "timed out connecting to admin socket {}: {err}",
                    admin_sock.display()
                );
            }
        }
    }
}

#[test]
fn hold_sandbox_socket_delays_bind_until_ready_and_applies_replayed_registrations() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let blob_dir = tmp.path().join("b");
    let cache_dir = tmp.path().join("c");
    let sock_path = tmp.path().join("p.sock");
    let admin_sock = tmp.path().join("a.sock");
    let addr_file = tmp.path().join("p.addr");

    let store = LocalDirStore::open(&blob_dir).unwrap();
    let payload = b"held-sandbox-socket-blob-payload!".repeat(512);
    let (blob_id, _) = store.put_data(&payload).unwrap();

    // Leave a stale Unix socket file at `sock_path` (simulating a crashed prior pager process).
    {
        let _stale = UnixListener::bind(&sock_path).expect("create stale sandbox socket");
    }
    assert!(
        sock_path.exists(),
        "stale sandbox socket must exist before start"
    );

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
            "--hold-sandbox-socket",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn rvisor-worker-pager --hold-sandbox-socket");

    let stdout = child.stdout.take().expect("piped stdout");
    let mut guard = ChildGuard(child);

    // Wait for admin socket readiness via PING/PONG.
    let mut admin = connect_admin_until_ready(&admin_sock, &mut guard.0);

    // While held: stale socket file was removed at start, nothing exists at `sock_path`,
    // `addr_file` is not written yet, and sandbox connects fail with a plain connection error.
    assert!(
        !sock_path.exists(),
        "stale sandbox socket must be removed at start and remain absent while held"
    );
    assert!(
        !addr_file.exists(),
        "addr file must not exist while sandbox socket is held"
    );
    let raw_err =
        UnixStream::connect(&sock_path).expect_err("connecting to held sandbox socket must fail");
    assert_eq!(raw_err.kind(), std::io::ErrorKind::NotFound);

    let job_kept = JobId::new(1, 701);
    let job_removed = JobId::new(1, 702);
    let job_after = JobId::new(1, 703);

    assert!(
        PagerClient::connect_unix(job_kept, &sock_path).is_err(),
        "PagerClient connect must fail while sandbox socket is held"
    );

    // Replay registrations and unregistrations before READY.
    admin
        .register_sandbox(job_kept, 11, PlacementEpoch(1), &[])
        .expect("register job_kept while held");
    admin
        .register_sandbox(job_removed, 11, PlacementEpoch(1), &[])
        .expect("register job_removed while held");
    admin
        .unregister_sandbox(job_removed)
        .expect("unregister job_removed while held");

    assert!(
        !sock_path.exists(),
        "registrations alone must not open the held sandbox socket"
    );

    // Release the hold with READY.
    admin.ready().expect("first READY must succeed");

    // `listening=` line and address file are now present.
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read listening line");
    let announced = line
        .trim()
        .strip_prefix("listening=")
        .expect("stdout must emit listening=<socket> upon READY");
    assert_eq!(announced, sock_path.to_str().unwrap());
    let addr_text = fs::read_to_string(&addr_file).expect("read addr_file after READY");
    assert_eq!(addr_text.trim(), sock_path.to_str().unwrap());

    // Registered sandbox connects and reads the blob on its very first attempt.
    let mut client =
        PagerClient::connect_unix(job_kept, &sock_path).expect("connect job_kept on first attempt");
    let resolved = client
        .resolve_blob(blob_id, 0, payload.len() as u64)
        .expect("resolve blob for job_kept");
    let mut got = vec![0u8; payload.len()];
    resolved.file.read_exact_at(&mut got, 0).unwrap();
    assert_eq!(got, payload);

    // Unregistration performed before READY is in force when the socket opens.
    let err = PagerClient::connect_unix(job_removed, &sock_path)
        .expect_err("job unregistered before READY must be rejected");
    assert!(matches!(err, PagerError::Unauthorized(_)));

    // READY is idempotent: a second call succeeds and does not disturb active clients.
    admin.ready().expect("second READY must succeed");
    let resolved2 = client
        .resolve_blob(blob_id, 0, 32)
        .expect("resolve blob after second READY");
    assert_eq!(resolved2.total_len, payload.len() as u64);

    // Registrations after READY work as today.
    admin
        .register_sandbox(job_after, 12, PlacementEpoch(1), &[])
        .expect("register job_after post-READY");
    let mut client_after =
        PagerClient::connect_unix(job_after, &sock_path).expect("connect job_after");
    let resolved_after = client_after
        .resolve_blob(blob_id, 0, 64)
        .expect("resolve blob for job_after");
    assert_eq!(resolved_after.total_len, payload.len() as u64);

    drop(client);
    drop(client_after);
    drop(admin);
    drop(guard);

    // Stopping the pager process leaves its bound socket files behind (matching `main`'s
    // behaviour without `--hold-sandbox-socket`; the next start removes stale sockets).
    assert!(admin_sock.exists(), "admin socket remains after stop");
    assert!(sock_path.exists(), "sandbox socket remains after stop");
}

#[test]
fn hold_sandbox_socket_never_released_keeps_sandbox_closed() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let cache_dir = tmp.path().join("c");
    let sock_path = tmp.path().join("p.sock");
    let admin_sock = tmp.path().join("a.sock");
    let addr_file = tmp.path().join("p.addr");

    let bin = env!("CARGO_BIN_EXE_rvisor-worker-pager");
    let mut child = Command::new(bin)
        .args([
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--socket",
            sock_path.to_str().unwrap(),
            "--admin-socket",
            admin_sock.to_str().unwrap(),
            "--addr-file",
            addr_file.to_str().unwrap(),
            "--hold-sandbox-socket",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn rvisor-worker-pager --hold-sandbox-socket");

    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut guard = ChildGuard(child);

    // Keep an admin connection open while held.
    let _admin = connect_admin_until_ready(&admin_sock, &mut guard.0);

    // Sandbox connection attempts fail for the whole bounded wait window.
    let wait_until = Instant::now() + Duration::from_millis(150);
    while Instant::now() < wait_until {
        assert!(!sock_path.exists(), "held sandbox socket must not exist");
        assert!(!addr_file.exists(), "addr file must not be written");
        assert!(
            UnixStream::connect(&sock_path).is_err(),
            "connect to unreleased sandbox socket must fail"
        );
        assert!(
            guard.0.try_wait().unwrap().is_none(),
            "pager must remain alive while held"
        );
        thread::sleep(Duration::from_millis(15));
    }

    // Stop the pager before READY is ever sent via the drop guard.
    drop(guard);
    assert!(
        admin_sock.exists(),
        "admin socket remains after stop while held (removed on next start)"
    );
    assert!(!sock_path.exists(), "sandbox socket must never have opened");
    assert!(
        !addr_file.exists(),
        "addr file must never have been written"
    );

    let mut out_text = String::new();
    stdout.read_to_string(&mut out_text).expect("read stdout");
    assert!(
        out_text.is_empty(),
        "listening= must not be printed when READY is never sent, got {out_text:?}"
    );
}

#[test]
fn not_held_opens_sandbox_socket_immediately_and_accepts_ready_noop() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let blob_dir = tmp.path().join("b");
    let cache_dir = tmp.path().join("c");
    let sock_path = tmp.path().join("p.sock");
    let admin_sock = tmp.path().join("a.sock");
    let addr_file = tmp.path().join("p.addr");

    let store = LocalDirStore::open(&blob_dir).unwrap();
    let payload = b"unheld-pager-blob-data!".repeat(256);
    let (blob_id, _) = store.put_data(&payload).unwrap();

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
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn rvisor-worker-pager without --hold-sandbox-socket");

    let stdout = child.stdout.take().expect("piped stdout");
    let guard = ChildGuard(child);

    // Without the flag, listening= and addr_file appear immediately without READY.
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read listening line");
    let announced = line
        .trim()
        .strip_prefix("listening=")
        .expect("stdout must emit listening=<socket> immediately");
    assert_eq!(announced, sock_path.to_str().unwrap());
    assert_eq!(
        fs::read_to_string(&addr_file).unwrap().trim(),
        sock_path.to_str().unwrap()
    );
    assert!(sock_path.exists());

    // READY is accepted as an idempotent no-op when not held.
    let mut admin = PagerAdminClient::connect(&admin_sock).expect("connect admin");
    admin.ready().expect("READY no-op must succeed");
    admin.ready().expect("second READY no-op must succeed");

    let job_id = JobId::new(2, 801);
    admin
        .register_sandbox(job_id, 21, PlacementEpoch(1), &[])
        .expect("register sandbox");
    let mut client = PagerClient::connect_unix(job_id, &sock_path).expect("connect pager");
    let resolved = client
        .resolve_blob(blob_id, 0, payload.len() as u64)
        .expect("resolve blob");
    let mut got = vec![0u8; payload.len()];
    resolved.file.read_exact_at(&mut got, 0).unwrap();
    assert_eq!(got, payload);

    drop(client);
    drop(admin);
    drop(guard);

    assert!(admin_sock.exists(), "admin socket remains after stop");
    assert!(sock_path.exists(), "sandbox socket remains after stop");
}

#[test]
fn hold_sandbox_socket_without_admin_socket_refused_at_start() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let cache_dir = tmp.path().join("c");
    let sock_path = tmp.path().join("p.sock");

    let bin = env!("CARGO_BIN_EXE_rvisor-worker-pager");
    let out = Command::new(bin)
        .args([
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--socket",
            sock_path.to_str().unwrap(),
            "--hold-sandbox-socket",
        ])
        .stdin(Stdio::null())
        .output()
        .expect("run rvisor-worker-pager --hold-sandbox-socket without --admin-socket");

    assert!(
        !out.status.success(),
        "--hold-sandbox-socket without --admin-socket must fail at start"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--hold-sandbox-socket") && stderr.contains("--admin-socket"),
        "expected clear error mentioning --hold-sandbox-socket and --admin-socket, got {stderr:?}"
    );
    assert!(
        !sock_path.exists(),
        "sandbox socket must not be created when startup is refused"
    );
}

#[test]
fn hold_sandbox_socket_ready_succeeds_when_stdout_pipe_closed() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let blob_dir = tmp.path().join("b");
    let cache_dir = tmp.path().join("c");
    let sock_path = tmp.path().join("p.sock");
    let admin_sock = tmp.path().join("a.sock");
    let addr_file = tmp.path().join("p.addr");

    let store = LocalDirStore::open(&blob_dir).unwrap();
    let payload = b"ready-with-closed-stdout-pipe!".repeat(256);
    let (blob_id, _) = store.put_data(&payload).unwrap();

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
            "--hold-sandbox-socket",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn rvisor-worker-pager --hold-sandbox-socket");

    let stdout = child.stdout.take().expect("piped stdout");
    let mut guard = ChildGuard(child);

    let mut admin = connect_admin_until_ready(&admin_sock, &mut guard.0);

    // Close the read end of the pager's stdout pipe before READY.
    drop(stdout);

    let job_id = JobId::new(3, 901);
    admin
        .register_sandbox(job_id, 31, PlacementEpoch(1), &[])
        .expect("register sandbox before READY");

    // READY must answer OK even though writing listening= to stdout hits EPIPE.
    admin
        .ready()
        .expect("READY must succeed when stdout pipe is closed");

    let mut client =
        PagerClient::connect_unix(job_id, &sock_path).expect("connect registered sandbox");
    let resolved = client
        .resolve_blob(blob_id, 0, payload.len() as u64)
        .expect("resolve blob over sandbox socket");
    let mut got = vec![0u8; payload.len()];
    resolved.file.read_exact_at(&mut got, 0).unwrap();
    assert_eq!(got, payload);

    assert_eq!(
        fs::read_to_string(&addr_file).unwrap().trim(),
        sock_path.to_str().unwrap()
    );

    // Process remains alive and admin socket continues to respond afterwards.
    admin
        .ping()
        .expect("admin PING must succeed after READY with closed stdout");
    assert!(
        guard.0.try_wait().unwrap().is_none(),
        "rvisor-worker-pager must remain alive after READY with closed stdout"
    );
}

#[test]
fn hold_sandbox_socket_removes_stale_addr_file_at_start() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let cache_dir = tmp.path().join("c");
    let sock_path = tmp.path().join("p.sock");
    let admin_sock = tmp.path().join("a.sock");
    let addr_file = tmp.path().join("p.addr");

    fs::write(&addr_file, "/stale/previous/pager.sock\n").expect("write stale addr_file");
    assert!(
        addr_file.exists(),
        "stale addr_file must exist before start"
    );

    let bin = env!("CARGO_BIN_EXE_rvisor-worker-pager");
    let mut child = Command::new(bin)
        .args([
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--socket",
            sock_path.to_str().unwrap(),
            "--admin-socket",
            admin_sock.to_str().unwrap(),
            "--addr-file",
            addr_file.to_str().unwrap(),
            "--hold-sandbox-socket",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn rvisor-worker-pager --hold-sandbox-socket");

    let _stdout = child.stdout.take().expect("piped stdout");
    let mut guard = ChildGuard(child);

    let mut admin = connect_admin_until_ready(&admin_sock, &mut guard.0);

    // Once the admin socket answers, the stale address file must already be gone.
    assert!(
        !addr_file.exists(),
        "stale addr_file must be removed at start while held"
    );
    assert!(
        !sock_path.exists(),
        "sandbox socket must remain absent while held"
    );

    admin.ready().expect("READY must succeed");
    let addr_text = fs::read_to_string(&addr_file).expect("read addr_file after READY");
    assert_eq!(addr_text.trim(), sock_path.to_str().unwrap());
}

#[test]
fn hold_sandbox_socket_without_socket_refused_at_start() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let cache_dir = tmp.path().join("c");
    let admin_sock = tmp.path().join("a.sock");

    let bin = env!("CARGO_BIN_EXE_rvisor-worker-pager");
    let out = Command::new(bin)
        .args([
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--admin-socket",
            admin_sock.to_str().unwrap(),
            "--hold-sandbox-socket",
        ])
        .stdin(Stdio::null())
        .output()
        .expect("run rvisor-worker-pager --hold-sandbox-socket without --socket");

    assert!(
        !out.status.success(),
        "--hold-sandbox-socket without --socket must fail at start"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--hold-sandbox-socket") && stderr.contains("--socket"),
        "expected clear error mentioning --hold-sandbox-socket and --socket, got {stderr:?}"
    );
    assert!(
        !admin_sock.exists(),
        "admin socket must not be created when startup is refused"
    );
}

#[cfg(unix)]
#[test]
fn sigterm_exits_cleanly_and_cleans_up_unix_sockets() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let cache_dir = tmp.path().join("c");
    let sock_path = tmp.path().join("p.sock");
    let admin_sock = tmp.path().join("a.sock");

    let bin = env!("CARGO_BIN_EXE_rvisor-worker-pager");
    let mut child = Command::new(bin)
        .args([
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--socket",
            sock_path.to_str().unwrap(),
            "--admin-socket",
            admin_sock.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn rvisor-worker-pager for SIGTERM test");

    let stdout = child.stdout.take().expect("piped stdout");
    let mut guard = ChildGuard(child);

    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read listening line");
    assert_eq!(
        line.trim().strip_prefix("listening="),
        Some(sock_path.to_str().unwrap())
    );

    let mut admin = connect_admin_until_ready(&admin_sock, &mut guard.0);
    admin.ping().expect("admin PING before SIGTERM");
    drop(admin);

    assert!(
        sock_path.exists(),
        "sandbox socket must exist while running"
    );
    assert!(admin_sock.exists(), "admin socket must exist while running");

    // Give the main thread a moment after printing `listening=` to finish registering SIGTERM.
    thread::sleep(Duration::from_millis(50));

    rustix::process::kill_process(
        rustix::process::Pid::from_child(&guard.0),
        rustix::process::Signal::TERM,
    )
    .expect("send SIGTERM to rvisor-worker-pager");

    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = guard.0.try_wait().expect("poll pager exit after SIGTERM") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "rvisor-worker-pager did not exit within 5s after SIGTERM"
        );
        thread::sleep(Duration::from_millis(10));
    };

    assert!(
        status.success(),
        "rvisor-worker-pager must exit 0 on SIGTERM, got {status}"
    );
    assert!(
        !sock_path.exists(),
        "sandbox Unix socket must be removed on clean SIGTERM shutdown"
    );
    assert!(
        !admin_sock.exists(),
        "admin Unix socket must be removed on clean SIGTERM shutdown"
    );
}

#[test]
fn s3_credentials_file_authenticates_against_mock_s3_and_resolves_blob() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let cache_dir = tmp.path().join("c");
    let sock_path = tmp.path().join("p.sock");
    let admin_sock = tmp.path().join("a.sock");
    let creds_path = tmp.path().join("s3.creds");

    let bucket = "pager-creds-test";
    let region = "us-east-1";
    let access_key = "pager-test-ak";
    let secret_key = "pager-test-sk";

    let s3 = MockS3Server::start_with_bucket(bucket, false).expect("start MockS3Server");
    s3.set_require_auth(true);
    s3.add_credentials(S3Credentials::new(access_key, secret_key));

    let seed_store = S3Store::new(S3Config::new(
        s3.endpoint(),
        region,
        bucket,
        access_key,
        secret_key,
    ))
    .expect("construct seed S3Store");
    let payload = b"authenticated via --s3-credentials-file!".repeat(1024);
    let (blob_id, _) = seed_store.put_data(&payload).expect("seed blob in MockS3");
    s3.reset_request_count();

    fs::write(
        &creds_path,
        format!("# pager S3 credentials\nAWS_ACCESS_KEY_ID={access_key}\nAWS_SECRET_ACCESS_KEY={secret_key}\n"),
    )
    .expect("write s3 credentials file");

    let bin = env!("CARGO_BIN_EXE_rvisor-worker-pager");
    let mut child = Command::new(bin)
        .args([
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--socket",
            sock_path.to_str().unwrap(),
            "--admin-socket",
            admin_sock.to_str().unwrap(),
            "--s3-endpoint",
            &s3.endpoint(),
            "--s3-bucket",
            bucket,
            "--s3-region",
            region,
            "--s3-credentials-file",
            creds_path.to_str().unwrap(),
        ])
        .env_remove("AWS_ACCESS_KEY_ID")
        .env_remove("AWS_SECRET_ACCESS_KEY")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn rvisor-worker-pager with --s3-credentials-file");

    let stdout = child.stdout.take().expect("piped stdout");
    let mut guard = ChildGuard(child);

    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read listening line");
    assert_eq!(
        line.trim().strip_prefix("listening="),
        Some(sock_path.to_str().unwrap())
    );

    let job_id = JobId::new(3, 99);
    let mut admin = connect_admin_until_ready(&admin_sock, &mut guard.0);
    admin
        .register_sandbox(job_id, 42, PlacementEpoch(1), &[])
        .expect("register sandbox");

    let mut client = PagerClient::connect_unix(job_id, &sock_path).expect("connect pager client");
    let resolved = client
        .resolve_blob(blob_id, 0, payload.len() as u64)
        .expect("resolve blob authenticated via --s3-credentials-file");
    assert_eq!(resolved.total_len, payload.len() as u64);

    let mut got = vec![0u8; payload.len()];
    resolved
        .file
        .read_exact_at(&mut got, 0)
        .expect("read resolved blob bytes");
    assert_eq!(got, payload);
    assert!(
        s3.request_count() > 0,
        "expected authenticated S3 requests against MockS3Server"
    );
}
