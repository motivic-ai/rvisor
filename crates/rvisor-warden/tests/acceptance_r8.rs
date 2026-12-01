#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]

//! Black-box acceptance tests for Package R8 (`rvisor-warden` binary).
//!
//! Launches the `rvisor-warden` binary with fresh temporary directories and
//! speaks `rvisor_protocol::WardenControlMessage` over its listening Unix socket.
//! Runs live on Linux `aarch64` and `x86_64` (default `SeccompTrapPlatform`, plus
//! explicit `PtracePlatform`, and `KvmPlatform` on `x86_64`).

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, FrameHeader, JobId, PlacementEpoch, RECORD_VERSION,
    WardenControlMessage, WardenStartColdBoot, WardenTerminate,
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
            thread::sleep(Duration::from_millis(20));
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

fn load_fixture(name: &str) -> Vec<u8> {
    let (env_var, subdir, target_triple) = fixture_arch_config();
    if let Some(dir) = std::env::var_os(env_var) {
        let p = PathBuf::from(dir).join(name);
        if p.is_file() {
            return fs::read(&p)
                .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", p.display()));
        }
    }

    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf();
    let fallback = workspace_root
        .join("target")
        .join("fixtures")
        .join(subdir)
        .join(name);
    let src_rel = match name {
        "spinloop" => "fixtures/spinloop.rs",
        "spinloop-raw-sigaction" => "fixtures/spinloop_raw_sigaction.rs",
        other => panic!(
            "unknown fixture `{other}` and {} does not exist (run `cargo xtask fixtures`)",
            fallback.display()
        ),
    };
    let src = workspace_root.join(src_rel);

    let fallback_fresh = fallback.is_file()
        && match (
            fs::metadata(&fallback).and_then(|m| m.modified()),
            fs::metadata(&src).and_then(|m| m.modified()),
        ) {
            (Ok(bin_m), Ok(src_m)) => bin_m >= src_m,
            _ => true,
        };
    if fallback_fresh {
        return fs::read(&fallback).unwrap_or_else(|e| {
            panic!(
                "failed to read fixture `{name}` from {}: {e}",
                fallback.display()
            )
        });
    }

    // Plain `cargo test --workspace` may run before `cargo xtask fixtures`; compile
    // the fixture on demand inside an RAII TempDir so panics never leak artifacts.
    let build_dir = TempDir::new("rvisor-r8-fixture");
    let tmp_out = build_dir.0.join(name);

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
        .unwrap_or_else(|e| {
            panic!(
                "failed to invoke rustc to build {target_triple} fixture `{name}` (run `cargo xtask fixtures`): {e}"
            )
        });
    assert!(
        status.success(),
        "{target_triple} fixture `{name}` missing/stale at {} and on-demand rustc build exited with {status} (run `cargo xtask fixtures`)",
        fallback.display()
    );
    fs::read(&tmp_out).unwrap_or_else(|e| panic!("failed to read compiled fixture `{name}`: {e}"))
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
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Err(e) => panic!(
                "rvisor-warden did not bind control socket {} within {:?}: {e}",
                sock.display(),
                timeout
            ),
        }
    }
}

fn read_warden_frame(stream: &mut UnixStream) -> WardenControlMessage {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read frame header");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode frame header");
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload).expect("read frame payload");
    full.extend_from_slice(&payload);
    let (_, msg) = WardenControlMessage::decode_frame(&full).expect("decode warden frame");
    msg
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
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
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

fn run_fixture_cold_boot_and_sigterm(fixture_name: &str, platform_override: Option<&str>) {
    let fixture_bytes = load_fixture(fixture_name);

    let tmp = TempDir::new("rvisor-r8");
    let sock_path = tmp.0.join("warden.sock");
    let blob_dir = tmp.0.join("blobs");
    let journal_path = tmp.0.join("exit.journal");

    // Populate B0 LocalDirStore with the fixture ELF data blob and ColdBootSpec index blob.
    let store = LocalDirStore::open(&blob_dir).expect("open LocalDirStore");
    let (elf_blob_id, _) = store
        .put_data(&fixture_bytes)
        .expect("store fixture ELF data blob");
    let spec = ColdBootSpec {
        image: elf_blob_id,
        argv: vec![fixture_name.to_owned()],
        env: vec![],
        tty: false,
        options: Default::default(),
    };
    let (spec_blob, _) = store
        .put_cold_boot_spec(&spec)
        .expect("store ColdBootSpec index blob");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"));
    cmd.arg("--control-socket")
        .arg(&sock_path)
        .arg("--blob-dir")
        .arg(&blob_dir)
        .arg("--exit-journal")
        .arg(&journal_path);
    if let Some(plat) = platform_override {
        cmd.env("RVISOR_PLATFORM", plat);
    } else {
        cmd.env_remove("RVISOR_PLATFORM");
    }
    let mut warden = ChildGuard::spawn(&mut cmd);
    let stdout_cap = PipeCapture::spawn(warden.take_stdout());
    let stderr_cap = PipeCapture::spawn(warden.take_stderr());

    let mut conn = connect_with_retry(&sock_path, Duration::from_secs(2));
    let start = WardenControlMessage::StartColdBoot(WardenStartColdBoot {
        job_id: JobId::new(1, 1),
        worker_id: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        spec_blob,
        lease_deadline_ms: 30_000,
    });
    conn.write_all(&start.encode_frame(1).unwrap())
        .expect("send StartColdBoot");

    assert_eq!(read_warden_frame(&mut conn), WardenControlMessage::Ready);

    // Wait for `ready\n` emitted by the fixture once its SIGTERM handler is installed
    // so there is zero startup/SIGTERM race (Issue #34).
    if let Err(captured) = stdout_cap.wait_for_bytes(b"ready\n", Duration::from_secs(10)) {
        panic!(
            "fixture `{fixture_name}` did not emit `ready\\n` on stdout (stdout={:?}, stderr={:?})",
            String::from_utf8_lossy(&captured),
            stderr_cap.snapshot()
        );
    }

    let term = WardenControlMessage::Terminate(WardenTerminate { grace_ms: 5_000 });
    conn.write_all(&term.encode_frame(2).unwrap())
        .expect("send Terminate");

    let exited = read_warden_frame(&mut conn);
    let socket_rec = match exited {
        WardenControlMessage::Exited(rec) => {
            assert_eq!(rec.record_version, RECORD_VERSION);
            assert_eq!(rec.job_id, JobId::new(1, 1));
            assert_eq!(rec.worker_id, 1);
            assert_eq!(rec.attempt, Attempt(1));
            assert_eq!(rec.epoch, PlacementEpoch(1));
            assert_eq!(rec.reason, ExitReason::Exited);
            assert_eq!(rec.exit_code, 0);
            rec
        }
        other => panic!(
            "expected WardenControlMessage::Exited(0), got {other:?} (stderr={:?})",
            stderr_cap.snapshot()
        ),
    };

    let status = warden
        .wait_timeout(Duration::from_secs(5))
        .expect("warden should exit cleanly after guest terminates");
    assert!(
        status.success(),
        "warden exited with {status} (stderr={:?})",
        stderr_cap.snapshot()
    );

    stdout_cap.join();
    stderr_cap.join();

    let journal_bytes = fs::read(&journal_path).expect("exit journal written");
    let rec = ExitRecord::decode(&journal_bytes).expect("decode ExitRecord from exit journal");
    assert_eq!(rec, socket_rec);
    assert_eq!(rec.reason, ExitReason::Exited);
    assert_eq!(rec.exit_code, 0);
    assert!(
        !sock_path.exists(),
        "warden must unlink control socket {} on clean exit",
        sock_path.display()
    );
}

#[test]
fn r8_cold_boot_spinloop_sigterm_exits_zero_and_journals() {
    run_fixture_cold_boot_and_sigterm("spinloop", None);
}

#[test]
fn r8_cold_boot_raw_sigaction_trampoline_exits_zero() {
    run_fixture_cold_boot_and_sigterm("spinloop-raw-sigaction", None);
}

#[test]
fn r8_cold_boot_spinloop_sigterm_on_ptrace() {
    run_fixture_cold_boot_and_sigterm("spinloop", Some("ptrace"));
}

#[test]
fn r8_cold_boot_raw_sigaction_trampoline_on_ptrace() {
    run_fixture_cold_boot_and_sigterm("spinloop-raw-sigaction", Some("ptrace"));
}

#[test]
fn r8_cold_boot_spinloop_sigterm_on_systrap() {
    run_fixture_cold_boot_and_sigterm("spinloop", Some("systrap"));
}

#[cfg(target_arch = "x86_64")]
#[test]
fn r8_cold_boot_spinloop_sigterm_on_kvm() {
    match rvisor_kernel_platform::KvmPlatform::new() {
        Ok(plat) => drop(plat),
        Err(rvisor_kernel_core::PlatformError::Unsupported) => {
            eprintln!("skipping r8_cold_boot_spinloop_sigterm_on_kvm: KvmPlatform unsupported");
            return;
        }
        Err(err) => panic!("unexpected KvmPlatform probe failure: {err}"),
    }
    run_fixture_cold_boot_and_sigterm("spinloop", Some("kvm"));
}
