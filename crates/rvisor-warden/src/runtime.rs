//! Guest sandbox runtime: process-wide `Host` initialization, native `Platform`
//! instantiation, static ELF64 loading, `run_task_loop` execution, and guaranteed
//! leak-free teardown.

use std::io::{self, Write};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::SigInfo;
use rvisor_kernel_core::{Platform, VcpuConfig, VcpuId, init_host, try_host};
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_platform::{BackingRegistry, ConsoleSink};
use rvisor_kernel_sys::{
    ElfLoadSpec, RunLoopError, RunLoopStats, TaskControl, TaskExit, load_static_elf64,
    run_task_loop,
};
use rvisor_kernel_table::{DeferredList, QuiescenceDomain};
use rvisor_kernel_task::{SpawnedTask, TaskHandleSet, TaskTables};

use crate::error::WardenError;
use crate::image::ResolvedColdBoot;

/// Outcome produced once the guest task loop finishes AND full kernel/stub
/// teardown (`vcpu`, `Task`, `ThreadGroup`, `AddressSpace`, `MmManager`,
/// `ExtentPool`) has completed.
#[derive(Debug)]
pub struct SandboxCompletion {
    /// Guest terminal exit reason or unrecoverable run-loop error.
    pub result: Result<TaskExit, RunLoopError>,
    /// Execution statistics gathered during `run_task_loop` (when it returned `Ok`).
    pub stats: Option<RunLoopStats>,
    /// Residual live frames reported by `ExtentPool::live_frames()` after full teardown
    /// (expected to be `0`).
    pub live_frames_after_teardown: usize,
}

/// Allocate a process-wide unique [`VcpuId`] so multiple sandboxes or in-process
/// tests never collide on a single platform instance.
fn next_vcpu_id() -> VcpuId {
    static NEXT_VCPU: AtomicU32 = AtomicU32::new(1);
    let raw = NEXT_VCPU.fetch_add(1, Ordering::Relaxed);
    VcpuId(if raw == 0 { 1 } else { raw })
}

/// Default console sink forwarding guest `write(1/2, ...)` bytes immediately to
/// Console sink forwarding guest console writes (`fd 1` and `fd 2`, since the
/// Gate G1 `Host::write_console` boundary does not carry an fd) directly to
/// the warden's `stdout` (flushing after each write so readiness markers like
/// `ready\n` are never delayed in pipes).
fn stdout_console_sink() -> ConsoleSink {
    Arc::new(|bytes| {
        let mut out = io::stdout().lock();
        let _ = out.write_all(bytes);
        let _ = out.flush();
    })
}

/// Ensure the process-wide [`rvisor_kernel_core::Host`] singleton is installed
/// and return the shared [`BackingRegistry::global`] wired to it.
///
/// - On Linux: installs [`rvisor_kernel_platform::LinuxHost`] with a stdout console sink.
/// - On non-Linux hosts (macOS, etc.): installs [`rvisor_kernel_platform::PortableHost`]
///   with a stdout console sink.
///
/// Idempotent across repeated calls in the same process.
pub fn ensure_host_initialized() -> Arc<BackingRegistry> {
    #[cfg(target_os = "linux")]
    {
        use rvisor_kernel_platform::LinuxHost;

        static LINUX_HOST: OnceLock<LinuxHost> = OnceLock::new();
        let host = LINUX_HOST.get_or_init(|| {
            LinuxHost::with_registry(BackingRegistry::global())
                .with_console_sink(stdout_console_sink())
        });
        let _ = init_host(host);
        BackingRegistry::global()
    }

    #[cfg(not(target_os = "linux"))]
    {
        use rvisor_kernel_platform::PortableHost;

        static PORTABLE_HOST: OnceLock<PortableHost> = OnceLock::new();
        let host = PORTABLE_HOST.get_or_init(|| {
            PortableHost::with_registry(BackingRegistry::global())
                .with_console_sink(stdout_console_sink())
        });
        let _ = init_host(host);
        BackingRegistry::global()
    }
}

/// Return monotonic nanoseconds from the installed [`Host`] singleton (falling back
/// to a process-local `Instant` epoch only if called before `ensure_host_initialized`).
pub fn monotonic_nanos() -> u64 {
    if let Some(h) = try_host() {
        return h.monotonic_nanos();
    }
    static FALLBACK_EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    let elapsed = FALLBACK_EPOCH
        .get_or_init(std::time::Instant::now)
        .elapsed();
    u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
}

/// Return current Unix wall-clock milliseconds via the installed [`Host`] singleton
/// (Rule H1), falling back to `SystemTime::now()` only if called before host init.
pub fn now_unix_ms() -> u64 {
    if let Some(h) = try_host() {
        return h.realtime_nanos() / 1_000_000;
    }
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(dur.as_millis()).unwrap_or(u64::MAX)
}

/// Handle to a live guest sandbox running `run_task_loop` on a dedicated OS thread.
///
/// Guarantees clean kernel + platform stub teardown on normal exit, signal exit,
/// termination, lease fence expiry, or unexpected drop.
pub struct RunningSandbox {
    quiescence: Arc<QuiescenceDomain>,
    control: TaskControl,
    done_rx: Option<mpsc::Receiver<SandboxCompletion>>,
    runner_thread: Option<JoinHandle<()>>,
    completed: bool,
}

impl RunningSandbox {
    /// Launch a resolved cold-boot ELF binary on the host's native guest [`Platform`]
    /// backend:
    /// - Linux `x86_64`: defaults to `SeccompTrapPlatform`, overridable via
    ///   `RVISOR_PLATFORM=systrap|kvm|ptrace`.
    /// - Linux `aarch64`: `PtracePlatform` (or `RVISOR_PLATFORM=ptrace`).
    ///
    /// Returns [`WardenError::UnsupportedPlatform`] on host OS/architectures without
    /// a supported native guest execution backend.
    pub fn launch_native(boot: ResolvedColdBoot) -> Result<Self, WardenError> {
        let registry = ensure_host_initialized();
        Self::launch_native_with_registry(registry, boot)
    }

    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    fn launch_native_with_registry(
        registry: Arc<BackingRegistry>,
        boot: ResolvedColdBoot,
    ) -> Result<Self, WardenError> {
        use rvisor_kernel_platform::PtracePlatform;

        let selected = match std::env::var("RVISOR_PLATFORM") {
            Ok(v) => v.trim().to_ascii_lowercase(),
            Err(std::env::VarError::NotPresent) => String::new(),
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(WardenError::Cli(
                    "RVISOR_PLATFORM must be valid UTF-8 on linux/aarch64 (expected `ptrace`)"
                        .into(),
                ));
            }
        };
        match selected.as_str() {
            "" | "ptrace" => {
                let platform = Arc::new(PtracePlatform::with_registry(registry)?);
                Self::launch_with_platform(platform, boot)
            }
            other => Err(WardenError::Cli(format!(
                "unsupported RVISOR_PLATFORM={other:?} on linux/aarch64 (expected `ptrace`)"
            ))),
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn launch_native_with_registry(
        registry: Arc<BackingRegistry>,
        boot: ResolvedColdBoot,
    ) -> Result<Self, WardenError> {
        use rvisor_kernel_platform::{KvmPlatform, PtracePlatform, SeccompTrapPlatform};

        let selected = match std::env::var("RVISOR_PLATFORM") {
            Ok(v) => v.trim().to_ascii_lowercase(),
            Err(std::env::VarError::NotPresent) => String::new(),
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(WardenError::Cli(
                    "RVISOR_PLATFORM must be valid UTF-8 on linux/x86_64 (expected one of: systrap, kvm, ptrace)"
                        .into(),
                ));
            }
        };
        match selected.as_str() {
            "" | "systrap" | "seccomp-trap" => {
                let platform = Arc::new(SeccompTrapPlatform::with_registry(registry)?);
                Self::launch_with_platform(platform, boot)
            }
            "kvm" => {
                let platform = Arc::new(KvmPlatform::with_registry(registry)?);
                Self::launch_with_platform(platform, boot)
            }
            "ptrace" => {
                let platform = Arc::new(PtracePlatform::with_registry(registry)?);
                Self::launch_with_platform(platform, boot)
            }
            other => Err(WardenError::Cli(format!(
                "unsupported RVISOR_PLATFORM={other:?} on linux/x86_64 (expected one of: systrap, kvm, ptrace)"
            ))),
        }
    }

    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    )))]
    fn launch_native_with_registry(
        _registry: Arc<BackingRegistry>,
        _boot: ResolvedColdBoot,
    ) -> Result<Self, WardenError> {
        Err(WardenError::UnsupportedPlatform {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            detail: "Gate G1 native ELF execution currently requires linux/aarch64 or linux/x86_64",
        })
    }

    /// Load `boot` into a fresh `ExtentPool` + `TaskTables` + `MmManager<P>`, install
    /// the Rule H2 trampoline, populate the 16-byte-aligned initial guest stack, and
    /// spawn the guest vCPU runner thread executing `run_task_loop`.
    ///
    /// If any setup step fails, all partially created kernel objects, extents, and
    /// platform address spaces / vCPUs are torn down before returning `Err`.
    pub fn launch_with_platform<P: Platform + 'static>(
        platform: Arc<P>,
        boot: ResolvedColdBoot,
    ) -> Result<Self, WardenError> {
        let _ = ensure_host_initialized();

        let quiescence = QuiescenceDomain::new();
        let pool = Arc::new(ExtentPool::new());
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence))?);
        let mm = MmManager::new(
            tasks.table_set(),
            Arc::clone(&pool),
            Arc::clone(&platform),
            MmConfig::default(),
        )?;

        let setup_thread = quiescence.register();
        let as_handle = mm.create_address_space(&setup_thread)?;

        let SpawnedTask {
            task: _,
            thread_group,
            mut owner,
            tid: _,
            tgid: _,
        } = match tasks.spawn_init_process(
            &setup_thread,
            TaskHandleSet {
                address_space: as_handle,
                ..TaskHandleSet::default()
            },
        ) {
            Ok(spawned) => spawned,
            Err(err) => {
                let _ = mm.destroy_address_space(&setup_thread, as_handle);
                drop(mm);
                return Err(WardenError::Host(err));
            }
        };

        let argv_slices: Vec<&[u8]> = boot.argv.iter().map(Vec::as_slice).collect();
        let envp_slices: Vec<&[u8]> = boot.envp.iter().map(Vec::as_slice).collect();
        let mut elf_spec = ElfLoadSpec::new(&argv_slices, &envp_slices);
        elf_spec.execfn = Some(&boot.execfn);
        if let Some(h) = try_host() {
            let mut random = [0u8; 16];
            if h.fill_random(&mut random).is_ok() {
                elf_spec.random = random;
            }
        }

        let loaded =
            match load_static_elf64(&mm, &setup_thread, as_handle, &boot.elf_bytes, &elf_spec) {
                Ok(loaded) => loaded,
                Err(err) => {
                    teardown_task_and_mm(
                        &tasks,
                        &mm,
                        Some(owner),
                        0,
                        thread_group,
                        as_handle,
                        &setup_thread,
                    );
                    drop(mm);
                    return Err(WardenError::Elf(err));
                }
            };

        loaded.install_into_task(&tasks, &mut owner);

        let pspace = match mm.platform_space(as_handle) {
            Ok(ps) => ps,
            Err(err) => {
                teardown_task_and_mm(
                    &tasks,
                    &mm,
                    Some(owner),
                    0,
                    thread_group,
                    as_handle,
                    &setup_thread,
                );
                drop(mm);
                return Err(WardenError::Mm(err));
            }
        };

        // Release the setup thread's quiescence registration before spawning the runner
        // so the setup thread never pins reclamation epochs.
        drop(setup_thread);

        let (init_tx, init_rx) = mpsc::sync_channel::<Result<TaskControl, WardenError>>(1);
        let (done_tx, done_rx) = mpsc::channel();

        let runner_quiescence = Arc::clone(&quiescence);
        let runner_thread =
            match thread::Builder::new()
                .name("warden-vcpu-0".into())
                .spawn(move || {
                    let mut thread = runner_quiescence.register();
                    // Create and destroy the vCPU on the exact OS thread that executes
                    // `run_task_loop`, satisfying platforms with `vcpu_thread_movable == false`
                    // (such as x86-64 `PtracePlatform`) as well as movable platforms.
                    let vcpu_id = next_vcpu_id();
                    let vcpu = match platform.new_vcpu(&VcpuConfig {
                        id: vcpu_id,
                        cpu_features: Default::default(),
                    }) {
                        Ok(v) => v,
                        Err(err) => {
                            teardown_task_and_mm(
                                &tasks,
                                &mm,
                                Some(owner),
                                0,
                                thread_group,
                                as_handle,
                                &thread,
                            );
                            drop(mm);
                            drop(tasks);
                            drop(thread);
                            drop(pool);
                            drop(platform);
                            let _ = init_tx.send(Err(WardenError::Platform(err)));
                            return;
                        }
                    };

                    let control = TaskControl::new(
                        Arc::clone(&platform) as Arc<dyn Platform>,
                        Arc::clone(&tasks),
                        thread_group,
                        vcpu,
                    );
                    let runner_control = control.clone();
                    let vcpu_guard = VcpuCleanupGuard::new(Arc::clone(&platform), vcpu);
                    if init_tx.send(Ok(control)).is_err() {
                        drop(vcpu_guard);
                        teardown_task_and_mm(
                            &tasks,
                            &mm,
                            Some(owner),
                            0,
                            thread_group,
                            as_handle,
                            &thread,
                        );
                        drop(runner_control);
                        drop(mm);
                        drop(tasks);
                        drop(thread);
                        drop(pool);
                        drop(platform);
                        return;
                    }

                    let run_res = run_task_loop(
                        platform.as_ref(),
                        &mm,
                        &tasks,
                        vcpu,
                        pspace,
                        owner,
                        thread_group,
                        as_handle,
                        &mut thread,
                    );
                    drop(vcpu_guard);

                    let (result, stats) = match run_res {
                        Ok(outcome) => {
                            runner_control.notify_exited(outcome.exit);
                            teardown_task_and_mm(
                                &tasks,
                                &mm,
                                Some(outcome.owner),
                                outcome.exit.code_or_signal(),
                                thread_group,
                                as_handle,
                                &thread,
                            );
                            (Ok(outcome.exit), Some(outcome.stats))
                        }
                        Err(err) => {
                            teardown_task_and_mm(
                                &tasks,
                                &mm,
                                None,
                                -1,
                                thread_group,
                                as_handle,
                                &thread,
                            );
                            (Err(err), None)
                        }
                    };

                    // Drop `MmManager` explicitly before sampling `pool.live_frames()` so the
                    // shared trampoline extent is released as well.
                    drop(mm);
                    let live_frames_after_teardown = pool.live_frames();
                    drop(tasks);
                    drop(thread);
                    drop(pool);
                    drop(platform);

                    let _ = done_tx.send(SandboxCompletion {
                        result,
                        stats,
                        live_frames_after_teardown,
                    });
                }) {
                Ok(handle) => handle,
                Err(err) => {
                    // Runner thread failed to spawn: note `platform`/`mm`/`tasks`/`owner` were
                    // moved into the closure and dropped by `spawn` failure; no leaked threads.
                    return Err(WardenError::ThreadSpawn(err));
                }
            };

        let control = match init_rx.recv() {
            Ok(Ok(ctrl)) => ctrl,
            Ok(Err(err)) => {
                let _ = runner_thread.join();
                return Err(err);
            }
            Err(_) => {
                let _ = runner_thread.join();
                return Err(WardenError::Internal(
                    "warden-vcpu-0 terminated during vCPU initialization".into(),
                ));
            }
        };

        Ok(Self {
            quiescence,
            control,
            done_rx: Some(done_rx),
            runner_thread: Some(runner_thread),
            completed: false,
        })
    }

    /// Queue a signal to the guest thread group and kick the running vCPU.
    pub fn send_signal(&self, signo: i32) -> Result<bool, Errno> {
        let ctrl_thread = self.quiescence.register();
        self.control
            .send_group_signal(signo, SigInfo::default(), &ctrl_thread)
    }

    /// Queue `SIGTERM` to the guest thread group and kick the running vCPU.
    pub fn send_sigterm(&self) -> Result<bool, Errno> {
        let ctrl_thread = self.quiescence.register();
        self.control.send_sigterm(&ctrl_thread)
    }

    /// Queue `SIGKILL` to the guest thread group and kick the running vCPU.
    pub fn send_sigkill(&self) -> Result<bool, Errno> {
        let ctrl_thread = self.quiescence.register();
        self.control.send_sigkill(&ctrl_thread)
    }

    /// Return a cloneable [`TaskControl`] handle to this running sandbox.
    pub fn task_control(&self) -> TaskControl {
        self.control.clone()
    }

    /// Detach the completion receiver so a supervisor loop can bridge completion
    /// into a unified event channel while keeping `self` alive for signaling/joining.
    pub(crate) fn take_completion_rx(&mut self) -> Option<mpsc::Receiver<SandboxCompletion>> {
        self.done_rx.take()
    }

    /// Block for up to `timeout` waiting for the guest runner thread to finish and
    /// report its [`SandboxCompletion`].
    ///
    /// If the runner thread exits abnormally (e.g., panics and drops the sender),
    /// joins the runner and returns a synthetic `Err(RunLoopError::Platform(...))`
    /// completion rather than `None` so callers never spin on `Disconnected`.
    pub fn recv_completion_timeout(&mut self, timeout: Duration) -> Option<SandboxCompletion> {
        let rx = self.done_rx.as_ref()?;
        match rx.recv_timeout(timeout) {
            Ok(comp) => {
                self.completed = true;
                self.done_rx = None;
                self.join_runner();
                Some(comp)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.completed = true;
                self.done_rx = None;
                self.join_runner();
                Some(SandboxCompletion {
                    result: Err(RunLoopError::Platform(
                        rvisor_kernel_core::PlatformError::Backend(-1),
                    )),
                    stats: None,
                    live_frames_after_teardown: 0,
                })
            }
        }
    }

    /// Mark completion observed externally (via [`Self::take_completion_rx`]) and join
    /// the runner thread cleanly.
    pub fn finish_after_completion(mut self) {
        self.completed = true;
        self.join_runner();
    }

    fn join_runner(&mut self) {
        if let Some(handle) = self.runner_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for RunningSandbox {
    fn drop(&mut self) {
        if !self.completed {
            let _ = self.send_sigkill();
        }
        self.join_runner();
    }
}

fn teardown_task_and_mm<P: Platform>(
    tasks: &TaskTables,
    mm: &MmManager<P>,
    owner: Option<rvisor_kernel_table::PrivateOwner<rvisor_kernel_core::kind::Task>>,
    exit_code: i32,
    thread_group: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::ThreadGroup>,
    as_handle: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::AddressSpace>,
    thread: &rvisor_kernel_table::RegisteredThread,
) {
    if let Some(owner) = owner {
        tasks.exit_task(owner, exit_code, thread);
    }
    let mut deferred = DeferredList::new();
    let _ = tasks.reap_thread_group(thread_group, thread, &mut deferred);
    tasks.drain_deferred_list(&mut deferred, thread, |_| {});
    let _ = mm.destroy_address_space(thread, as_handle);
}

struct VcpuCleanupGuard<P: Platform> {
    platform: Arc<P>,
    vcpu: VcpuId,
}

impl<P: Platform> VcpuCleanupGuard<P> {
    fn new(platform: Arc<P>, vcpu: VcpuId) -> Self {
        Self { platform, vcpu }
    }
}

impl<P: Platform> Drop for VcpuCleanupGuard<P> {
    fn drop(&mut self) {
        let _ = self.platform.destroy_vcpu(self.vcpu);
    }
}
