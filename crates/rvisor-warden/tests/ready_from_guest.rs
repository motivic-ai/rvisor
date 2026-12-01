#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]

//! Black-box tests for `--ready-from-guest` and `/run/rvisor/ready` through the
//! `rvisor-warden` binary and control socket.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobId, BlobStore, ColdBootSpec, LocalDirStore};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, FrameHeader, JobId, PlacementEpoch, RECORD_VERSION,
    SnapshotMode, SnapshotParts, SpawnMode, WardenControlMessage, WardenSnapshot,
    WardenStartColdBoot, WardenStartFromManifest, WardenStatus, WardenTerminate,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-warden");
        Self(Some(child))
    }

    fn take_stdout(&mut self) -> std::process::ChildStdout {
        self.0
            .as_mut()
            .expect("child running")
            .stdout
            .take()
            .expect("stdout piped")
    }

    fn take_stderr(&mut self) -> std::process::ChildStderr {
        self.0
            .as_mut()
            .expect("child running")
            .stderr
            .take()
            .expect("stderr piped")
    }

    fn wait_timeout(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(child) = self.0.as_mut()
                && let Ok(Some(status)) = child.try_wait()
            {
                let _ = self.0.take();
                return Some(status);
            }
            thread::sleep(Duration::from_millis(10));
        }
        None
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[derive(Default)]
struct PipeBuffer {
    bytes: Vec<u8>,
    eof: bool,
}

struct PipeCapture {
    state: Arc<(Mutex<PipeBuffer>, Condvar)>,
    thread: Option<thread::JoinHandle<()>>,
}

impl PipeCapture {
    fn spawn<R: Read + Send + 'static>(mut reader: R) -> Self {
        let state = Arc::new((Mutex::new(PipeBuffer::default()), Condvar::new()));
        let state_bg = Arc::clone(&state);
        let handle = thread::spawn(move || {
            let mut buf = [0u8; 512];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let (lock, cv) = &*state_bg;
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        guard.bytes.extend_from_slice(&buf[..n]);
                        cv.notify_all();
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let (lock, cv) = &*state_bg;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.eof = true;
            cv.notify_all();
        });
        Self {
            state,
            thread: Some(handle),
        }
    }

    fn wait_for_bytes(&self, needle: &[u8], timeout: Duration) -> Result<(), Vec<u8>> {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if guard.bytes.windows(needle.len()).any(|w| w == needle) {
                return Ok(());
            }
            if guard.eof {
                return Err(guard.bytes.clone());
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(guard.bytes.clone());
            }
            let (g, _) = cv
                .wait_timeout(guard, rem)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
    }

    fn snapshot(&self) -> String {
        let (lock, _) = &*self.state;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&guard.bytes).into_owned()
    }

    fn join(mut self) {
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn fixture_arch_config() -> (&'static str, &'static str, &'static str) {
    #[cfg(target_arch = "aarch64")]
    {
        (
            "RVISOR_FIXTURES_DIR",
            "aarch64-linux-musl",
            "aarch64-unknown-linux-musl",
        )
    }
    #[cfg(target_arch = "x86_64")]
    {
        (
            "RVISOR_X86_64_FIXTURES_DIR",
            "x86_64-linux-musl",
            "x86_64-unknown-linux-musl",
        )
    }
}

fn load_spinloop_fixture() -> Vec<u8> {
    let (env_var, subdir, target_triple) = fixture_arch_config();
    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf();
    let src = workspace_root.join("fixtures/spinloop.rs");

    let is_fresh = |path: &Path| {
        path.is_file()
            && match (
                fs::metadata(path).and_then(|m| m.modified()),
                fs::metadata(&src).and_then(|m| m.modified()),
            ) {
                (Ok(bin_m), Ok(src_m)) => bin_m >= src_m,
                _ => true,
            }
    };

    if let Some(dir) = std::env::var_os(env_var) {
        let p = PathBuf::from(dir).join("spinloop");
        if is_fresh(&p) {
            return fs::read(&p)
                .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", p.display()));
        }
    }

    let fallback = workspace_root
        .join("target")
        .join("fixtures")
        .join(subdir)
        .join("spinloop");
    if is_fresh(&fallback) {
        return fs::read(&fallback)
            .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", fallback.display()));
    }

    let build_dir = TempDir::new("rvisor-ready-fixture");
    let tmp_out = build_dir.0.join("spinloop");
    let status = Command::new("rustc")
        .current_dir(&workspace_root)
        .args([
            "--edition=2024",
            "--target",
            target_triple,
            "-C",
            "linker=rust-lld",
            "-C",
            "target-feature=+crt-static",
            "-C",
            "relocation-model=static",
            "-O",
            "-o",
        ])
        .arg(&tmp_out)
        .arg(&src)
        .status()
        .expect("invoke rustc for spinloop fixture");
    assert!(
        status.success(),
        "on-demand rustc build exited with {status}"
    );
    fs::read(&tmp_out).expect("read compiled spinloop fixture")
}

fn seed_spinloop_spec(blob_dir: &Path, elf_bytes: &[u8], argv: &[&str]) -> BlobId {
    let store = LocalDirStore::open(blob_dir).expect("open LocalDirStore");
    let (elf_blob_id, _) = store.put_data(elf_bytes).expect("store ELF blob");
    let spec = ColdBootSpec {
        image: elf_blob_id,
        argv: argv.iter().map(|s| (*s).to_owned()).collect(),
        env: vec![],
        tty: false,
    };
    store
        .put_cold_boot_spec(&spec)
        .expect("store ColdBootSpec")
        .0
}

fn connect_with_retry(sock: &Path, timeout: Duration) -> UnixStream {
    let deadline = Instant::now() + timeout;
    loop {
        match UnixStream::connect(sock) {
            Ok(s) => {
                s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
                return s;
            }
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!(
                "rvisor-warden did not bind control socket {} within {:?}: {e}",
                sock.display(),
                timeout
            ),
        }
    }
}

fn read_warden_frame(stream: &mut UnixStream) -> (FrameHeader, WardenControlMessage) {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read frame header");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode frame header");
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    if hdr.payload_len > 0 {
        let mut payload = vec![0u8; hdr.payload_len as usize];
        stream.read_exact(&mut payload).expect("read frame payload");
        full.extend_from_slice(&payload);
    }
    WardenControlMessage::decode_frame(&full).expect("decode warden frame")
}

fn spawn_ready_warden(sock: &Path, blob_dir: &Path, journal: &Path) -> ChildGuard {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"));
    cmd.arg("--control-socket")
        .arg(sock)
        .arg("--blob-dir")
        .arg(blob_dir)
        .arg("--exit-journal")
        .arg(journal)
        .arg("--ready-from-guest")
        .env_remove("RVISOR_PLATFORM");
    ChildGuard::spawn(&mut cmd)
}

#[test]
fn ready_from_guest_immediate_terminate_exits_zero_repeated() {
    let fixture_bytes = load_spinloop_fixture();
    let shared_blobs = TempDir::new("rvisor-ready-node-blobs");
    let spec_blob = seed_spinloop_spec(
        &shared_blobs.0,
        &fixture_bytes,
        &["spinloop", "--ready-node"],
    );

    for iter in 0..20u64 {
        let tmp = TempDir::new("rvisor-ready-node-iter");
        let sock_path = tmp.0.join("warden.sock");
        let journal_path = tmp.0.join("exit.journal");

        let mut warden = spawn_ready_warden(&sock_path, &shared_blobs.0, &journal_path);
        let stderr_cap = PipeCapture::spawn(warden.take_stderr());

        let mut conn = connect_with_retry(&sock_path, Duration::from_secs(3));
        let job_id = JobId::new(1, iter + 1);
        let start = WardenControlMessage::StartColdBoot(WardenStartColdBoot {
            job_id,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob,
            lease_deadline_ms: 30_000,
        });
        conn.write_all(&start.encode_frame(1).unwrap())
            .expect("send StartColdBoot");

        let (hdr, msg) = read_warden_frame(&mut conn);
        assert_eq!(hdr.correlation_id, 1);
        assert_eq!(
            msg,
            WardenControlMessage::Ready,
            "iter {iter}: expected Ready (stderr={:?})",
            stderr_cap.snapshot()
        );

        // Immediately send Terminate with zero sleep and without waiting on stdout.
        let term = WardenControlMessage::Terminate(WardenTerminate { grace_ms: 5_000 });
        conn.write_all(&term.encode_frame(2).unwrap())
            .expect("send Terminate");

        let (_, exited) = read_warden_frame(&mut conn);
        let socket_rec = match exited {
            WardenControlMessage::Exited(rec) => {
                assert_eq!(rec.record_version, RECORD_VERSION);
                assert_eq!(rec.job_id, job_id);
                assert_eq!(
                    rec.reason,
                    ExitReason::Exited,
                    "iter {iter}: guest should catch SIGTERM and exit cleanly (rec={rec:?}, stderr={:?})",
                    stderr_cap.snapshot()
                );
                assert_eq!(
                    rec.exit_code,
                    0,
                    "iter {iter}: expected exit status 0 (rec={rec:?}, stderr={:?})",
                    stderr_cap.snapshot()
                );
                rec
            }
            other => panic!(
                "iter {iter}: expected Exited(0), got {other:?} (stderr={:?})",
                stderr_cap.snapshot()
            ),
        };

        let status = warden
            .wait_timeout(Duration::from_secs(5))
            .expect("warden should exit cleanly");
        assert!(
            status.success(),
            "iter {iter}: warden exited with {status} (stderr={:?})",
            stderr_cap.snapshot()
        );
        stderr_cap.join();

        let journal_rec = ExitRecord::decode(&fs::read(&journal_path).expect("read exit journal"))
            .expect("decode exit journal");
        assert_eq!(journal_rec, socket_rec);
        assert!(!sock_path.exists());
    }
}

#[test]
fn ready_from_guest_never_writes_node_query_status_and_terminate() {
    let fixture_bytes = load_spinloop_fixture();
    let tmp = TempDir::new("rvisor-ready-never");
    let sock_path = tmp.0.join("warden.sock");
    let blob_dir = tmp.0.join("blobs");
    let journal_path = tmp.0.join("exit.journal");

    // Default `spinloop` installs SIGTERM handler and prints `ready\n`, never writes `/run/rvisor/ready`.
    let spec_blob = seed_spinloop_spec(&blob_dir, &fixture_bytes, &["spinloop"]);

    let mut warden = spawn_ready_warden(&sock_path, &blob_dir, &journal_path);
    let stdout_cap = PipeCapture::spawn(warden.take_stdout());
    let stderr_cap = PipeCapture::spawn(warden.take_stderr());

    let mut conn = connect_with_retry(&sock_path, Duration::from_secs(3));
    let start = WardenControlMessage::StartColdBoot(WardenStartColdBoot {
        job_id: JobId::new(2, 1),
        worker_id: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        spec_blob,
        lease_deadline_ms: 30_000,
    });
    conn.write_all(&start.encode_frame(1).unwrap())
        .expect("send StartColdBoot");

    // Confirm the guest is actually executing before checking that Ready is held.
    if let Err(captured) = stdout_cap.wait_for_bytes(b"ready\n", Duration::from_secs(10)) {
        panic!(
            "guest did not emit stdout marker (stdout={:?}, stderr={:?})",
            String::from_utf8_lossy(&captured),
            stderr_cap.snapshot()
        );
    }

    // No Ready frame should arrive over a bounded wait.
    conn.set_read_timeout(Some(Duration::from_millis(250)))
        .unwrap();
    let mut probe = [0u8; 1];
    match conn.read(&mut probe) {
        Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {}
        other => panic!(
            "expected no Ready frame when guest never writes /run/rvisor/ready, got {other:?}"
        ),
    }
    conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

    // QueryStatus and RenewLease still answer while waiting for readiness.
    conn.write_all(&WardenControlMessage::QueryStatus.encode_frame(2).unwrap())
        .unwrap();
    let (hdr, status_msg) = read_warden_frame(&mut conn);
    assert_eq!(hdr.correlation_id, 2);
    assert_eq!(status_msg, WardenControlMessage::Status(WardenStatus::Idle));

    conn.write_all(
        &WardenControlMessage::RenewLease {
            lease_deadline_ms: 30_000,
        }
        .encode_frame(3)
        .unwrap(),
    )
    .unwrap();
    let (hdr, renew_msg) = read_warden_frame(&mut conn);
    assert_eq!(hdr.correlation_id, 3);
    assert_eq!(renew_msg, WardenControlMessage::RenewLeaseAck);

    // Terminate still delivers SIGTERM and ends the guest cleanly with an exit record.
    conn.write_all(
        &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 5_000 })
            .encode_frame(4)
            .unwrap(),
    )
    .unwrap();
    let (hdr, exited) = read_warden_frame(&mut conn);
    assert_eq!(hdr.correlation_id, 4);
    let socket_rec = match exited {
        WardenControlMessage::Exited(rec) => {
            assert_eq!(rec.job_id, JobId::new(2, 1));
            assert_eq!(rec.reason, ExitReason::Exited);
            assert_eq!(rec.exit_code, 0);
            rec
        }
        other => panic!(
            "expected Exited without preceding Ready, got {other:?} (stderr={:?})",
            stderr_cap.snapshot()
        ),
    };

    let status = warden
        .wait_timeout(Duration::from_secs(5))
        .expect("warden should exit cleanly");
    assert!(
        status.success(),
        "warden exited with {status} (stderr={:?})",
        stderr_cap.snapshot()
    );
    stdout_cap.join();
    stderr_cap.join();

    let journal_rec = ExitRecord::decode(&fs::read(&journal_path).expect("read exit journal"))
        .expect("decode exit journal");
    assert_eq!(journal_rec, socket_rec);
    assert!(!sock_path.exists());
}

#[test]
fn ready_from_guest_exit_before_ready_journals_and_sends_exited_without_ready() {
    let fixture_bytes = load_spinloop_fixture();
    let tmp = TempDir::new("rvisor-ready-early-exit");
    let sock_path = tmp.0.join("warden.sock");
    let blob_dir = tmp.0.join("blobs");
    let journal_path = tmp.0.join("exit.journal");

    let spec_blob = seed_spinloop_spec(&blob_dir, &fixture_bytes, &["spinloop", "--exit-now"]);

    let mut warden = spawn_ready_warden(&sock_path, &blob_dir, &journal_path);
    let stderr_cap = PipeCapture::spawn(warden.take_stderr());

    let mut conn = connect_with_retry(&sock_path, Duration::from_secs(3));
    let start = WardenControlMessage::StartColdBoot(WardenStartColdBoot {
        job_id: JobId::new(3, 1),
        worker_id: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        spec_blob,
        lease_deadline_ms: 30_000,
    });
    conn.write_all(&start.encode_frame(1).unwrap())
        .expect("send StartColdBoot");

    // Exit before readiness emits Exited directly with no preceding Ready.
    let (_, first) = read_warden_frame(&mut conn);
    let socket_rec = match first {
        WardenControlMessage::Exited(rec) => {
            assert_eq!(rec.record_version, RECORD_VERSION);
            assert_eq!(rec.job_id, JobId::new(3, 1));
            assert_eq!(rec.reason, ExitReason::Exited);
            assert_eq!(rec.exit_code, 0);
            rec
        }
        other => panic!(
            "expected Exited without preceding Ready, got {other:?} (stderr={:?})",
            stderr_cap.snapshot()
        ),
    };

    let status = warden
        .wait_timeout(Duration::from_secs(5))
        .expect("warden should exit cleanly");
    assert!(
        status.success(),
        "warden exited with {status} (stderr={:?})",
        stderr_cap.snapshot()
    );
    stderr_cap.join();

    let journal_rec = ExitRecord::decode(&fs::read(&journal_path).expect("read exit journal"))
        .expect("decode exit journal");
    assert_eq!(journal_rec, socket_rec);
    assert!(!sock_path.exists());
}

#[test]
fn ready_from_guest_start_from_manifest_sends_ready_immediately() {
    let fixture_bytes = load_spinloop_fixture();
    let tmp = TempDir::new("rvisor-ready-manifest");
    let blob_dir = tmp.0.join("blobs");
    // Default `spinloop` never writes `/run/rvisor/ready`.
    let spec_blob = seed_spinloop_spec(&blob_dir, &fixture_bytes, &["spinloop"]);
    let job_id = JobId::new(4, 1);

    // 1. Cold-boot without `--ready-from-guest` and capture a live snapshot.
    let sock_a = tmp.0.join("a.sock");
    let journal_a = tmp.0.join("a.journal");
    let mut cmd_a = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"));
    cmd_a
        .arg("--control-socket")
        .arg(&sock_a)
        .arg("--blob-dir")
        .arg(&blob_dir)
        .arg("--exit-journal")
        .arg(&journal_a)
        .env_remove("RVISOR_PLATFORM");
    let mut warden_a = ChildGuard::spawn(&mut cmd_a);
    let stdout_a = PipeCapture::spawn(warden_a.take_stdout());
    let stderr_a = PipeCapture::spawn(warden_a.take_stderr());

    let mut conn_a = connect_with_retry(&sock_a, Duration::from_secs(3));
    conn_a
        .write_all(
            &WardenControlMessage::StartColdBoot(WardenStartColdBoot {
                job_id,
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob,
                lease_deadline_ms: 30_000,
            })
            .encode_frame(1)
            .unwrap(),
        )
        .unwrap();
    assert_eq!(
        read_warden_frame(&mut conn_a).1,
        WardenControlMessage::Ready
    );
    stdout_a
        .wait_for_bytes(b"ready\n", Duration::from_secs(10))
        .expect("parent spinloop ready");

    conn_a
        .write_all(
            &WardenControlMessage::Snapshot(WardenSnapshot {
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Fork,
                parts: SnapshotParts::FS_AND_MEMORY,
            })
            .encode_frame(2)
            .unwrap(),
        )
        .unwrap();
    let manifest = match read_warden_frame(&mut conn_a).1 {
        WardenControlMessage::SnapshotCommitted(c) => c.manifest,
        other => panic!("expected SnapshotCommitted, got {other:?}"),
    };
    conn_a
        .write_all(
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 })
                .encode_frame(3)
                .unwrap(),
        )
        .unwrap();
    assert!(matches!(
        read_warden_frame(&mut conn_a).1,
        WardenControlMessage::Exited(_)
    ));
    assert!(
        warden_a
            .wait_timeout(Duration::from_secs(5))
            .expect("parent warden exit")
            .success()
    );
    stdout_a.join();
    stderr_a.join();

    // 2. Restore with `--ready-from-guest`: `Ready` must still be sent at launch.
    let sock_b = tmp.0.join("b.sock");
    let journal_b = tmp.0.join("b.journal");
    let mut warden_b = spawn_ready_warden(&sock_b, &blob_dir, &journal_b);
    let stderr_b = PipeCapture::spawn(warden_b.take_stderr());

    let mut conn_b = connect_with_retry(&sock_b, Duration::from_secs(3));
    conn_b
        .write_all(
            &WardenControlMessage::StartFromManifest(WardenStartFromManifest {
                job_id,
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(2),
                manifest,
                spec_blob: BlobId::ZERO,
                mode: SpawnMode::Resume,
                lease_deadline_ms: 30_000,
            })
            .encode_frame(1)
            .unwrap(),
        )
        .unwrap();
    let (hdr, msg) = read_warden_frame(&mut conn_b);
    assert_eq!(hdr.correlation_id, 1);
    assert_eq!(
        msg,
        WardenControlMessage::Ready,
        "StartFromManifest must send Ready immediately even with --ready-from-guest (stderr={:?})",
        stderr_b.snapshot()
    );

    conn_b
        .write_all(
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 5_000 })
                .encode_frame(2)
                .unwrap(),
        )
        .unwrap();
    match read_warden_frame(&mut conn_b).1 {
        WardenControlMessage::Exited(rec) => {
            assert_eq!(rec.reason, ExitReason::Exited);
            assert_eq!(rec.exit_code, 0);
        }
        other => panic!("expected Exited(0), got {other:?}"),
    }
    assert!(
        warden_b
            .wait_timeout(Duration::from_secs(5))
            .expect("restored warden exit")
            .success()
    );
    stderr_b.join();
}
