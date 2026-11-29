#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! Multi-task guests through `rvisor-warden`: one host thread and vCPU per guest
//! task, a live snapshot that stops all of them, and leak-free teardown.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_kernel_abi::signal::SIGKILL;
use rvisor_kernel_sys::TaskExit;
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden::error::WardenError;
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};
use rvisor_warden_snapshot::{CaptureOptions, SnapshotError};

const HOST_ARCH: HostArch = if cfg!(target_arch = "x86_64") {
    HostArch::X86_64
} else {
    HostArch::Arm64
};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "rvisor-m2-multitask-{}-{}",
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

/// `fixtures/proc_model.rs` for the host arch (prebuilt or compiled on demand).
fn proc_model(dir: &TempDir) -> Vec<u8> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (target, subdir) = if cfg!(target_arch = "x86_64") {
        ("x86_64-unknown-linux-musl", "x86_64-linux-musl")
    } else {
        ("aarch64-unknown-linux-musl", "aarch64-linux-musl")
    };
    let src = root.join("fixtures/proc_model.rs");
    let prebuilt = root.join("target/fixtures").join(subdir).join("proc-model");
    let fresh = std::fs::metadata(&prebuilt)
        .and_then(|b| Ok(b.modified()? >= std::fs::metadata(&src)?.modified()?))
        .unwrap_or(false);
    if fresh {
        return std::fs::read(&prebuilt).unwrap();
    }
    let out = dir.0.join("proc-model");
    let status = std::process::Command::new("rustc")
        .current_dir(&root)
        .args([
            "--edition=2024",
            "--target",
            target,
            "-C",
            "linker=rust-lld",
        ])
        .args([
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
        .expect("rustc for proc-model (or run `cargo xtask fixtures`)");
    assert!(status.success(), "building proc-model failed: {status}");
    std::fs::read(&out).unwrap()
}

fn boot(elf: Vec<u8>, mode: &str) -> ResolvedColdBoot {
    ResolvedColdBoot {
        elf_bytes: elf,
        argv: vec![b"/bin/proc-model".to_vec(), mode.as_bytes().to_vec()],
        envp: Vec::new(),
        execfn: b"/bin/proc-model".to_vec(),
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

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        set_console_sink(None);
    }
}

#[test]
fn warden_runs_threads_and_forked_processes_leak_free() {
    let dir = TempDir::new();
    let elf = proc_model(&dir);
    for backend in [PlatformBackend::Auto, PlatformBackend::Ptrace] {
        for (mode, want) in [
            ("fork", "fork ok\n"),
            ("vfork", "vfork ok\n"),
            ("threads", "threads ok\n"),
        ] {
            let console = Console::capture();
            let mut sb = RunningSandbox::launch_on_backend(backend, boot(elf.clone(), mode))
                .expect("launch proc-model");
            let done = sb
                .recv_completion_timeout(Duration::from_secs(60))
                .expect("guest finished");
            assert_eq!(
                done.result,
                Ok(TaskExit::GroupExited(0)),
                "{backend:?} {mode}"
            );
            assert_eq!(console.text(), want, "{backend:?} {mode}");
            assert_eq!(done.live_frames_after_teardown, 0, "{backend:?} {mode}");
            assert!(done.stats.is_some_and(|s| s.syscalls > 0));
        }
    }
}

/// A syscall result the kernel writes into a writable and executable private page reaches
/// the guest after a fork write-protected that page, also when the page holds a hot
/// syscall site (x86-64 `SeccompTrapPlatform` patches such sites in its own copy of a
/// page it maps without write).
#[cfg(target_arch = "x86_64")]
#[test]
fn warden_kernel_writes_reach_a_write_protected_exec_page_after_fork() {
    let dir = TempDir::new();
    let elf = proc_model(&dir);
    for backend in [PlatformBackend::SeccompTrap, PlatformBackend::Ptrace] {
        let console = Console::capture();
        let mut sb = RunningSandbox::launch_on_backend(backend, boot(elf.clone(), "rwx-fork"))
            .expect("launch proc-model");
        let done = sb
            .recv_completion_timeout(Duration::from_secs(60))
            .expect("guest finished");
        assert_eq!(console.text(), "rwx-fork ok\n", "{backend:?}");
        assert_eq!(done.result, Ok(TaskExit::GroupExited(0)), "{backend:?}");
        assert_eq!(done.live_frames_after_teardown, 0, "{backend:?}");
    }
}

/// A live snapshot of a multi-task guest (two threads blocked in `futex`, a
/// spinning child process, a parent in `wait4`) is refused before stop-the-world
/// instead of describing only init's address space (multi-process snapshot is
/// M3 work). The guest keeps running and dies cleanly. Stop-the-world parking
/// of every task is covered by `live_*_stw_parks_every_task` in kernel-sys.
#[test]
fn live_snapshot_of_multitask_guest_is_refused_without_hanging() {
    let dir = TempDir::new();
    let elf = proc_model(&dir);
    let console = Console::capture();
    let mut sb = RunningSandbox::launch_native(boot(elf, "spin")).expect("launch spin");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !console.text().contains("spinning") {
        assert!(Instant::now() < deadline, "guest never started spinning");
        std::thread::sleep(Duration::from_millis(5));
    }
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(dir.0.join("blobs")).expect("open LocalDirStore"));
    let started = Instant::now();
    let res = sb.snapshot_live(
        &store,
        CaptureOptions::durable_full(JobId::new(9, 1), HOST_ARCH),
    );
    assert!(started.elapsed() < Duration::from_secs(20));
    match res {
        Err(WardenError::Snapshot(SnapshotError::InvalidArgument(msg))) => {
            assert!(msg.contains("more than one task"), "{msg}")
        }
        other => panic!(
            "expected the multi-task refusal, got {:?}",
            other.map(|_| ())
        ),
    }

    sb.send_sigkill().expect("SIGKILL");
    let done = sb
        .recv_completion_timeout(Duration::from_secs(30))
        .expect("guest died");
    assert_eq!(
        done.result,
        Ok(TaskExit::Signaled {
            signo: SIGKILL,
            core_dump: false
        })
    );
    assert_eq!(done.live_frames_after_teardown, 0);
}
