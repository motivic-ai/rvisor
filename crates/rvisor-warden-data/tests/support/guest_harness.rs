//! Shared harness for the data guest: build the musl guest, run it natively, under `runsc`, or
//! on an rvisor `Platform` with `/run/rvisor/data` mounted, and host the data server.

#![allow(dead_code)]

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::ArchKind;
use rvisor_kernel_core::{Platform, VcpuConfig, VcpuId, host, init_host};
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_fs::{
    FdTable, FileKind, FileOpContext, FileOps, MemFs, MountFlags, OpenFlags, Vfs,
};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_platform::{
    BackingRegistry, KvmPlatform, LinuxHost, PtracePlatform, SeccompTrapPlatform,
};
use rvisor_kernel_sys::{
    ElfLoadSpec, NoopHooks, RunLoopServices, TaskControl, TaskExit, load_static_elf64,
    run_task_loop_with_services,
};
use rvisor_kernel_table::{DeferredList, QuiescenceDomain};
use rvisor_kernel_task::{SpawnedTask, TaskHandleSet, TaskTables};
use rvisor_warden_data::{DATA_FILE_DIR, DataFile, mount_data_file};

pub const GUEST_SRC: &str = include_str!("../../guest/data_guest.rs");
pub const COMPILE_TIMEOUT: Duration = Duration::from_secs(120);

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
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

pub struct ChildGuard(pub Option<Child>);

impl ChildGuard {
    pub fn wait_timeout(&mut self, timeout: Duration) -> Result<ExitStatus, String> {
        let deadline = Instant::now() + timeout;
        let child = self.0.as_mut().ok_or("child already reaped")?;
        loop {
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                self.0 = None;
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err(format!("timed out after {timeout:?}"));
            }
            thread::sleep(Duration::from_millis(5));
        }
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

/// Run `cmd` to completion with `timeout`, returning stdout on exit 0.
pub fn run_bounded(cmd: &mut Command, timeout: Duration) -> Result<String, String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn failed: {e}"))?;
    let mut out = child.stdout.take().expect("piped stdout");
    let mut err = child.stderr.take().expect("piped stderr");
    let out_t = thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let err_t = thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    let mut guard = ChildGuard(Some(child));
    let status = guard.wait_timeout(timeout);
    drop(guard);
    let stdout = out_t.join().unwrap_or_default();
    let stderr = err_t.join().unwrap_or_default();
    match status {
        Ok(s) if s.success() => Ok(stdout),
        Ok(s) => Err(format!("{s}\nstdout:\n{stdout}\nstderr:\n{stderr}")),
        Err(e) => Err(format!("{e}\nstdout:\n{stdout}\nstderr:\n{stderr}")),
    }
}

/// Compile the guest as a static musl x86-64 ELF in `dir`, returning its path.
pub fn compile_guest(dir: &Path) -> Result<PathBuf, String> {
    let src = dir.join("data_guest.rs");
    let bin = dir.join("data_guest");
    fs::write(&src, GUEST_SRC).map_err(|e| e.to_string())?;
    run_bounded(
        Command::new("rustc")
            .args([
                "--edition=2024",
                "--target",
                "x86_64-unknown-linux-musl",
                "-C",
                "linker=rust-lld",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                "-C",
                "opt-level=3",
                "-o",
            ])
            .arg(&bin)
            .arg(&src),
        COMPILE_TIMEOUT,
    )
    .map_err(|e| format!("rustc x86_64-unknown-linux-musl guest build failed: {e}"))?;
    Ok(bin)
}

// ---------------------------------------------------------------------------
// rvisor: process-wide LinuxHost and lazily built platforms on one BackingRegistry
// ---------------------------------------------------------------------------

struct HostState {
    host: &'static LinuxHost,
    registry: Arc<BackingRegistry>,
}

fn host_state() -> &'static HostState {
    static STATE: OnceLock<HostState> = OnceLock::new();
    STATE.get_or_init(|| {
        let registry = Arc::new(BackingRegistry::new());
        let host: &'static LinuxHost =
            Box::leak(Box::new(LinuxHost::with_registry(Arc::clone(&registry))));
        let _ = init_host(host);
        HostState { host, registry }
    })
}

pub fn systrap() -> Result<Arc<SeccompTrapPlatform>, String> {
    static P: OnceLock<Result<Arc<SeccompTrapPlatform>, String>> = OnceLock::new();
    P.get_or_init(|| {
        SeccompTrapPlatform::with_registry(Arc::clone(&host_state().registry))
            .map(Arc::new)
            .map_err(|e| format!("SeccompTrapPlatform unavailable: {e:?}"))
    })
    .clone()
}

pub fn ptrace() -> Result<Arc<PtracePlatform>, String> {
    static P: OnceLock<Result<Arc<PtracePlatform>, String>> = OnceLock::new();
    P.get_or_init(|| {
        PtracePlatform::with_registry(Arc::clone(&host_state().registry))
            .map(Arc::new)
            .map_err(|e| format!("PtracePlatform unavailable: {e:?}"))
    })
    .clone()
}

pub fn kvm() -> Result<Arc<KvmPlatform>, String> {
    static P: OnceLock<Result<Arc<KvmPlatform>, String>> = OnceLock::new();
    P.get_or_init(|| {
        KvmPlatform::with_registry(Arc::clone(&host_state().registry))
            .map(Arc::new)
            .map_err(|e| format!("KvmPlatform unavailable: {e:?}"))
    })
    .clone()
}

struct StdioFileOps;

impl FileOps for StdioFileOps {
    fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
        Ok(0)
    }

    fn write(&self, _ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        host().write_console(data);
        Ok(data.len())
    }
}

struct Watchdog {
    done: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<bool>>,
}

impl Watchdog {
    fn spawn(control: TaskControl, quiescence: Arc<QuiescenceDomain>, timeout: Duration) -> Self {
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let done_bg = Arc::clone(&done);
        let handle = thread::spawn(move || {
            let ctrl_thread = quiescence.register();
            let deadline = Instant::now() + timeout;
            let (lock, cv) = &*done_bg;
            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*finished {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    let _ = control.send_sigkill(&ctrl_thread);
                    return true;
                }
                finished = cv
                    .wait_timeout(finished, rem.min(Duration::from_millis(50)))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            false
        });
        Self {
            done,
            handle: Some(handle),
        }
    }

    fn disarm(mut self) -> bool {
        self.stop()
    }

    fn stop(&mut self) -> bool {
        {
            let (lock, cv) = &*self.done;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cv.notify_all();
        }
        self.handle
            .take()
            .map(|h| h.join().unwrap_or(false))
            .unwrap_or(false)
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.stop();
    }
}

fn next_vcpu_id() -> VcpuId {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    VcpuId(NEXT.fetch_add(1, Ordering::Relaxed))
}

fn console_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Run `elf` on `platform` with `data_file` mounted at `/run/rvisor/data`, returning the
/// guest's stdout once it exits 0.
pub fn run_rvisor<P: Platform + 'static>(
    platform: Arc<P>,
    elf: &[u8],
    argv: &[&str],
    data_file: Arc<DataFile>,
    timeout: Duration,
) -> Result<String, String> {
    let _console = console_lock();
    let err = |what: &str, e: &dyn std::fmt::Debug| format!("{what}: {e:?}");

    let quiescence = QuiescenceDomain::new();
    let pool = Arc::new(ExtentPool::new());
    let tasks =
        Arc::new(TaskTables::new(Arc::clone(&quiescence)).map_err(|e| err("TaskTables::new", &e))?);
    let mm = MmManager::new(
        tasks.table_set(),
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig::default(),
    )
    .map_err(|e| err("MmManager::new", &e))?;

    let vfs = Vfs::with_tasks(Arc::clone(&tasks)).map_err(|e| err("Vfs::with_tasks", &e))?;
    let mut thread = quiescence.register();
    let root = MemFs::new(
        Arc::clone(&quiescence),
        &thread,
        Arc::clone(vfs.mem_store()),
    )
    .map_err(|e| err("MemFs::new", &e))?;
    vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
        .map_err(|e| err("mount_root", &e))?;
    let fs_ctx = vfs
        .create_root_fs_context(&thread, 0o022)
        .map_err(|e| err("create_root_fs_context", &e))?;
    let fds = FdTable::with_default_limit();

    let stdio_kind = FileKind(FileKind::CUSTOM_BASE);
    vfs.register_file_ops(stdio_kind, Arc::new(StdioFileOps));
    for _ in 0..3 {
        vfs.create_anon_fd(&thread, &fds, stdio_kind, OpenFlags::RDWR, 0, 0)
            .map_err(|e| err("install stdio fd", &e))?;
    }
    let (_data_tree, _data_mount) =
        mount_data_file(&vfs, &thread, fs_ctx, DATA_FILE_DIR, data_file)
            .map_err(|e| err("mount_data_file", &e))?;

    let as_handle = mm
        .create_address_space(&thread)
        .map_err(|e| err("create_address_space", &e))?;
    let SpawnedTask {
        thread_group,
        mut owner,
        ..
    } = tasks
        .spawn_init_process(
            &thread,
            TaskHandleSet {
                address_space: as_handle,
                ..TaskHandleSet::default()
            },
        )
        .map_err(|e| err("spawn_init_process", &e))?;
    let argv: Vec<&[u8]> = argv.iter().map(|a| a.as_bytes()).collect();
    let loaded = load_static_elf64(&mm, &thread, as_handle, elf, &ElfLoadSpec::new(&argv, &[]))
        .map_err(|e| err("load_static_elf64", &e))?;
    if loaded.arch != ArchKind::X86_64 {
        return Err(format!("guest arch {:?}", loaded.arch));
    }
    loaded.install_into_task(&tasks, &mut owner);

    let pspace = mm
        .platform_space(as_handle)
        .map_err(|e| err("platform_space", &e))?;
    let vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: next_vcpu_id(),
            cpu_features: Default::default(),
        })
        .map_err(|e| err("new_vcpu", &e))?;

    let console = Arc::new(Mutex::new(Vec::<u8>::new()));
    let sink = Arc::clone(&console);
    host_state()
        .host
        .set_console_sink(Some(Arc::new(move |bytes: &[u8]| {
            sink.lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(bytes);
        })));

    let control = TaskControl::new(
        Arc::clone(&platform) as Arc<dyn Platform>,
        Arc::clone(&tasks),
        thread_group,
        vcpu,
    );
    let watchdog = Watchdog::spawn(control.clone(), Arc::clone(&quiescence), timeout);
    let services = RunLoopServices {
        vfs: Some(&vfs),
        fd_table: Some(&fds),
        fs_ctx: Some(fs_ctx),
        net: None,
    };
    let outcome = run_task_loop_with_services(
        platform.as_ref(),
        &mm,
        &tasks,
        vcpu,
        pspace,
        owner,
        thread_group,
        as_handle,
        &mut thread,
        &mut NoopHooks,
        services,
    );
    host_state().host.set_console_sink(None);
    let _ = platform.destroy_vcpu(vcpu);
    let outcome = outcome.map_err(|e| err("run_task_loop_with_services", &e))?;
    control.notify_exited(outcome.exit);
    let fired = watchdog.disarm();
    let stdout =
        String::from_utf8_lossy(&console.lock().unwrap_or_else(|e| e.into_inner())).into_owned();

    vfs.close_all_fds(&thread, &fds);
    vfs.unpin_fs_context(&thread, fs_ctx);
    let mut deferred = DeferredList::new();
    tasks.exit_task(outcome.owner, 0, &thread);
    let _ = tasks.reap_thread_group(thread_group, &thread, &mut deferred);
    tasks.drain_deferred_list(&mut deferred, &thread, |_| {});
    mm.destroy_address_space(&thread, as_handle)
        .map_err(|e| err("destroy_address_space", &e))?;
    drop(mm);

    if fired {
        return Err(format!(
            "guest killed by watchdog after {timeout:?}\n{stdout}"
        ));
    }
    if outcome.exit != TaskExit::GroupExited(0) {
        return Err(format!("guest exit {:?}\n{stdout}", outcome.exit));
    }
    if pool.live_frames() != 0 {
        return Err(format!("{} ExtentPool frames leaked", pool.live_frames()));
    }
    Ok(stdout)
}
