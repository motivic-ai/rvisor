#![allow(dead_code)]

//! Shared harness for `tests/gpu_chardev.rs` and `examples/bench_gpu_chardev`: builds the
//! static musl guest, runs it on `PtracePlatform` with a real `Vfs` + `/dev`, and owns the
//! `rvisor-warden-gpuio` broker child.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_core::{Platform, VcpuConfig, VcpuId, host, init_host};
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_fs::{
    FdTable, FileKind, FileOpContext, FileOps, Filesystem, MemFs, MountFlags, OpenFlags, Vfs,
};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_platform::{BackingRegistry, LinuxHost, PtracePlatform};
use rvisor_kernel_sys::{
    ElfLoadSpec, GuestMm, RunLoopHooks, RunLoopServices, TaskControl, TaskExit, load_static_elf64,
    run_task_loop_with_services,
};
use rvisor_kernel_table::{DeferredList, Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{SpawnedTask, TaskHandleSet, TaskTables};
use rvisor_warden_gpu::broker_transport::GpuioBrokerTransport;
use rvisor_warden_gpu::dxg::{DXG_DEVICE_PATH, WinLuid, probe_host_adapters};
use rvisor_warden_gpu::passthrough::BrokerTransport;

pub const GUEST_SRC: &str = include_str!("gpu_guest.rs");
pub const PASS_MARKER: &str = "RVISOR_GPU_CHARDEV_GUEST_PASS\n";
const COMPILE_TIMEOUT: Duration = Duration::from_secs(60);

struct HostState {
    host: &'static LinuxHost,
    platform: Arc<PtracePlatform>,
}

fn host_state() -> &'static HostState {
    static STATE: OnceLock<HostState> = OnceLock::new();
    STATE.get_or_init(|| {
        let registry = Arc::new(BackingRegistry::new());
        let host: &'static LinuxHost =
            Box::leak(Box::new(LinuxHost::with_registry(Arc::clone(&registry))));
        let _ = init_host(host);
        let platform = Arc::new(
            PtracePlatform::with_registry(registry).expect("PtracePlatform::with_registry"),
        );
        HostState { host, platform }
    })
}

/// Install the process-wide `LinuxHost` (shared with the `PtracePlatform`).
pub fn init_linux_host() {
    let _ = host_state();
}

/// The `BackingRegistry` of the `PtracePlatform` guests run on (device descriptors).
pub fn platform_registry() -> Arc<BackingRegistry> {
    host_state().platform.registry()
}

/// Fresh `<tmp>/<prefix>-<pid>-<n>` directory removed on drop.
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

/// Child process killed and reaped on drop.
pub struct ChildGuard(pub Option<Child>);

impl ChildGuard {
    pub fn wait_with_timeout(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let deadline = Instant::now() + timeout;
        let child = self.0.as_mut().expect("child present");
        loop {
            if let Some(status) = child.try_wait().expect("try_wait child") {
                self.0 = None;
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "child still running after {timeout:?}"
            );
            thread::sleep(Duration::from_millis(10));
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

/// Compile [`GUEST_SRC`] into a static musl x86-64 ELF.
pub fn compile_guest() -> Vec<u8> {
    let tmp = TempDir::new("rvisor-gpu-chardev-guest");
    let src = tmp.0.join("gpu_guest.rs");
    let bin = tmp.0.join("gpu_guest");
    let log = tmp.0.join("rustc.stderr");
    fs::write(&src, GUEST_SRC).expect("write guest source");
    let child = Command::new("rustc")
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
            "-O",
            "-o",
        ])
        .arg(&bin)
        .arg(&src)
        .stdout(Stdio::null())
        .stderr(fs::File::create(&log).expect("create rustc log"))
        .spawn()
        .expect("spawn rustc for x86_64-unknown-linux-musl guest");
    let status = ChildGuard(Some(child)).wait_with_timeout(COMPILE_TIMEOUT);
    assert!(
        status.success(),
        "rustc failed to build the GPU guest ({status}):\n{}",
        fs::read_to_string(&log).unwrap_or_default()
    );
    fs::read(&bin).expect("read guest ELF")
}

/// `rvisor-warden-gpuio` broker child that printed `READY`, killed and reaped on drop.
pub struct BrokerChild {
    child: ChildGuard,
    pub socket_path: PathBuf,
}

impl BrokerChild {
    /// Spawn `cmd`, which must run the broker CLI on `socket_path`, and wait for `READY`.
    pub fn spawn(mut cmd: Command, socket_path: PathBuf) -> Self {
        let child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn broker child");
        let mut guard = Self {
            child: ChildGuard(Some(child)),
            socket_path,
        };
        let stdout = guard.child.0.as_mut().unwrap().stdout.take().unwrap();
        let mut line = String::new();
        let mut reader = BufReader::new(stdout);
        while reader.read_line(&mut line).expect("read broker stdout") > 0 {
            if line.starts_with("READY ") {
                return guard;
            }
            line.clear();
        }
        panic!("broker child exited before READY");
    }

    /// Wait for the broker to exit on its own after the last detach.
    pub fn wait_exit(&mut self) -> std::process::ExitStatus {
        self.child.wait_with_timeout(Duration::from_secs(5))
    }

    /// Kill and reap the broker now (a broker crash).
    pub fn kill(&mut self) {
        if let Some(mut child) = self.child.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Broker CLI arguments for a `/dev/dxg`-only broker.
pub fn broker_args(socket: &Path, arena_base: u64, arena_size: usize) -> Vec<String> {
    vec![
        "--socket".into(),
        socket.to_str().unwrap().into(),
        "--arena-base".into(),
        format!("{arena_base:#x}"),
        "--arena-size".into(),
        arena_size.to_string(),
        "--workers".into(),
        "4".into(),
        "--allow-prefix".into(),
        DXG_DEVICE_PATH.into(),
    ]
}

/// The discrete adapter (else the largest VRAM budget); never assume index 0.
pub fn pick_dxg_luid(transport: &GpuioBrokerTransport) -> (WinLuid, usize) {
    let fd = transport
        .open_device(DXG_DEVICE_PATH, 2)
        .expect("open /dev/dxg");
    let adapters = probe_host_adapters(transport, fd).expect("probe /dev/dxg adapters");
    transport.close_fd(fd).expect("close probe fd");
    let best = adapters
        .iter()
        .find(|a| a.adapter_type.hybrid_discrete())
        .or_else(|| adapters.iter().max_by_key(|a| a.local_vram_budget))
        .expect("at least one /dev/dxg adapter");
    (best.luid, adapters.len())
}

struct StdioFile;

impl FileOps for StdioFile {
    fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
        Ok(0)
    }

    fn write(&self, _ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        host().write_console(data);
        Ok(data.len())
    }
}

struct NoHooks;

impl RunLoopHooks for NoHooks {}

/// Sends `SIGKILL` to the guest if it outlives `timeout`.
struct Watchdog {
    done: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<thread::JoinHandle<bool>>,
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
                    .wait_timeout(finished, rem)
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
        let (lock, cv) = &*self.done;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cv.notify_all();
        self.handle
            .take()
            .is_some_and(|h| h.join().unwrap_or(false))
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Outcome of one guest run.
pub struct GuestRun {
    pub exit: TaskExit,
    pub stdout: String,
    pub timed_out: bool,
}

/// Serialises guest runs: the console sink is process-wide.
fn console_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a [`run_guest`] side thread sees while the guest runs.
pub struct SideView<'a> {
    pub mm: &'a dyn GuestMm,
    pub space: Handle<AddressSpace>,
    /// Set once the guest has exited.
    pub stop: &'a AtomicBool,
    stdout: &'a Mutex<Vec<u8>>,
}

impl SideView<'_> {
    /// Whether the guest has written `needle` to stdout so far.
    pub fn stdout_contains(&self, needle: &str) -> bool {
        self.stdout_count(needle) > 0
    }

    /// How many times the guest has written `needle` to stdout so far.
    pub fn stdout_count(&self, needle: &str) -> usize {
        let out = self.stdout.lock().unwrap_or_else(|e| e.into_inner());
        out.windows(needle.len())
            .filter(|w| *w == needle.as_bytes())
            .count()
    }

    /// Wait until the guest has written `needle` `count` times; `false` if it exited first.
    pub fn wait_stdout(&self, needle: &str, count: usize) -> bool {
        while self.stdout_count(needle) < count {
            if self.stop.load(Ordering::Acquire) {
                return false;
            }
            thread::sleep(Duration::from_micros(100));
        }
        true
    }
}

/// Run `elf` with `argv` as PID 1 of a fresh sandbox with `/dev` mounted. `install`
/// adds device nodes to `/dev`; `side` runs on its own thread until the guest exits.
pub fn run_guest(
    elf: &[u8],
    argv: &[&[u8]],
    timeout: Duration,
    install: impl FnOnce(&Vfs, &RegisteredThread, &Filesystem),
    side: impl FnOnce(SideView<'_>) + Send,
) -> GuestRun {
    static NEXT_VCPU: AtomicU32 = AtomicU32::new(1);
    let _console = console_lock();
    let state = host_state();
    let platform = Arc::clone(&state.platform);

    let quiescence = QuiescenceDomain::new();
    let pool = Arc::new(ExtentPool::new());
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).expect("TaskTables::new"));
    let mm = MmManager::new(
        tasks.table_set(),
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig::default(),
    )
    .expect("MmManager::new");

    let vfs = Vfs::with_tasks(Arc::clone(&tasks)).expect("Vfs::with_tasks");
    let mut thread = quiescence.register();
    let root = MemFs::new(
        Arc::clone(&quiescence),
        &thread,
        Arc::clone(vfs.mem_store()),
    )
    .unwrap();
    vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
        .unwrap();
    let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
    vfs.mkdir(&thread, fs_ctx, b"/dev", 0o755).unwrap();
    let (devfs, _devpts) = vfs.mount_devfs(&thread, fs_ctx, b"/dev").unwrap();
    install(&vfs, &thread, &devfs.filesystem());

    let fds = FdTable::with_default_limit();
    let stdio = FileKind(FileKind::CUSTOM_BASE);
    vfs.register_file_ops(stdio, Arc::new(StdioFile));
    for want in 0..3 {
        let fd = vfs
            .create_anon_fd(&thread, &fds, stdio, OpenFlags::RDWR, 0, 0)
            .unwrap();
        assert_eq!(fd, want);
    }

    let as_handle = mm.create_address_space(&thread).unwrap();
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
        .unwrap();
    let loaded = load_static_elf64(&mm, &thread, as_handle, elf, &ElfLoadSpec::new(argv, &[]))
        .expect("load_static_elf64");
    loaded.install_into_task(&tasks, &mut owner);
    let pspace = mm.platform_space(as_handle).unwrap();
    let vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(NEXT_VCPU.fetch_add(1, Ordering::Relaxed)),
            cpu_features: Default::default(),
        })
        .unwrap();

    let console = Arc::new(Mutex::new(Vec::<u8>::new()));
    let sink = Arc::clone(&console);
    state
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
    let stop = AtomicBool::new(false);
    let services = RunLoopServices {
        vfs: Some(&vfs),
        fd_table: Some(&fds),
        fs_ctx: Some(fs_ctx),
        net: None,
        kernel: None,
    };
    let outcome = thread::scope(|s| {
        s.spawn(|| {
            side(SideView {
                mm: &mm,
                space: as_handle,
                stop: &stop,
                stdout: &console,
            })
        });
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
            &mut NoHooks,
            services,
        );
        stop.store(true, Ordering::Release);
        outcome
    })
    .expect("run_task_loop_with_services");
    let _ = platform.destroy_vcpu(vcpu);
    control.notify_exited(outcome.exit);
    let timed_out = watchdog.disarm();
    state.host.set_console_sink(None);

    vfs.close_all_fds(&thread, &fds);
    vfs.unpin_fs_context(&thread, fs_ctx);
    let mut deferred = DeferredList::new();
    tasks.exit_task(outcome.owner, 0, &thread);
    let _ = tasks.reap_thread_group(thread_group, &thread, &mut deferred);
    tasks.drain_deferred_list(&mut deferred, &thread, |_| {});
    mm.destroy_address_space(&thread, as_handle).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0, "guest ExtentPool frames leaked");

    let stdout = String::from_utf8_lossy(&console.lock().unwrap()).into_owned();
    GuestRun {
        exit: outcome.exit,
        stdout,
        timed_out,
    }
}
