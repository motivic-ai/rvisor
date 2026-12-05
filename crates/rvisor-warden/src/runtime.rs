//! Guest sandbox runtime: process-wide `Host` initialization, native `Platform`
//! instantiation (`PtracePlatform`, `KvmPlatform`, `SeccompTrapPlatform`), static
//! ELF64 loading, live STW snapshot & lazy restore, `run_task_loop` execution,
//! and guaranteed leak-free teardown.

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_blob::{BlobId, BlobStore};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::SigInfo;
use rvisor_kernel_core::kind::{AddressSpace, FileContent, Task, ThreadGroup};
use rvisor_kernel_core::{Platform, VcpuConfig, VcpuId, init_host, try_host};
use rvisor_kernel_frames::{ExtentPool, PoolStats};
use rvisor_kernel_fs::{CgroupController, FdTable, Vfs, VfsSnapshot};
use rvisor_kernel_mm::{MmManager, VmaOrigin};
use rvisor_kernel_net::addr::JobId as NetJobId;
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_platform::{BackingRegistry, ConsoleSink};
use rvisor_kernel_sys::{
    ElfLoadSpec, Executable, GuestMm, Kernel, KernelConfig, NewTask, RunLoopError, RunLoopStats,
    SyscallTrace, TaskControl, TaskExit, TaskSpawner, load_static_elf64, run_guest_task,
};
use rvisor_kernel_table::{
    DeferredList, Handle, PrivateOwner, QuiescenceDomain, RegisteredThread, TableConfig,
};
use rvisor_kernel_task::{
    SpawnedTask, StopTheWorldCoordinator, TaskCredentials, TaskHandleSet, TaskResourceIds,
    TaskTables, TaskTreeSnapshot, ThreadGroupLifecycleSnapshot,
};
use rvisor_protocol::{HostArch, JobId, JobTier};
use rvisor_warden_control::LeaseFence;
use rvisor_warden_data::{DeadlineBreachEvent, LeaseGuardian, LeaseWatchdogHandle};
use rvisor_warden_gpu::sandbox::InstalledSandboxGpus;
use rvisor_warden_guestfs::{GuestFs, GuestFsConfig, MaintenanceKind, with_calling_thread_group};
use rvisor_warden_snapshot::{
    BackingStatsSnapshot, BlobProfile, CaptureOptions, CommittedSnapshot, GuestCpuFeatures,
    PassPolicy, RestoreInput, RestoreMode, RestoreOptions, SchemaRegistry, SnapshotEngine,
    SnapshotError, SnapshotLineage, TableImageIndex,
};

use crate::cgroup::HostCgroupBridge;
use crate::error::WardenError;
use crate::fs_mount::{
    CONSOLE_FDS_KIND, ConsoleFdSnapshot, ConsoleOutputPump, ConsoleTtyState, PROC_META_KIND,
    ProcMetaSnapshot, RVFS_FS_KIND, RVPT_TABLE_NAME, RootSource, SandboxFs, SandboxFsConfig,
    WardenDataFile, WeakMmHost,
};
use crate::guestfs_bridge::{
    ForkTxHandler, WardenGuestSignalSink, WardenGuestTxBackend, WardenGuestTxHandle,
    format_blob_id_hex,
};
use crate::image::{ResolvedColdBoot, resolve_guest_user};
use crate::pass_driver::{BackgroundPassConfig, BackgroundPassHandle, BackgroundPassObserver};
use crate::services::{NetServices, NicSource, PreservedNic};
use crate::snapshot::{
    LiveRestoreInfo, LiveSnapshotOps, LiveSnapshotState, LiveSnapshotWithHookOutcome,
};
use crate::tasks::WardenSpawner;
use crate::tty::{TtyHandle, TtySize};
use crate::vdso::GuestVdso;

/// Minimum 2 MiB (512 x 4 KiB pages) slab size for `ExtentPool` anonymous backing
/// regions so small sandboxes start with a single 2 MiB `memfd` while avoiding
/// per-page `memfd` FD exhaustion (`EMFILE`).
const WARDEN_EXTENT_SLAB_PAGES: u32 = 512;

/// Maximum 1 GiB (262,144 x 4 KiB pages) slab size for `ExtentPool` anonymous backing
/// regions. Slabs double logarithmically from `WARDEN_EXTENT_SLAB_PAGES` up to this
/// cap (`2 MiB -> 2 MiB -> 4 MiB -> 8 MiB -> ... -> 1 GiB`), keeping a 4 GiB sandbox
/// to 13 `memfd`s / KVM memslots and a 64 GiB sparse reservation to 73 `memfd`s with
/// zero RSS overhead for untouched tail pages (see `BENCHMARKS.md`, `slab_growth`).
const WARDEN_EXTENT_MAX_SLAB_PAGES: u32 = 262_144;

/// Minimum slab size (4 MiB = 1,024 x 4 KiB pages) at which GPU sandboxes opt large
/// dense anonymous slabs into 2 MiB `MADV_HUGEPAGE` backing (`Host::alloc_backing_hugepage`).
/// Kept strictly above `WARDEN_EXTENT_SLAB_PAGES` (2 MiB) so initial small/control slabs
/// stay 4 KiB-granular while multi-GiB GPU checkpoint slabs map 2 MiB PMDs (#2885).
const WARDEN_GPU_HUGEPAGE_SLAB_MIN_PAGES: u32 = 1024;

/// Mask stripping the 4-bit extent-tree object namespace prefix to recover a raw object ID.
const OBJECT_ID_RAW_MASK: u64 = (1u64 << 60) - 1;

/// Selectable native guest execution [`Platform`] backend.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum PlatformBackend {
    /// Host default backend (`SeccompTrapPlatform` on Linux `x86_64` and `aarch64`), overridable via
    /// `RVISOR_PLATFORM=auto|systrap|ptrace` (plus `kvm` on `x86_64`).
    #[default]
    Auto,
    /// Linux `ptrace`-based userspace interception (`linux/aarch64` and `linux/x86_64`).
    Ptrace,
    /// Linux `/dev/kvm` hardware-virtualized guest execution (`linux/x86_64`).
    Kvm,
    /// Linux seccomp-BPF SIGSYS trap backend (`linux/aarch64` and `linux/x86_64`).
    SeccompTrap,
}

impl PlatformBackend {
    /// Backend chosen by `auto`: `SeccompTrap` on Linux `x86_64` and `aarch64`,
    /// `Ptrace` elsewhere.
    pub const fn host_default() -> Self {
        if cfg!(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )) {
            Self::SeccompTrap
        } else {
            Self::Ptrace
        }
    }

    /// Parse a `--platform` / `RVISOR_PLATFORM` value (`auto|systrap|kvm|ptrace`);
    /// `auto` resolves to [`Self::host_default`]. `kvm` is `x86_64`-only.
    pub fn parse(name: &str) -> Result<Self, String> {
        let linux = cfg!(target_os = "linux");
        let x86 = linux && cfg!(target_arch = "x86_64");
        let systrap = x86 || (linux && cfg!(target_arch = "aarch64"));
        match name.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::host_default()),
            "ptrace" => Ok(Self::Ptrace),
            "systrap" | "seccomp-trap" if systrap => Ok(Self::SeccompTrap),
            "kvm" if x86 => Ok(Self::Kvm),
            other => Err(format!(
                "unsupported platform {other:?} on {}/{} (expected one of: {})",
                std::env::consts::OS,
                std::env::consts::ARCH,
                match (x86, systrap) {
                    (true, _) => "auto, systrap, kvm, ptrace",
                    (false, true) => "auto, systrap, ptrace",
                    _ => "auto, ptrace",
                }
            )),
        }
    }
}

/// Concrete native guest execution [`Platform`] backend after resolving [`PlatformBackend::Auto`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum ResolvedPlatformBackend {
    Ptrace,
    Kvm,
    SeccompTrap,
}

impl ResolvedPlatformBackend {
    const fn host_default() -> Self {
        if cfg!(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )) {
            Self::SeccompTrap
        } else {
            Self::Ptrace
        }
    }

    const fn from_platform_backend(backend: PlatformBackend) -> Self {
        match backend {
            PlatformBackend::Auto => Self::host_default(),
            PlatformBackend::Ptrace => Self::Ptrace,
            PlatformBackend::Kvm => Self::Kvm,
            PlatformBackend::SeccompTrap => Self::SeccompTrap,
        }
    }

    /// Resolve `backend` into a concrete backend, consulting `RVISOR_PLATFORM` only for
    /// [`PlatformBackend::Auto`].
    fn resolve(backend: PlatformBackend) -> Result<Self, WardenError> {
        match backend {
            PlatformBackend::Auto => match std::env::var("RVISOR_PLATFORM") {
                Err(std::env::VarError::NotPresent) => Ok(Self::host_default()),
                Ok(v) if v.trim().is_empty() => Ok(Self::host_default()),
                Ok(v) => PlatformBackend::parse(&v)
                    .map(Self::from_platform_backend)
                    .map_err(|e| WardenError::Cli(format!("RVISOR_PLATFORM: {e}"))),
                Err(std::env::VarError::NotUnicode(_)) => Err(WardenError::Cli(
                    "RVISOR_PLATFORM must be valid UTF-8 (expected one of: auto, systrap, kvm, ptrace)"
                        .into(),
                )),
            },
            explicit => Ok(Self::from_platform_backend(explicit)),
        }
    }
}

/// Outcome of tearing down a live sandbox prior to loading a rollback target snapshot.
pub(crate) struct RollbackTeardown {
    /// Preserved live shared-memory NIC (when the sandbox had `--nic-socket`),
    /// ready to be re-attached to the restored sandbox without switch port teardown.
    pub(crate) preserved_nic: Option<PreservedNic>,
    /// Residual live `ExtentPool` frames reported after tearing down the prior guest (`0` when clean).
    pub(crate) live_frames_after_teardown: usize,
}

/// Outcome produced once the guest task loop finishes AND full kernel/stub
/// teardown (`vcpu`, `Task`, `ThreadGroup`, `AddressSpace`, lazy backing
/// `FileContent`s, `MmManager`, `ExtentPool`) has completed.
#[derive(Debug)]
pub struct SandboxCompletion {
    /// Guest terminal exit reason or unrecoverable run-loop error.
    pub result: Result<TaskExit, RunLoopError>,
    /// Execution statistics gathered during `run_task_loop` (when it returned `Ok`).
    pub stats: Option<RunLoopStats>,
    /// Residual live frames reported by `ExtentPool::live_frames()` after full teardown
    /// (expected to be `0`).
    pub live_frames_after_teardown: usize,
    /// Exported `RVIM` root image id on guest exit 0 when `export_root_at_exit` was set.
    pub root_export: Option<Result<BlobId, String>>,
    /// Summary of any shared volume final publish failure during teardown.
    pub volume_sync_error: Option<String>,
}

/// Allocate a process-wide unique [`VcpuId`] so multiple sandboxes or in-process
/// tests never collide on a single platform instance.
pub(crate) fn next_vcpu_id() -> VcpuId {
    static NEXT_VCPU: AtomicU32 = AtomicU32::new(1);
    let raw = NEXT_VCPU.fetch_add(1, Ordering::Relaxed);
    VcpuId(if raw == 0 { 1 } else { raw })
}

/// Console sink forwarding guest console writes (`fd 1` and `fd 2`, since the
/// Gate G1 `Host::write_console` boundary does not carry an fd) directly to
/// the warden's `stdout` (flushing after each write so readiness markers like
/// `ready\n` are never delayed in pipes).
fn stdout_console_sink() -> ConsoleSink {
    static ONE_WRITER: Mutex<()> = Mutex::new(());
    Arc::new(|bytes| {
        let _ = io::stdout().lock().flush();
        let _one = ONE_WRITER.lock().unwrap_or_else(|e| e.into_inner());
        crate::tty::write_stdout_all(bytes);
    })
}

#[cfg(target_os = "linux")]
fn host_instance() -> &'static rvisor_kernel_platform::LinuxHost {
    use rvisor_kernel_platform::LinuxHost;

    static LINUX_HOST: OnceLock<LinuxHost> = OnceLock::new();
    LINUX_HOST.get_or_init(|| {
        LinuxHost::with_registry(BackingRegistry::global()).with_console_sink(stdout_console_sink())
    })
}

#[cfg(not(target_os = "linux"))]
fn host_instance() -> &'static rvisor_kernel_platform::PortableHost {
    use rvisor_kernel_platform::PortableHost;

    static PORTABLE_HOST: OnceLock<PortableHost> = OnceLock::new();
    PORTABLE_HOST.get_or_init(|| {
        PortableHost::with_registry(BackingRegistry::global())
            .with_console_sink(stdout_console_sink())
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
    let host = host_instance();
    let _ = init_host(host);
    BackingRegistry::global()
}

/// Replace the guest console sink on the process-wide warden [`Host`].
///
/// Passing `None` restores the default stdout-flushing console sink.
pub fn set_console_sink(sink: Option<ConsoleSink>) {
    let _ = ensure_host_initialized();
    let effective = sink.unwrap_or_else(stdout_console_sink);
    host_instance().set_console_sink(Some(effective));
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

/// Live snapshot handle detached from [`RunningSandbox`] (see [`RunningSandbox::live_snapshotter`]).
#[derive(Clone)]
pub struct LiveSnapshotter(Arc<dyn LiveSnapshotOps>);

impl LiveSnapshotter {
    /// Same as [`RunningSandbox::snapshot_live`].
    pub fn snapshot_live(
        &self,
        store: &Arc<dyn BlobStore>,
        options: CaptureOptions,
    ) -> Result<CommittedSnapshot, WardenError> {
        self.0.snapshot_live(store, options)
    }

    /// Live snapshot (`SnapshotMode::Fork`) running `after_phase1` right after
    /// Phase 1 CoW freeze, guest resume, and `teardown_gate` release, overlapping
    /// with Phase 2 blob hashing and disk writes.
    pub(crate) fn snapshot_live_with_after_phase1(
        &self,
        store: &Arc<dyn BlobStore>,
        options: CaptureOptions,
        after_phase1: &mut dyn FnMut() -> Result<(), String>,
        on_hook_failure: &mut dyn FnMut(),
    ) -> LiveSnapshotWithHookOutcome {
        self.0
            .snapshot_live_with_after_phase1(store, options, after_phase1, on_hook_failure)
    }

    /// Same as [`RunningSandbox::snapshot_and_end`].
    pub fn snapshot_and_end(
        &self,
        store: &Arc<dyn BlobStore>,
        options: CaptureOptions,
        end: &mut dyn FnMut(&CommittedSnapshot) -> bool,
    ) -> Result<CommittedSnapshot, WardenError> {
        self.0.snapshot_and_end(store, options, end)
    }

    /// Export a portable `RVIM` rootfs image under a brief STW pause without capturing
    /// RAM, `RVFS`, `RVPT`, or GPU state.
    pub(crate) fn export_image_live(
        &self,
        store: &Arc<dyn BlobStore>,
        stop_after: bool,
        on_committed: Option<&mut dyn FnMut(&crate::rootfs::ExportedImage) -> bool>,
    ) -> Result<crate::rootfs::ExportedImage, WardenError> {
        self.0.export_image_live(store, stop_after, on_committed)
    }

    /// Return `true` when this sandbox has mounted shared volumes.
    pub(crate) fn has_mounted_volumes(&self) -> bool {
        self.0.has_mounted_volumes()
    }

    #[cfg(test)]
    pub(crate) fn with_mounted_volumes_for_test(self) -> Self {
        struct WithVolumes(Arc<dyn LiveSnapshotOps>);

        impl LiveSnapshotOps for WithVolumes {
            fn snapshot_live(
                &self,
                store: &Arc<dyn BlobStore>,
                options: CaptureOptions,
            ) -> Result<CommittedSnapshot, WardenError> {
                self.0.snapshot_live(store, options)
            }

            fn snapshot_live_with_after_phase1(
                &self,
                store: &Arc<dyn BlobStore>,
                options: CaptureOptions,
                after_phase1: &mut dyn FnMut() -> Result<(), String>,
                on_hook_failure: &mut dyn FnMut(),
            ) -> LiveSnapshotWithHookOutcome {
                self.0.snapshot_live_with_after_phase1(
                    store,
                    options,
                    after_phase1,
                    on_hook_failure,
                )
            }

            fn snapshot_and_end(
                &self,
                store: &Arc<dyn BlobStore>,
                options: CaptureOptions,
                end: &mut dyn FnMut(&CommittedSnapshot) -> bool,
            ) -> Result<CommittedSnapshot, WardenError> {
                self.0.snapshot_and_end(store, options, end)
            }

            fn fs_diff(
                &self,
                opts: &rvisor_warden_guestfs::FsDiffOptions,
            ) -> Result<rvisor_warden_guestfs::FsDiff, WardenError> {
                self.0.fs_diff(opts)
            }

            fn export_image_live(
                &self,
                store: &Arc<dyn BlobStore>,
                stop_after: bool,
                on_committed: Option<&mut dyn FnMut(&crate::rootfs::ExportedImage) -> bool>,
            ) -> Result<crate::rootfs::ExportedImage, WardenError> {
                self.0.export_image_live(store, stop_after, on_committed)
            }

            fn backing_stats(&self) -> BackingStatsSnapshot {
                self.0.backing_stats()
            }

            fn finish_blob_profile(&self) -> Option<BlobProfile> {
                self.0.finish_blob_profile()
            }

            fn sandbox_epoch(&self) -> u64 {
                self.0.sandbox_epoch()
            }

            fn lineage(&self) -> SnapshotLineage {
                self.0.lineage()
            }

            fn guest_cpu(&self) -> Option<GuestCpuFeatures> {
                self.0.guest_cpu()
            }

            fn fatal_error(&self) -> Option<String> {
                self.0.fatal_error()
            }

            fn has_mounted_volumes(&self) -> bool {
                true
            }
        }

        Self(Arc::new(WithVolumes(self.0)))
    }
}

enum RestoreGuestfsEvent {
    Resume {
        job_id: JobId,
        manifest_hex: String,
    },
    Clone {
        job_id: JobId,
        epoch: u64,
        manifest_hex: String,
    },
}

fn fire_restore_guestfs_event(guestfs: &GuestFs, ev: RestoreGuestfsEvent) {
    match ev {
        RestoreGuestfsEvent::Resume {
            job_id,
            manifest_hex,
        } => {
            let _ = guestfs.resolve_pending_for_resume(
                job_id,
                Some(manifest_hex.clone()),
                Some(manifest_hex),
            );
            let _ = guestfs.record_resume();
        }
        RestoreGuestfsEvent::Clone {
            job_id,
            epoch,
            manifest_hex,
        } => {
            guestfs.apply_clone_identity(job_id, None, None);
            let _ = guestfs.resolve_pending_transactions_for_clone(
                job_id,
                epoch,
                Some(manifest_hex.clone()),
                Some(manifest_hex),
            );
            let _ = guestfs.record_clone();
        }
    }
}

/// Default idle wakeup cap for [`LeaseGuardian::spawn_watchdog`] (the watchdog sleeps on a
/// condition variable until the exact earliest safe stop deadline and wakes immediately on
/// lease changes).
const DEFAULT_LEASE_WATCHDOG_POLL: Duration = Duration::from_millis(50);

/// Handle to a live guest sandbox running `run_task_loop` on a dedicated OS thread.
///
/// Supports live stop-the-world snapshots ([`Self::snapshot_live`]), lazy restore
/// ([`Self::restore_native`], [`Self::restore_on_backend`], [`Self::restore_with_platform`]),
/// and guaranteed leak-free kernel + platform stub teardown on normal exit, signal
/// exit, termination, lease fence expiry, or unexpected drop.
pub struct RunningSandbox {
    pub(crate) executor: crate::exec::GuestExecutor,
    exec_manager: crate::exec::ExecManager,
    direct_fs: crate::direct_fs::SandboxDirectFs,
    quiescence: Arc<QuiescenceDomain>,
    pool: Weak<ExtentPool>,
    guestfs: Arc<GuestFs>,
    cgroup_controller: Option<Arc<CgroupController>>,
    host_cgroup_bridge: Option<Arc<HostCgroupBridge>>,
    data_file: Option<WardenDataFile>,
    exited: Arc<AtomicBool>,
    fatal_error: Arc<Mutex<Option<String>>>,
    control: TaskControl,
    signal_delivery_lock: Arc<Mutex<()>>,
    done_rx: Option<mpsc::Receiver<SandboxCompletion>>,
    runner_thread: Option<JoinHandle<()>>,
    completed: bool,
    live_snapshot: Arc<dyn LiveSnapshotOps>,
    tty: Option<TtyHandle>,
    console_output: Arc<ConsoleOutputPump>,
    installed_gpus: Option<Weak<InstalledSandboxGpus>>,
    guest_tx: Option<WardenGuestTxHandle>,
    pass_driver: Option<BackgroundPassHandle>,
    lease_guardian: Option<Arc<LeaseGuardian>>,
    lease_watchdog: Option<LeaseWatchdogHandle>,
    lease_breaches: Arc<Mutex<Vec<DeadlineBreachEvent>>>,
    pending_restore_event: Option<RestoreGuestfsEvent>,
    detach_nic_for_rollback: Arc<AtomicBool>,
    preserved_nic: Arc<Mutex<Option<PreservedNic>>>,
    teardown_live_frames: Arc<std::sync::atomic::AtomicUsize>,
}

impl RunningSandbox {
    /// Launch a resolved cold-boot ELF binary on the host's default native guest
    /// [`Platform`] backend (`SeccompTrapPlatform` on Linux `x86_64` and `aarch64`), honoring `RVISOR_PLATFORM=auto|systrap|kvm|ptrace`.
    ///
    /// Returns [`WardenError::UnsupportedPlatform`] on host OS/architectures without
    /// a supported native guest execution backend.
    pub fn launch_native(boot: ResolvedColdBoot) -> Result<Self, WardenError> {
        Self::launch_on_backend(PlatformBackend::Auto, boot)
    }

    /// Launch a resolved cold-boot ELF binary on the explicitly chosen [`PlatformBackend`].
    ///
    /// Explicit variants (`Ptrace`, `Kvm`, `SeccompTrap`) ignore `RVISOR_PLATFORM`;
    /// only `PlatformBackend::Auto` consults it.
    pub fn launch_on_backend(
        backend: PlatformBackend,
        boot: ResolvedColdBoot,
    ) -> Result<Self, WardenError> {
        Self::launch_with_fs(backend, boot, SandboxFsConfig::default())
    }

    /// Launch on `backend` with the sandbox root and `/run/rvisor` identity in `fs`.
    pub fn launch_with_fs(
        backend: PlatformBackend,
        boot: ResolvedColdBoot,
        fs: SandboxFsConfig,
    ) -> Result<Self, WardenError> {
        let registry = ensure_host_initialized();
        match ResolvedPlatformBackend::resolve(backend)? {
            ResolvedPlatformBackend::Ptrace => {
                Self::launch_ptrace_with_registry(registry, boot, fs)
            }
            ResolvedPlatformBackend::Kvm => Self::launch_kvm_with_registry(registry, boot, fs),
            ResolvedPlatformBackend::SeccompTrap => {
                Self::launch_systrap_with_registry(registry, boot, fs)
            }
        }
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    ))]
    fn launch_ptrace_with_registry(
        registry: Arc<BackingRegistry>,
        boot: ResolvedColdBoot,
        fs: SandboxFsConfig,
    ) -> Result<Self, WardenError> {
        use rvisor_kernel_platform::PtracePlatform;

        let platform = Arc::new(PtracePlatform::with_registry(registry)?);
        Self::launch_with_platform_and_fs(platform, boot, fs)
    }

    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    )))]
    fn launch_ptrace_with_registry(
        _registry: Arc<BackingRegistry>,
        _boot: ResolvedColdBoot,
        _fs: SandboxFsConfig,
    ) -> Result<Self, WardenError> {
        Err(WardenError::UnsupportedPlatform {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            detail: "native PtracePlatform execution requires linux/aarch64 or linux/x86_64",
        })
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn launch_kvm_with_registry(
        registry: Arc<BackingRegistry>,
        boot: ResolvedColdBoot,
        fs: SandboxFsConfig,
    ) -> Result<Self, WardenError> {
        use rvisor_kernel_platform::KvmPlatform;

        let platform = Arc::new(KvmPlatform::with_registry(registry)?);
        let vdso_fast_path = platform.guest_tsc_is_host_tsc();
        Self::launch_with_vdso(platform, boot, fs, vdso_fast_path)
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    fn launch_kvm_with_registry(
        _registry: Arc<BackingRegistry>,
        _boot: ResolvedColdBoot,
        _fs: SandboxFsConfig,
    ) -> Result<Self, WardenError> {
        Err(WardenError::UnsupportedPlatform {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            detail: "native KvmPlatform execution currently requires linux/x86_64",
        })
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    ))]
    fn launch_systrap_with_registry(
        registry: Arc<BackingRegistry>,
        boot: ResolvedColdBoot,
        fs: SandboxFsConfig,
    ) -> Result<Self, WardenError> {
        use rvisor_kernel_platform::SeccompTrapPlatform;

        let platform = Arc::new(SeccompTrapPlatform::with_registry(registry)?);
        Self::launch_with_platform_and_fs(platform, boot, fs)
    }

    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    )))]
    fn launch_systrap_with_registry(
        _registry: Arc<BackingRegistry>,
        _boot: ResolvedColdBoot,
        _fs: SandboxFsConfig,
    ) -> Result<Self, WardenError> {
        Err(WardenError::UnsupportedPlatform {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            detail: "native SeccompTrapPlatform execution requires linux/aarch64 or linux/x86_64",
        })
    }

    /// Restore a live sandbox lazily from `manifest_id` in `store` on the host's
    /// default native [`Platform`] backend (`SeccompTrapPlatform` on Linux `x86_64` and
    /// `aarch64`), honoring `RVISOR_PLATFORM=auto|systrap|kvm|ptrace`.
    pub fn restore_native(
        store: &Arc<dyn BlobStore>,
        manifest_id: &BlobId,
        options: RestoreOptions,
    ) -> Result<(Self, LiveRestoreInfo), WardenError> {
        Self::restore_on_backend(PlatformBackend::Auto, store, manifest_id, options)
    }

    /// Restore a live sandbox lazily from `manifest_id` in `store` on the chosen [`PlatformBackend`].
    ///
    /// Explicit variants (`Ptrace`, `Kvm`, `SeccompTrap`) ignore `RVISOR_PLATFORM`;
    /// only `PlatformBackend::Auto` consults it.
    pub fn restore_on_backend(
        backend: PlatformBackend,
        store: &Arc<dyn BlobStore>,
        manifest_id: &BlobId,
        options: RestoreOptions,
    ) -> Result<(Self, LiveRestoreInfo), WardenError> {
        Self::restore_on_backend_with_fs(
            backend,
            store,
            manifest_id,
            options,
            SandboxFsConfig::default(),
        )
    }

    /// [`Self::restore_on_backend`] with `eth0` attached to the NIC received over `nic`.
    pub fn restore_on_backend_with_nic(
        backend: PlatformBackend,
        store: &Arc<dyn BlobStore>,
        manifest_id: &BlobId,
        options: RestoreOptions,
        nic: Option<NicSource>,
    ) -> Result<(Self, LiveRestoreInfo), WardenError> {
        Self::restore_on_backend_with_fs(
            backend,
            store,
            manifest_id,
            options,
            SandboxFsConfig {
                nic,
                ..SandboxFsConfig::default()
            },
        )
    }

    /// Same as [`Self::restore_on_backend`], applying NIC and data-mount configuration from `fs`
    /// (`nic`, `data_socket`, `data_worker_socket`, `data_namespace`, `data_lease_guardian`,
    /// `data_lease_safety_margin`) to the restored sandbox's fresh `/run/rvisor`.
    pub fn restore_on_backend_with_fs(
        backend: PlatformBackend,
        store: &Arc<dyn BlobStore>,
        manifest_id: &BlobId,
        options: RestoreOptions,
        fs: SandboxFsConfig,
    ) -> Result<(Self, LiveRestoreInfo), WardenError> {
        let registry = ensure_host_initialized();
        match ResolvedPlatformBackend::resolve(backend)? {
            ResolvedPlatformBackend::Ptrace => {
                Self::restore_ptrace_with_registry(registry, store, manifest_id, options, fs)
            }
            ResolvedPlatformBackend::Kvm => {
                Self::restore_kvm_with_registry(registry, store, manifest_id, options, fs)
            }
            ResolvedPlatformBackend::SeccompTrap => {
                Self::restore_systrap_with_registry(registry, store, manifest_id, options, fs)
            }
        }
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    ))]
    fn restore_ptrace_with_registry(
        registry: Arc<BackingRegistry>,
        store: &Arc<dyn BlobStore>,
        manifest_id: &BlobId,
        options: RestoreOptions,
        fs: SandboxFsConfig,
    ) -> Result<(Self, LiveRestoreInfo), WardenError> {
        use rvisor_kernel_platform::PtracePlatform;

        let platform = Arc::new(PtracePlatform::with_registry(registry)?);
        Self::restore_with_platform_and_fs(platform, store, manifest_id, options, fs)
    }

    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    )))]
    fn restore_ptrace_with_registry(
        _registry: Arc<BackingRegistry>,
        _store: &Arc<dyn BlobStore>,
        _manifest_id: &BlobId,
        _options: RestoreOptions,
        _fs: SandboxFsConfig,
    ) -> Result<(Self, LiveRestoreInfo), WardenError> {
        Err(WardenError::UnsupportedPlatform {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            detail: "native PtracePlatform restore requires linux/aarch64 or linux/x86_64",
        })
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn restore_kvm_with_registry(
        registry: Arc<BackingRegistry>,
        store: &Arc<dyn BlobStore>,
        manifest_id: &BlobId,
        options: RestoreOptions,
        fs: SandboxFsConfig,
    ) -> Result<(Self, LiveRestoreInfo), WardenError> {
        use rvisor_kernel_platform::KvmPlatform;

        let platform = Arc::new(KvmPlatform::with_registry(registry)?);
        let vdso_fast_path = platform.guest_tsc_is_host_tsc();
        Self::restore_with_fs_and_vdso(platform, store, manifest_id, options, fs, vdso_fast_path)
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    fn restore_kvm_with_registry(
        _registry: Arc<BackingRegistry>,
        _store: &Arc<dyn BlobStore>,
        _manifest_id: &BlobId,
        _options: RestoreOptions,
        _fs: SandboxFsConfig,
    ) -> Result<(Self, LiveRestoreInfo), WardenError> {
        Err(WardenError::UnsupportedPlatform {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            detail: "native KvmPlatform restore currently requires linux/x86_64",
        })
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    ))]
    fn restore_systrap_with_registry(
        registry: Arc<BackingRegistry>,
        store: &Arc<dyn BlobStore>,
        manifest_id: &BlobId,
        options: RestoreOptions,
        fs: SandboxFsConfig,
    ) -> Result<(Self, LiveRestoreInfo), WardenError> {
        use rvisor_kernel_platform::SeccompTrapPlatform;

        let platform = Arc::new(SeccompTrapPlatform::with_registry(registry)?);
        Self::restore_with_platform_and_fs(platform, store, manifest_id, options, fs)
    }

    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    )))]
    fn restore_systrap_with_registry(
        _registry: Arc<BackingRegistry>,
        _store: &Arc<dyn BlobStore>,
        _manifest_id: &BlobId,
        _options: RestoreOptions,
        _fs: SandboxFsConfig,
    ) -> Result<(Self, LiveRestoreInfo), WardenError> {
        Err(WardenError::UnsupportedPlatform {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            detail: "native SeccompTrapPlatform restore requires linux/aarch64 or linux/x86_64",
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
        Self::launch_with_platform_and_fs(platform, boot, SandboxFsConfig::default())
    }

    /// [`Self::launch_with_platform`] with an explicit sandbox filesystem config.
    pub fn launch_with_platform_and_fs<P: Platform + 'static>(
        platform: Arc<P>,
        boot: ResolvedColdBoot,
        fs_config: SandboxFsConfig,
    ) -> Result<Self, WardenError> {
        Self::launch_with_vdso(platform, boot, fs_config, true)
    }

    /// [`Self::launch_with_platform_and_fs`]; `vdso_fast_path == false` keeps the
    /// guest's vDSO on the syscall path (its counter is not the host's).
    fn launch_with_vdso<P: Platform + 'static>(
        platform: Arc<P>,
        mut boot: ResolvedColdBoot,
        mut fs_config: SandboxFsConfig,
        vdso_fast_path: bool,
    ) -> Result<Self, WardenError> {
        let _ = ensure_host_initialized();
        let recorded_guest_cpu = crate::cpu_snapshot::capture_host_guest_cpu();
        let guest_cpu = active_arch_guest_cpu(recorded_guest_cpu).unwrap_or_else(boot_guest_cpu);
        let (hwcap, hwcap2) = guest_hwcap_pair(&guest_cpu);
        fs_config.arm64_hwcap = hwcap;
        fs_config.arm64_hwcap2 = hwcap2;
        let image = boot.rootfs.take();
        if let Some(image) = &image {
            fs_config.root = RootSource::Rvim(Arc::clone(image));
        }
        let fs_cwd = fs_config.cwd.take();
        let fs_user = fs_config.user.take();
        if let Some(ref dir) = fs_cwd
            && !dir.starts_with('/')
        {
            return Err(WardenError::Cli(format!(
                "`--cwd` must be an absolute path: `{dir}`"
            )));
        }

        let quiescence = QuiescenceDomain::new();
        let mut pool = ExtentPool::with_slab_pages_range(
            WARDEN_EXTENT_SLAB_PAGES,
            WARDEN_EXTENT_MAX_SLAB_PAGES,
        );
        if fs_config.gpus.is_some() {
            pool = pool.with_hugepage_slab_min_pages(WARDEN_GPU_HUGEPAGE_SLAB_MIN_PAGES);
        }
        let pool = Arc::new(pool);
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence))?);
        let mm = Arc::new(MmManager::new(
            tasks.table_set(),
            Arc::clone(&pool),
            Arc::clone(&platform),
            crate::vdso::mm_config(),
        )?);

        let setup_thread = quiescence.register();
        let net_config = (fs_config.guest.job_id, fs_config.nic.clone());
        let fs = SandboxFs::build(
            &setup_thread,
            &tasks,
            Arc::new(WeakMmHost(Arc::downgrade(&mm))),
            fs_config,
        )?;
        let working_dir = fs_cwd.as_deref().or_else(|| {
            image
                .as_ref()
                .map(|i| i.reader().config().working_dir.as_str())
        });
        if let Some(dir) = working_dir
            && !dir.is_empty()
        {
            fs.chdir(&setup_thread, dir.as_bytes())?;
        }
        let effective_user = fs_user.or_else(|| {
            image
                .as_ref()
                .map(|i| i.reader().config().user.clone())
                .filter(|u| !u.is_empty())
        });
        let resolved_user = effective_user
            .as_deref()
            .map(|spec| resolve_guest_user(fs.vfs(), &setup_thread, fs.fs_ctx(), spec))
            .transpose()?;
        fs.prepare_boot(&setup_thread, &mut boot)?;
        let as_handle = mm.create_address_space(&setup_thread)?;

        let SpawnedTask {
            task: _,
            thread_group,
            mut owner,
            tid: _,
            tgid,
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

        let loaded = {
            let mut argv = boot.argv.clone();
            let vfs = fs.vfs();
            let exe = if boot.elf_bytes.is_empty() {
                Some(Executable::open(
                    vfs,
                    &setup_thread,
                    fs.fs_ctx(),
                    &boot.execfn,
                    &mut argv,
                ))
            } else {
                None
            };
            let argv_slices: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
            let envp_slices: Vec<&[u8]> = boot.envp.iter().map(Vec::as_slice).collect();
            let mut elf_spec = ElfLoadSpec::new(&argv_slices, &envp_slices);
            if let Some(ref resolved) = resolved_user {
                elf_spec.uid = u64::from(resolved.uid);
                elf_spec.euid = u64::from(resolved.uid);
                elf_spec.gid = u64::from(resolved.gid);
                elf_spec.egid = u64::from(resolved.gid);
            }
            elf_spec.execfn = Some(&boot.execfn);
            if exe.is_none() {
                elf_spec.exe_origin = vfs
                    .vma_origin_for_path(&setup_thread, fs.fs_ctx(), &boot.execfn)
                    .map(Arc::new);
            }
            elf_spec.vdso_base = mm.vdso_base();
            (elf_spec.hwcap, elf_spec.hwcap2) = (hwcap, hwcap2);
            if let Some(h) = try_host() {
                let mut random = [0u8; 16];
                if h.fill_random(&mut random).is_ok() {
                    elf_spec.random = random;
                }
            }

            match exe {
                Some(exe) => exe
                    .and_then(|exe| exe.load(mm.as_ref(), as_handle, &elf_spec))
                    .map_err(|errno| {
                        WardenError::ImageResolve(format!(
                            "cannot load `{}` from the sandbox root: {errno:?}",
                            String::from_utf8_lossy(&boot.execfn)
                        ))
                    }),
                None => load_static_elf64(
                    mm.as_ref(),
                    &setup_thread,
                    as_handle,
                    &boot.elf_bytes,
                    &elf_spec,
                )
                .map_err(WardenError::Elf),
            }
        };
        let loaded = match loaded {
            Ok(loaded) => loaded,
            Err(err) => {
                teardown_task_and_mm(
                    &tasks,
                    mm.as_ref(),
                    Some(owner),
                    0,
                    thread_group,
                    as_handle,
                    &[],
                    &[],
                    &setup_thread,
                );
                drop(mm);
                return Err(err);
            }
        };

        loaded.install_into_task(&tasks, &mut owner);
        if let Some(resolved_user) = resolved_user {
            tasks.set_task_credentials(
                &mut owner,
                TaskCredentials::from_uid_gid(resolved_user.uid, resolved_user.gid),
            );
            if !resolved_user.groups.is_empty() {
                tasks.set_task_groups(&mut owner, resolved_user.groups);
            }
        }
        tasks.set_comm_from_exec_path(owner.handle(), &boot.execfn);
        fs.register_init_process(tgid, Some(&boot), loaded.auxv_bytes());

        let extra_tasks =
            UnadoptedExtraTasks::empty(Arc::clone(fs.vfs()), Arc::clone(fs.fd_table()));
        Self::spawn_runner(
            platform,
            quiescence,
            pool,
            tasks,
            mm,
            fs,
            guest_cpu,
            recorded_guest_cpu,
            boot.envp,
            setup_thread,
            as_handle,
            1,
            thread_group,
            owner,
            extra_tasks,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            SnapshotLineage::default(),
            None,
            Vec::new(),
            vdso_fast_path,
            None,
            false,
            (net_config.0, net_config.1, None),
        )
    }

    /// Lazily restore a sandbox from `manifest_id` in `store` (e.g. `LocalDirStore`,
    /// `FamilyArenaStore`, or `PagerClientBlobStore` over `rvisor-ring`) onto `platform`
    /// and immediately resume its live guest task in `run_task_loop`.
    ///
    /// Guest pages remain demand-paged through `SnapshotExtentBacking` (or preloaded
    /// via `BlobProfile` warm cache) and every lazy backing `FileContent` is destroyed
    /// on teardown so `live_frames_after_teardown == 0`.
    pub fn restore_with_platform<P: Platform + 'static>(
        platform: Arc<P>,
        store: &Arc<dyn BlobStore>,
        manifest_id: &BlobId,
        options: RestoreOptions,
        nic: Option<NicSource>,
    ) -> Result<(Self, LiveRestoreInfo), WardenError> {
        Self::restore_with_platform_and_fs(
            platform,
            store,
            manifest_id,
            options,
            SandboxFsConfig {
                nic,
                ..SandboxFsConfig::default()
            },
        )
    }

    /// [`Self::restore_with_platform`] with explicit data-mount / filesystem configuration.
    pub fn restore_with_platform_and_fs<P: Platform + 'static>(
        platform: Arc<P>,
        store: &Arc<dyn BlobStore>,
        manifest_id: &BlobId,
        options: RestoreOptions,
        fs_override: SandboxFsConfig,
    ) -> Result<(Self, LiveRestoreInfo), WardenError> {
        Self::restore_with_fs_and_vdso(platform, store, manifest_id, options, fs_override, true)
    }

    /// [`Self::restore_with_platform_and_fs`] with the vDSO fast path chosen as in
    /// [`Self::launch_with_vdso`].
    fn restore_with_fs_and_vdso<P: Platform + 'static>(
        platform: Arc<P>,
        store: &Arc<dyn BlobStore>,
        manifest_id: &BlobId,
        options: RestoreOptions,
        fs_override: SandboxFsConfig,
        vdso_fast_path: bool,
    ) -> Result<(Self, LiveRestoreInfo), WardenError> {
        let _ = ensure_host_initialized();

        let quiescence = QuiescenceDomain::new();
        let mut pool = ExtentPool::with_slab_pages_range(
            WARDEN_EXTENT_SLAB_PAGES,
            WARDEN_EXTENT_MAX_SLAB_PAGES,
        );
        if fs_override.gpus.is_some() {
            pool = pool.with_hugepage_slab_min_pages(WARDEN_GPU_HUGEPAGE_SLAB_MIN_PAGES);
        }
        let pool = Arc::new(pool);
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence))?);
        let mut mm_config = crate::vdso::mm_config();
        if options.fetch_unit_pages > mm_config.file_fault_around_pages {
            mm_config.file_fault_around_pages = options.fetch_unit_pages;
        }
        let mm = Arc::new(MmManager::new(
            tasks.table_set(),
            Arc::clone(&pool),
            Arc::clone(&platform),
            mm_config,
        )?);
        let schema_registry = SchemaRegistry::new();

        let setup_thread = quiescence.register();
        let mut restore_deferred = DeferredList::new();
        let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
        let mut restore_input = RestoreInput {
            schema_registry: &schema_registry,
            clock_rebase: tasks.clock_rebase(),
            tasks: Some(&tasks),
            mm: Some(mm.as_ref()),
            thread: Some(&setup_thread),
            deferred: Some(&mut restore_deferred),
            tables: &mut empty_tables,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };

        let is_clone = matches!(options.mode, RestoreMode::Clone { .. });
        let manifest = rvisor_warden_snapshot::SnapshotManifest::load(store.as_ref(), manifest_id)?;
        if manifest
            .fs_roots
            .iter()
            .any(|r| r.fs_kind == "proc_meta_v1")
        {
            return Err(WardenError::Snapshot(SnapshotError::InvalidManifest(
                "unsupported proc_meta_v1 blob (expected proc_meta_v2)".into(),
            )));
        }
        if manifest
            .fs_roots
            .iter()
            .any(|r| r.fs_kind == "console_fds_v1")
        {
            return Err(WardenError::Snapshot(SnapshotError::InvalidManifest(
                "unsupported console_fds_v1 blob (expected console_fds_v2)".into(),
            )));
        }
        if is_clone && (!manifest.volume_mounts.is_empty() || !fs_override.volume_mounts.is_empty())
        {
            return Err(WardenError::Snapshot(SnapshotError::InvalidArgument(
                "cloning a sandbox with mounted shared volumes is not supported".into(),
            )));
        }
        crate::volume::check_volume_mounts_match(
            &manifest.volume_mounts,
            &fs_override.volume_mounts,
        )
        .map_err(|msg| WardenError::Snapshot(SnapshotError::InvalidArgument(msg)))?;
        if !manifest.volume_mounts.is_empty() {
            if !manifest.fs_roots.iter().any(|r| r.fs_kind == RVFS_FS_KIND) {
                return Err(WardenError::Snapshot(SnapshotError::InvalidManifest(
                    "manifest with volume_mounts requires RVFS0001 VFS state".into(),
                )));
            }
            if fs_override.volume_pager.is_none() {
                return Err(WardenError::Volume(
                    "--volume requires --pager-socket".into(),
                ));
            }
        }
        let mut image_roots = manifest
            .fs_roots
            .iter()
            .filter(|r| r.fs_kind == crate::fs_mount::RVIM_FS_KIND);
        let root = if let Some(image) = image_roots.next() {
            if image.mount_path != "/"
                || image_roots.next().is_some()
                || !manifest.fs_roots.iter().any(|r| r.fs_kind == RVFS_FS_KIND)
            {
                return Err(WardenError::Snapshot(SnapshotError::InvalidManifest(
                    "invalid image root or missing VFS state".into(),
                )));
            }
            RootSource::Rvim(Arc::new(crate::rootfs::RvimExtentImageSource::load(
                Arc::clone(store),
                &image.root_blob,
            )?))
        } else {
            RootSource::Empty
        };
        if fs_override.export_root_at_exit && !matches!(root, RootSource::Rvim(_)) {
            return Err(WardenError::Cli(
                crate::fs_mount::EXPORT_REQUIRES_RVIM_MSG.into(),
            ));
        }
        let content_host: Arc<dyn rvisor_kernel_fs::FileContentHost> =
            Arc::new(WeakMmHost(Arc::downgrade(&mm)));
        let image_root = crate::fs_mount::PreparedImageRoot::new(
            &quiescence,
            &setup_thread,
            Arc::clone(&content_host),
            &root,
        )?;
        let restored = SnapshotEngine::restore_with_image_files(
            store,
            manifest_id,
            manifest,
            options,
            &mut restore_input,
            |ino, map| {
                let image = image_root.as_ref().ok_or_else(|| {
                    SnapshotError::InvalidManifest("image mapping requires image root".into())
                })?;
                image
                    .fs
                    .with_image_file(&setup_thread, u64::from(ino), map)
                    .map_err(|e| {
                        SnapshotError::InvalidManifest(format!(
                            "image mapping for inode {ino}: {e:?}"
                        ))
                    })?
            },
        )?;
        tasks.drain_deferred_list(&mut restore_deferred, &setup_thread, |_| {});

        let recorded_guest_cpu =
            match crate::cpu_snapshot::check_host_can_restore_manifest(&restored.manifest) {
                Ok(cpu) => cpu,
                Err(err) => {
                    for &(_, h) in &restored.restored_spaces {
                        let _ = mm.destroy_address_space(&setup_thread, h);
                    }
                    destroy_file_contents(
                        mm.as_ref(),
                        &restored.lazy_backing_files,
                        &restored.restored_files,
                        &setup_thread,
                    );
                    drop(mm);
                    return Err(WardenError::Snapshot(err));
                }
            };

        let Some(&(first_as_oid, first_as_handle)) = restored.restored_spaces.first() else {
            destroy_file_contents(
                mm.as_ref(),
                &restored.lazy_backing_files,
                &restored.restored_files,
                &setup_thread,
            );
            drop(mm);
            return Err(WardenError::Snapshot(SnapshotError::InvalidManifest(
                "snapshot manifest contains no restored address spaces".into(),
            )));
        };

        let cleanup_spaces_and_files = |mm: &MmManager<P>, thread: &RegisteredThread| {
            for &(_, h) in &restored.restored_spaces {
                let _ = mm.destroy_address_space(thread, h);
            }
            destroy_file_contents(
                mm,
                &restored.lazy_backing_files,
                &restored.restored_files,
                thread,
            );
        };

        // Preserve the manifest's recorded boot-time `guest_cpu` when present so the
        // restored sandbox keeps showing and re-recording the original CPU feature view
        // rather than recomputing it from the new host (Issue #457 / #960). Fall back
        // to the host's boot view only for legacy manifests with `guest_cpu == None`.
        let sandbox_guest_cpu =
            recorded_guest_cpu.or_else(crate::cpu_snapshot::capture_host_guest_cpu);
        let guest_cpu = active_arch_guest_cpu(sandbox_guest_cpu).unwrap_or_else(boot_guest_cpu);
        let (hwcap, hwcap2) = guest_hwcap_pair(&guest_cpu);
        let nic = fs_override.nic;
        let defer_restore_event = fs_override.defer_restore_event;
        let fs_cfg = SandboxFsConfig {
            root,
            guest: GuestFsConfig::new(restored.effective_job_id, "", "", JobTier::OnDemand)
                .with_sandbox_epoch(restored.sandbox_epoch),
            arm64_hwcap: hwcap,
            arm64_hwcap2: hwcap2,
            data_socket: fs_override.data_socket,
            data_worker_socket: fs_override.data_worker_socket,
            data_namespace: fs_override.data_namespace,
            data_lease_guardian: fs_override.data_lease_guardian,
            data_lease_safety_margin: fs_override.data_lease_safety_margin,
            guest_cgroup_dir: fs_override.guest_cgroup_dir,
            export_root_at_exit: fs_override.export_root_at_exit,
            gpus: fs_override.gpus,
            volume_mounts: fs_override.volume_mounts,
            bucket_mounts: fs_override.bucket_mounts,
            volume_pager: fs_override.volume_pager,
            volume_placement_epoch: fs_override.volume_placement_epoch,
            ..SandboxFsConfig::default()
        };

        let space_by_raw_id: HashMap<u32, Handle<AddressSpace>> = restored
            .restored_spaces
            .iter()
            .map(|&(oid, h)| ((oid & OBJECT_ID_RAW_MASK) as u32, h))
            .collect();

        // 1. Restore task/process tree: prefer `RVPT0003` in `manifest.table_entries`,
        //    falling back to legacy single-task `manifest.live_tasks` for backwards compatibility.
        struct ExtraTaskSpec {
            tid: u32,
            owner: PrivateOwner<Task>,
            thread_group: Handle<ThreadGroup>,
            address_space: Handle<AddressSpace>,
            resources: TaskResourceIds,
        }

        let (
            tasks,
            as_handle,
            as_raw_id,
            thread_group,
            owner,
            tgid,
            init_resources,
            init_nofile,
            live_tgs,
            extra_task_specs,
        ) = if let Some(rvpt_entry) = restored.manifest.table_entry(RVPT_TABLE_NAME) {
            let rvpt_idx = match TableImageIndex::load_from(store.as_ref(), &rvpt_entry.image_blob)
                .and_then(|idx| idx.load_base_bytes(store.as_ref()))
            {
                Ok(bytes) => bytes,
                Err(err) => {
                    cleanup_spaces_and_files(mm.as_ref(), &setup_thread);
                    drop(mm);
                    return Err(WardenError::Snapshot(err));
                }
            };
            let task_tree = match TaskTreeSnapshot::decode(&rvpt_idx) {
                Ok(tree) => tree,
                Err(err) => {
                    cleanup_spaces_and_files(mm.as_ref(), &setup_thread);
                    drop(mm);
                    return Err(WardenError::Snapshot(SnapshotError::InvalidManifest(
                        format!("invalid RVPT0003 task tree snapshot: {err}"),
                    )));
                }
            };
            let dst_fp = mm.platform().caps().fp_state;
            for ts in &task_tree.tasks {
                if let Some(ref ext) = ts.fp_ext
                    && let Err(err) = rvisor_warden_snapshot::validate_fp_ext_compat(ext, dst_fp)
                {
                    cleanup_spaces_and_files(mm.as_ref(), &setup_thread);
                    drop(mm);
                    return Err(WardenError::Snapshot(err));
                }
            }
            let restored_tree = match TaskTables::restore_task_tree_snapshot(
                Arc::clone(&quiescence),
                TableConfig::default(),
                &setup_thread,
                &task_tree,
                |_tid, res| TaskHandleSet {
                    address_space: space_by_raw_id
                        .get(&res.address_space_id)
                        .copied()
                        .unwrap_or(first_as_handle),
                    ..TaskHandleSet::default()
                },
            ) {
                Ok(tree) => tree,
                Err(err) => {
                    cleanup_spaces_and_files(mm.as_ref(), &setup_thread);
                    drop(mm);
                    return Err(WardenError::Snapshot(SnapshotError::InvalidManifest(
                        format!("RVPT0003 task tree restore failed: {err}"),
                    )));
                }
            };
            restored_tree
                .tables
                .clock_rebase()
                .rebase_from_snapshot(restored.manifest.saved_clocks.into());
            restored_tree
                .tables
                .sync_sandbox_epoch(restored.sandbox_epoch);

            // Share each restored AddressSpace across every additional live task referencing it.
            let mut as_use_counts: HashMap<Handle<AddressSpace>, usize> = HashMap::new();
            for ts in &task_tree.tasks {
                let ash = space_by_raw_id
                    .get(&ts.resources.address_space_id)
                    .copied()
                    .unwrap_or(first_as_handle);
                let count = as_use_counts.entry(ash).or_insert(0);
                *count += 1;
                if *count > 1
                    && let Err(err) = mm.get_address_space(ash)
                {
                    cleanup_spaces_and_files(mm.as_ref(), &setup_thread);
                    drop(mm);
                    return Err(WardenError::Mm(err));
                }
            }

            let init_tgid = task_tree.init_tgid;
            let Some(&init_tg_handle) = restored_tree.thread_groups.get(&init_tgid) else {
                cleanup_spaces_and_files(mm.as_ref(), &setup_thread);
                drop(mm);
                return Err(WardenError::Snapshot(SnapshotError::InvalidManifest(
                    "RVPT0003 snapshot missing init thread group".into(),
                )));
            };
            let init_tg_snap = task_tree
                .thread_groups
                .iter()
                .find(|tg| tg.tgid == init_tgid)
                .unwrap();
            let init_tid = if init_tg_snap.member_tids.contains(&init_tgid) {
                init_tgid
            } else {
                init_tg_snap.member_tids[0]
            };

            let mut restored_tasks_map = restored_tree.tasks;
            let Some((_, init_owner)) = restored_tasks_map.remove(&init_tid) else {
                cleanup_spaces_and_files(mm.as_ref(), &setup_thread);
                drop(mm);
                return Err(WardenError::Snapshot(SnapshotError::InvalidManifest(
                    "RVPT0003 snapshot missing init task".into(),
                )));
            };
            let init_task_snap = task_tree.tasks.iter().find(|t| t.tid == init_tid).unwrap();
            let init_as_handle = space_by_raw_id
                .get(&init_task_snap.resources.address_space_id)
                .copied()
                .unwrap_or(first_as_handle);
            let init_as_raw_id = u64::from(init_task_snap.resources.address_space_id)
                .max(first_as_oid & OBJECT_ID_RAW_MASK);
            let init_nofile =
                init_tg_snap.limits[rvisor_kernel_task::resources::RLIMIT_NOFILE as usize]
                    .cur
                    .clamp(1, u64::from(rvisor_kernel_fs::MAX_FD_LIMIT)) as u32;

            let live_tgs: Vec<(u32, Handle<ThreadGroup>)> = task_tree
                .thread_groups
                .iter()
                .filter(|tg| matches!(tg.lifecycle, ThreadGroupLifecycleSnapshot::Alive))
                .filter_map(|tg| {
                    restored_tree
                        .thread_groups
                        .get(&tg.tgid)
                        .map(|&h| (tg.tgid, h))
                })
                .collect();

            let mut extra_specs = Vec::with_capacity(task_tree.tasks.len().saturating_sub(1));
            for ts in &task_tree.tasks {
                if ts.tid == init_tid {
                    continue;
                }
                let Some((_, extra_owner)) = restored_tasks_map.remove(&ts.tid) else {
                    continue;
                };
                let Some(&tg_h) = restored_tree.thread_groups.get(&ts.tgid) else {
                    continue;
                };
                let ash = space_by_raw_id
                    .get(&ts.resources.address_space_id)
                    .copied()
                    .unwrap_or(first_as_handle);
                extra_specs.push(ExtraTaskSpec {
                    tid: ts.tid,
                    owner: extra_owner,
                    thread_group: tg_h,
                    address_space: ash,
                    resources: ts.resources,
                });
            }

            (
                restored_tree.tables,
                init_as_handle,
                init_as_raw_id,
                init_tg_handle,
                init_owner,
                init_tgid,
                init_task_snap.resources,
                init_nofile,
                live_tgs,
                extra_specs,
            )
        } else {
            let task_state = match restored.manifest.live_tasks.as_slice() {
                [one] => Some(one.clone()),
                _ => None,
            };
            let Some(task_state) = task_state else {
                cleanup_spaces_and_files(mm.as_ref(), &setup_thread);
                drop(mm);
                return Err(WardenError::Snapshot(SnapshotError::InvalidManifest(
                    "snapshot manifest must hold RVPT0003 or exactly one live task".into(),
                )));
            };

            let SpawnedTask {
                task: _,
                thread_group,
                mut owner,
                tid: _,
                tgid,
            } = match tasks.spawn_init_process(
                &setup_thread,
                TaskHandleSet {
                    address_space: first_as_handle,
                    ..TaskHandleSet::default()
                },
            ) {
                Ok(spawned) => spawned,
                Err(err) => {
                    cleanup_spaces_and_files(mm.as_ref(), &setup_thread);
                    drop(mm);
                    return Err(WardenError::Host(err));
                }
            };

            // Install the exact captured GPRs, FP/FXSAVE state, RestartRecord, and
            // signal/TLS private fields onto the restored live task before first entry.
            *tasks.general_regs_mut(&mut owner) = task_state.general_regs;
            *tasks.fp_state_mut(&mut owner) = task_state.fp_state;
            tasks.set_fp_ext_state(&mut owner, task_state.fp_ext);
            *tasks.restart_record_mut(&mut owner) = task_state.restart_record;
            {
                let dst = tasks.private_state_mut(&mut owner);
                dst.clear_child_tid = task_state.private_state.clear_child_tid;
                dst.set_child_tid = task_state.private_state.set_child_tid;
                dst.robust_list_head = task_state.private_state.robust_list_head;
                dst.robust_list_len = task_state.private_state.robust_list_len;
                dst.sigaltstack_sp = task_state.private_state.sigaltstack_sp;
                dst.sigaltstack_size = task_state.private_state.sigaltstack_size;
                dst.saved_sigmask = task_state.private_state.saved_sigmask;
                dst.sigaltstack_flags = task_state.private_state.sigaltstack_flags;
                dst.has_saved_sigmask = task_state.private_state.has_saved_sigmask;
            }
            tasks.set_blocked_mask(
                &mut owner,
                rvisor_kernel_abi::signal::SigSet(task_state.private_state.blocked_mask),
            );
            if let Err(errno) =
                tasks.restore_process_snapshot_state(&owner, &setup_thread, &task_state.process)
            {
                teardown_task_and_mm(
                    &tasks,
                    mm.as_ref(),
                    Some(owner),
                    0,
                    thread_group,
                    first_as_handle,
                    &restored.lazy_backing_files,
                    &restored.restored_files,
                    &setup_thread,
                );
                drop(mm);
                return Err(WardenError::Snapshot(SnapshotError::InvalidManifest(
                    format!("restoring the live task's signal state failed: {errno:?}"),
                )));
            }
            let nofile =
                task_state.process.limits[rvisor_kernel_task::resources::RLIMIT_NOFILE as usize]
                    .cur
                    .clamp(1, u64::from(rvisor_kernel_fs::MAX_FD_LIMIT)) as u32;
            (
                tasks,
                first_as_handle,
                first_as_oid & OBJECT_ID_RAW_MASK,
                thread_group,
                owner,
                tgid,
                TaskResourceIds {
                    address_space_id: 1,
                    fs_context_id: 1,
                    fd_table_id: 1,
                },
                nofile,
                vec![(tgid, thread_group)],
                Vec::new(),
            )
        };

        let exec_env = if let Some(root) = restored
            .manifest
            .fs_roots
            .iter()
            .find(|r| r.fs_kind == crate::exec::EXEC_ENV_KIND)
        {
            let bytes = store
                .get_verified(&root.root_blob)
                .map_err(SnapshotError::from)?;
            bytes.split(|c| *c == 0).map(<[u8]>::to_vec).collect()
        } else {
            Vec::new()
        };
        // 2. Load optional `/proc` metadata and `console_fds_v2` blobs from `manifest.fs_roots`.
        let proc_meta = match restored
            .manifest
            .fs_roots
            .iter()
            .find(|r| r.fs_kind == PROC_META_KIND)
        {
            Some(r) => {
                let bytes = store
                    .get_verified(&r.root_blob)
                    .map_err(SnapshotError::from)?;
                Some(ProcMetaSnapshot::decode(&bytes)?)
            }
            None => None,
        };
        let console_fds = match restored
            .manifest
            .fs_roots
            .iter()
            .find(|r| r.fs_kind == CONSOLE_FDS_KIND)
        {
            Some(r) => {
                let bytes = store
                    .get_verified(&r.root_blob)
                    .map_err(SnapshotError::from)?;
                Some(ConsoleFdSnapshot::decode(&bytes)?)
            }
            None => None,
        };

        // 3. Build SandboxFs: restore `RVFS0001` if present in `manifest.fs_roots`,
        //    otherwise fall back to a clean empty SandboxFs (legacy manifests).
        let (fs, mut extra_tasks, prebuilt_net) = if let Some(rvfs_ref) = restored
            .manifest
            .fs_roots
            .iter()
            .find(|r| r.fs_kind == RVFS_FS_KIND)
        {
            let rvfs_bytes = store
                .get_verified(&rvfs_ref.root_blob)
                .map_err(SnapshotError::from)?;
            let vfs_snap = VfsSnapshot::decode(&rvfs_bytes).map_err(|err| {
                WardenError::Snapshot(SnapshotError::InvalidManifest(format!(
                    "invalid RVFS0001 VFS snapshot: {err}"
                )))
            })?;
            let net = NetSubsystem::new_default(NetJobId::new(
                restored.effective_job_id.shard,
                restored.effective_job_id.sequence,
            ));
            let init_table_id = init_resources.fd_table_id.max(1);
            let (fs, restored_vfs) = match SandboxFs::restore_with_image_root(
                &setup_thread,
                &tasks,
                content_host,
                image_root,
                fs_cfg,
                &vfs_snap,
                init_resources.fs_context_id.max(1),
                init_table_id,
                console_fds.as_ref(),
                |vfs| net.register_with_vfs(vfs),
            ) {
                Ok(pair) => pair,
                Err(err) => {
                    cleanup_spaces_and_files(mm.as_ref(), &setup_thread);
                    drop(mm);
                    return Err(err);
                }
            };
            #[cfg(test)]
            test_hooks::observe_restored_vfs(fs.vfs());

            let mut used_tables = HashSet::from([init_table_id]);
            // Wire each extra live task's restored FdTable and FsContext (sharing pins).
            let mut extra_tasks = Vec::with_capacity(extra_task_specs.len());
            for spec in extra_task_specs {
                let _ = spec.tid;
                used_tables.insert(spec.resources.fd_table_id);
                let files = restored_vfs
                    .fd_tables
                    .get(&spec.resources.fd_table_id)
                    .cloned()
                    .or_else(|| Some(Arc::clone(fs.fd_table())));
                let fs_ctx = restored_vfs
                    .fs_contexts
                    .get(&spec.resources.fs_context_id)
                    .copied()
                    .and_then(|c| fs.vfs().fs_contexts().share(&setup_thread, c).ok())
                    .or_else(|| {
                        fs.vfs()
                            .fs_contexts()
                            .share(&setup_thread, fs.fs_ctx())
                            .ok()
                    });
                extra_tasks.push(NewTask {
                    owner: spec.owner,
                    thread_group: spec.thread_group,
                    address_space: spec.address_space,
                    files,
                    fs_ctx,
                });
            }

            for (id, table) in restored_vfs.fd_tables {
                if !used_tables.contains(&id) {
                    fs.vfs().close_all_fds(&setup_thread, &table);
                }
            }
            // Release the builder's initial refcount on every restored FsContext now that
            // `SandboxFs` and every live task hold their own pins.
            for (_, ctx_h) in restored_vfs.fs_contexts {
                fs.vfs().unpin_fs_context(&setup_thread, ctx_h);
            }
            let extra_tasks = UnadoptedExtraTasks::new(
                Arc::clone(fs.vfs()),
                Arc::clone(fs.fd_table()),
                extra_tasks,
            );
            (fs, extra_tasks, Some(net))
        } else {
            if let Some(cfds) = console_fds.as_ref()
                && !matches!(cfds.console_tty, ConsoleTtyState::None)
            {
                cleanup_spaces_and_files(mm.as_ref(), &setup_thread);
                drop(mm);
                return Err(WardenError::Snapshot(SnapshotError::InvalidManifest(
                    "console_fds_v2 requires RVFS0001 when console_tty is Live or Closed".into(),
                )));
            }
            let mut legacy_fs_cfg = fs_cfg;
            legacy_fs_cfg.tty = None;
            let fs = match SandboxFs::build(
                &setup_thread,
                &tasks,
                Arc::new(WeakMmHost(Arc::downgrade(&mm))),
                legacy_fs_cfg,
            ) {
                Ok(fs) => fs,
                Err(err) => {
                    cleanup_spaces_and_files(mm.as_ref(), &setup_thread);
                    drop(mm);
                    return Err(err);
                }
            };
            let mut extra_tasks = Vec::with_capacity(extra_task_specs.len());
            for spec in extra_task_specs {
                let (files, fs_ctx) = fs.init_task_files(&setup_thread);
                extra_tasks.push(NewTask {
                    owner: spec.owner,
                    thread_group: spec.thread_group,
                    address_space: spec.address_space,
                    files: Some(files),
                    fs_ctx,
                });
            }
            let extra_tasks = UnadoptedExtraTasks::new(
                Arc::clone(fs.vfs()),
                Arc::clone(fs.fd_table()),
                extra_tasks,
            );
            (fs, extra_tasks, None)
        };

        let manifest_hex = format_blob_id_hex(&restored.manifest_id);
        let restore_event = if is_clone {
            RestoreGuestfsEvent::Clone {
                job_id: restored.effective_job_id,
                epoch: restored.sandbox_epoch,
                manifest_hex,
            }
        } else {
            RestoreGuestfsEvent::Resume {
                job_id: restored.effective_job_id,
                manifest_hex,
            }
        };

        // Restore `/run/rvisor/*` open FDs, signal registrations, active holds, and
        // pending transaction state BEFORE applying a potentially lowered `RLIMIT_NOFILE`
        // and BEFORE `spawn_runner` fires `record_resume` / `on_clone_restore` (Issue #659).
        if let Some(guestfs_bytes) = restored.manifest.guestfs_state.as_deref() {
            let _ = fs
                .fd_table()
                .set_nofile_limit(rvisor_kernel_fs::MAX_FD_LIMIT);
            if let Err(err) =
                fs.restore_guestfs_state(&setup_thread, thread_group, tgid, guestfs_bytes)
            {
                extra_tasks.release(&setup_thread);
                teardown_task_and_mm(
                    &tasks,
                    mm.as_ref(),
                    Some(owner),
                    0,
                    thread_group,
                    as_handle,
                    &restored.lazy_backing_files,
                    &restored.restored_files,
                    &setup_thread,
                );
                fs.teardown(&setup_thread);
                drop(mm);
                return Err(WardenError::Snapshot(err));
            }
        }
        let _ = fs.fd_table().set_nofile_limit(init_nofile);

        let info = LiveRestoreInfo {
            manifest_id: restored.manifest_id,
            manifest: restored.manifest,
            effective_job_id: restored.effective_job_id,
            sandbox_epoch: restored.sandbox_epoch,
            clock_offsets: restored.clock_offsets,
            reseeded_rng_seed: restored.reseeded_rng_seed,
            preload_report: restored.preload_report,
        };
        fs.register_restored_processes(tgid, &live_tgs, proc_meta.as_ref());
        if let Some(ref meta) = proc_meta {
            let vfs = fs.vfs();
            for entry in &meta.entries {
                if entry.vmas.is_empty() {
                    continue;
                }
                let Some(&(_, tg_h)) = live_tgs.iter().find(|&&(id, _)| id == entry.tgid) else {
                    continue;
                };
                let space = tasks
                    .thread_group_meta(&setup_thread, tg_h)
                    .and_then(|m| tasks.task_handles(&setup_thread, m.leader))
                    .map(|h| h.address_space)
                    .filter(|s| s.is_valid())
                    .or_else(|| {
                        tasks.thread_group_tasks(tg_h).and_then(|list| {
                            list.into_iter().find_map(|th| {
                                tasks
                                    .task_handles(&setup_thread, th)
                                    .map(|h| h.address_space)
                                    .filter(|s| s.is_valid())
                            })
                        })
                    });
                let Some(space) = space else {
                    continue;
                };
                let origins: Vec<(u64, u64, u64, Arc<VmaOrigin>)> = entry
                    .vmas
                    .iter()
                    .map(|v| {
                        let orig = if v.dev == 0 && v.ino == 0 && v.path == "[stack]" {
                            VmaOrigin::stack()
                        } else if v.dev == 0 && v.ino == 0 && v.path == "[heap]" {
                            VmaOrigin::heap()
                        } else if !v.deleted
                            && v.path.starts_with('/')
                            && !v.path.starts_with("/memfd:")
                            && let Some(live) = vfs.vma_origin_for_path(
                                &setup_thread,
                                fs.fs_ctx(),
                                v.path.as_bytes(),
                            )
                            && live.dev == v.dev
                            && live.ino == v.ino
                        {
                            Arc::new(live)
                        } else {
                            Arc::new(VmaOrigin::new(
                                v.path.clone(),
                                v.dev,
                                v.ino,
                                Handle::INVALID,
                                Handle::INVALID,
                                v.deleted,
                            ))
                        };
                        (v.start, v.end, v.file_offset, orig)
                    })
                    .collect();
                let _ = mm.restore_vma_origins(space, &origins);
            }
        }
        let extra_tgs: Vec<Handle<ThreadGroup>> = live_tgs
            .iter()
            .filter_map(|&(id, tg)| (id != tgid).then_some(tg))
            .collect();

        let sandbox = Self::spawn_runner(
            platform,
            quiescence,
            pool,
            tasks,
            mm,
            fs,
            guest_cpu,
            sandbox_guest_cpu,
            exec_env,
            setup_thread,
            as_handle,
            as_raw_id,
            thread_group,
            owner,
            extra_tasks,
            extra_tgs,
            restored.lazy_backing_files,
            restored.restored_files,
            restored.lineage,
            restored.profile_recorder,
            restored.backings,
            vdso_fast_path,
            Some(restore_event),
            defer_restore_event,
            (info.effective_job_id, nic, prebuilt_net),
        )?;

        Ok((sandbox, info))
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_runner<P: Platform + 'static>(
        platform: Arc<P>,
        quiescence: Arc<QuiescenceDomain>,
        pool: Arc<ExtentPool>,
        tasks: Arc<TaskTables>,
        mm: Arc<MmManager<P>>,
        fs: SandboxFs,
        guest_cpu: rvisor_kernel_arch::CpuFeatures,
        recorded_guest_cpu: Option<GuestCpuFeatures>,
        exec_env: Vec<Vec<u8>>,
        mut setup_thread: RegisteredThread,
        as_handle: Handle<AddressSpace>,
        as_raw_id: u64,
        thread_group: Handle<ThreadGroup>,
        owner: PrivateOwner<Task>,
        mut extra_tasks: UnadoptedExtraTasks,
        extra_tgs: Vec<Handle<ThreadGroup>>,
        lazy_backing_files: Vec<Handle<FileContent>>,
        restored_files: Vec<(u64, Handle<FileContent>)>,
        lineage: SnapshotLineage,
        profile_recorder: Option<Arc<rvisor_warden_snapshot::BlobProfileRecorder>>,
        backings: Vec<Arc<rvisor_warden_snapshot::SnapshotExtentBacking>>,
        vdso_fast_path: bool,
        restore_event: Option<RestoreGuestfsEvent>,
        defer_restore_event: bool,
        (job_id, nic, prebuilt_net): (
            rvisor_protocol::JobId,
            Option<NicSource>,
            Option<Arc<NetSubsystem>>,
        ),
    ) -> Result<Self, WardenError> {
        let (vdso, net) = match mm
            .platform_space(as_handle)
            .map_err(WardenError::Mm)
            .and_then(|_| {
                let vdso = GuestVdso::start(mm.as_ref(), Arc::clone(&tasks), vdso_fast_path)?;
                let net_res = match prebuilt_net {
                    Some(net) => {
                        NetServices::attach_registered(net, &fs, &mut setup_thread, nic.as_ref())
                    }
                    None => NetServices::attach(&fs, &mut setup_thread, job_id, nic.as_ref()),
                };
                let net = match net_res {
                    Ok(net) => net,
                    Err(err) => {
                        if let Some(v) = vdso {
                            v.shutdown();
                        }
                        return Err(err);
                    }
                };
                Ok((vdso, net))
            }) {
            Ok(pair) => pair,
            Err(err) => {
                extra_tasks.release(&setup_thread);
                teardown_task_and_mm(
                    &tasks,
                    mm.as_ref(),
                    Some(owner),
                    0,
                    thread_group,
                    as_handle,
                    &lazy_backing_files,
                    &restored_files,
                    &setup_thread,
                );
                fs.teardown(&setup_thread);
                drop(mm);
                return Err(err);
            }
        };
        let runner_vdso = VdsoOwner(vdso.clone());

        let (init_files, init_fs_ctx) = fs.init_task_files(&setup_thread);
        if let Some(ctx) = init_fs_ctx {
            let _ = tasks.swap_fs_context(owner.handle(), ctx);
        }
        let mut fs_guard = fs.snapshot_guard();
        let tty = fs.tty_handle();
        let console_output = fs.console_output();
        let installed_gpus = fs.installed_gpus().map(Arc::downgrade);
        let guestfs = Arc::clone(fs.guestfs());
        let cgroup_controller = fs.cgroup_controller().cloned();
        let host_cgroup_bridge = fs.host_cgroup_bridge().cloned();
        let data_file = fs.data_file().cloned();
        let initial_guardian = data_file.as_ref().and_then(|d| d.guardian().cloned());

        // Release the setup thread's quiescence registration before spawning the runner
        // so the setup thread never pins reclamation epochs or STW safe points.
        drop(setup_thread);

        let vcpu_id = next_vcpu_id();
        let spawner = WardenSpawner::new(Arc::clone(&platform), Arc::clone(&quiescence));
        let kernel = Kernel::new(KernelConfig {
            platform: Arc::clone(&platform) as Arc<dyn Platform>,
            mm: Arc::clone(&mm) as Arc<dyn GuestMm>,
            tasks: Arc::clone(&tasks),
            vfs: Some(Arc::clone(fs.vfs())),
            net: Some(Arc::clone(net.net())),
            spawner: Arc::clone(&spawner) as Arc<dyn TaskSpawner>,
            guest_cpu,
        });
        fs_guard.kernel = Arc::downgrade(&kernel);
        kernel.adopt_task_files(owner.handle(), &init_files);
        let extra_tasks = extra_tasks.into_tasks();
        for task in &extra_tasks {
            if let Some(files) = &task.files {
                kernel.adopt_task_files(task.owner.handle(), files);
            }
        }
        kernel.watch_itimers(thread_group);
        for tg in extra_tgs {
            kernel.watch_itimers(tg);
        }
        let runner_kernel_weak = Arc::downgrade(&kernel);
        if let Some(trace) = syscall_trace_from_env() {
            kernel.set_syscall_trace(trace);
        }
        let vcpus = Arc::clone(kernel.vcpus());
        let signal_sink = WardenGuestSignalSink::new(
            Arc::downgrade(&tasks),
            Arc::clone(&quiescence),
            Arc::clone(&vcpus),
        );
        let signal_delivery_lock = Arc::clone(&signal_sink.delivery_lock);
        guestfs.set_signal_sink(Some(signal_sink));
        // Fire restore/clone event transitions AFTER installing `WardenGuestSignalSink`
        // and restoring `GuestFsSnapshotState` (and before spawning the vCPU runner
        // thread), so restored pending transactions resolve with `resumed`/`cloned`
        // and guest-registered `/run/rvisor/signal` signals are queued automatically.
        // When `defer_restore_event` is set (e.g. GPU checkpoint resume), hold the event
        // on `RunningSandbox` until the caller invokes `fire_pending_restore_event`.
        let pending_restore_event = if defer_restore_event {
            restore_event
        } else {
            if let Some(ev) = restore_event {
                fire_restore_guestfs_event(&guestfs, ev);
            }
            None
        };
        let exited = Arc::new(AtomicBool::new(false));
        let teardown_gate = Arc::new(RwLock::new(true));
        let commit_gate = Arc::new(RwLock::new(()));
        let (vcpu_init_tx, vcpu_init_rx) =
            mpsc::sync_channel::<Result<TaskControl, rvisor_kernel_core::PlatformError>>(1);
        let (done_tx, done_rx) = mpsc::channel();

        let runner_platform = Arc::clone(&platform);
        let runner_quiescence = Arc::clone(&quiescence);
        let runner_tasks = Arc::clone(&tasks);
        let runner_exited = Arc::clone(&exited);
        let fatal_error = Arc::new(Mutex::new(None));
        let runner_fatal_error = Arc::clone(&fatal_error);
        let runner_gate = Arc::clone(&teardown_gate);
        let runner_commit_gate = Arc::clone(&commit_gate);
        let runner_mm_weak = Arc::downgrade(&mm);
        let pool_weak = Arc::downgrade(&pool);
        let detach_nic_for_rollback = Arc::new(AtomicBool::new(false));
        let runner_detach_nic = Arc::clone(&detach_nic_for_rollback);
        let preserved_nic: Arc<Mutex<Option<PreservedNic>>> = Arc::new(Mutex::new(None));
        let runner_preserved_nic = Arc::clone(&preserved_nic);
        let teardown_live_frames = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let runner_teardown_live_frames = Arc::clone(&teardown_live_frames);
        let init_creds = tasks.task_credentials(&owner);
        let default_direct_fs_cred = if init_creds.fsuid == 0 {
            rvisor_kernel_fs::DacCred::from_caps_and_ids(
                tasks.caps(owner.handle()),
                init_creds.fsuid,
                init_creds.fsgid,
            )
        } else {
            rvisor_kernel_fs::DacCred {
                fsuid: init_creds.fsuid,
                fsgid: init_creds.fsgid,
                cap_dac_override: false,
                cap_dac_read_search: false,
                cap_fowner: false,
                cap_fsetid: false,
            }
        };

        // RAII guard ensuring that if `thread::Builder::spawn` fails before the closure
        // executes, all kernel objects (Task, ThreadGroup, AddressSpace, lazy FileContents,
        // and MmManager) are cleanly torn down on drop.
        let mut spawn_guard = PreSpawnCleanupGuard {
            inner: Some(PreSpawnState {
                kernel,
                spawner,
                quiescence: Arc::clone(&quiescence),
                tasks: Arc::clone(&tasks),
                mm,
                fs,
                net,
                owner,
                thread_group,
                as_handle,
                extra_tasks,
                lazy_backing_files,
                restored_files,
            }),
        };

        // `PtracePlatform` pins each `VcpuId` to the OS thread that called `new_vcpu`
        // (`caps().vcpu_thread_movable == false`), so create, run, and destroy the
        // vCPU all on the dedicated `warden-vcpu-0` runner thread.
        let runner_thread =
            match thread::Builder::new()
                .name("warden-vcpu-0".into())
                .spawn(move || {
                    let PreSpawnState {
                        kernel,
                        spawner,
                        quiescence: _,
                        tasks: _,
                        mm,
                        fs,
                        net,
                        owner,
                        thread_group,
                        as_handle,
                        extra_tasks,
                        lazy_backing_files,
                        restored_files,
                    } = spawn_guard.take();
                    let unwind = RunnerUnwindGuard {
                        kernel: Arc::clone(&kernel),
                        spawner: Arc::clone(&spawner),
                        quiescence: Arc::clone(&runner_quiescence),
                    };
                    let mut thread = runner_quiescence.register();
                    let vcpu = match runner_platform.new_vcpu(&VcpuConfig {
                        id: vcpu_id,
                        cpu_features: Default::default(),
                    }) {
                        Ok(v) => v,
                        Err(err) => {
                            runner_exited.store(true, Ordering::Release);
                            for extra in extra_tasks {
                                kernel.discard_task(extra, &thread);
                            }
                            kernel.release_task_files(owner.handle(), &thread);
                            drop(kernel);
                            drop(runner_vdso);
                            thread.while_offline(|| {
                                if runner_detach_nic.load(Ordering::Acquire) {
                                    if let Some(preserved) = net.detach_for_rollback() {
                                        *runner_preserved_nic
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner()) = Some(preserved);
                                    }
                                } else {
                                    net.shutdown();
                                }
                            });
                            teardown_task_and_mm(
                                &runner_tasks,
                                mm.as_ref(),
                                Some(owner),
                                0,
                                thread_group,
                                as_handle,
                                &lazy_backing_files,
                                &restored_files,
                                &thread,
                            );
                            fs.teardown(&thread);
                            drop(mm);
                            drop(runner_tasks);
                            drop(thread);
                            drop(pool);
                            drop(runner_platform);
                            let _ = vcpu_init_tx.send(Err(err));
                            return;
                        }
                    };

                    let runner_control = TaskControl::new(
                        Arc::clone(&runner_platform) as Arc<dyn Platform>,
                        Arc::clone(&runner_tasks),
                        thread_group,
                        vcpu,
                    )
                    .with_vcpus(Arc::clone(kernel.vcpus()));
                    let _ = vcpu_init_tx.send(Ok(runner_control.clone()));
                    let vcpu_guard = VcpuCleanupGuard::new(Arc::clone(&runner_platform), vcpu);
                    let init = NewTask {
                        owner,
                        thread_group,
                        address_space: as_handle,
                        files: Some(init_files),
                        fs_ctx: init_fs_ctx,
                    };
                    // Spawn all additional restored threads/processes (from `RVPT0002`)
                    // right before entering init's run loop.
                    for extra in extra_tasks {
                        if let Err(t) = kernel.spawn(extra) {
                            kernel.discard_task(t, &thread);
                        }
                    }
                    // Bind calling thread-group context for `/run/rvisor/signal` writes.
                    // Note: only the init task's runner is wrapped here; non-init tasks
                    // spawned via `WardenSpawner` currently receive `ESRCH` on `/run/rvisor/signal`.
                    let run_res = with_calling_thread_group(thread_group, || {
                        run_guest_task(&kernel, init, vcpu, &mut thread)
                    });
                    drop(vcpu_guard);
                    // Init's death SIGKILLs every other task; wait for them all.
                    let leaked_tasks = join_tasks(&kernel, &spawner, run_res.is_err(), &mut thread);
                    thread.while_offline(|| {
                        if runner_detach_nic.load(Ordering::Acquire) {
                            if let Some(preserved) = net.detach_for_rollback() {
                                *runner_preserved_nic
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner()) = Some(preserved);
                            }
                        } else {
                            net.shutdown();
                        }
                    });

                    let result = run_res.and_then(|exit| match kernel.fatal_error() {
                        Some(err) => Err(err),
                        None => Ok(kernel.init_exit().unwrap_or(exit)),
                    });
                    if let Err(ref err) = result {
                        *runner_fatal_error.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(format!("{err:?}"));
                    }
                    let stats = result.is_ok().then(|| kernel.stats());
                    if let Ok(exit) = result {
                        runner_control.notify_exited(exit);
                    }
                    runner_exited.store(true, Ordering::Release);
                    close_teardown_gate(&runner_gate, &mut thread);
                    fs.vfs().watches().close_all();
                    // Guest tasks are joined and live snapshots are blocked; export before
                    // teardown releases the page cache and overlay.
                    let root_export = if fs.export_root_at_exit()
                        && matches!(result, Ok(TaskExit::Exited(0) | TaskExit::GroupExited(0)))
                    {
                        Some(if leaked_tasks == 0 {
                            export_sandbox_root(&fs, &mut thread).map_err(|e| e.to_string())
                        } else {
                            Err(format!("{leaked_tasks} guest task thread(s) still running"))
                        })
                    } else {
                        None
                    };
                    reap_and_destroy_files(
                        &runner_tasks,
                        mm.as_ref(),
                        thread_group,
                        &lazy_backing_files,
                        &restored_files,
                        &thread,
                    );
                    drop(unwind);
                    drop(kernel);
                    drop(spawner);

                    let volume_sync_error = fs.teardown(&thread);
                    // Drop `MmManager` explicitly before sampling `pool.live_frames()` so the
                    // shared trampoline extent is released as well. Because `teardown_gate` is
                    // now closed and `LiveSnapshotState` only holds a `Weak<MmManager>`, the
                    // runner holds the sole strong reference here unless `join_tasks` gave up
                    // on leaked task threads (their `Kernel` keeps `mm` alive and the leak
                    // shows in `live_frames_after_teardown`). `commit_gate` waits out an
                    // in-flight Phase 2 commit still holding frozen extent refs. The `vvar`
                    // page holds its own extent reference, so release it first.
                    drop(runner_vdso);
                    drop(mm);
                    let live_frames_after_teardown = thread.while_offline(|| {
                        let _commits = runner_commit_gate
                            .write()
                            .unwrap_or_else(|e| e.into_inner());
                        pool.live_frames()
                    });
                    runner_teardown_live_frames
                        .store(live_frames_after_teardown, Ordering::Release);
                    drop(runner_tasks);
                    drop(thread);
                    drop(pool);
                    drop(runner_platform);

                    let _ = done_tx.send(SandboxCompletion {
                        result,
                        stats,
                        live_frames_after_teardown,
                        root_export,
                        volume_sync_error,
                    });
                }) {
                Ok(handle) => handle,
                Err(err) => {
                    return Err(WardenError::ThreadSpawn(err));
                }
            };

        let control = match vcpu_init_rx.recv() {
            Ok(Ok(control)) => control,
            Ok(Err(err)) => {
                let _ = runner_thread.join();
                return Err(WardenError::Platform(err));
            }
            Err(_) => {
                let _ = runner_thread.join();
                return Err(WardenError::Internal(
                    "warden runner thread terminated before creating vCPU".into(),
                ));
            }
        };

        drop(platform);
        let saved_exec_env = exec_env.join(&0u8);
        let executor = crate::exec::GuestExecutor::new(
            runner_kernel_weak.clone(),
            Arc::clone(&quiescence),
            Arc::clone(&teardown_gate),
            exec_env,
            Arc::clone(&exited),
        );
        let exec_manager = crate::exec::ExecManager::new(executor.clone());
        let direct_fs = crate::direct_fs::SandboxDirectFs::new(
            runner_kernel_weak.clone(),
            Arc::clone(&quiescence),
            Arc::clone(&teardown_gate),
            default_direct_fs_cred,
        );
        let live_snapshot: Arc<dyn LiveSnapshotOps> = Arc::new(LiveSnapshotState {
            tasks: Arc::clone(&tasks),
            quiescence: Arc::clone(&quiescence),
            mm: runner_mm_weak,
            kernel: runner_kernel_weak,
            as_raw_id,
            vcpus,
            stw: StopTheWorldCoordinator::new(),
            exited: Arc::clone(&exited),
            teardown_gate,
            commit_gate,
            lineage: Mutex::new(lineage),
            vdso,
            profile_recorder,
            backings,
            fs_guard,
            signal_delivery_lock: Arc::clone(&signal_delivery_lock),
            exec_env: saved_exec_env,
            guest_cpu: recorded_guest_cpu,
            #[cfg(test)]
            test_on_task_capture: None,
            #[cfg(test)]
            test_after_vfs_capture: None,
        });
        let mut sandbox = Self {
            executor,
            exec_manager,
            direct_fs,
            quiescence,
            pool: pool_weak,
            guestfs,
            cgroup_controller,
            host_cgroup_bridge,
            data_file,
            exited,
            fatal_error,
            control,
            signal_delivery_lock,
            done_rx: Some(done_rx),
            runner_thread: Some(runner_thread),
            completed: false,
            live_snapshot,
            tty,
            console_output,
            installed_gpus,
            guest_tx: None,
            pass_driver: None,
            lease_guardian: None,
            lease_watchdog: None,
            lease_breaches: Arc::new(Mutex::new(Vec::new())),
            pending_restore_event,
            detach_nic_for_rollback,
            preserved_nic,
            teardown_live_frames,
        };
        if let Some(guardian) = initial_guardian {
            sandbox.attach_lease_guardian(guardian)?;
        }
        Ok(sandbox)
    }

    /// Fire any deferred guestfs `record_resume` / `record_clone` event held when
    /// restored with [`SandboxFsConfig::defer_restore_event`] set. No-op if none is
    /// pending.
    pub fn fire_pending_restore_event(&mut self) {
        if let Some(ev) = self.pending_restore_event.take() {
            fire_restore_guestfs_event(&self.guestfs, ev);
        }
    }

    /// Execute a separate guest process in this sandbox and collect both output streams.
    pub fn exec(
        &self,
        request: rvisor_protocol::RuntimeExec,
    ) -> rvisor_protocol::RuntimeExecResult {
        self.executor.exec(request)
    }

    /// Managed background and live-streaming guest exec controller for this sandbox.
    pub fn exec_manager(&self) -> &crate::exec::ExecManager {
        &self.exec_manager
    }

    /// Start a managed background or live-streaming guest exec session in this sandbox.
    pub fn start_exec(
        &self,
        request: rvisor_protocol::RuntimeExec,
        options: crate::exec::ExecStartOptions,
    ) -> Result<crate::exec::ExecHandle, crate::exec::ExecError> {
        self.exec_manager.start(request, options)
    }

    /// Zero-fork, in-process handle to this sandbox's live VFS (`read`, `write`, `stat`,
    /// `ls`, `mkdir`, `rm`, `mv`, `watch`).
    pub fn direct_fs(&self) -> crate::direct_fs::SandboxDirectFs {
        self.direct_fs.clone()
    }

    /// Whether this sandbox has a warden-managed console terminal (`--tty`).
    pub fn has_tty(&self) -> bool {
        self.tty.is_some()
    }
    /// Set the window size of the sandbox's terminal (`SandboxFsConfig::tty`); its
    /// foreground process group gets `SIGWINCH`. Does nothing without a terminal.
    pub fn resize_tty(&self, size: TtySize) {
        if let Some(tty) = &self.tty {
            tty.resize(size);
        }
    }

    /// Take a live stop-the-world snapshot (`Full` or `Delta`) of this running sandbox
    /// and commit it into `store` (e.g. `LocalDirStore`, `FamilyArenaStore`, or
    /// `PagerClientBlobStore`).
    ///
    /// The guest pauses briefly during STW to capture GPRs, FP/FXSAVE state, restart
    /// record, and write-protected extent holds, then resumes immediately while extent
    /// hashing, false-dirt filtering, tree updates, and blob uploads run outside STW.
    pub fn snapshot_live(
        &self,
        store: &Arc<dyn BlobStore>,
        options: CaptureOptions,
    ) -> Result<CommittedSnapshot, WardenError> {
        self.live_snapshot.snapshot_live(store, options)
    }

    /// A snapshot that ends the sandbox (`Stop`, `Move`): the guest stays stopped from
    /// the capture through the commit and `end`, which sees the committed snapshot. If
    /// `end` returns `true` the guest is killed before it can run again; otherwise
    /// (and when the capture or commit fails) it resumes.
    pub fn snapshot_and_end(
        &self,
        store: &Arc<dyn BlobStore>,
        options: CaptureOptions,
        end: &mut dyn FnMut(&CommittedSnapshot) -> bool,
    ) -> Result<CommittedSnapshot, WardenError> {
        self.live_snapshot.snapshot_and_end(store, options, end)
    }

    /// Cloneable [`Self::snapshot_live`] handle that can run on another thread.
    pub fn live_snapshotter(&self) -> LiveSnapshotter {
        LiveSnapshotter(Arc::clone(&self.live_snapshot))
    }

    /// Compute a host-side `O(dirty_inodes)` overlay upper-layer diff (`FsDiff`) under a
    /// brief stop-the-world pause with zero guest `exec` and zero scan of untouched base
    /// directories. Fails closed on non-image (`TmpFs`-only) roots.
    pub fn fs_diff(
        &self,
        opts: &crate::fs_diff::FsDiffOptions,
    ) -> Result<crate::fs_diff::FsDiff, WardenError> {
        self.live_snapshot.fs_diff(opts)
    }

    /// Export a portable `RVIM` rootfs image from this running sandbox under a brief
    /// stop-the-world pause without capturing RAM, `RVFS`, `RVPT`, or GPU state.
    pub fn export_image(
        &self,
        store: &Arc<dyn BlobStore>,
    ) -> Result<crate::rootfs::ExportedImage, WardenError> {
        self.live_snapshot.export_image_live(store, false, None)
    }

    /// Aggregate lazy demand-paging / warm-cache statistics across every restored
    /// `SnapshotExtentBacking` attached to this sandbox (zeroes for cold boots).
    pub fn backing_stats(&self) -> BackingStatsSnapshot {
        self.live_snapshot.backing_stats()
    }

    /// Snapshot of live [`ExtentPool`] frame/extent/region accounting while this
    /// sandbox is still alive (`None` once the runner thread has dropped the pool).
    pub fn pool_stats(&self) -> Option<PoolStats> {
        self.pool.upgrade().map(|p| p.stats())
    }

    /// Return the formatted kernel fatal error (e.g. `Fault(OutOfMemory)`) if any guest
    /// task terminated the sandbox with an unrecoverable kernel/fault error.
    pub fn fatal_error(&self) -> Option<String> {
        self.live_snapshot.fatal_error().or_else(|| {
            self.fatal_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        })
    }

    /// Finalize and return the [`BlobProfile`] recorded during this restored sandbox's
    /// execution (returns `None` unless `RestoreOptions::record_profile_key` was set).
    pub fn finish_blob_profile(&self) -> Option<BlobProfile> {
        self.live_snapshot.finish_blob_profile()
    }

    /// Current `TaskTables::sandbox_epoch()` of this sandbox.
    pub fn sandbox_epoch(&self) -> u64 {
        self.live_snapshot.sandbox_epoch()
    }

    /// Snapshot lineage currently tracked by this sandbox (family ID, last manifest,
    /// last extent-tree root, and clean-page baseline).
    pub fn lineage(&self) -> SnapshotLineage {
        self.live_snapshot.lineage()
    }

    /// Guest-visible CPU feature descriptor active for this sandbox (captured at cold
    /// boot or preserved from the restored snapshot manifest).
    pub fn guest_cpu(&self) -> Option<GuestCpuFeatures> {
        self.live_snapshot.guest_cpu()
    }

    /// Queue a signal to the guest thread group and kick the running vCPU.
    pub fn send_signal(&self, signo: i32) -> Result<bool, Errno> {
        let _delivery = self
            .signal_delivery_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let ctrl_thread = self.quiescence.register();
        self.control
            .send_group_signal(signo, SigInfo::default(), &ctrl_thread)
    }

    /// Queue `SIGTERM` to the guest thread group and kick the running vCPU.
    pub fn send_sigterm(&self) -> Result<bool, Errno> {
        let ctrl_thread = self.quiescence.register();
        self.control.send_sigterm(&ctrl_thread)
    }

    /// Kill all guest groups before waking tasks blocked in the GPU broker.
    pub fn send_sigkill(&self) -> Result<bool, Errno> {
        let result = self.control.send_sigkill(&self.quiescence.register());
        self.exec_manager.kill_all();
        abandon_gpu_broker(&self.installed_gpus);
        result
    }

    pub fn discard_console_output(&self) {
        self.console_output.discard();
    }

    pub(crate) fn console_output(&self) -> Arc<ConsoleOutputPump> {
        Arc::clone(&self.console_output)
    }

    /// Return a cloneable [`TaskControl`] handle to this running sandbox.
    /// Use [`Self::send_signal`] for job-control delivery concurrent with live snapshots.
    pub fn task_control(&self) -> TaskControl {
        self.control.clone()
    }

    /// Read-only accessor to the sandbox's `/run/rvisor` [`GuestFs`] coordinator.
    pub fn guestfs(&self) -> &Arc<GuestFs> {
        &self.guestfs
    }

    /// Live [`CgroupController`] mounted at `/sys/fs/cgroup`.
    pub fn cgroup_controller(&self) -> Option<&Arc<CgroupController>> {
        self.cgroup_controller.as_ref()
    }

    /// Host-to-guest nested cgroup v2 synchronization bridge, if configured or discovered.
    pub fn host_cgroup_bridge(&self) -> Option<&Arc<HostCgroupBridge>> {
        self.host_cgroup_bridge.as_ref()
    }

    /// Tracked GPU bytes (device VRAM + UVM) across attached GPUs, or `0` when none
    /// or after teardown.
    pub fn tracked_gpu_bytes(&self) -> u64 {
        self.installed_gpus
            .as_ref()
            .and_then(Weak::upgrade)
            .map_or(0, |g| g.tracked_gpu_bytes())
    }

    /// Pre-lock check for whether the sandbox's current GPU state is eligible for
    /// GPU checkpointing, returning a human-readable refusal reason if not.
    ///
    /// Returns `Ok(())` when no GPUs are attached, and fails closed if a GPU
    /// sandbox's [`InstalledSandboxGpus`] has already been torn down.
    pub fn check_gpu_checkpointable(&self) -> Result<(), String> {
        match &self.installed_gpus {
            None => Ok(()),
            Some(weak) => match weak.upgrade() {
                Some(gpus) => gpus.is_checkpointable(),
                None => Err("GPU sandbox state is no longer live (torn down)".into()),
            },
        }
    }

    /// Weak handle to the sandbox's installed GPU proxies, if any.
    ///
    /// Kept weak so callers such as the control-socket snapshot runner can inspect
    /// pre-lock GPU checkpointability without extending [`InstalledSandboxGpus`]
    /// lifetime past `SandboxFs::teardown()`.
    pub fn installed_gpus_weak(&self) -> Option<Weak<InstalledSandboxGpus>> {
        self.installed_gpus.clone()
    }

    /// Guest-visible `/run/rvisor/data` backend, if configured on this sandbox.
    pub fn data_file(&self) -> Option<&WardenDataFile> {
        self.data_file.as_ref()
    }

    /// Detach all open `/run/rvisor/data` host/worker connections and wipe scoped grants for M3
    /// clone hygiene. Returns the number of live connections detached (`0` if unconfigured).
    pub fn detach_data_for_clone(&self) -> usize {
        self.data_file
            .as_ref()
            .map_or(0, WardenDataFile::detach_for_clone)
    }

    /// Attached [`LeaseGuardian`], if one was configured in `SandboxFsConfig` or attached via
    /// [`Self::attach_lease_guardian`].
    pub fn lease_guardian(&self) -> Option<&Arc<LeaseGuardian>> {
        self.lease_guardian.as_ref()
    }

    /// Snapshot of all [`DeadlineBreachEvent`]s recorded by the attached [`LeaseGuardian`].
    pub fn lease_breaches(&self) -> Vec<DeadlineBreachEvent> {
        self.lease_breaches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Attach a [`LeaseGuardian`] to this running sandbox with the default watchdog poll interval.
    ///
    /// Installs a breach callback that immediately records the [`DeadlineBreachEvent`] and stops
    /// the guest via `SIGKILL` strictly before server-side lease TTL expiration
    /// (`now + safety_margin >= monotonic_deadline`), and spawns the guardian's condition-variable
    /// watchdog thread. Dropping `self` cleanly shuts down and joins the watchdog thread.
    pub fn attach_lease_guardian(
        &mut self,
        guardian: Arc<LeaseGuardian>,
    ) -> Result<(), WardenError> {
        self.attach_lease_guardian_with_poll(guardian, DEFAULT_LEASE_WATCHDOG_POLL)
    }

    /// Same as [`Self::attach_lease_guardian`], with an explicit watchdog idle poll cap.
    pub fn attach_lease_guardian_with_poll(
        &mut self,
        guardian: Arc<LeaseGuardian>,
        max_poll_interval: Duration,
    ) -> Result<(), WardenError> {
        if let Some(prev) = self.lease_watchdog.take() {
            prev.shutdown();
        }
        let control = self.control.clone();
        let quiescence = Arc::clone(&self.quiescence);
        let breaches = Arc::clone(&self.lease_breaches);
        let console_output = Arc::clone(&self.console_output);
        let installed_gpus = self.installed_gpus.clone();
        let exec_manager = self.exec_manager.clone();
        guardian.set_breach_callback(Arc::new(move |ev: &DeadlineBreachEvent| {
            breaches
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(ev.clone());
            console_output.discard();
            let _ = control.send_sigkill(&quiescence.register());
            exec_manager.kill_all();
            abandon_gpu_broker(&installed_gpus);
        }));
        let watchdog = guardian.spawn_watchdog(max_poll_interval).map_err(|err| {
            WardenError::Internal(format!("failed to spawn LeaseGuardian watchdog: {err}"))
        })?;
        self.lease_guardian = Some(guardian);
        self.lease_watchdog = Some(watchdog);
        Ok(())
    }

    /// Compose an optional placement [`LeaseFence`] with the attached [`LeaseGuardian`]'s
    /// earliest safe stop deadline (whichever fires first, failing closed on unverified restored
    /// leases).
    pub fn effective_lease_fence_deadline(&self, fence: Option<LeaseFence>) -> Option<Instant> {
        let fence_dl = fence.and_then(|f| f.deadline());
        match &self.lease_guardian {
            Some(g) => g.effective_fence_deadline(fence_dl),
            None => fence_dl,
        }
    }

    /// Attach a non-blocking [`WardenGuestTxBackend`] handling guest writes to
    /// `/run/rvisor/snapshot` (and returning a structured error on `/run/rvisor/fork`).
    ///
    /// Snapshot work runs on a dedicated non-registered worker thread so guest vCPU
    /// writes never self-deadlock Stop-The-World. The worker thread shuts down and
    /// joins cleanly when the sandbox exits or drops.
    pub fn attach_snapshot_tx_backend(
        &mut self,
        store: Arc<dyn BlobStore>,
        arch: HostArch,
        job_id: JobId,
    ) -> Result<Arc<WardenGuestTxBackend>, WardenError> {
        self.attach_snapshot_tx_backend_with_fork(store, arch, job_id, None)
    }

    /// Same as [`Self::attach_snapshot_tx_backend`], with an optional `/run/rvisor/fork`
    /// callback handler.
    pub fn attach_snapshot_tx_backend_with_fork(
        &mut self,
        store: Arc<dyn BlobStore>,
        arch: HostArch,
        job_id: JobId,
        fork_handler: Option<ForkTxHandler>,
    ) -> Result<Arc<WardenGuestTxBackend>, WardenError> {
        if let Some(mut prev) = self.guest_tx.take() {
            prev.stop_and_join();
        }
        let (backend, handle) = WardenGuestTxBackend::spawn(
            Arc::downgrade(&self.guestfs),
            self.live_snapshotter(),
            store,
            arch,
            job_id,
            Arc::clone(&self.exited),
            fork_handler,
        )?;
        self.guestfs.set_tx_backend(Arc::clone(&backend) as _);
        backend.dispatch_pending(&self.guestfs);
        self.guest_tx = Some(handle);
        Ok(backend)
    }

    /// Publish a maintenance notice into `/run/rvisor/maintenance`, bump
    /// `/run/rvisor/events`, and automatically dispatch any catchable signals
    /// registered via `/run/rvisor/signal` for `EventKey::Maintenance` through
    /// the installed [`WardenGuestSignalSink`].
    pub fn publish_maintenance_notice(
        &self,
        id: impl Into<String>,
        kind: MaintenanceKind,
        deadline_ns: u64,
    ) -> Result<u64, Errno> {
        self.guestfs.publish_maintenance(id, kind, deadline_ns)
    }

    /// Publish a maintenance notice with an optional single-token `reason`
    /// (for example `"quota_exhausted"`), bumping `/run/rvisor/events` and
    /// dispatching any catchable signals registered on `/run/rvisor/signal`
    /// for `EventKey::Maintenance`.
    pub fn publish_maintenance_notice_with_reason(
        &self,
        id: impl Into<String>,
        kind: MaintenanceKind,
        deadline_ns: u64,
        reason: Option<String>,
    ) -> Result<u64, Errno> {
        self.guestfs
            .publish_maintenance_with_reason(id, kind, deadline_ns, reason)
    }

    /// Publish a graceful termination notice (`id = "terminate"`,
    /// `MaintenanceKind::Terminate`) into `/run/rvisor/maintenance` for `grace_ms`,
    /// bumping `/run/rvisor/events` and dispatching any `/run/rvisor/signal`
    /// registration for `EventKey::Maintenance`.
    pub fn publish_termination_notice(
        &self,
        reason: Option<&str>,
        grace_ms: u32,
    ) -> Result<u64, Errno> {
        let grace_ns = u64::from(grace_ms).saturating_mul(1_000_000);
        let deadline_ns = monotonic_nanos().saturating_add(grace_ns);
        self.publish_maintenance_notice_with_reason(
            "terminate",
            MaintenanceKind::Terminate,
            deadline_ns,
            reason.map(str::to_owned),
        )
    }

    /// Start the background [`rvisor_warden_snapshot::PassScheduler`] driver thread
    /// enforcing `policy` (timed & dirty-threshold `Full` -> `Delta` passes) while
    /// honoring `/run/rvisor/hold` up to [`BackgroundPassConfig::from_policy`]'s
    /// warden-side cap. Stops and joins cleanly on sandbox exit or drop.
    pub fn start_background_passes(
        &mut self,
        store: Arc<dyn BlobStore>,
        policy: PassPolicy,
        arch: HostArch,
        job_id: JobId,
    ) -> Result<BackgroundPassObserver, WardenError> {
        self.start_background_passes_with_config(
            store,
            BackgroundPassConfig::from_policy(policy),
            arch,
            job_id,
        )
    }

    /// Start the background [`rvisor_warden_snapshot::PassScheduler`] driver thread
    /// with an explicit [`BackgroundPassConfig`] (including a custom warden-side
    /// `/run/rvisor/hold` deferral cap). Stops and joins cleanly on sandbox exit or drop.
    pub fn start_background_passes_with_config(
        &mut self,
        store: Arc<dyn BlobStore>,
        config: BackgroundPassConfig,
        arch: HostArch,
        job_id: JobId,
    ) -> Result<BackgroundPassObserver, WardenError> {
        if let Some(mut prev) = self.pass_driver.take() {
            prev.stop_and_join();
        }
        let (handle, observer) = BackgroundPassHandle::spawn(
            self.live_snapshotter(),
            Arc::downgrade(&self.guestfs),
            store,
            config,
            arch,
            job_id,
            Arc::clone(&self.exited),
        )?;
        self.pass_driver = Some(handle);
        Ok(observer)
    }

    /// Stop and join the background [`rvisor_warden_snapshot::PassScheduler`] driver,
    /// if running.
    pub fn stop_background_passes(&mut self) {
        if let Some(mut driver) = self.pass_driver.take() {
            driver.stop_and_join();
        }
    }

    fn stop_background_workers(&mut self) {
        self.exec_manager.shutdown();
        if let Some(watchdog) = self.lease_watchdog.take() {
            watchdog.shutdown();
        }
        if let Some(mut driver) = self.pass_driver.take() {
            driver.stop_and_join();
        }
        if let Some(mut tx) = self.guest_tx.take() {
            tx.stop_and_join();
        }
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
                self.stop_background_workers();
                Some(comp)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.completed = true;
                self.done_rx = None;
                self.join_runner();
                self.stop_background_workers();
                Some(SandboxCompletion {
                    result: Err(RunLoopError::Platform(
                        rvisor_kernel_core::PlatformError::Backend(-1),
                    )),
                    stats: None,
                    live_frames_after_teardown: 0,
                    root_export: None,
                    volume_sync_error: None,
                })
            }
        }
    }

    /// Mark completion observed externally (via [`Self::take_completion_rx`]) and join
    /// the runner thread cleanly.
    pub fn finish_after_completion(mut self) {
        self.completed = true;
        self.join_runner();
        self.stop_background_workers();
    }

    /// Pause/kill the running guest, tear down all dirty upper RAM, overlay FS,
    /// tasks, and kernel state cleanly, while detaching any attached switch NIC
    /// so it can be re-attached to the rolled-back sandbox without tearing down
    /// the switch port, L7 tunnel URL, or mesh IP/alias.
    pub(crate) fn teardown_for_rollback(mut self) -> RollbackTeardown {
        if let Some(driver) = &self.pass_driver {
            driver.signal_stop();
        }
        if let Some(tx) = &self.guest_tx {
            tx.signal_stop();
        }
        self.guestfs.set_signal_sink(None);
        self.guestfs.set_ready_sink(None);
        self.detach_nic_for_rollback.store(true, Ordering::Release);
        self.console_output.discard();
        let _ = self.send_sigkill();
        self.completed = true;
        self.join_runner();
        self.stop_background_workers();
        let preserved_nic = self
            .preserved_nic
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let live_frames_after_teardown = self.teardown_live_frames.load(Ordering::Acquire);
        RollbackTeardown {
            preserved_nic,
            live_frames_after_teardown,
        }
    }

    fn join_runner(&mut self) {
        if let Some(handle) = self.runner_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for RunningSandbox {
    fn drop(&mut self) {
        if let Some(driver) = &self.pass_driver {
            driver.signal_stop();
        }
        if let Some(tx) = &self.guest_tx {
            tx.signal_stop();
        }
        self.guestfs.set_signal_sink(None);
        self.guestfs.set_ready_sink(None);
        if !self.completed {
            self.console_output.discard();
            let _ = self.send_sigkill();
        }
        self.join_runner();
        self.stop_background_workers();
    }
}

/// Transition `teardown_gate` to `false` while marked offline for quiescence so
/// an in-progress STW snapshot completes immediately without deadlock and releases
/// its strong `Arc<MmManager>` before teardown destroys `AddressSpace` and `mm`.
fn close_teardown_gate(gate: &RwLock<bool>, thread: &mut RegisteredThread) {
    thread.while_offline(|| {
        let mut w = gate.write().unwrap_or_else(|e| e.into_inner());
        *w = false;
    });
}

fn export_sandbox_root(
    fs: &SandboxFs,
    thread: &mut RegisteredThread,
) -> Result<BlobId, WardenError> {
    let (Some(efs), Some(rvim)) = (fs.extent_root(), fs.rvim()) else {
        return Err(WardenError::Internal(
            crate::fs_mount::EXPORT_REQUIRES_RVIM_MSG.into(),
        ));
    };
    let delta = crate::rootfs::image_delta(
        efs,
        thread,
        rvim.reader(),
        &crate::fs_mount::EXPORT_MOUNTPOINTS,
    )?;
    // `ImageDelta` owns its bytes, so blocking blob-store I/O runs offline.
    let committed = thread.while_offline(|| {
        rvisor_image::commit_image_delta(
            rvim.store().as_ref(),
            rvim.reader(),
            &delta,
            &rvisor_image::IngestOptions::default(),
        )
    })?;
    Ok(committed.image_id)
}

fn destroy_file_contents<P: Platform>(
    mm: &MmManager<P>,
    lazy_backing_files: &[Handle<FileContent>],
    restored_files: &[(u64, Handle<FileContent>)],
    thread: &RegisteredThread,
) {
    for &fc in lazy_backing_files {
        let _ = mm.destroy_file_content(thread, fc);
    }
    for &(_, fc) in restored_files {
        let _ = mm.destroy_file_content(thread, fc);
    }
}

#[allow(clippy::too_many_arguments)]
fn teardown_task_and_mm<P: Platform>(
    tasks: &TaskTables,
    mm: &MmManager<P>,
    owner: Option<PrivateOwner<Task>>,
    exit_code: i32,
    thread_group: Handle<ThreadGroup>,
    as_handle: Handle<AddressSpace>,
    lazy_backing_files: &[Handle<FileContent>],
    restored_files: &[(u64, Handle<FileContent>)],
    thread: &RegisteredThread,
) {
    if let Some(owner) = owner {
        tasks.exit_task(owner, exit_code, thread);
    }
    teardown_mm_and_files(
        tasks,
        mm,
        thread_group,
        as_handle,
        lazy_backing_files,
        restored_files,
        thread,
    );
}

/// Teardown after the guest ran: every task already released its address space.
fn reap_and_destroy_files<P: Platform>(
    tasks: &TaskTables,
    mm: &MmManager<P>,
    thread_group: Handle<ThreadGroup>,
    lazy_backing_files: &[Handle<FileContent>],
    restored_files: &[(u64, Handle<FileContent>)],
    thread: &RegisteredThread,
) {
    let mut deferred = DeferredList::new();
    let _ = tasks.reap_thread_group(thread_group, thread, &mut deferred);
    tasks.drain_deferred_list(&mut deferred, thread, |_| {});
    destroy_file_contents(mm, lazy_backing_files, restored_files, thread);
}

fn teardown_mm_and_files<P: Platform>(
    tasks: &TaskTables,
    mm: &MmManager<P>,
    thread_group: Handle<ThreadGroup>,
    as_handle: Handle<AddressSpace>,
    lazy_backing_files: &[Handle<FileContent>],
    restored_files: &[(u64, Handle<FileContent>)],
    thread: &RegisteredThread,
) {
    let mut deferred = DeferredList::new();
    let _ = tasks.reap_thread_group(thread_group, thread, &mut deferred);
    tasks.drain_deferred_list(&mut deferred, thread, |_| {});
    let _ = mm.destroy_address_space(thread, as_handle);
    destroy_file_contents(mm, lazy_backing_files, restored_files, thread);
}

/// RAII guard for restored non-init tasks before [`Kernel`] adopts them.
///
/// On restore or runner-setup failure prior to `Kernel::adopt_task_files`,
/// closes every distinct non-init [`FdTable`] (leaving `init_fd_table` for
/// `SandboxFs::teardown` / `Drop` and never double-closing shared tables) and
/// releases every extra task's [`FsContext`] pin.
struct UnadoptedExtraTasks {
    vfs: Arc<Vfs>,
    init_fd_table: Arc<FdTable>,
    tasks: Vec<NewTask>,
}

impl UnadoptedExtraTasks {
    fn new(vfs: Arc<Vfs>, init_fd_table: Arc<FdTable>, tasks: Vec<NewTask>) -> Self {
        Self {
            vfs,
            init_fd_table,
            tasks,
        }
    }

    fn empty(vfs: Arc<Vfs>, init_fd_table: Arc<FdTable>) -> Self {
        Self::new(vfs, init_fd_table, Vec::new())
    }

    fn release(&mut self, thread: &RegisteredThread) {
        let tasks = std::mem::take(&mut self.tasks);
        if tasks.is_empty() {
            return;
        }
        let mut closed_tables = HashSet::from([Arc::as_ptr(&self.init_fd_table) as usize]);
        for task in tasks {
            if let Some(files) = task.files
                && closed_tables.insert(Arc::as_ptr(&files) as usize)
            {
                self.vfs.close_all_fds(thread, &files);
            }
            if let Some(ctx) = task.fs_ctx {
                self.vfs.unpin_fs_context(thread, ctx);
            }
        }
    }

    fn into_tasks(mut self) -> Vec<NewTask> {
        std::mem::take(&mut self.tasks)
    }
}

impl Drop for UnadoptedExtraTasks {
    fn drop(&mut self) {
        if self.tasks.is_empty() {
            return;
        }
        let thread = self.vfs.quiescence().register();
        self.release(&thread);
    }
}

struct PreSpawnState<P: Platform + 'static> {
    kernel: Arc<Kernel>,
    spawner: Arc<WardenSpawner<P>>,
    quiescence: Arc<QuiescenceDomain>,
    tasks: Arc<TaskTables>,
    mm: Arc<MmManager<P>>,
    fs: SandboxFs,
    net: NetServices,
    owner: PrivateOwner<Task>,
    thread_group: Handle<ThreadGroup>,
    as_handle: Handle<AddressSpace>,
    extra_tasks: Vec<NewTask>,
    lazy_backing_files: Vec<Handle<FileContent>>,
    restored_files: Vec<(u64, Handle<FileContent>)>,
}

struct PreSpawnCleanupGuard<P: Platform + 'static> {
    inner: Option<PreSpawnState<P>>,
}

impl<P: Platform + 'static> PreSpawnCleanupGuard<P> {
    fn take(&mut self) -> PreSpawnState<P> {
        self.inner.take().expect("PreSpawnCleanupGuard armed")
    }
}

impl<P: Platform + 'static> Drop for PreSpawnCleanupGuard<P> {
    fn drop(&mut self) {
        if let Some(state) = self.inner.take() {
            let thread = state.quiescence.register();
            for extra in state.extra_tasks {
                state.kernel.discard_task(extra, &thread);
            }
            state
                .kernel
                .release_task_files(state.owner.handle(), &thread);
            drop(state.kernel);
            drop(state.spawner);
            state.net.shutdown();
            teardown_task_and_mm(
                &state.tasks,
                state.mm.as_ref(),
                Some(state.owner),
                -1,
                state.thread_group,
                state.as_handle,
                &state.lazy_backing_files,
                &state.restored_files,
                &thread,
            );
            state.fs.teardown(&thread);
            drop(state.mm);
            drop(thread);
        }
    }
}

/// Stops a sandbox's `vvar` recalibration and releases its page when dropped.
struct VdsoOwner(Option<Arc<GuestVdso>>);

impl Drop for VdsoOwner {
    fn drop(&mut self) {
        if let Some(vdso) = self.0.take() {
            vdso.shutdown();
        }
    }
}

pub(crate) fn abandon_gpu_broker(installed_gpus: &Option<Weak<InstalledSandboxGpus>>) {
    if let Some(gpus) = installed_gpus.as_ref().and_then(Weak::upgrade) {
        gpus.abandon_broker();
    }
}

/// Allow five seconds for snapshot teardown to reap guest tasks on a busy host.
pub(crate) const SNAPSHOT_TEARDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// How long tasks may outlive init (after its `SIGKILL` to them) before the
/// warden kills them again, and then gives up on them.
const TASK_EXIT_GRACE: Duration = Duration::from_secs(10);

/// Wait for every non-init task thread. While init's thread group lives this
/// waits indefinitely; once init is gone, stragglers (for example a task a racing
/// `clone` published after `kill_all`) are killed again and then reported.
fn join_tasks<P: Platform + 'static>(
    kernel: &Kernel,
    spawner: &WardenSpawner<P>,
    init_failed: bool,
    thread: &mut RegisteredThread,
) -> usize {
    let mut deadline: Option<std::time::Instant> = None;
    let mut killed_again = false;
    loop {
        let left = thread.while_offline(|| spawner.join_all(Duration::from_millis(500)));
        if left == 0 {
            return 0;
        }
        if !init_failed && kernel.init_exit().is_none() {
            continue;
        }
        let now = std::time::Instant::now();
        let d = *deadline.get_or_insert(now + TASK_EXIT_GRACE);
        if now < d {
            continue;
        }
        if !killed_again {
            kernel.kill_all(thread);
            killed_again = true;
            deadline = Some(now + TASK_EXIT_GRACE);
            continue;
        }
        eprintln!("rvisor-warden: {left} guest task thread(s) did not exit after SIGKILL");
        return left;
    }
}

/// If the init runner unwinds, kill and reap every other task so no detached
/// host thread keeps running guest code.
struct RunnerUnwindGuard<P: Platform + 'static> {
    kernel: Arc<Kernel>,
    spawner: Arc<WardenSpawner<P>>,
    quiescence: Arc<QuiescenceDomain>,
}

impl<P: Platform + 'static> Drop for RunnerUnwindGuard<P> {
    fn drop(&mut self) {
        if thread::panicking() {
            let t = self.quiescence.register();
            self.kernel.kill_all(&t);
            drop(t);
            let _ = self.spawner.join_all(TASK_EXIT_GRACE);
        }
    }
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

/// `RVISOR_TRACE_SYSCALLS=all|fail|enosys`: one stderr line per guest syscall, per
/// failed syscall, or per syscall that returned `ENOSYS` (a debugging aid).
fn syscall_trace_from_env() -> Option<SyscallTrace> {
    use rvisor_kernel_abi::errno::Errno;
    use rvisor_kernel_sys::{SyscallArgs, SyscallOutcome, lookup_syscall};

    let mode = std::env::var("RVISOR_TRACE_SYSCALLS").ok()?;
    let (all, fail) = match mode.as_str() {
        "all" => (true, true),
        "fail" => (false, true),
        "enosys" => (false, false),
        _ => return None,
    };
    Some(Arc::new(
        move |tid: u32, nr: u64, args: &SyscallArgs, outcome: SyscallOutcome| {
            let wanted = match outcome {
                SyscallOutcome::Error(Errno::ENOSYS) => true,
                SyscallOutcome::Error(_) => fail,
                _ => all,
            };
            if wanted {
                let name = lookup_syscall(nr as usize).map_or("?", |e| e.name);
                let shown = match outcome {
                    SyscallOutcome::Return(v) => format!("{v:#x}"),
                    other => format!("{other:?}"),
                };
                eprintln!("[{tid}] {name}#{nr}{:x?} = {shown}", args.args);
            }
        },
    ))
}

/// Extract the active target architecture's [`rvisor_kernel_arch::CpuFeatures`] from a
/// tagged [`GuestCpuFeatures`] descriptor.
fn active_arch_guest_cpu(
    guest_cpu: Option<GuestCpuFeatures>,
) -> Option<rvisor_kernel_arch::CpuFeatures> {
    match guest_cpu {
        #[cfg(target_arch = "x86_64")]
        Some(GuestCpuFeatures::X86_64(cpu)) => Some(cpu),
        #[cfg(not(target_arch = "x86_64"))]
        Some(GuestCpuFeatures::Arm64(cpu)) => Some(cpu),
        _ => None,
    }
}

/// Guest-visible CPU feature descriptor for a newly booted sandbox.
fn boot_guest_cpu() -> rvisor_kernel_arch::CpuFeatures {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    ))]
    {
        rvisor_kernel_platform::host_cpu_features().guest_view()
    }
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    )))]
    {
        rvisor_kernel_arch::CpuFeatures::default()
    }
}

#[cfg(not(target_arch = "x86_64"))]
const fn guest_hwcap_pair(cpu: &rvisor_kernel_arch::CpuFeatures) -> (u64, u64) {
    let view = cpu.guest_view();
    (view.hwcap, view.hwcap2)
}

#[cfg(target_arch = "x86_64")]
const fn guest_hwcap_pair(_cpu: &rvisor_kernel_arch::CpuFeatures) -> (u64, u64) {
    (0, 0)
}

#[cfg(test)]
mod test_hooks {
    use std::cell::RefCell;
    use std::sync::Arc;

    use rvisor_kernel_fs::Vfs;

    type VfsObserver = Box<dyn FnMut(&Arc<Vfs>)>;

    thread_local! {
        static RESTORED_VFS_OBSERVER: RefCell<Option<VfsObserver>> = RefCell::new(None);
    }

    pub(super) struct RestoredVfsObserverGuard;

    impl RestoredVfsObserverGuard {
        pub(super) fn install(f: impl FnMut(&Arc<Vfs>) + 'static) -> Self {
            RESTORED_VFS_OBSERVER.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(f));
            });
            Self
        }
    }

    impl Drop for RestoredVfsObserverGuard {
        fn drop(&mut self) {
            RESTORED_VFS_OBSERVER.with(|slot| {
                *slot.borrow_mut() = None;
            });
        }
    }

    pub(super) fn observe_restored_vfs(vfs: &Arc<Vfs>) {
        RESTORED_VFS_OBSERVER.with(|slot| {
            if let Some(ref mut hook) = *slot.borrow_mut() {
                hook(vfs);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use rvisor_blob::{BlobId, BlobStore, MemoryStore};
    use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs};
    use rvisor_kernel_core::kind::FileDescription;
    use rvisor_kernel_core::{
        DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot,
        SpaceId, VcpuConfig, VcpuId,
    };
    use rvisor_kernel_frames::ExtentPool;
    use rvisor_kernel_fs::{FdTable, FileReleaseHook, OpenFlags, Vfs, VfsSnapshot};
    use rvisor_kernel_mm::MmManager;
    use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread, held_lock_count};
    use rvisor_kernel_task::{
        ForkOptions, StopTheWorldCoordinator, TaskHandleSet, TaskResourceIds, TaskTables,
        ThreadCloneOptions,
    };
    use rvisor_protocol::{HostArch, JobId};
    use rvisor_warden_snapshot::{
        CaptureInput, CaptureOptions, RestoreOptions, SnapshotEngine, SnapshotError,
        SnapshotLineage,
    };

    use super::{RunningSandbox, test_hooks};
    use crate::error::WardenError;
    use crate::fs_mount::{
        RVFS_FS_KIND, RVFS_MOUNT_PATH, RVPT_TABLE_NAME, SandboxFs, SandboxFsConfig, WeakMmHost,
    };
    use crate::services::NicSource;

    struct CountingReleaseHook(Arc<AtomicUsize>);

    impl FileReleaseHook for CountingReleaseHook {
        fn on_file_release(&self, _thread: &RegisteredThread, _file: Handle<FileDescription>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    struct RollbackMockPlatform;

    impl Platform for RollbackMockPlatform {
        fn caps(&self) -> PlatformCaps {
            #[cfg(target_arch = "x86_64")]
            let (arch, fp_state) = (
                ArchKind::X86_64,
                rvisor_kernel_arch::x86_64::FXSAVE_FP_LAYOUT,
            );
            #[cfg(not(target_arch = "x86_64"))]
            let (arch, fp_state) = (
                ArchKind::Arm64,
                rvisor_kernel_arch::arm64::DEFAULT_FP_LAYOUT,
            );
            PlatformCaps {
                arch,
                cpu_feature_masking: false,
                native_dirty_tracking: false,
                precise_fault_access: false,
                device_mapping: false,
                vcpu_thread_movable: false,
                fp_state,
            }
        }

        fn layout(&self) -> AddressSpaceLayout {
            #[cfg(target_arch = "x86_64")]
            {
                rvisor_kernel_arch::x86_64::X86_64_LAYOUT
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                rvisor_kernel_arch::arm64::ARM64_LAYOUT
            }
        }

        fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            Ok(SpaceId(NEXT.fetch_add(1, Ordering::Relaxed)))
        }

        fn destroy_address_space(&self, _space: SpaceId) -> Result<(), PlatformError> {
            Ok(())
        }

        fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
            Ok(cfg.id)
        }

        fn destroy_vcpu(&self, _vcpu: VcpuId) -> Result<(), PlatformError> {
            Ok(())
        }

        fn map(
            &self,
            _space: SpaceId,
            _range: GuestRange,
            _source: MapSource,
            _prot: Prot,
        ) -> Result<(), PlatformError> {
            Ok(())
        }

        fn protect(
            &self,
            _space: SpaceId,
            _range: GuestRange,
            _prot: Prot,
        ) -> Result<(), PlatformError> {
            Ok(())
        }

        fn unmap(&self, _space: SpaceId, _range: GuestRange) -> Result<(), PlatformError> {
            Ok(())
        }

        fn run(
            &self,
            _vcpu: VcpuId,
            _space: SpaceId,
            _regs: &mut Regs,
        ) -> Result<Exit, PlatformError> {
            Ok(Exit::Syscall)
        }

        fn get_fp_state(&self, _vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
            out.fill(0);
            Ok(())
        }

        fn set_fp_state(&self, _vcpu: VcpuId, _data: &[u8]) -> Result<(), PlatformError> {
            Ok(())
        }

        fn kick(&self, _vcpu: VcpuId) -> Result<(), PlatformError> {
            Ok(())
        }

        fn set_dirty_tracking(&self, _enabled: bool) -> Result<(), PlatformError> {
            Ok(())
        }

        fn take_dirty(&self) -> Option<DirtyFrames> {
            None
        }
    }

    fn build_multi_task_snapshot(guestfs_state: Option<Vec<u8>>) -> (Arc<dyn BlobStore>, BlobId) {
        let _ = super::ensure_host_initialized();
        let quiescence = QuiescenceDomain::new();
        let pool = Arc::new(ExtentPool::with_min_slab_pages(16));
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
        let platform = Arc::new(RollbackMockPlatform);
        let mm = Arc::new(
            MmManager::new(
                tasks.table_set(),
                Arc::clone(&pool),
                Arc::clone(&platform),
                crate::vdso::mm_config(),
            )
            .unwrap(),
        );
        let thread = quiescence.register();
        let as_handle = mm.create_address_space(&thread).unwrap();

        let init = tasks
            .spawn_init_process(
                &thread,
                TaskHandleSet {
                    address_space: as_handle,
                    ..TaskHandleSet::default()
                },
            )
            .unwrap();
        // Extra thread in init's process sharing table 1 & ctx 1.
        let init_peer = tasks
            .clone_thread_with_options(&init.owner, ThreadCloneOptions::default(), &thread)
            .unwrap();
        // Child process leader owning distinct table 2 & ctx 2.
        let child = tasks
            .fork_process(&init.owner, ForkOptions::default(), &thread)
            .unwrap();
        // Second thread in child process sharing table 2 & ctx 2.
        let child_peer = tasks
            .clone_thread_with_options(&child.owner, ThreadCloneOptions::default(), &thread)
            .unwrap();

        let fs = SandboxFs::build(
            &thread,
            &tasks,
            Arc::new(WeakMmHost(Arc::downgrade(&mm))),
            SandboxFsConfig::default(),
        )
        .unwrap();
        let vfs = fs.vfs();

        // Open 1 regular file in init's table (table 1).
        let _init_file = vfs
            .open(
                &thread,
                fs.fs_ctx(),
                fs.fd_table(),
                b"/tmp/init.txt",
                OpenFlags::RDWR | OpenFlags::CREAT,
                0o644,
            )
            .unwrap();

        // Distinct FsContext (cwd = /tmp) + distinct FdTable (table 2) for the child process,
        // holding 1 regular file + 2 pipe FDs (3 open file descriptions).
        let child_ctx = vfs
            .fs_contexts()
            .clone_context(&thread, vfs.mounts(), fs.fs_ctx())
            .unwrap();
        vfs.chdir(&thread, child_ctx, b"/tmp").unwrap();
        let child_fds = FdTable::with_default_limit();
        let _child_file = vfs
            .open(
                &thread,
                child_ctx,
                &child_fds,
                b"/tmp/child.txt",
                OpenFlags::RDWR | OpenFlags::CREAT,
                0o644,
            )
            .unwrap();
        let (_pipe_r, _pipe_w) = vfs.create_pipe(&thread, &child_fds, 0).unwrap();

        let console_handles: HashSet<Handle<FileDescription>> = fs
            .fd_table()
            .list_open_fds()
            .into_iter()
            .filter_map(|(fd, h)| (fd <= 2).then_some(h))
            .collect();
        let vfs_snap = VfsSnapshot::capture_filtered(
            vfs,
            &thread,
            &[(1, fs.fs_ctx()), (2, child_ctx)],
            &[(1, fs.fd_table().as_ref()), (2, child_fds.as_ref())],
            |_, _, h| console_handles.contains(&h),
        )
        .unwrap();

        let init_h = init.owner.handle();
        let init_peer_h = init_peer.owner.handle();
        let child_h = child.owner.handle();
        let child_peer_h = child_peer.owner.handle();
        let live_owners = [
            (init_h, &init.owner),
            (init_peer_h, &init_peer.owner),
            (child_h, &child.owner),
            (child_peer_h, &child_peer.owner),
        ];
        let task_tree = tasks
            .capture_task_tree_snapshot(&thread, &live_owners, |task_h, _| {
                if task_h == child_h || task_h == child_peer_h {
                    TaskResourceIds {
                        address_space_id: 1,
                        fs_context_id: 2,
                        fd_table_id: 2,
                    }
                } else {
                    TaskResourceIds {
                        address_space_id: 1,
                        fs_context_id: 1,
                        fd_table_id: 1,
                    }
                }
            })
            .unwrap();

        // Exit the 4 captured tasks and drop the setup quiescence registration so
        // `prepare_snapshot_stopped` has no unparked tasks or extra online threads to wait on.
        tasks.exit_task(child_peer.owner, 0, &thread);
        tasks.exit_task(child.owner, 0, &thread);
        tasks.exit_task(init_peer.owner, 0, &thread);
        tasks.exit_task(init.owner, 0, &thread);
        vfs.close_all_fds(&thread, &child_fds);
        vfs.unpin_fs_context(&thread, child_ctx);
        drop(thread);

        let arch = if cfg!(target_arch = "x86_64") {
            HostArch::X86_64
        } else {
            HostArch::Arm64
        };
        let stw = StopTheWorldCoordinator::new();
        let input = CaptureInput {
            tasks: &tasks,
            stw: &stw,
            quiescence: &quiescence,
            clock_rebase: Some(tasks.clock_rebase()),
            mm: Some(mm.as_ref()),
            address_spaces: &[(1, as_handle)],
            file_contents: &[],
            tables: &[],
            secrets_provider: None,
        };
        let lineage = SnapshotLineage::new();
        let (mut frozen, stopped) = SnapshotEngine::prepare_snapshot_stopped(
            &input,
            CaptureOptions::durable_full(JobId::new(1, 1), arch),
            &lineage,
            |_| {},
            || Ok(()),
        )
        .unwrap();
        frozen.push_raw_table_blob(RVPT_TABLE_NAME, 0, 1, 0, task_tree.encode());
        frozen.push_fs_root_blob(RVFS_MOUNT_PATH, RVFS_FS_KIND, 0, vfs_snap.encode());
        frozen.set_guestfs_state(guestfs_state);
        drop(stopped);

        let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
        let committed = frozen.commit_to_store(&store).unwrap();

        let thread = quiescence.register();
        let _ = mm.destroy_address_space(&thread, as_handle);
        fs.teardown(&thread);
        drop(mm);
        (store, committed.manifest_id)
    }

    #[test]
    fn restore_rolls_back_extra_task_tables_and_contexts_on_guestfs_error() {
        let (store, manifest_id) =
            build_multi_task_snapshot(Some(b"corrupt-guestfs-state".to_vec()));

        let released = Arc::new(AtomicUsize::new(0));
        let observed_vfs: Arc<Mutex<Option<Arc<Vfs>>>> = Arc::new(Mutex::new(None));
        let _guard = {
            let released = Arc::clone(&released);
            let observed_vfs = Arc::clone(&observed_vfs);
            test_hooks::RestoredVfsObserverGuard::install(move |vfs| {
                vfs.file_table()
                    .register_release_hook(Arc::new(CountingReleaseHook(Arc::clone(&released))));
                *observed_vfs.lock().unwrap() = Some(Arc::clone(vfs));
            })
        };

        let platform = Arc::new(RollbackMockPlatform);
        let res = RunningSandbox::restore_with_platform_and_fs(
            platform,
            &store,
            &manifest_id,
            RestoreOptions::resume(1),
            SandboxFsConfig::default(),
        );
        let err = match res {
            Ok(_) => panic!("expected corrupt guestfs_state restore failure"),
            Err(err) => err,
        };
        assert!(
            matches!(
                err,
                WardenError::Snapshot(SnapshotError::InvalidManifest(_))
            ),
            "unexpected error: {err:?}"
        );

        let vfs = observed_vfs
            .lock()
            .unwrap()
            .take()
            .expect("restore must observe Vfs before guestfs failure");
        assert_eq!(
            vfs.file_table().stats().live_rows,
            0,
            "extra task FdTable and init FdTable must have zero live FileDescriptions after guestfs rollback"
        );
        assert_eq!(
            vfs.fs_contexts().stats().live_rows,
            0,
            "all extra task FsContext pins and init FsContext must be released after guestfs rollback"
        );
        assert!(
            released.load(Ordering::Acquire) >= 4,
            "expected FileReleaseHook for init + child regular file + pipe pair, got {}",
            released.load(Ordering::Acquire)
        );
        assert_eq!(held_lock_count(), 0);
    }

    #[test]
    fn restore_rolls_back_extra_task_tables_and_contexts_on_runner_setup_error() {
        let (store, manifest_id) = build_multi_task_snapshot(None);

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let tmp_dir = std::env::temp_dir().join(format!(
            "rvisor-restore-rollback-runner-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&tmp_dir).expect("create tempdir");
        struct DirGuard(PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _dir_guard = DirGuard(tmp_dir.clone());
        let missing_nic = tmp_dir.join("missing-nic.sock");

        let released = Arc::new(AtomicUsize::new(0));
        let observed_vfs: Arc<Mutex<Option<Arc<Vfs>>>> = Arc::new(Mutex::new(None));
        let _guard = {
            let released = Arc::clone(&released);
            let observed_vfs = Arc::clone(&observed_vfs);
            test_hooks::RestoredVfsObserverGuard::install(move |vfs| {
                vfs.file_table()
                    .register_release_hook(Arc::new(CountingReleaseHook(Arc::clone(&released))));
                *observed_vfs.lock().unwrap() = Some(Arc::clone(vfs));
            })
        };

        let platform = Arc::new(RollbackMockPlatform);
        let res = RunningSandbox::restore_with_platform_and_fs(
            platform,
            &store,
            &manifest_id,
            RestoreOptions::resume(1),
            SandboxFsConfig {
                nic: Some(NicSource::Connect(missing_nic)),
                ..SandboxFsConfig::default()
            },
        );
        assert!(
            res.is_err(),
            "expected runner setup failure when NIC socket does not exist"
        );

        let vfs = observed_vfs
            .lock()
            .unwrap()
            .take()
            .expect("restore must observe Vfs before runner setup failure");
        assert_eq!(
            vfs.file_table().stats().live_rows,
            0,
            "extra task FdTable and init FdTable must have zero live FileDescriptions after runner setup rollback"
        );
        assert_eq!(
            vfs.fs_contexts().stats().live_rows,
            0,
            "all extra task FsContext pins and init FsContext must be released after runner setup rollback"
        );
        assert!(
            released.load(Ordering::Acquire) >= 4,
            "expected FileReleaseHook for init + child regular file + pipe pair, got {}",
            released.load(Ordering::Acquire)
        );
        assert_eq!(held_lock_count(), 0);
    }
}
