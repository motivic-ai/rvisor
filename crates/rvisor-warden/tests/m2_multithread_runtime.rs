#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! Full multi-threaded Rust `std` runtime workload under `rvisor-warden`.
//!
//! Compiles `tests/guests/mt_runtime.rs` as a static musl ELF for the host
//! architecture, executes it natively on the host Linux kernel as the oracle,
//! and then executes the exact same binary under `rvisor-warden` across
//! `PlatformBackend::Auto` (`SeccompTrapPlatform`) and
//! `PlatformBackend::Ptrace` for multiple iterations to expose concurrency
//! races. Verifies byte-for-byte stdout parity, `TaskExit::GroupExited(0)`,
//! and zero leaked frames on teardown.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::signal::{SIGKILL, SIGTERM};
use rvisor_kernel_sys::TaskExit;
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "rvisor-m2-mt-runtime-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Compile `crates/rvisor-warden/tests/guests/mt_runtime.rs` as a static musl
/// ELF for the host architecture inside `dir`.
fn build_mt_runtime(dir: &TempDir) -> (PathBuf, Vec<u8>) {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let src = manifest_dir.join("tests/guests/mt_runtime.rs");
    let target = if cfg!(target_arch = "x86_64") {
        "x86_64-unknown-linux-musl"
    } else {
        "aarch64-unknown-linux-musl"
    };
    let out = dir.0.join("mt-runtime");
    let status = Command::new("rustc")
        .args([
            "--edition=2024",
            "--target",
            target,
            "-C",
            "linker=rust-lld",
            "-C",
            "target-feature=+crt-static",
            "-C",
            "relocation-model=static",
            "-O",
            "-o",
        ])
        .arg(&out)
        .arg(&src)
        .status()
        .expect("invoke rustc for mt-runtime guest");
    assert!(status.success(), "building mt-runtime failed: {status}");
    let bytes = std::fs::read(&out).expect("read compiled mt-runtime ELF");
    (out, bytes)
}

fn run_native(bin: &Path, work_dir: &Path) -> Vec<u8> {
    std::fs::create_dir_all(work_dir).expect("create native work_dir");
    let output = Command::new(bin)
        .arg(work_dir)
        .output()
        .expect("execute mt-runtime natively");
    assert!(
        output.status.success(),
        "native mt-runtime failed: status={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "unexpected native stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn boot_mt_runtime(elf: Vec<u8>, arg: &str) -> ResolvedColdBoot {
    ResolvedColdBoot {
        rootfs: None,
        elf_bytes: elf,
        argv: vec![b"/bin/mt-runtime".to_vec(), arg.as_bytes().to_vec()],
        envp: Vec::new(),
        execfn: b"/bin/mt-runtime".to_vec(),
        tty: false,
    }
}

struct Console(
    Arc<Mutex<Vec<u8>>>,
    #[allow(dead_code)] std::sync::MutexGuard<'static, ()>,
);

impl Console {
    fn capture() -> Self {
        static LOCK: Mutex<()> = Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&buf);
        set_console_sink(Some(Arc::new(move |b: &[u8]| {
            sink.lock().unwrap().extend_from_slice(b)
        })));
        Self(buf, lock)
    }

    fn bytes(&self) -> Vec<u8> {
        self.0.lock().unwrap().clone()
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        set_console_sink(None);
    }
}

#[test]
fn multithreaded_rust_std_runtime_matches_native_linux() {
    let dir = TempDir::new();
    let (bin_path, elf_bytes) = build_mt_runtime(&dir);

    let native_stdout = run_native(&bin_path, &dir.0.join("native-tmp"));
    let native_text = String::from_utf8_lossy(&native_stdout);
    for phase in [
        "phase1=ok",
        "phase2=ok",
        "phase3=ok",
        "phase4=ok",
        "phase5=worker_exit_group",
    ] {
        assert!(
            native_text.contains(phase),
            "native stdout missing {phase:?}:\n{native_text}"
        );
    }

    const ITERATIONS: usize = 5;
    for backend in [PlatformBackend::Auto, PlatformBackend::Ptrace] {
        for iter in 0..ITERATIONS {
            let console = Console::capture();
            let mut sb = RunningSandbox::launch_on_backend(
                backend,
                boot_mt_runtime(elf_bytes.clone(), "/tmp"),
            )
            .unwrap_or_else(|e| panic!("launch failed ({backend:?} iter={iter}): {e}"));
            let done = sb
                .recv_completion_timeout(Duration::from_secs(90))
                .unwrap_or_else(|| {
                    let _ = sb.send_sigkill();
                    panic!(
                        "guest timed out ({backend:?} iter={iter}); partial stdout:\n{}",
                        String::from_utf8_lossy(&console.bytes())
                    );
                });
            let got_bytes = console.bytes();
            assert_eq!(
                done.result,
                Ok(TaskExit::GroupExited(0)),
                "unexpected exit ({backend:?} iter={iter}); stdout:\n{}",
                String::from_utf8_lossy(&got_bytes)
            );
            assert_eq!(
                got_bytes,
                native_stdout,
                "stdout mismatch vs native ({backend:?} iter={iter})\n--- native ---\n{}\n--- rvisor ---\n{}",
                native_text,
                String::from_utf8_lossy(&got_bytes)
            );
            assert_eq!(
                done.live_frames_after_teardown, 0,
                "leaked frames after teardown ({backend:?} iter={iter})"
            );
            assert!(
                done.stats.is_some_and(|s| s.syscalls > 0),
                "expected nonzero syscall count ({backend:?} iter={iter})"
            );
        }
    }
}

#[test]
fn multithreaded_rust_std_signal_termination_is_leak_free() {
    let dir = TempDir::new();
    let (_bin_path, elf_bytes) = build_mt_runtime(&dir);

    for backend in [PlatformBackend::Auto, PlatformBackend::Ptrace] {
        for signo in [SIGTERM, SIGKILL] {
            let console = Console::capture();
            let mut sb = RunningSandbox::launch_on_backend(
                backend,
                boot_mt_runtime(elf_bytes.clone(), "--hold"),
            )
            .unwrap_or_else(|e| panic!("launch --hold failed ({backend:?} sig={signo}): {e}"));

            let deadline = Instant::now() + Duration::from_secs(30);
            while !String::from_utf8_lossy(&console.bytes()).contains("hold=ready") {
                assert!(
                    Instant::now() < deadline,
                    "guest never reached hold=ready ({backend:?} sig={signo}); stdout:\n{}",
                    String::from_utf8_lossy(&console.bytes())
                );
                std::thread::sleep(Duration::from_millis(5));
            }

            if signo == SIGTERM {
                sb.send_sigterm().expect("send SIGTERM");
            } else {
                sb.send_sigkill().expect("send SIGKILL");
            }

            let done = sb
                .recv_completion_timeout(Duration::from_secs(30))
                .unwrap_or_else(|| {
                    let _ = sb.send_sigkill();
                    panic!("guest did not terminate on signal {signo} ({backend:?})");
                });
            assert_eq!(
                done.result,
                Ok(TaskExit::Signaled {
                    signo,
                    core_dump: false
                }),
                "unexpected exit for signal {signo} ({backend:?})"
            );
            assert_eq!(
                done.live_frames_after_teardown, 0,
                "leaked frames after signal {signo} teardown ({backend:?})"
            );
        }
    }
}
