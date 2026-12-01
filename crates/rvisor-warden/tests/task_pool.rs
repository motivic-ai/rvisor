#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! End-to-end Linux integration tests for `WardenSpawner` thread/vCPU pooling:
//! 1. Live STW snapshot & restore while parked worker threads (and cached vCPUs)
//!    exist: parked threads/vCPUs never appear in `manifest.live_tasks`, and
//!    both original teardown and restored execution succeed leak-free.
//! 2. Cross-task register and floating-point isolation across reused threads
//!    and vCPUs (both same-address-space threads and cross-address-space child
//!    processes) across `SeccompTrap`, `Ptrace`, and (when available) `Kvm`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_kernel_abi::signal::SIGKILL;
use rvisor_kernel_sys::TaskExit;
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden::fs_mount::{RootSource, SandboxFsConfig};
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};
use rvisor_warden_snapshot::{CaptureOptions, RestoreOptions};

const HOST_ARCH: HostArch = if cfg!(target_arch = "x86_64") {
    HostArch::X86_64
} else {
    HostArch::Arm64
};

const GUEST_SRC: &str = r#"
use std::env;
use std::io::Write;
use std::process::Command;
use std::thread;
use std::time::Duration;

fn fp_checksum(seed: u64) -> u64 {
    let mut a = (seed as f64) * 1.375 + 0.5;
    let mut b = (seed as f64) * 0.625 + 1.25;
    for i in 1..=64u64 {
        a = a * 1.000_976_562_5 + (i as f64) * 0.125;
        b = b + a * 0.0625;
    }
    a.to_bits() ^ b.to_bits().rotate_left(17)
}

fn spawn_child(seed: u64) {
    let status = Command::new("/guest")
        .arg("child")
        .arg(seed.to_string())
        .status()
        .expect("spawn child");
    assert!(status.success(), "child {seed} failed: {status}");
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.get(1).map(String::as_str) == Some("child") {
        let seed: u64 = args[2].parse().expect("seed");
        let got = fp_checksum(seed);
        let want = fp_checksum(seed);
        assert_eq!(got, want);
        std::process::exit(0);
    }

    if args.get(1).map(String::as_str) == Some("fp_churn") {
        for round in 0..8u64 {
            let handles: Vec<_> = (0..3u64)
                .map(|i| {
                    let s = round * 10 + i + 1;
                    thread::spawn(move || fp_checksum(s))
                })
                .collect();
            for (i, h) in handles.into_iter().enumerate() {
                let s = round * 10 + (i as u64) + 1;
                assert_eq!(h.join().unwrap(), fp_checksum(s));
            }
            spawn_child(round + 100);
        }
        let _ = std::io::stdout().write_all(b"FP_CHURN_OK\n");
        let _ = std::io::stdout().flush();
        return;
    }

    // Default mode ("snapshot"): park multiple worker threads from concurrent
    // and sequential threads, wait for a live snapshot, then run more threads
    // after restore.
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
    let handles: Vec<_> = (0..4u64)
        .map(|i| {
            let b = std::sync::Arc::clone(&barrier);
            thread::spawn(move || {
                b.wait();
                fp_checksum(i + 1)
            })
        })
        .collect();
    for (i, h) in handles.into_iter().enumerate() {
        assert_eq!(h.join().unwrap(), fp_checksum((i as u64) + 1));
    }
    for i in 0..4u64 {
        let s = i + 10;
        let h = thread::spawn(move || fp_checksum(s));
        assert_eq!(h.join().unwrap(), fp_checksum(s));
    }

    let _ = std::io::stdout().write_all(b"PARKED_READY\n");
    let _ = std::io::stdout().flush();

    for _ in 0..60 {
        thread::sleep(Duration::from_millis(10));
    }

    for i in 0..4u64 {
        let s = i + 20;
        let h = thread::spawn(move || fp_checksum(s));
        assert_eq!(h.join().unwrap(), fp_checksum(s));
    }
    let _ = std::io::stdout().write_all(b"AFTER_RESTORE_OK\n");
    let _ = std::io::stdout().flush();
}
"#;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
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

struct ConsoleCapture {
    buf: Arc<(Mutex<Vec<u8>>, Condvar)>,
    _lock: MutexGuard<'static, ()>,
}

impl ConsoleCapture {
    fn new() -> Self {
        static LOCK: Mutex<()> = Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let buf = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
        let sink = Arc::clone(&buf);
        set_console_sink(Some(Arc::new(move |bytes: &[u8]| {
            let (m, cv) = &*sink;
            m.lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(bytes);
            cv.notify_all();
        })));
        Self { buf, _lock: lock }
    }

    fn clear(&self) {
        let (m, _) = &*self.buf;
        m.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    fn text(&self) -> String {
        let (m, _) = &*self.buf;
        String::from_utf8_lossy(&m.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    }

    fn wait_for(&self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let (m, cv) = &*self.buf;
        let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if String::from_utf8_lossy(&g).contains(needle) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            g = cv
                .wait_timeout(g, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

impl Drop for ConsoleCapture {
    fn drop(&mut self) {
        set_console_sink(None);
    }
}

fn compile_guest(dir: &Path) -> (PathBuf, Vec<u8>) {
    let src = dir.join("guest.rs");
    let rootfs = dir.join("rootfs");
    fs::create_dir_all(&rootfs).expect("create rootfs");
    let bin = rootfs.join("guest");
    fs::write(&src, GUEST_SRC).expect("write guest source");

    let target = if cfg!(target_arch = "x86_64") {
        "x86_64-unknown-linux-musl"
    } else {
        "aarch64-unknown-linux-musl"
    };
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
        .arg(&bin)
        .arg(&src)
        .status()
        .expect("compile static musl guest binary");
    assert!(status.success(), "rustc failed: {status}");
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).expect("chmod guest");
    let bytes = fs::read(&bin).expect("read compiled guest");
    (rootfs, bytes)
}

fn available_backends() -> Vec<PlatformBackend> {
    let mut backends = vec![PlatformBackend::SeccompTrap, PlatformBackend::Ptrace];
    if cfg!(target_arch = "x86_64")
        && fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .is_ok()
    {
        backends.push(PlatformBackend::Kvm);
    }
    backends
}

#[test]
fn live_snapshot_and_restore_with_parked_task_threads_across_backends() {
    let dir = TempDir::new("rvisor-task-pool-snap");
    let (_rootfs, elf) = compile_guest(dir.path());

    for (idx, backend) in available_backends().into_iter().enumerate() {
        let console = ConsoleCapture::new();
        let boot = ResolvedColdBoot {
            rootfs: None,
            elf_bytes: elf.clone(),
            argv: vec![b"/guest".to_vec(), b"snapshot".to_vec()],
            envp: Vec::new(),
            execfn: b"/guest".to_vec(),
            tty: false,
        };
        let mut sb = RunningSandbox::launch_on_backend(backend, boot).expect("launch guest");
        assert!(
            console.wait_for("PARKED_READY\n", Duration::from_secs(30)),
            "{backend:?}: guest never reached PARKED_READY; output={:?}",
            console.text()
        );

        let store: Arc<dyn BlobStore> = Arc::new(
            LocalDirStore::open(dir.path().join(format!("blobs-{idx}")))
                .expect("open LocalDirStore"),
        );
        let committed = sb
            .snapshot_live(
                &store,
                CaptureOptions::durable_full(JobId::new(1, 400 + idx as u64), HOST_ARCH),
            )
            .expect("snapshot_live with parked threads");

        assert_eq!(
            committed.manifest.live_tasks.len(),
            1,
            "{backend:?}: parked threads/vCPUs must not appear in manifest.live_tasks"
        );
        assert_eq!(
            committed.manifest.live_tasks[0].tid, 1,
            "{backend:?}: only init task (tid 1) should be captured"
        );

        sb.send_sigkill().expect("SIGKILL original");
        let done = sb
            .recv_completion_timeout(Duration::from_secs(30))
            .expect("original exited");
        assert_eq!(
            done.result,
            Ok(TaskExit::Signaled {
                signo: SIGKILL,
                core_dump: false
            }),
            "{backend:?}"
        );
        assert_eq!(done.live_frames_after_teardown, 0, "{backend:?}");

        console.clear();
        let restore_opts = RestoreOptions::clone_sandbox(1, JobId::new(1, 500 + idx as u64), None);
        let (mut restored, _) = RunningSandbox::restore_on_backend(
            backend,
            &store,
            &committed.manifest_id,
            restore_opts,
        )
        .expect("restore_on_backend");
        let restored_done = restored
            .recv_completion_timeout(Duration::from_secs(30))
            .expect("restored guest exited");
        assert_eq!(
            restored_done.result,
            Ok(TaskExit::GroupExited(0)),
            "{backend:?}: restored guest failed; output={:?}",
            console.text()
        );
        assert!(
            console.text().contains("AFTER_RESTORE_OK\n"),
            "{backend:?}: missing AFTER_RESTORE_OK; output={:?}",
            console.text()
        );
        assert_eq!(restored_done.live_frames_after_teardown, 0, "{backend:?}");
    }
}

#[test]
fn cross_task_fp_isolation_on_reused_vcpus() {
    let dir = TempDir::new("rvisor-task-pool-fp");
    let (rootfs, elf) = compile_guest(dir.path());

    for backend in available_backends() {
        let console = ConsoleCapture::new();
        let boot = ResolvedColdBoot {
            rootfs: None,
            elf_bytes: elf.clone(),
            argv: vec![b"/guest".to_vec(), b"fp_churn".to_vec()],
            envp: Vec::new(),
            execfn: b"/guest".to_vec(),
            tty: false,
        };
        let fs_cfg = SandboxFsConfig::with_root(RootSource::HostDir(rootfs.clone()));
        let mut sb =
            RunningSandbox::launch_with_fs(backend, boot, fs_cfg).expect("launch fp_churn");
        let done = sb
            .recv_completion_timeout(Duration::from_secs(60))
            .expect("fp_churn exited");
        assert_eq!(
            done.result,
            Ok(TaskExit::GroupExited(0)),
            "{backend:?}: fp_churn failed; output={:?}",
            console.text()
        );
        assert!(
            console.text().contains("FP_CHURN_OK\n"),
            "{backend:?}: missing FP_CHURN_OK; output={:?}",
            console.text()
        );
        assert_eq!(done.live_frames_after_teardown, 0, "{backend:?}");
    }
}
