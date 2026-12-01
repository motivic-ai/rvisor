#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! End-to-end Linux integration tests for `WardenSpawner` thread pooling:
//! 1. Live full and delta STW snapshots and restores while parked worker threads
//!    exist: parked threads never appear in `manifest.live_tasks`, a page dirtied
//!    by an exited thread before parking is preserved in a delta snapshot, and
//!    teardown leaves zero live frames.
//! 2. Cross-task floating-point isolation across reused threads (same-space
//!    threads and child processes) against independently computed expectations.
//! 3. Cross-task `fs`/`gs` null-selector and `MXCSR` rounding-mode isolation on
//!    x86-64 `SeccompTrap`, `Ptrace`, and (when available) `Kvm`.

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
use rvisor_warden_snapshot::{CaptureOptions, RestoreOptions, SnapshotMode};

const HOST_ARCH: HostArch = if cfg!(target_arch = "x86_64") {
    HostArch::X86_64
} else {
    HostArch::Arm64
};

fn expected_fp_checksum(seed: u64) -> u64 {
    let mut a = (seed as f64) * 1.375 + 0.5;
    let mut b = (seed as f64) * 0.625 + 1.25;
    for i in 1..=64u64 {
        a = a * 1.000_976_562_5 + (i as f64) * 0.125;
        b += a * 0.0625;
    }
    a.to_bits() ^ b.to_bits().rotate_left(17)
}

const GUEST_SRC: &str = r#"
use std::env;
use std::io::Write;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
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

fn spawn_child(seed: u64, want: u64) {
    let status = Command::new("/guest")
        .arg("child")
        .arg(seed.to_string())
        .arg(want.to_string())
        .status()
        .expect("spawn child");
    assert!(status.success(), "child {seed} failed: {status}");
}

#[cfg(target_arch = "x86_64")]
fn run_fs_gs_mxcsr() {
    use core::arch::asm;
    use std::sync::atomic::{AtomicU32, AtomicU64};

    const CLONE_VM: u64 = 0x0000_0100;
    const CLONE_FS: u64 = 0x0000_0200;
    const CLONE_FILES: u64 = 0x0000_0400;
    const CLONE_SIGHAND: u64 = 0x0000_0800;
    const CLONE_THREAD: u64 = 0x0001_0000;
    const CLONE_SETTLS: u64 = 0x0008_0000;
    const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;
    const FLAGS: u64 = CLONE_VM
        | CLONE_FS
        | CLONE_FILES
        | CLONE_SIGHAND
        | CLONE_THREAD
        | CLONE_SETTLS
        | CLONE_CHILD_CLEARTID;

    const TLS_SENTINEL: u64 = 0x5256_4953_4f52_544c;
    const DEFAULT_MXCSR: u32 = 0x1f80;
    const MUTATED_MXCSR: u32 = 0x7f80;

    #[repr(align(4096))]
    struct AlignedPage([u8; 4096]);

    let mut stack = Box::new(AlignedPage([0u8; 4096]));
    let mut tls = Box::new(AlignedPage([0u8; 4096]));
    tls.0[..8].copy_from_slice(&TLS_SENTINEL.to_ne_bytes());

    let ctid = AtomicU32::new(0);
    let obs_fs0 = AtomicU64::new(0);
    let obs_mxcsr = AtomicU32::new(0);
    let mxcsr_mut: u32 = MUTATED_MXCSR;
    let mxcsr_def: u32 = DEFAULT_MXCSR;

    let stack_top = unsafe { stack.0.as_mut_ptr().add(4096) } as u64;
    let tls_addr = tls.0.as_ptr() as u64;

    unsafe {
        asm!("ldmxcsr [{}]", in(reg) &mxcsr_def, options(nostack));
    }

    for _ in 0..4 {
        obs_fs0.store(0, Ordering::Release);
        obs_mxcsr.store(0, Ordering::Release);

        ctid.store(1, Ordering::Release);
        let tid1: i64;
        unsafe {
            asm!(
                "syscall",
                "test rax, rax",
                "jnz 2f",
                "ldmxcsr dword ptr [r12]",
                "xor eax, eax",
                "mov fs, ax",
                "mov gs, ax",
                "mov eax, 60",
                "xor edi, edi",
                "syscall",
                "2:",
                inlateout("rax") 56i64 => tid1,
                in("rdi") FLAGS,
                in("rsi") stack_top,
                in("rdx") 0u64,
                in("r10") &ctid as *const AtomicU32 as u64,
                in("r8") tls_addr,
                in("r12") &mxcsr_mut as *const u32 as u64,
                out("rcx") _,
                out("r11") _,
            );
        }
        assert!(tid1 > 0, "clone task 1 failed: {tid1}");
        while ctid.load(Ordering::Acquire) != 0 {
            thread::sleep(Duration::from_millis(1));
        }
        // Let task 1's worker thread finish teardown and park before spawning task 2.
        thread::sleep(Duration::from_millis(5));

        ctid.store(1, Ordering::Release);
        let tid2: i64;
        unsafe {
            asm!(
                "syscall",
                "test rax, rax",
                "jnz 2f",
                "mov rax, qword ptr fs:[0]",
                "mov qword ptr [r12], rax",
                "stmxcsr dword ptr [r13]",
                "cmp rax, r14",
                "jne 3f",
                "mov eax, dword ptr [r13]",
                "cmp eax, 0x1f80",
                "jne 3f",
                "mov eax, 60",
                "xor edi, edi",
                "syscall",
                "3:",
                "mov eax, 231",
                "mov edi, 1",
                "syscall",
                "2:",
                inlateout("rax") 56i64 => tid2,
                in("rdi") FLAGS,
                in("rsi") stack_top,
                in("rdx") 0u64,
                in("r10") &ctid as *const AtomicU32 as u64,
                in("r8") tls_addr,
                in("r12") &obs_fs0 as *const AtomicU64 as u64,
                in("r13") &obs_mxcsr as *const AtomicU32 as u64,
                in("r14") TLS_SENTINEL,
                out("rcx") _,
                out("r11") _,
            );
        }
        assert!(tid2 > 0, "clone task 2 failed: {tid2}");
        while ctid.load(Ordering::Acquire) != 0 {
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(5));

        assert_eq!(obs_fs0.load(Ordering::Acquire), TLS_SENTINEL);
        assert_eq!(obs_mxcsr.load(Ordering::Acquire), DEFAULT_MXCSR);
    }

    let _ = std::io::stdout().write_all(b"FS_GS_MXCSR_OK\n");
    let _ = std::io::stdout().flush();
}

#[repr(align(4096))]
struct AlignedAtomicPage([AtomicU8; 4096]);

fn run_delta_snapshot() {
    let page = Arc::new(AlignedAtomicPage(std::array::from_fn(|_| AtomicU8::new(0x11))));

    let _ = std::io::stdout().write_all(b"BASE_READY\n");
    let _ = std::io::stdout().flush();

    for _ in 0..50 {
        thread::sleep(Duration::from_millis(10));
    }

    let worker_page = Arc::clone(&page);
    thread::spawn(move || {
        for b in &worker_page.0 {
            b.store(0xA5, Ordering::Release);
        }
    })
    .join()
    .expect("dirty worker join");
    thread::sleep(Duration::from_millis(10));

    let _ = std::io::stdout().write_all(b"DIRTY_PARKED\n");
    let _ = std::io::stdout().flush();

    for _ in 0..60 {
        thread::sleep(Duration::from_millis(10));
    }

    assert!(page.0.iter().all(|b| b.load(Ordering::Acquire) == 0xA5));
    let _ = std::io::stdout().write_all(b"DELTA_RESTORE_OK\n");
    let _ = std::io::stdout().flush();
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.get(1).map(String::as_str) == Some("child") {
        let seed: u64 = args[2].parse().expect("seed");
        let want: u64 = args[3].parse().expect("want");
        assert_eq!(fp_checksum(seed), want);
        std::process::exit(0);
    }

    if args.get(1).map(String::as_str) == Some("fp_churn") {
        let mut total = 0u64;
        for round in 0..8u64 {
            let handles: Vec<_> = (0..3u64)
                .map(|i| {
                    let s = round * 10 + i + 1;
                    thread::spawn(move || fp_checksum(s))
                })
                .collect();
            for (i, h) in handles.into_iter().enumerate() {
                let s = round * 10 + (i as u64) + 1;
                let got = h.join().unwrap();
                assert_eq!(got, fp_checksum(s));
                total ^= got.rotate_left((s & 63) as u32);
            }
            let child_seed = round + 100;
            let child_want = fp_checksum(child_seed);
            spawn_child(child_seed, child_want);
            total ^= child_want.rotate_left((child_seed & 63) as u32);
        }
        let line = format!("FP_CHURN_OK {total}\n");
        let _ = std::io::stdout().write_all(line.as_bytes());
        let _ = std::io::stdout().flush();
        return;
    }

    if args.get(1).map(String::as_str) == Some("delta_snapshot") {
        run_delta_snapshot();
        return;
    }

    #[cfg(target_arch = "x86_64")]
    if args.get(1).map(String::as_str) == Some("fs_gs_mxcsr") {
        run_fs_gs_mxcsr();
        return;
    }

    let barrier = Arc::new(std::sync::Barrier::new(4));
    let handles: Vec<_> = (0..4u64)
        .map(|i| {
            let b = Arc::clone(&barrier);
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
            "{backend:?}: parked threads must not appear in manifest.live_tasks"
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
fn delta_snapshot_after_parked_task_dirties_page_across_backends() {
    let dir = TempDir::new("rvisor-task-pool-delta");
    let (_rootfs, elf) = compile_guest(dir.path());

    for (idx, backend) in available_backends().into_iter().enumerate() {
        let console = ConsoleCapture::new();
        let boot = ResolvedColdBoot {
            rootfs: None,
            elf_bytes: elf.clone(),
            argv: vec![b"/guest".to_vec(), b"delta_snapshot".to_vec()],
            envp: Vec::new(),
            execfn: b"/guest".to_vec(),
            tty: false,
        };
        let mut sb =
            RunningSandbox::launch_on_backend(backend, boot).expect("launch delta_snapshot guest");
        assert!(
            console.wait_for("BASE_READY\n", Duration::from_secs(30)),
            "{backend:?}: guest never reached BASE_READY; output={:?}",
            console.text()
        );

        let store: Arc<dyn BlobStore> = Arc::new(
            LocalDirStore::open(dir.path().join(format!("delta-blobs-{idx}")))
                .expect("open LocalDirStore"),
        );
        let job_id = JobId::new(1, 600 + idx as u64);
        let full = sb
            .snapshot_live(&store, CaptureOptions::durable_full(job_id, HOST_ARCH))
            .expect("base full snapshot");
        assert_eq!(full.manifest.mode, SnapshotMode::Full, "{backend:?}");
        assert!(
            !console.text().contains("DIRTY_PARKED\n"),
            "{backend:?}: worker dirtied page before full snapshot finished"
        );

        assert!(
            console.wait_for("DIRTY_PARKED\n", Duration::from_secs(30)),
            "{backend:?}: guest never reached DIRTY_PARKED; output={:?}",
            console.text()
        );

        let delta = sb
            .snapshot_live(&store, CaptureOptions::durable_delta(job_id, HOST_ARCH))
            .expect("delta snapshot after parked task dirtied page");
        assert_eq!(delta.manifest.mode, SnapshotMode::Delta, "{backend:?}");
        assert_eq!(
            delta.manifest.parent_manifest,
            Some(full.manifest_id),
            "{backend:?}"
        );
        assert_eq!(
            delta.manifest.live_tasks.len(),
            1,
            "{backend:?}: parked thread must not appear in delta manifest.live_tasks"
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
        let restore_opts = RestoreOptions::clone_sandbox(1, JobId::new(1, 700 + idx as u64), None);
        let (mut restored, _) =
            RunningSandbox::restore_on_backend(backend, &store, &delta.manifest_id, restore_opts)
                .expect("restore delta snapshot");
        let restored_done = restored
            .recv_completion_timeout(Duration::from_secs(30))
            .expect("restored delta guest exited");
        assert_eq!(
            restored_done.result,
            Ok(TaskExit::GroupExited(0)),
            "{backend:?}: restored delta guest failed; output={:?}",
            console.text()
        );
        assert!(
            console.text().contains("DELTA_RESTORE_OK\n"),
            "{backend:?}: missing DELTA_RESTORE_OK; output={:?}",
            console.text()
        );
        assert_eq!(restored_done.live_frames_after_teardown, 0, "{backend:?}");
    }
}

#[test]
fn cross_task_fp_isolation_on_reused_threads() {
    let dir = TempDir::new("rvisor-task-pool-fp");
    let (rootfs, elf) = compile_guest(dir.path());

    let mut expected_total = 0u64;
    for round in 0..8u64 {
        for i in 0..3u64 {
            let s = round * 10 + i + 1;
            expected_total ^= expected_fp_checksum(s).rotate_left((s & 63) as u32);
        }
        let child_seed = round + 100;
        expected_total ^= expected_fp_checksum(child_seed).rotate_left((child_seed & 63) as u32);
    }
    let expected_line = format!("FP_CHURN_OK {expected_total}\n");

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
            console.text().contains(&expected_line),
            "{backend:?}: missing {expected_line:?}; output={:?}",
            console.text()
        );
        assert_eq!(done.live_frames_after_teardown, 0, "{backend:?}");
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
fn cross_task_fs_gs_mxcsr_isolation_across_backends() {
    let dir = TempDir::new("rvisor-task-pool-fs-gs-mxcsr");
    let (_rootfs, elf) = compile_guest(dir.path());

    for backend in available_backends() {
        let console = ConsoleCapture::new();
        let boot = ResolvedColdBoot {
            rootfs: None,
            elf_bytes: elf.clone(),
            argv: vec![b"/guest".to_vec(), b"fs_gs_mxcsr".to_vec()],
            envp: Vec::new(),
            execfn: b"/guest".to_vec(),
            tty: false,
        };
        let mut sb =
            RunningSandbox::launch_on_backend(backend, boot).expect("launch fs_gs_mxcsr guest");
        let done = sb
            .recv_completion_timeout(Duration::from_secs(30))
            .expect("fs_gs_mxcsr guest exited");
        assert_eq!(
            done.result,
            Ok(TaskExit::GroupExited(0)),
            "{backend:?}: fs_gs_mxcsr failed; output={:?}",
            console.text()
        );
        assert!(
            console.text().contains("FS_GS_MXCSR_OK\n"),
            "{backend:?}: missing FS_GS_MXCSR_OK; output={:?}",
            console.text()
        );
        assert_eq!(done.live_frames_after_teardown, 0, "{backend:?}");
    }
}
