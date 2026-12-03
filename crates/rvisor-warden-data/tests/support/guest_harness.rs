//! Shared harness for the data guest: build the musl guest, run it natively, under `runsc`, or
//! on an rvisor `Platform` with `/run/rvisor/data` mounted, and host the data server.

#![allow(dead_code)]

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::ArchKind;
use rvisor_kernel_core::kind::{AddressSpace, FsContext, Task, ThreadGroup};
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
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{SpawnedTask, TaskHandleSet, TaskTables};
use rvisor_protocol::JobId;
use rvisor_warden_data::{DATA_FILE_DIR, DataFile, WorkerRelayDataFile};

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
    run_bounded_with(cmd, timeout, || {})
}

/// As [`run_bounded`]; on timeout `on_timeout` runs before the child is killed, to stop any
/// processes the child started. Output readers are waited for at most [`DRAIN_TIMEOUT`].
pub fn run_bounded_with(
    cmd: &mut Command,
    timeout: Duration,
    on_timeout: impl FnOnce(),
) -> Result<String, String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn failed: {e}"))?;
    let out = drain(child.stdout.take().expect("piped stdout"));
    let err = drain(child.stderr.take().expect("piped stderr"));
    let mut guard = ChildGuard(Some(child));
    let status = guard.wait_timeout(timeout);
    if status.is_err() {
        on_timeout();
    }
    drop(guard);
    let deadline = Instant::now() + DRAIN_TIMEOUT;
    let collect = |rx: mpsc::Receiver<String>| {
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|_| "<pipe still held open by a leftover process>".into())
    };
    let stdout = collect(out);
    let stderr = collect(err);
    match status {
        Ok(s) if s.success() => Ok(stdout),
        Ok(s) => Err(format!("{s}\nstdout:\n{stdout}\nstderr:\n{stderr}")),
        Err(e) => Err(format!("{e}\nstdout:\n{stdout}\nstderr:\n{stderr}")),
    }
}

pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

fn drain(mut pipe: impl Read + Send + 'static) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut s = String::new();
        let _ = pipe.read_to_string(&mut s);
        let _ = tx.send(s);
    });
    rx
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

/// Kills the guest at `timeout`. Before it does, it records whether the guest's task was parked
/// in an interruptible wait and whether the quiescence domain's epoch still advanced.
struct Watchdog {
    done: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<Option<String>>>,
}

impl Watchdog {
    fn spawn(
        control: TaskControl,
        tasks: Arc<TaskTables>,
        task: Handle<Task>,
        timeout: Duration,
    ) -> Self {
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let done_bg = Arc::clone(&done);
        let handle = thread::spawn(move || {
            let mut ctrl_thread = tasks.quiescence().register();
            let deadline = Instant::now() + timeout;
            let (lock, cv) = &*done_bg;
            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*finished {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    let parked = tasks.waiters().is_in_interruptible_wait(task);
                    let first = ctrl_thread.quiesce_and_advance();
                    let last = (0..3).map(|_| ctrl_thread.quiesce_and_advance()).last();
                    let _ = control.send_sigkill(&ctrl_thread);
                    return Some(format!(
                        "interruptible wait: {parked}, epoch advancing: {}",
                        last > Some(first)
                    ));
                }
                finished = cv
                    .wait_timeout(finished, rem.min(Duration::from_millis(50)))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            None
        });
        Self {
            done,
            handle: Some(handle),
        }
    }

    fn disarm(mut self) -> Option<String> {
        self.stop()
    }

    fn stop(&mut self) -> Option<String> {
        {
            let (lock, cv) = &*self.done;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cv.notify_all();
        }
        self.handle.take().and_then(|h| h.join().unwrap_or(None))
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

struct Teardown<'a, P: Platform> {
    thread: RegisteredThread,
    vfs: &'a Vfs,
    fds: &'a FdTable,
    fs_ctx: Handle<FsContext>,
    tasks: &'a TaskTables,
    mm: &'a MmManager<P>,
    space: Option<Handle<AddressSpace>>,
    thread_group: Option<Handle<ThreadGroup>>,
    owner: Option<PrivateOwner<Task>>,
}

impl<P: Platform> Drop for Teardown<'_, P> {
    fn drop(&mut self) {
        let t = &self.thread;
        self.vfs.close_all_fds(t, self.fds);
        self.vfs.unpin_fs_context(t, self.fs_ctx);
        if let Some(owner) = self.owner.take() {
            self.tasks.exit_task(owner, 0, t);
        }
        if let Some(tg) = self.thread_group {
            let mut deferred = DeferredList::new();
            let _ = self.tasks.reap_thread_group(tg, t, &mut deferred);
            self.tasks.drain_deferred_list(&mut deferred, t, |_| {});
        }
        if let Some(space) = self.space {
            let _ = self.mm.destroy_address_space(t, space);
        }
    }
}

enum GuestDataMount<'a> {
    Direct(&'a Path),
    WorkerRelay {
        sock: &'a Path,
        job_id: JobId,
        namespace: Option<String>,
    },
}

enum InstalledDataFile {
    Direct(Arc<DataFile>),
    WorkerRelay(Arc<WorkerRelayDataFile>),
}

impl InstalledDataFile {
    fn open_count(&self) -> usize {
        match self {
            Self::Direct(f) => f.open_count(),
            Self::WorkerRelay(f) => f.open_count(),
        }
    }
}

/// Run `elf` on `platform` with `/run/rvisor/data` forwarding to the data server at `sock`
/// returning the guest's stdout once it exits 0.
pub fn run_rvisor<P: Platform + 'static>(
    platform: Arc<P>,
    elf: &[u8],
    argv: &[&str],
    sock: &Path,
    timeout: Duration,
) -> Result<String, String> {
    run_rvisor_mounted(platform, elf, argv, GuestDataMount::Direct(sock), timeout)
}

/// Run `elf` on `platform` with `/run/rvisor/data` backed by `WorkerRelayDataFile` connected
/// over `rvisor-ring` shared memory to the `WorkerDataDaemon` at `relay_sock`.
pub fn run_rvisor_worker_relay<P: Platform + 'static>(
    platform: Arc<P>,
    elf: &[u8],
    argv: &[&str],
    relay_sock: &Path,
    job_id: JobId,
    namespace: Option<String>,
    timeout: Duration,
) -> Result<String, String> {
    run_rvisor_mounted(
        platform,
        elf,
        argv,
        GuestDataMount::WorkerRelay {
            sock: relay_sock,
            job_id,
            namespace,
        },
        timeout,
    )
}

fn run_rvisor_mounted<P: Platform + 'static>(
    platform: Arc<P>,
    elf: &[u8],
    argv: &[&str],
    mount: GuestDataMount<'_>,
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
    let thread = quiescence.register();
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
    let mut td = Teardown {
        thread,
        vfs: &vfs,
        fds: &fds,
        fs_ctx,
        tasks: &tasks,
        mm: &mm,
        space: None,
        thread_group: None,
        owner: None,
    };

    let stdio_kind = FileKind(FileKind::CUSTOM_BASE);
    vfs.register_file_ops(stdio_kind, Arc::new(StdioFileOps));
    for _ in 0..3 {
        vfs.create_anon_fd(&td.thread, &fds, stdio_kind, OpenFlags::RDWR, 0, 0)
            .map_err(|e| err("install stdio fd", &e))?;
    }
    let data_file = match mount {
        GuestDataMount::Direct(sock) => InstalledDataFile::Direct(
            DataFile::install(&vfs, &td.thread, fs_ctx, DATA_FILE_DIR, sock)
                .map_err(|e| err("DataFile::install", &e))?,
        ),
        GuestDataMount::WorkerRelay {
            sock,
            job_id,
            namespace,
        } => InstalledDataFile::WorkerRelay(
            WorkerRelayDataFile::install(
                &vfs,
                &td.thread,
                fs_ctx,
                DATA_FILE_DIR,
                sock,
                job_id,
                namespace,
            )
            .map_err(|e| err("WorkerRelayDataFile::install", &e))?,
        ),
    };

    let as_handle = mm
        .create_address_space(&td.thread)
        .map_err(|e| err("create_address_space", &e))?;
    td.space = Some(as_handle);
    let SpawnedTask {
        task,
        thread_group,
        owner,
        ..
    } = tasks
        .spawn_init_process(
            &td.thread,
            TaskHandleSet {
                address_space: as_handle,
                ..TaskHandleSet::default()
            },
        )
        .map_err(|e| err("spawn_init_process", &e))?;
    td.thread_group = Some(thread_group);
    let owner = td.owner.insert(owner);
    let argv: Vec<&[u8]> = argv.iter().map(|a| a.as_bytes()).collect();
    let loaded = load_static_elf64(
        &mm,
        &td.thread,
        as_handle,
        elf,
        &ElfLoadSpec::new(&argv, &[]),
    )
    .map_err(|e| err("load_static_elf64", &e))?;
    if loaded.arch != ArchKind::X86_64 {
        return Err(format!("guest arch {:?}", loaded.arch));
    }
    loaded.install_into_task(&tasks, owner);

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
    let watchdog = Watchdog::spawn(control.clone(), Arc::clone(&tasks), task, timeout);
    let services = RunLoopServices {
        vfs: Some(&vfs),
        fd_table: Some(&fds),
        fs_ctx: Some(fs_ctx),
        net: None,
        kernel: None,
    };
    let owner = td.owner.take().expect("owner installed above");
    let outcome = run_task_loop_with_services(
        platform.as_ref(),
        &mm,
        &tasks,
        vcpu,
        pspace,
        owner,
        thread_group,
        as_handle,
        &mut td.thread,
        &mut NoopHooks,
        services,
    );
    host_state().host.set_console_sink(None);
    let _ = platform.destroy_vcpu(vcpu);
    let outcome = outcome.map_err(|e| err("run_task_loop_with_services", &e))?;
    control.notify_exited(outcome.exit);
    let killed = watchdog.disarm();
    let stdout =
        String::from_utf8_lossy(&console.lock().unwrap_or_else(|e| e.into_inner())).into_owned();

    td.owner = Some(outcome.owner);
    drop(td);
    drop(mm);

    if let Some(state) = killed {
        return Err(format!(
            "guest killed by watchdog after {timeout:?} ({state})\n{stdout}"
        ));
    }
    if outcome.exit != TaskExit::GroupExited(0) {
        return Err(format!("guest exit {:?}\n{stdout}", outcome.exit));
    }
    if data_file.open_count() != 0 {
        return Err(format!(
            "{} host connections not released",
            data_file.open_count()
        ));
    }
    if pool.live_frames() != 0 {
        return Err(format!("{} ExtentPool frames leaked", pool.live_frames()));
    }
    Ok(stdout)
}
