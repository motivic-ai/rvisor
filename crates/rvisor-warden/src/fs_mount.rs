//! Per-sandbox VFS: the root filesystem ([`RootSource`]), the standard mounts
//! (`/dev`, `/dev/pts`, `/dev/shm`, `/proc`, `/sys`, `/sys/fs/cgroup`, `/tmp`,
//! `/run/rvisor`) and guest FDs 0/1/2 bound to the warden's stdin and console,
//! or to a guest terminal ([`crate::tty`]) when the config asks for one. A sandbox
//! whose root is exported at exit has no mount at `/tmp`: it stays part of the root.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_blob::VolumeMountSpec;
use rvisor_kernel_abi::errno::Errno;
#[cfg(target_os = "linux")]
use rvisor_kernel_core::RegionId;
use rvisor_kernel_core::kind::{
    AddressSpace, FileContent, FileDescription, FsContext, Mount, ThreadGroup, WaitQueue,
};
use rvisor_kernel_core::{Platform, host};
use rvisor_kernel_fs::{
    CgroupConfig, CgroupController, CreateInodeSpec, DevFs, DevPtsFs, EpollRegistry, ExtentFs,
    ExtentFsConfig, ExtentImageSource, FD_CLOEXEC, FdTable, FileContentHost, FileDescSpec,
    FileKind, FileOpContext, FileOps, FsContextState, MountFlags, OpenFlags, PinnedFile,
    PollEvents, ProcFsConfig, ProcLimits, ProcProcessInfo, ProcProcessProvider,
    ProcProcessRegistry, RestoredVfsState, S_IFCHR, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG, Stat,
    SysFsConfig, TmpFs, TmpFsConfig, UtimeSpec, Vfs, VfsSnapshot, VfsSnapshotError, makedev,
};
use rvisor_kernel_mm::{FileBacking, MappingKind, MmManager};
#[cfg(target_os = "linux")]
use rvisor_kernel_platform::BackingRegistry;
use rvisor_kernel_table::{DeferredList, Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskTables;
use rvisor_protocol::{JobId, JobTier, PlacementEpoch};
use rvisor_warden_control::{HostCgroupSnapshot, HostMemoryEvents};
use rvisor_warden_data::{
    DATA_FILE_KIND, DATA_FILE_NAME, DATA_FILE_RDEV, DataFile, DataScope, LeaseGuardian,
    WorkerRelayDataFile,
};
use rvisor_warden_gpu::chardev::DeviceRegistry;
use rvisor_warden_gpu::sandbox::{InstalledSandboxGpus, SandboxDevices, SandboxGpus};
use rvisor_warden_guestfs::{
    CustomNodeSpec, GuestFs, GuestFsConfig, GuestFsOpenFd, GuestFsSnapshotState,
};
use rvisor_warden_snapshot::{SnapshotError, SnapshotParts, VolumeMountManifestEntry};

use crate::cgroup::{
    HostCgroupBridge, cgroup_config_from_host_snapshot, sync_host_snapshot_into_controller,
};
use crate::cli::validate_data_namespace;
use crate::error::WardenError;
use crate::image::ResolvedColdBoot;
use crate::pager_session::WardenPagerBlobStore;
use crate::rootfs::RvimExtentImageSource;
use crate::services::NicSource;
use crate::tty::{TtyConsole, TtyHandle, TtySize, TtySnapshotQuiesce};
use crate::volume::{MountedVolumes, MountedVolumesInner, RecallPauseGuard};

/// Guest-visible `/run/rvisor/data` backend installed on a sandbox.
#[derive(Clone)]
pub enum WardenDataFile {
    /// Direct host Unix-socket forwarding to `rvisor-infra-data` (optionally scoped via `DataScope`).
    Direct(Arc<DataFile>),
    /// Same-worker shared-memory relay (`rvisor-ring`) to a local `WorkerDataDaemon`.
    WorkerRelay(Arc<WorkerRelayDataFile>),
}

impl fmt::Debug for WardenDataFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Direct(file) => f
                .debug_struct("WardenDataFile::Direct")
                .field("socket", &file.socket_path())
                .field("open_count", &file.open_count())
                .finish(),
            Self::WorkerRelay(file) => f
                .debug_struct("WardenDataFile::WorkerRelay")
                .field("relay_socket", &file.relay_socket_path())
                .field("job_id", &file.job_id())
                .field("namespace", &file.namespace())
                .field("open_count", &file.open_count())
                .finish(),
        }
    }
}

impl WardenDataFile {
    /// Number of open file descriptions currently holding a live host/worker connection.
    pub fn open_count(&self) -> usize {
        match self {
            Self::Direct(f) => f.open_count(),
            Self::WorkerRelay(f) => f.open_count(),
        }
    }

    /// Number of open file description entries tracked (including detached descriptions).
    pub fn tracked_fd_count(&self) -> usize {
        match self {
            Self::Direct(f) => f.tracked_fd_count(),
            Self::WorkerRelay(f) => f.tracked_fd_count(),
        }
    }

    /// Detach all open `/run/rvisor/data` connections and wipe all scoped object/session grants
    /// for M3 clone hygiene. Returns the number of live connections detached.
    pub fn detach_for_clone(&self) -> usize {
        match self {
            Self::Direct(f) => f.detach_for_clone(),
            Self::WorkerRelay(f) => f.detach_for_clone(),
        }
    }

    /// Same as [`Self::detach_for_clone`], reusing the caller's [`RegisteredThread`].
    pub fn detach_for_clone_with_thread(&self, thread: &RegisteredThread) -> usize {
        match self {
            Self::Direct(f) => f.detach_for_clone_with_thread(thread),
            Self::WorkerRelay(f) => f.detach_for_clone_with_thread(thread),
        }
    }

    /// Create a fresh [`WardenDataFile`] for a cloned sandbox backed by the same endpoint,
    /// with zero inherited connections, buffers, session/object grants, or [`LeaseGuardian`].
    pub fn clone_for_new_sandbox(
        &self,
        vfs: &Vfs,
        new_job_id: JobId,
        new_scope: Option<DataScope>,
        new_namespace: Option<String>,
    ) -> io::Result<Self> {
        match self {
            Self::Direct(f) => {
                let scope = new_scope.or_else(|| new_namespace.map(DataScope::new));
                f.clone_for_new_sandbox(vfs, scope).map(Self::Direct)
            }
            Self::WorkerRelay(f) => {
                let ns = new_namespace.or_else(|| new_scope.map(|s| s.namespace));
                Ok(Self::WorkerRelay(
                    f.clone_for_new_sandbox(vfs, new_job_id, ns),
                ))
            }
        }
    }

    /// Borrow the underlying [`DataFile`] if this is [`Self::Direct`].
    pub fn as_direct(&self) -> Option<&Arc<DataFile>> {
        match self {
            Self::Direct(f) => Some(f),
            Self::WorkerRelay(_) => None,
        }
    }

    /// Borrow the underlying [`WorkerRelayDataFile`] if this is [`Self::WorkerRelay`].
    pub fn as_worker_relay(&self) -> Option<&Arc<WorkerRelayDataFile>> {
        match self {
            Self::Direct(_) => None,
            Self::WorkerRelay(f) => Some(f),
        }
    }

    /// Attached [`LeaseGuardian`] (present when [`Self::Direct`] is scoped with a guardian).
    pub fn guardian(&self) -> Option<&Arc<LeaseGuardian>> {
        match self {
            Self::Direct(f) => f.guardian(),
            Self::WorkerRelay(_) => None,
        }
    }

    fn as_file_ops(&self) -> Arc<dyn FileOps> {
        match self {
            Self::Direct(f) => Arc::clone(f) as Arc<dyn FileOps>,
            Self::WorkerRelay(f) => Arc::clone(f) as Arc<dyn FileOps>,
        }
    }
}

/// Where a sandbox's `/` comes from.
#[derive(Clone, Default)]
pub enum RootSource {
    /// Empty in-memory `tmpfs`; the boot ELF is copied in at its `execfn` path.
    #[default]
    Empty,
    /// In-memory `tmpfs` populated from a host directory (`--rootfs <dir>`):
    /// regular files, directories and symlinks with their permission bits, mtimes
    /// and owners, the owner of `<dir>` itself shown as root.
    HostDir(PathBuf),
    /// `ExtentFs` copy-up overlay over a read-only base image, e.g. storage's
    /// `RvimExtentImageSource` over an `RVIM` image (issue 221).
    Image(Arc<dyn ExtentImageSource>),
    /// Content-addressed image whose overlay can be checkpointed.
    Rvim(Arc<RvimExtentImageSource>),
}

impl RootSource {
    fn rvim(&self) -> Option<Arc<RvimExtentImageSource>> {
        match self {
            Self::Rvim(image) => Some(Arc::clone(image)),
            _ => None,
        }
    }
}

/// A root page cache can back restored memory mappings before the task tree is ready.
pub(crate) struct PreparedImageRoot {
    pub(crate) fs: Arc<ExtentFs>,
    files: Arc<rvisor_kernel_fs::ExtentFileStore>,
}

impl PreparedImageRoot {
    pub(crate) fn new(
        quiescence: &Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        host: Arc<dyn FileContentHost>,
        source: &RootSource,
    ) -> Result<Option<Self>, WardenError> {
        let source: Arc<dyn ExtentImageSource> = match source {
            RootSource::Rvim(source) => source.clone(),
            RootSource::Image(source) => Arc::clone(source),
            _ => return Ok(None),
        };
        let files = rvisor_kernel_fs::ExtentFileStore::new();
        let fs = ExtentFs::new(
            Arc::clone(quiescence),
            thread,
            source,
            Arc::clone(&files),
            host,
            ExtentFsConfig::default(),
        )
        .map_err(fs_err("create image root"))?;
        Ok(Some(Self {
            fs: Arc::new(fs),
            files,
        }))
    }
}

/// Bind pipes, epoll, locks, and signal notifications to the actual restored
/// task tables. Only the image page cache is needed during memory restore.
fn build_root_vfs(
    tasks: &Arc<TaskTables>,
    thread: &RegisteredThread,
    host: Arc<dyn FileContentHost>,
    image: Option<PreparedImageRoot>,
) -> Result<(Arc<Vfs>, Option<Arc<ExtentFs>>), WardenError> {
    let Some(image) = image else {
        return Ok((Vfs::with_content_host(Arc::clone(tasks), host)?, None));
    };
    let vfs = Vfs::with_file_stores(
        Arc::clone(tasks),
        rvisor_kernel_fs::MemFileStore::with_content_host(host),
        image.files,
    )?;
    vfs.mount_root(thread, image.fs.filesystem(), MountFlags::EMPTY)
        .map_err(fs_err("mount image root"))?;
    Ok((vfs, Some(image.fs)))
}

impl fmt::Debug for RootSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("Empty"),
            Self::HostDir(dir) => f.debug_tuple("HostDir").field(dir).finish(),
            Self::Image(_) => f.write_str("Image(..)"),
            Self::Rvim(image) => image.fmt(f),
        }
    }
}

/// Everything the warden needs to assemble one sandbox's VFS.
#[derive(Clone, Debug)]
pub struct SandboxFsConfig {
    /// Guest fd 2 goes to the warden's own stderr (direct `--run`). Otherwise it
    /// shares the console sink with fd 1, so a supervised warden's stderr carries
    /// the warden's diagnostics and nothing a tenant wrote.
    pub stderr_passthrough: bool,
    pub root: RootSource,
    /// Identity served under `/run/rvisor/meta/*`; `eth0` derives from its job id.
    pub guest: GuestFsConfig,
    /// `--tty`: guest fds 0/1/2 are a terminal of this size instead of plain
    /// console files.
    pub tty: Option<TtySize>,
    /// GPU device files in `/dev`, through the sandbox's broker; `None` adds nothing.
    pub gpus: Option<SandboxGpus>,
    /// Where to receive the switch's shared-memory NIC from (`eth0`).
    pub nic: Option<NicSource>,
    /// Guest-visible arm64 `AT_HWCAP` bits rendered into `/proc/cpuinfo`.
    pub arm64_hwcap: u64,
    /// Guest-visible arm64 `AT_HWCAP2` bits rendered into `/proc/cpuinfo`.
    pub arm64_hwcap2: u64,
    /// Optional host Unix socket path for `/run/rvisor/data` (`DataFile` -> `rvisor-infra-data`).
    /// Mutually exclusive with `data_worker_socket`. When both are `None`, `/run/rvisor/data` is
    /// not created.
    pub data_socket: Option<PathBuf>,
    /// Optional local `WorkerDataDaemon` Unix handshake socket path for `/run/rvisor/data`
    /// (`WorkerRelayDataFile` over `rvisor-ring` shared memory). Mutually exclusive with
    /// `data_socket`.
    pub data_worker_socket: Option<PathBuf>,
    /// Optional tenant namespace pinning for `/run/rvisor/data` via `DataScope` (direct) or
    /// `WorkerRelayDataFile` namespace enforcement.
    pub data_namespace: Option<String>,
    /// Optional [`LeaseGuardian`] wired into `DataScope::with_guardian` when `data_socket` and
    /// `data_namespace` are set, enabling automatic guest lock lease tracking and expiry stop.
    pub data_lease_guardian: Option<Arc<LeaseGuardian>>,
    /// Optional safety margin override for `data_lease_guardian` (defaults to
    /// `rvisor_warden_data::DEFAULT_SAFETY_MARGIN`).
    pub data_lease_safety_margin: Option<Duration>,
    /// Optional host nested `<job_cgroup>/guest` directory (`--guest-cgroup <path>` or
    /// auto-discovered from `/proc/self/cgroup`). When set, `/sys/fs/cgroup` is seeded
    /// from its limits, PSI, and `memory.events` and exposes a live [`HostCgroupBridge`].
    pub guest_cgroup_dir: Option<PathBuf>,
    /// Export the `RVIM` root overlay on guest exit status 0 (requires [`RootSource::Rvim`]).
    pub export_root_at_exit: bool,
    /// Initial working directory, overriding the image config's `working_dir`.
    pub cwd: Option<String>,
    /// Shared volumes mounted over the sandbox's pager session on cold boot (`--volume`).
    pub volume_mounts: Vec<VolumeMountSpec>,
    /// Pager session shared with image blob reads for volume RPC relay and extent I/O.
    pub volume_pager: Option<Arc<WardenPagerBlobStore>>,
    /// Placement epoch passed to `SharedVolumeMount` when mounting `volume_mounts`.
    pub volume_placement_epoch: PlacementEpoch,
}

impl Default for SandboxFsConfig {
    fn default() -> Self {
        Self {
            stderr_passthrough: false,
            root: RootSource::Empty,
            guest: GuestFsConfig::new(JobId::new(0, 0), "", "", JobTier::OnDemand),
            tty: None,
            gpus: None,
            nic: None,
            arm64_hwcap: 0,
            arm64_hwcap2: 0,
            data_socket: None,
            data_worker_socket: None,
            data_namespace: None,
            data_lease_guardian: None,
            data_lease_safety_margin: None,
            guest_cgroup_dir: None,
            export_root_at_exit: false,
            cwd: None,
            volume_mounts: Vec::new(),
            volume_pager: None,
            volume_placement_epoch: PlacementEpoch(1),
        }
    }
}

pub(crate) const EXPORT_REQUIRES_RVIM_MSG: &str =
    "`export_root_at_exit` requires an RVIM image root";

impl SandboxFsConfig {
    pub(crate) fn validate_export_root(&self) -> Result<(), WardenError> {
        if self.export_root_at_exit && !matches!(self.root, RootSource::Rvim(_)) {
            return Err(WardenError::Cli(EXPORT_REQUIRES_RVIM_MSG.into()));
        }
        Ok(())
    }

    pub fn with_root(root: RootSource) -> Self {
        Self {
            root,
            ..Self::default()
        }
    }

    pub fn for_job(job_id: JobId) -> Self {
        Self {
            guest: GuestFsConfig::new(job_id, "", "", JobTier::OnDemand),
            ..Self::default()
        }
    }

    /// With `tty`, guest fds 0/1/2 are a 24x80 terminal, as with `--tty`.
    pub fn with_tty(self, tty: bool) -> Self {
        Self {
            tty: tty.then(TtySize::default),
            ..self
        }
    }
}

const CONSOLE_KIND: FileKind = FileKind::CONSOLE;
const STDIN: u64 = 0;
const STDOUT: u64 = 1;
const STDERR: u64 = 2;
/// Directories the warden creates on the root (when missing) for its own mounts.
pub const MOUNTPOINTS: [&[u8]; 6] = [b"/dev", b"/proc", b"/sys", b"/tmp", b"/run", b"/run/rvisor"];
/// [`MOUNTPOINTS`] of a sandbox whose root is exported at exit: `/tmp` stays part of the root.
pub const EXPORT_MOUNTPOINTS: [&[u8]; 5] = [b"/dev", b"/proc", b"/sys", b"/run", b"/run/rvisor"];

fn mountpoints(export_root_at_exit: bool) -> &'static [&'static [u8]] {
    if export_root_at_exit {
        &EXPORT_MOUNTPOINTS
    } else {
        &MOUNTPOINTS
    }
}

/// Contents written to `/etc/resolv.conf` when a sandbox attaches a switch NIC
/// (`--nic-socket`). Points guest resolvers at `rvisor-worker-switch`'s DNS
/// proxy (`100.64.0.53` IPv4 / `fd00:7276:2::53` IPv6).
pub const DEFAULT_NIC_RESOLV_CONF: &[u8] = b"nameserver 100.64.0.53\nnameserver fd00:7276:2::53\n";

/// A sandbox's assembled VFS, FD table and root `FsContext`, handed to the run loop
/// through `KernelConfig.vfs` and the init task's [`Self::init_task_files`].
pub struct SandboxFs {
    vfs: Arc<Vfs>,
    fd_table: Arc<FdTable>,
    fs_ctx: Handle<FsContext>,
    stdin_queue: Handle<WaitQueue>,
    stdout_queue: Handle<WaitQueue>,
    stdout_waker: Option<Arc<StdoutWaker>>,
    console_output: Arc<ConsoleOutputPump>,
    extent_root: Option<Arc<ExtentFs>>,
    rvim: Option<Arc<RvimExtentImageSource>>,
    export_root_at_exit: bool,
    tmpfs: Vec<Arc<TmpFs>>,
    processes: Arc<ProcProcessRegistry>,
    guestfs: Arc<GuestFs>,
    tty: Option<TtyConsole>,
    devfs_mount: Handle<Mount>,
    guestfs_mount: Handle<Mount>,
    gpu_file_kind: Option<FileKind>,
    data_file: Option<WardenDataFile>,
    installed_gpus: Option<Arc<InstalledSandboxGpus>>,
    cgroup_controller: Option<Arc<CgroupController>>,
    host_cgroup_bridge: Option<Arc<HostCgroupBridge>>,
    volumes: Option<MountedVolumes>,
    live: bool,
}

impl SandboxFs {
    /// Build the VFS for one sandbox. `content_host` backs `ExtentFs` file pages
    /// (normally the sandbox's `MmManager`, see [`WeakMmHost`]).
    pub fn build(
        thread: &RegisteredThread,
        tasks: &Arc<TaskTables>,
        content_host: Arc<dyn FileContentHost>,
        config: SandboxFsConfig,
    ) -> Result<Self, WardenError> {
        config.validate_export_root()?;
        let image = PreparedImageRoot::new(
            tasks.quiescence(),
            thread,
            Arc::clone(&content_host),
            &config.root,
        )?;
        let (vfs, extent_root) = build_root_vfs(tasks, thread, content_host, image)?;
        let quiescence = Arc::clone(vfs.quiescence());
        let tmpfs_root = if extent_root.is_none() {
            let root = TmpFs::new(
                Arc::clone(&quiescence),
                thread,
                TmpFsConfig {
                    root_mode: 0o755,
                    ..TmpFsConfig::with_limits(None, None)
                },
                Arc::clone(vfs.mem_store()),
            )
            .map_err(fs_err("create tmpfs root"))?;
            vfs.mount_root(thread, root.filesystem(), MountFlags::EMPTY)
                .map_err(fs_err("mount tmpfs root"))?;
            Some(Arc::new(root))
        } else {
            None
        };

        let fs_ctx = vfs
            .create_root_fs_context(thread, 0)
            .map_err(fs_err("create root fs context"))?;
        let processes = Arc::clone(vfs.proc_processes());
        let stdin_queue = tasks.wait_table().create_queue(thread)?;
        let stdout_queue = tasks.wait_table().create_queue(thread)?;
        let stdout_waker = Arc::new(StdoutWaker {
            tasks: Arc::clone(tasks),
            epoll: Arc::clone(vfs.epoll_registry()),
            queue: stdout_queue,
        });
        let console_output = ConsoleOutputPump::new(Arc::downgrade(&stdout_waker));
        let fd_table = FdTable::with_default_limit();
        let guestfs = GuestFs::new(
            Arc::clone(&quiescence),
            thread,
            Arc::clone(vfs.attr_store()),
            config.guest.clone(),
        )
        .map_err(fs_err("create /run/rvisor"))?;
        let mut sandbox = Self {
            vfs,
            fd_table,
            fs_ctx,
            stdin_queue,
            stdout_queue,
            stdout_waker: Some(stdout_waker),
            console_output,
            extent_root,
            rvim: config.root.rvim(),
            export_root_at_exit: config.export_root_at_exit,
            tmpfs: tmpfs_root.into_iter().collect(),
            processes,
            guestfs,
            tty: None,
            devfs_mount: Handle::INVALID,
            guestfs_mount: Handle::INVALID,
            gpu_file_kind: None,
            data_file: None,
            installed_gpus: None,
            cgroup_controller: None,
            host_cgroup_bridge: None,
            volumes: None,
            live: true,
        };

        if let RootSource::HostDir(dir) = &config.root {
            sandbox.populate_from_host_dir(thread, dir)?;
        }
        if let Some(ref gpus) = config.gpus {
            sandbox.install_nvidia_driver_layer(thread, gpus)?;
        }
        sandbox.mount_standard(
            thread,
            tasks,
            config.gpus.as_ref(),
            config.arm64_hwcap,
            config.arm64_hwcap2,
            config.guest_cgroup_dir.as_deref(),
        )?;
        if config.nic.is_some() {
            sandbox.install_resolv_conf(thread)?;
        }
        if config.data_socket.is_some() && config.data_worker_socket.is_some() {
            return Err(WardenError::Cli(
                "`--data-socket` and `--data-worker-socket` are mutually exclusive".into(),
            ));
        }
        let validated_namespace = config
            .data_namespace
            .clone()
            .map(|ns| validate_data_namespace(ns).map_err(WardenError::Cli))
            .transpose()?;
        if validated_namespace.is_some()
            && config.data_socket.is_none()
            && config.data_worker_socket.is_none()
        {
            return Err(WardenError::Cli(
                "`--data-namespace` requires `--data-socket` or `--data-worker-socket`".into(),
            ));
        }

        let data_file = if let Some(ref sock) = config.data_socket {
            let file = match validated_namespace {
                Some(ns) => {
                    let mut scope = DataScope::new(ns);
                    if let Some(guardian) = config.data_lease_guardian.clone() {
                        scope = scope.with_guardian(guardian);
                    }
                    if let Some(margin) = config.data_lease_safety_margin {
                        scope = scope.with_guardian_safety_margin(margin);
                    }
                    DataFile::new_scoped(&sandbox.vfs, sock.clone(), scope)
                }
                None => DataFile::new(&sandbox.vfs, sock.clone()),
            }
            .map_err(|source| WardenError::Io {
                context: "create /run/rvisor/data",
                source,
            })?;
            Some(WardenDataFile::Direct(file))
        } else if let Some(ref worker_sock) = config.data_worker_socket {
            let file = WorkerRelayDataFile::new(
                &sandbox.vfs,
                worker_sock.clone(),
                config.guest.job_id,
                validated_namespace,
            );
            Some(WardenDataFile::WorkerRelay(file))
        } else {
            None
        };
        if let Some(data_file) = data_file {
            sandbox
                .guestfs
                .add_custom_node(
                    &sandbox.vfs,
                    thread,
                    DATA_FILE_NAME,
                    CustomNodeSpec {
                        mode: 0o666,
                        rdev: DATA_FILE_RDEV,
                        kind: DATA_FILE_KIND,
                    },
                    data_file.as_file_ops(),
                )
                .map_err(fs_err("install /run/rvisor/data"))?;
            sandbox.data_file = Some(data_file);
        }
        if !config.volume_mounts.is_empty() {
            let pager = config.volume_pager.ok_or_else(|| {
                WardenError::Volume(
                    "mounting shared volumes requires a connected pager session".into(),
                )
            })?;
            let mounted = MountedVolumes::mount_all(
                &sandbox.vfs,
                thread,
                sandbox.fs_ctx,
                &config.volume_mounts,
                config.guest.job_id,
                config.volume_placement_epoch,
                pager,
            )?;
            sandbox.volumes = Some(mounted);
        }
        match config.tty {
            Some(size) => sandbox.tty = Some(TtyConsole::install(&sandbox, thread, size)?),
            None => sandbox.install_console(thread, tasks, config.stderr_passthrough)?,
        }
        let _ = sandbox.vfs.fs_contexts().set_umask(sandbox.fs_ctx, 0o022);
        Ok(sandbox)
    }

    /// Build a sandbox VFS from a captured `RVFS0001` [`VfsSnapshot`] (plus optional
    /// `console_fds_v2` console state), mounting virtual filesystems
    /// (`/dev`, `/dev/pts`, `/proc`, `/sys`, `/sys/fs/cgroup`, `/run/rvisor`) right
    /// after `/` is mounted and before `/dev/shm`, `/tmp`, `CharDev`, and `FsContext`s
    /// are restored.
    #[allow(clippy::too_many_arguments)]
    pub fn build_from_vfs_snapshot(
        thread: &RegisteredThread,
        tasks: &Arc<TaskTables>,
        content_host: Arc<dyn FileContentHost>,
        config: SandboxFsConfig,
        vfs_snapshot: &VfsSnapshot,
        init_fs_ctx_id: u32,
        init_fd_table_id: u32,
        console_fds: Option<&ConsoleFdSnapshot>,
    ) -> Result<(Self, RestoredVfsState), WardenError> {
        let image = PreparedImageRoot::new(
            tasks.quiescence(),
            thread,
            Arc::clone(&content_host),
            &config.root,
        )?;
        Self::restore_with_image_root(
            thread,
            tasks,
            content_host,
            image,
            config,
            vfs_snapshot,
            init_fs_ctx_id,
            init_fd_table_id,
            console_fds,
            |_| {},
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn restore_with_image_root(
        thread: &RegisteredThread,
        tasks: &Arc<TaskTables>,
        content_host: Arc<dyn FileContentHost>,
        image: Option<PreparedImageRoot>,
        config: SandboxFsConfig,
        vfs_snapshot: &VfsSnapshot,
        init_fs_ctx_id: u32,
        init_fd_table_id: u32,
        console_fds: Option<&ConsoleFdSnapshot>,
        pre_restore_ops: impl FnOnce(&Arc<Vfs>),
    ) -> Result<(Self, RestoredVfsState), WardenError> {
        config.validate_export_root()?;
        if !config.volume_mounts.is_empty() && config.volume_pager.is_none() {
            return Err(WardenError::Volume(
                "--volume requires --pager-socket".into(),
            ));
        }
        if config.data_socket.is_some() && config.data_worker_socket.is_some() {
            return Err(WardenError::Cli(
                "`--data-socket` and `--data-worker-socket` are mutually exclusive".into(),
            ));
        }
        let validated_namespace = config
            .data_namespace
            .clone()
            .map(|ns| validate_data_namespace(ns).map_err(WardenError::Cli))
            .transpose()?;
        if validated_namespace.is_some()
            && config.data_socket.is_none()
            && config.data_worker_socket.is_none()
        {
            return Err(WardenError::Cli(
                "`--data-namespace` requires `--data-socket` or `--data-worker-socket`".into(),
            ));
        }

        let console_tty = console_fds
            .map(|c| c.console_tty)
            .unwrap_or(ConsoleTtyState::None);
        let external_masters: &[u64] = match &console_tty {
            ConsoleTtyState::Live(pty_id) => core::slice::from_ref(pty_id),
            ConsoleTtyState::None | ConsoleTtyState::Closed => &[],
        };
        vfs_snapshot
            .validate_external_master_ptys(external_masters)
            .map_err(|err| {
                WardenError::Snapshot(SnapshotError::InvalidManifest(format!(
                    "console/VFS PTY master mismatch: {err}"
                )))
            })?;

        let (vfs, extent_root) = build_root_vfs(tasks, thread, content_host, image)?;
        let quiescence = Arc::clone(vfs.quiescence());
        let processes = Arc::clone(vfs.proc_processes());
        let stdin_queue = tasks.wait_table().create_queue(thread)?;
        let stdout_queue = tasks.wait_table().create_queue(thread)?;
        let stdout_waker = Arc::new(StdoutWaker {
            tasks: Arc::clone(tasks),
            epoll: Arc::clone(vfs.epoll_registry()),
            queue: stdout_queue,
        });
        let console_output = ConsoleOutputPump::new(Arc::downgrade(&stdout_waker));
        let guestfs = GuestFs::new(
            Arc::clone(&quiescence),
            thread,
            Arc::clone(vfs.attr_store()),
            config.guest.clone(),
        )
        .map_err(fs_err("create /run/rvisor"))?;

        // Register console ops before restoring FDs.
        let waker = Arc::new(StdinWaker {
            tasks: Arc::clone(tasks),
            epoll: Arc::clone(vfs.epoll_registry()),
            queue: stdin_queue,
            subscribed: AtomicBool::new(false),
        });
        vfs.register_file_ops(
            CONSOLE_KIND,
            Arc::new(ConsoleOps {
                waker,
                stdout_queue,
                output: Arc::clone(&console_output),
                stderr_passthrough: config.stderr_passthrough,
            }),
        );
        pre_restore_ops(&vfs);

        let mut devfs_mount = Handle::INVALID;
        let mut guestfs_mount = Handle::INVALID;
        let mut gpu_file_kind = None;
        let mut mount_err: Option<WardenError> = None;
        let mut vol_mount_err: Option<WardenError> = None;
        let mut installed_gpus_out: Option<Arc<InstalledSandboxGpus>> = None;
        let mut cgroup_controller_out: Option<Arc<CgroupController>> = None;
        let mut host_cgroup_bridge_out: Option<Arc<HostCgroupBridge>> = None;
        let mut volumes_out: Option<MountedVolumes> = None;

        let restored = match vfs_snapshot.restore_with_mount_hooks(
            &vfs,
            thread,
            |vfs, thread| {
                let root_ctx = vfs.create_root_fs_context(thread, 0)?;
                let res = (|| -> Result<(), WardenError> {
                    for dir in mountpoints(config.export_root_at_exit) {
                        match vfs.mkdir(thread, root_ctx, dir, 0o755) {
                            Ok(()) | Err(Errno::EEXIST) => {}
                            Err(errno) => {
                                return Err(fs_error(format!("mkdir {}", show(dir)), errno));
                            }
                        }
                    }
                    let devfs = DevFs::new(Arc::clone(&quiescence), thread)
                        .map_err(fs_err("create devfs"))?;
                    let dev = devfs.filesystem();
                    dev.create_entry(
                        thread,
                        dev.root_dentry(),
                        b"shm",
                        &CreateInodeSpec::directory(0o1777),
                        false,
                    )
                    .map_err(fs_err("create /dev/shm"))?;
                    if let Some(ref gpus) = config.gpus {
                        #[cfg(target_os = "linux")]
                        let registry = BackingRegistry::global();
                        let device_registry = Arc::new(BackingDeviceRegistry {
                            #[cfg(target_os = "linux")]
                            registry: Arc::clone(&registry),
                        });
                        let installed = gpus
                            .install_mappable(vfs, thread, &dev, device_registry)
                            .map_err(WardenError::Gpu)?;
                        #[cfg(target_os = "linux")]
                        if let Some(proxy) = installed.nvidia_proxy() {
                            let resolver_registry = Arc::clone(&registry);
                            proxy.passthrough().broker().set_region_resolver(Arc::new(
                                move |region| resolve_backing_region(&resolver_registry, region),
                            ));
                        }
                        gpu_file_kind = Some(match gpus.devices {
                            SandboxDevices::Nvidia { .. } => FileKind::GPU_NVIDIA,
                            SandboxDevices::Dxg { .. } => FileKind::GPU_DXG,
                        });
                        installed_gpus_out = Some(Arc::new(installed));
                    }
                    devfs_mount = vfs
                        .mount_at(thread, root_ctx, b"/dev", dev, MountFlags::RDONLY)
                        .map_err(fs_err("mount /dev"))?;
                    let devpts = DevPtsFs::new(Arc::clone(&quiescence), thread, vfs.pty_registry())
                        .map_err(fs_err("create devpts"))?;
                    vfs.mount_at(
                        thread,
                        root_ctx,
                        b"/dev/pts",
                        devpts.filesystem(),
                        MountFlags::EMPTY,
                    )
                    .map_err(fs_err("mount /dev/pts"))?;
                    let procfs = vfs
                        .mount_procfs(
                            thread,
                            root_ctx,
                            b"/proc",
                            ProcFsConfig {
                                arm64_hwcap: config.arm64_hwcap,
                                arm64_hwcap2: config.arm64_hwcap2,
                                process_provider: Some(Arc::clone(&processes) as _),
                                ..ProcFsConfig::default()
                            },
                        )
                        .map_err(fs_err("mount /proc"))?;
                    // Mountpoints for the network's `/proc/net` and `/proc/sys/net`; ProcFs
                    // refuses mkdir, and `/proc/sys` may already exist for `/proc/sys/fs/nr_open`.
                    let proc = procfs.filesystem();
                    let dir = CreateInodeSpec::directory(0o555);
                    let (sys, pinned_sys) =
                        match proc.create_entry(thread, proc.root_dentry(), b"sys", &dir, false) {
                            Ok((d, _)) => (d, false),
                            Err(Errno::EEXIST) => (
                                proc.lookup_child_pinned(thread, proc.root_dentry(), b"sys")
                                    .map_err(fs_err("lookup /proc/sys"))?,
                                true,
                            ),
                            Err(e) => return Err(fs_err("create /proc/sys")(e)),
                        };
                    let net_res = proc
                        .create_entry(thread, proc.root_dentry(), b"net", &dir, false)
                        .and_then(|_| proc.create_entry(thread, sys, b"net", &dir, false));
                    if pinned_sys {
                        proc.unpin_dentry(thread, sys);
                    }
                    net_res.map_err(fs_err("create /proc/net"))?;
                    vfs.mount_sysfs(thread, root_ctx, b"/sys", SysFsConfig::default())
                        .map_err(fs_err("mount /sys"))?;
                    let host_cgroup_seed = match config.guest_cgroup_dir.as_deref() {
                        Some(dir) => Some((dir.to_path_buf(), HostCgroupSnapshot::read_from(dir)?)),
                        None => None,
                    };
                    let cgroup_cfg = match &host_cgroup_seed {
                        Some((_, snapshot)) => {
                            cgroup_config_from_host_snapshot(snapshot, Some(Arc::clone(tasks)))
                        }
                        None => CgroupConfig {
                            tasks: Some(Arc::clone(tasks)),
                            ..CgroupConfig::default()
                        },
                    };
                    let cgroupfs = vfs
                        .mount_cgroupfs(thread, root_ctx, b"/sys/fs/cgroup", cgroup_cfg)
                        .map_err(fs_err("mount /sys/fs/cgroup"))?;
                    let cgroup_controller = Arc::clone(cgroupfs.controller());
                    if let Some((dir, snapshot)) = host_cgroup_seed {
                        let mut prev_events = HostMemoryEvents::default();
                        sync_host_snapshot_into_controller(
                            &cgroup_controller,
                            &snapshot,
                            &mut prev_events,
                        );
                        host_cgroup_bridge_out = Some(Arc::new(HostCgroupBridge::new(
                            dir,
                            Arc::clone(&cgroup_controller),
                            prev_events,
                        )));
                    }
                    cgroup_controller_out = Some(cgroup_controller);
                    guestfs_mount = vfs
                        .mount_at(
                            thread,
                            root_ctx,
                            b"/run/rvisor",
                            guestfs.filesystem(),
                            MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
                        )
                        .map_err(fs_err("mount /run/rvisor"))?;
                    Ok(())
                })();
                vfs.unpin_fs_context(thread, root_ctx);
                if let Err(err) = res {
                    mount_err = Some(err);
                    return Err(VfsSnapshotError::Errno(Errno::EIO));
                }
                Ok(())
            },
            |vfs, thread, root_ctx| {
                if !config.volume_mounts.is_empty() {
                    let Some(pager) = config.volume_pager.clone() else {
                        vol_mount_err = Some(WardenError::Volume(
                            "--volume requires --pager-socket".into(),
                        ));
                        return Err(VfsSnapshotError::Errno(Errno::EINVAL));
                    };
                    match MountedVolumes::mount_all(
                        vfs,
                        thread,
                        root_ctx,
                        &config.volume_mounts,
                        config.guest.job_id,
                        config.volume_placement_epoch,
                        pager,
                    ) {
                        Ok(mounted) => volumes_out = Some(mounted),
                        Err(err) => {
                            vol_mount_err = Some(err);
                            return Err(VfsSnapshotError::Errno(Errno::EIO));
                        }
                    }
                }
                Ok(())
            },
        ) {
            Ok(restored) => restored,
            Err(err) => {
                if let Some(vols) = volumes_out.take() {
                    vols.unmount_only(&vfs, thread);
                }
                return Err(mount_err.or(vol_mount_err).unwrap_or_else(|| {
                    WardenError::Snapshot(SnapshotError::InvalidManifest(format!(
                        "RVFS0001 restore failed: {err}"
                    )))
                }));
            }
        };

        let restored = RestoredVfsRollback::new(Arc::clone(&vfs), thread, restored);

        let init_fd_table = restored
            .state()
            .fd_tables
            .get(&init_fd_table_id)
            .cloned()
            .unwrap_or_else(FdTable::with_default_limit);
        let init_fs_ctx = match restored.state().fs_contexts.get(&init_fs_ctx_id).copied() {
            Some(ctx) => vfs
                .fs_contexts()
                .share(thread, ctx)
                .map_err(fs_err("share restored root fs context"))?,
            None => vfs
                .create_root_fs_context(thread, 0)
                .map_err(fs_err("create fallback root fs context"))?,
        };

        let mut sandbox = Self {
            vfs,
            fd_table: init_fd_table,
            fs_ctx: init_fs_ctx,
            stdin_queue,
            stdout_queue,
            stdout_waker: Some(stdout_waker),
            console_output,
            extent_root,
            rvim: config.root.rvim(),
            export_root_at_exit: config.export_root_at_exit,
            tmpfs: Vec::new(),
            processes,
            guestfs,
            tty: None,
            devfs_mount,
            guestfs_mount,
            gpu_file_kind,
            data_file: None,
            installed_gpus: installed_gpus_out,
            cgroup_controller: cgroup_controller_out,
            host_cgroup_bridge: host_cgroup_bridge_out,
            volumes: volumes_out,
            live: true,
        };
        // Rebind after `sandbox` so any early error drops `restored` first (closing
        // all restored FdTables and releasing builder FsContext pins) before
        // `SandboxFs::drop` tears down mounts, volumes, and `extent_root`.
        let restored = restored;

        // Re-install saved console FDs into the restored FdTables at their exact original numbers,
        // preserving `dup()` sharing via `desc_id`.
        if let Some(cfds) = console_fds {
            let mut created_descs: HashMap<u32, Handle<FileDescription>> = HashMap::new();
            for entry in &cfds.entries {
                let Some(ft) = restored.state().fd_tables.get(&entry.table_id) else {
                    continue;
                };
                let saved_limit = ft.nofile_limit();
                let _ = ft.set_nofile_limit(rvisor_kernel_fs::MAX_FD_LIMIT);
                let fh = if let Some(&existing) = created_descs.get(&entry.desc_id) {
                    let ok = {
                        let pin = thread.pin();
                        sandbox.vfs.file_table().try_pin_external(&pin, existing)
                    };
                    if !ok {
                        let _ = ft.set_nofile_limit(saved_limit);
                        return Err(WardenError::Snapshot(SnapshotError::InvalidManifest(
                            format!("failed to pin duplicated console fd {}", entry.fd),
                        )));
                    }
                    existing
                } else {
                    let spec = FileDescSpec {
                        kind: CONSOLE_KIND,
                        flags: OpenFlags::from_bits(entry.status_flags),
                        mount: Handle::INVALID,
                        dentry: Handle::INVALID,
                        inode: Handle::INVALID,
                        backend_id: entry.stream,
                        backend_aux: 0,
                    };
                    let h = sandbox
                        .vfs
                        .file_table()
                        .alloc(thread, spec)
                        .map_err(fs_err("restore console fd"))?;
                    created_descs.insert(entry.desc_id, h);
                    h
                };
                match ft.install_at(entry.fd, fh, entry.cloexec) {
                    Ok(replaced) => {
                        if let Some(prev) = replaced {
                            sandbox.vfs.unpin_file(thread, PinnedFile(prev));
                        }
                    }
                    Err(errno) => {
                        sandbox.vfs.unpin_file(thread, PinnedFile(fh));
                        let _ = ft.set_nofile_limit(saved_limit);
                        return Err(WardenError::Snapshot(SnapshotError::InvalidManifest(
                            format!(
                                "failed to install restored console fd {}: {errno:?}",
                                entry.fd
                            ),
                        )));
                    }
                }
                let _ = ft.set_nofile_limit(saved_limit);
            }
        }

        // Rebuild `TtyConsole` solely from the manifest's console state (ignoring
        // any disagreeing `config.tty` on the restore request).
        let restored_tty = match console_tty {
            ConsoleTtyState::None => None,
            ConsoleTtyState::Live(pty_id) => {
                Some(TtyConsole::restore(&sandbox.vfs, thread, pty_id)?)
            }
            ConsoleTtyState::Closed => Some(TtyConsole::restore_closed()),
        };
        sandbox.tty = restored_tty;

        let data_file = if let Some(ref sock) = config.data_socket {
            let file = match validated_namespace {
                Some(ns) => {
                    let mut scope = DataScope::new(ns);
                    if let Some(guardian) = config.data_lease_guardian.clone() {
                        scope = scope.with_guardian(guardian);
                    }
                    if let Some(margin) = config.data_lease_safety_margin {
                        scope = scope.with_guardian_safety_margin(margin);
                    }
                    DataFile::new_scoped(&sandbox.vfs, sock.clone(), scope)
                }
                None => DataFile::new(&sandbox.vfs, sock.clone()),
            }
            .map_err(|source| WardenError::Io {
                context: "create /run/rvisor/data",
                source,
            })?;
            Some(WardenDataFile::Direct(file))
        } else if let Some(ref worker_sock) = config.data_worker_socket {
            let file = WorkerRelayDataFile::new(
                &sandbox.vfs,
                worker_sock.clone(),
                config.guest.job_id,
                validated_namespace,
            );
            Some(WardenDataFile::WorkerRelay(file))
        } else {
            None
        };
        if let Some(data_file) = data_file {
            sandbox
                .guestfs
                .add_custom_node(
                    &sandbox.vfs,
                    thread,
                    DATA_FILE_NAME,
                    CustomNodeSpec {
                        mode: 0o666,
                        rdev: DATA_FILE_RDEV,
                        kind: DATA_FILE_KIND,
                    },
                    data_file.as_file_ops(),
                )
                .map_err(fs_err("install /run/rvisor/data"))?;
            sandbox.data_file = Some(data_file);
        }

        if config.nic.is_some() {
            sandbox.install_resolv_conf(thread)?;
        }

        Ok((sandbox, restored.disarm()))
    }

    fn mount_standard(
        &mut self,
        thread: &RegisteredThread,
        tasks: &Arc<TaskTables>,
        gpus: Option<&SandboxGpus>,
        arm64_hwcap: u64,
        arm64_hwcap2: u64,
        guest_cgroup_dir: Option<&Path>,
    ) -> Result<(), WardenError> {
        let vfs = &self.vfs;
        let ctx = self.fs_ctx;
        let quiescence = Arc::clone(vfs.quiescence());
        for dir in mountpoints(self.export_root_at_exit) {
            match vfs.mkdir(thread, ctx, dir, 0o755) {
                Ok(()) | Err(Errno::EEXIST) => {}
                Err(errno) => return Err(fs_error(format!("mkdir {}", show(dir)), errno)),
            }
        }

        let devfs = DevFs::new(Arc::clone(&quiescence), thread).map_err(fs_err("create devfs"))?;
        let dev = devfs.filesystem();
        dev.create_entry(
            thread,
            dev.root_dentry(),
            b"shm",
            &CreateInodeSpec::directory(0o1777),
            false,
        )
        .map_err(fs_err("create /dev/shm"))?;
        if let Some(gpus) = gpus {
            #[cfg(target_os = "linux")]
            let registry = BackingRegistry::global();
            let device_registry = Arc::new(BackingDeviceRegistry {
                #[cfg(target_os = "linux")]
                registry: Arc::clone(&registry),
            });
            let installed = gpus
                .install_mappable(vfs, thread, &dev, device_registry)
                .map_err(WardenError::Gpu)?;
            #[cfg(target_os = "linux")]
            if let Some(proxy) = installed.nvidia_proxy() {
                let resolver_registry = Arc::clone(&registry);
                proxy
                    .passthrough()
                    .broker()
                    .set_region_resolver(Arc::new(move |region| {
                        resolve_backing_region(&resolver_registry, region)
                    }));
            }
            self.gpu_file_kind = Some(match gpus.devices {
                SandboxDevices::Nvidia { .. } => FileKind::GPU_NVIDIA,
                SandboxDevices::Dxg { .. } => FileKind::GPU_DXG,
            });
            self.installed_gpus = Some(Arc::new(installed));
        }
        self.devfs_mount = vfs
            .mount_at(thread, ctx, b"/dev", dev, MountFlags::RDONLY)
            .map_err(fs_err("mount /dev"))?;
        let devpts = DevPtsFs::new(Arc::clone(&quiescence), thread, vfs.pty_registry())
            .map_err(fs_err("create devpts"))?;
        vfs.mount_at(
            thread,
            ctx,
            b"/dev/pts",
            devpts.filesystem(),
            MountFlags::EMPTY,
        )
        .map_err(fs_err("mount /dev/pts"))?;
        let shm = vfs
            .mount_tmpfs(thread, ctx, b"/dev/shm", TmpFsConfig::default())
            .map_err(fs_err("mount /dev/shm"))?;

        let procfs = vfs
            .mount_procfs(
                thread,
                ctx,
                b"/proc",
                ProcFsConfig {
                    arm64_hwcap,
                    arm64_hwcap2,
                    process_provider: Some(Arc::clone(&self.processes) as _),
                    ..ProcFsConfig::default()
                },
            )
            .map_err(fs_err("mount /proc"))?;
        // Mountpoints for the network's `/proc/net` and `/proc/sys/net`; ProcFs refuses mkdir.
        let proc = procfs.filesystem();
        let dir = CreateInodeSpec::directory(0o555);
        let (sys, pinned_sys) =
            match proc.create_entry(thread, proc.root_dentry(), b"sys", &dir, false) {
                Ok((d, _)) => (d, false),
                Err(Errno::EEXIST) => (
                    proc.lookup_child_pinned(thread, proc.root_dentry(), b"sys")
                        .map_err(fs_err("lookup /proc/sys"))?,
                    true,
                ),
                Err(e) => return Err(fs_err("create /proc/sys")(e)),
            };
        let net_res = proc
            .create_entry(thread, proc.root_dentry(), b"net", &dir, false)
            .and_then(|_| proc.create_entry(thread, sys, b"net", &dir, false));
        if pinned_sys {
            proc.unpin_dentry(thread, sys);
        }
        net_res.map_err(fs_err("create /proc/net"))?;
        vfs.mount_sysfs(thread, ctx, b"/sys", SysFsConfig::default())
            .map_err(fs_err("mount /sys"))?;
        let host_cgroup_seed = match guest_cgroup_dir {
            Some(dir) => Some((dir.to_path_buf(), HostCgroupSnapshot::read_from(dir)?)),
            None => None,
        };
        let cgroup_cfg = match &host_cgroup_seed {
            Some((_, snapshot)) => {
                cgroup_config_from_host_snapshot(snapshot, Some(Arc::clone(tasks)))
            }
            None => CgroupConfig {
                tasks: Some(Arc::clone(tasks)),
                ..CgroupConfig::default()
            },
        };
        let cgroupfs = vfs
            .mount_cgroupfs(thread, ctx, b"/sys/fs/cgroup", cgroup_cfg)
            .map_err(fs_err("mount /sys/fs/cgroup"))?;
        let cgroup_controller = Arc::clone(cgroupfs.controller());
        if let Some((dir, snapshot)) = host_cgroup_seed {
            let mut prev_events = HostMemoryEvents::default();
            sync_host_snapshot_into_controller(&cgroup_controller, &snapshot, &mut prev_events);
            self.host_cgroup_bridge = Some(Arc::new(HostCgroupBridge::new(
                dir,
                Arc::clone(&cgroup_controller),
                prev_events,
            )));
        }
        self.cgroup_controller = Some(cgroup_controller);
        self.tmpfs.push(Arc::new(shm));
        if !self.export_root_at_exit {
            let tmp = vfs
                .mount_tmpfs(thread, ctx, b"/tmp", TmpFsConfig::default())
                .map_err(fs_err("mount /tmp"))?;
            self.tmpfs.push(Arc::new(tmp));
        }
        self.guestfs_mount = vfs
            .mount_at(
                thread,
                ctx,
                b"/run/rvisor",
                self.guestfs.filesystem(),
                MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
            )
            .map_err(fs_err("mount /run/rvisor"))?;
        Ok(())
    }

    fn install_nvidia_driver_layer(
        &self,
        thread: &RegisteredThread,
        gpus: &SandboxGpus,
    ) -> Result<(), WardenError> {
        let Some(manifest) = gpus.validate_driver_layer().map_err(WardenError::Gpu)? else {
            return Ok(());
        };
        for entry in &manifest.entries {
            let guest_path = os_bytes(entry.guest_path.as_os_str());
            if let Some(slash) = guest_path.iter().rposition(|&b| b == b'/')
                && slash > 0
            {
                self.mkdir_p_checked(thread, &guest_path[..slash])?;
            }
            match self.vfs.unlink(thread, self.fs_ctx, &guest_path) {
                Ok(()) | Err(Errno::ENOENT) => {}
                Err(errno) => {
                    return Err(fs_error(format!("unlink {}", show(&guest_path)), errno));
                }
            }
            let data = fs::read(&entry.host_path).map_err(|source| WardenError::Io {
                context: "failed to read --nvidia-driver-layer file",
                source,
            })?;
            let mode = if entry.executable { 0o555 } else { 0o444 };
            self.write_file(thread, &guest_path, mode | 0o200, &data)
                .map_err(|e| fs_error(format!("write {}", show(&guest_path)), e))?;
            self.vfs
                .chmod(thread, self.fs_ctx, &guest_path, mode)
                .map_err(|e| fs_error(format!("chmod {}", show(&guest_path)), e))?;

            for sym in &entry.symlinks {
                let sym_path = os_bytes(sym.guest_path.as_os_str());
                if let Some(slash) = sym_path.iter().rposition(|&b| b == b'/')
                    && slash > 0
                {
                    self.mkdir_p_checked(thread, &sym_path[..slash])?;
                }
                match self.vfs.unlink(thread, self.fs_ctx, &sym_path) {
                    Ok(()) | Err(Errno::ENOENT) => {}
                    Err(errno) => {
                        return Err(fs_error(format!("unlink {}", show(&sym_path)), errno));
                    }
                }
                self.vfs
                    .symlink(thread, self.fs_ctx, sym.target.as_bytes(), &sym_path)
                    .map_err(|e| fs_error(format!("symlink {}", show(&sym_path)), e))?;
            }
        }
        Ok(())
    }

    fn install_resolv_conf(&self, thread: &RegisteredThread) -> Result<(), WardenError> {
        match self.vfs.mkdir(thread, self.fs_ctx, b"/etc", 0o755) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(errno) => return Err(fs_error("mkdir /etc".to_owned(), errno)),
        }
        // Unlink any pre-existing regular file or symlink (e.g. a stock Ubuntu
        // dangling symlink to `/run/systemd/resolve/stub-resolv.conf`) so we
        // replace `/etc/resolv.conf` instead of following a symlink target.
        match self.vfs.unlink(thread, self.fs_ctx, b"/etc/resolv.conf") {
            Ok(()) | Err(Errno::ENOENT) => {}
            Err(errno) => return Err(fs_error("unlink /etc/resolv.conf".to_owned(), errno)),
        }
        self.write_file(thread, b"/etc/resolv.conf", 0o644, DEFAULT_NIC_RESOLV_CONF)
            .map_err(fs_err("write /etc/resolv.conf"))?;
        Ok(())
    }

    fn install_console(
        &mut self,
        thread: &RegisteredThread,
        tasks: &Arc<TaskTables>,
        stderr_passthrough: bool,
    ) -> Result<(), WardenError> {
        let waker = Arc::new(StdinWaker {
            tasks: Arc::clone(tasks),
            epoll: Arc::clone(self.vfs.epoll_registry()),
            queue: self.stdin_queue,
            subscribed: AtomicBool::new(false),
        });
        let ops = ConsoleOps {
            waker,
            stdout_queue: self.stdout_queue,
            output: Arc::clone(&self.console_output),
            stderr_passthrough,
        };
        self.vfs.register_file_ops(CONSOLE_KIND, Arc::new(ops));
        for (stream, flags) in [
            (STDIN, OpenFlags::RDONLY),
            (STDOUT, OpenFlags::WRONLY),
            (STDERR, OpenFlags::WRONLY),
        ] {
            let fd = self
                .vfs
                .create_anon_fd(thread, &self.fd_table, CONSOLE_KIND, flags, stream, 0)
                .map_err(fs_err("install console fd"))?;
            debug_assert_eq!(u64::from(fd), stream);
        }
        Ok(())
    }

    fn populate_from_host_dir(
        &mut self,
        thread: &RegisteredThread,
        dir: &Path,
    ) -> Result<(), WardenError> {
        let io_err = |source| WardenError::Io {
            context: "failed to read --rootfs directory",
            source,
        };
        let root_owner = file_owner(&fs::metadata(dir).map_err(io_err)?);
        let mut chmods = Vec::new();
        let mut chowns = Vec::new();
        let mut times = Vec::new();
        let mut skipped = Vec::new();
        let mut stack = vec![(dir.to_path_buf(), b"/".to_vec())];
        while let Some((host_dir, guest_dir)) = stack.pop() {
            for entry in fs::read_dir(&host_dir).map_err(io_err)? {
                let entry = entry.map_err(io_err)?;
                let meta = entry.path().symlink_metadata().map_err(io_err)?;
                let mut guest = guest_dir.clone();
                if guest.len() > 1 {
                    guest.push(b'/');
                }
                guest.extend_from_slice(&os_bytes(&entry.file_name()));
                let mode = file_mode(&meta);
                let kind = meta.file_type();
                if !(kind.is_dir() || kind.is_symlink() || kind.is_file()) {
                    skipped.push(guest);
                    continue;
                }
                times.push((guest.clone(), mtime_ns(&meta)));
                let owner = guest_owner(file_owner(&meta), root_owner);
                if owner != (0, 0) {
                    chowns.push((guest.clone(), owner));
                    if !kind.is_symlink() {
                        chmods.push((guest.clone(), mode));
                    }
                }
                if kind.is_dir() {
                    self.vfs
                        .mkdir(thread, self.fs_ctx, &guest, mode | 0o700)
                        .map_err(|e| fs_error(format!("mkdir {}", show(&guest)), e))?;
                    if mode | 0o700 != mode {
                        chmods.push((guest.clone(), mode));
                    }
                    stack.push((entry.path(), guest));
                } else if kind.is_symlink() {
                    let target = fs::read_link(entry.path()).map_err(io_err)?;
                    self.vfs
                        .symlink(thread, self.fs_ctx, &os_bytes(target.as_os_str()), &guest)
                        .map_err(|e| fs_error(format!("symlink {}", show(&guest)), e))?;
                } else if kind.is_file() {
                    let data = fs::read(entry.path()).map_err(io_err)?;
                    self.write_file(thread, &guest, mode | 0o200, &data)
                        .map_err(|e| fs_error(format!("write {}", show(&guest)), e))?;
                    if mode | 0o200 != mode {
                        chmods.push((guest, mode));
                    }
                }
            }
        }
        if let Some(first) = skipped.first() {
            eprintln!(
                "rvisor-warden: --rootfs: left out {} special file(s) (no mknod in the sandbox), first {}",
                skipped.len(),
                show(first)
            );
        }
        for (guest, (uid, gid)) in &chowns {
            self.vfs
                .chown(thread, self.fs_ctx, guest, Some(*uid), Some(*gid), false)
                .map_err(|e| fs_error(format!("chown {}", show(guest)), e))?;
        }
        for (guest, mode) in chmods.iter().rev() {
            self.vfs
                .chmod(thread, self.fs_ctx, guest, *mode)
                .map_err(|e| fs_error(format!("chmod {}", show(guest)), e))?;
        }
        for (guest, mtime) in times.iter().rev() {
            let at = UtimeSpec::Set(*mtime);
            self.vfs
                .utimens(thread, self.fs_ctx, guest, at, at, false)
                .map_err(|e| fs_error(format!("utimens {}", show(guest)), e))?;
        }
        Ok(())
    }

    fn write_file(
        &self,
        thread: &RegisteredThread,
        path: &[u8],
        mode: u32,
        data: &[u8],
    ) -> Result<(), Errno> {
        let fds = FdTable::new(4);
        let fd = self.vfs.open(
            thread,
            self.fs_ctx,
            &fds,
            path,
            OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
            mode,
        )?;
        let mut written = 0;
        let res = loop {
            if written == data.len() {
                break Ok(());
            }
            match self.vfs.write(thread, &fds, fd, &data[written..]) {
                Ok(0) => break Err(Errno::EIO),
                Ok(n) => written += n,
                Err(e) => break Err(e),
            }
        };
        let _ = self.vfs.close(thread, &fds, fd);
        res
    }

    /// Reconcile the boot image with the root: an empty `boot.elf_bytes` means
    /// "the launcher loads `execfn` from the root"; otherwise the ELF is copied into
    /// the root at `execfn` (best effort, so `/proc/self/exe`-style re-reads find it).
    pub fn prepare_boot(
        &self,
        thread: &RegisteredThread,
        boot: &mut ResolvedColdBoot,
    ) -> Result<(), WardenError> {
        let path = absolute(&boot.execfn);
        if boot.elf_bytes.is_empty() {
            boot.execfn = path;
            return Ok(());
        }
        if let Some(slash) = path.iter().rposition(|&b| b == b'/')
            && slash > 0
        {
            self.mkdir_p(thread, &path[..slash]);
        }
        let _ = self.write_file(thread, &path, 0o755, &boot.elf_bytes);
        Ok(())
    }

    fn mkdir_p(&self, thread: &RegisteredThread, dir: &[u8]) {
        for (i, &b) in dir.iter().enumerate().skip(1) {
            if b == b'/' {
                let _ = self.vfs.mkdir(thread, self.fs_ctx, &dir[..i], 0o755);
            }
        }
        let _ = self.vfs.mkdir(thread, self.fs_ctx, dir, 0o755);
    }

    fn mkdir_p_checked(&self, thread: &RegisteredThread, dir: &[u8]) -> Result<(), WardenError> {
        for (i, &b) in dir.iter().enumerate().skip(1) {
            if b == b'/' {
                match self.vfs.mkdir(thread, self.fs_ctx, &dir[..i], 0o755) {
                    Ok(()) | Err(Errno::EEXIST) => {}
                    Err(errno) => {
                        return Err(fs_error(format!("mkdir {}", show(&dir[..i])), errno));
                    }
                }
            }
        }
        match self.vfs.mkdir(thread, self.fs_ctx, dir, 0o755) {
            Ok(()) | Err(Errno::EEXIST) => Ok(()),
            Err(errno) => Err(fs_error(format!("mkdir {}", show(dir)), errno)),
        }
    }

    /// Publish the init process under `/proc/<tgid>/{comm,cmdline,exe,fd,limits,auxv}`.
    pub fn register_init_process(&self, tgid: u32, boot: Option<&ResolvedColdBoot>, auxv: Vec<u8>) {
        let mut info = ProcProcessInfo {
            fd_table: Some(Arc::clone(&self.fd_table)),
            auxv,
            ..ProcProcessInfo::default()
        };
        if let Some(tg) = self.vfs.tasks().find_thread_group_by_pid(tgid)
            && let Ok(limits) = self.vfs.tasks().all_rlimits(tg)
        {
            info.limits = ProcLimits::from_rlimits(&limits);
        }
        if let Some(boot) = boot {
            let exe = String::from_utf8_lossy(&absolute(&boot.execfn)).into_owned();
            info.comm = exe
                .rsplit('/')
                .next()
                .unwrap_or("")
                .chars()
                .take(15)
                .collect();
            info.cmdline = boot
                .argv
                .iter()
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect();
            info.exe = Some(exe);
        }
        self.processes.upsert(tgid, info);
        if let Some(tty) = &self.tty {
            tty.attach_init(&self.vfs, tgid);
        }
    }

    /// Publish restored process metadata under `/proc/<tgid>/{comm,cmdline,exe,fd,limits,auxv}`
    /// for every live thread group restored from a snapshot manifest.
    pub fn register_restored_processes(
        &self,
        init_tgid: u32,
        live_tgs: &[(u32, Handle<ThreadGroup>)],
        proc_meta: Option<&ProcMetaSnapshot>,
    ) {
        let meta_map: HashMap<u32, &SavedProcMeta> = proc_meta
            .map(|pm| pm.entries.iter().map(|e| (e.tgid, e)).collect())
            .unwrap_or_default();
        let tasks = self.vfs.tasks();
        for &(tgid, tg) in live_tgs {
            let mut info = ProcProcessInfo {
                fd_table: (tgid == init_tgid).then(|| Arc::clone(&self.fd_table)),
                ..ProcProcessInfo::default()
            };
            if let Ok(limits) = tasks.all_rlimits(tg) {
                info.limits = ProcLimits::from_rlimits(&limits);
            }
            if let Some(saved) = meta_map.get(&tgid) {
                info.comm = saved.comm.clone();
                info.cmdline = saved.cmdline.clone();
                info.exe = saved.exe.clone();
                info.auxv = saved.auxv.clone();
            }
            if let Some(leader) = tasks.find_task_by_tid(tgid) {
                let raw = tasks.comm(leader);
                let len = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                if len > 0 {
                    info.comm = String::from_utf8_lossy(&raw[..len]).into_owned();
                }
            }
            self.processes.upsert(tgid, info);
        }
        if let Some(tty) = &self.tty {
            tty.attach_restored();
        }
    }

    /// Resizes the sandbox's terminal, when it has one.
    pub fn tty_handle(&self) -> Option<TtyHandle> {
        self.tty.as_ref().map(TtyConsole::handle)
    }

    pub(crate) fn console_output(&self) -> Arc<ConsoleOutputPump> {
        Arc::clone(&self.console_output)
    }

    /// The init task's FD table and a pin on the root `FsContext`; the task
    /// releases its own references when it exits.
    pub fn init_task_files(
        &self,
        thread: &RegisteredThread,
    ) -> (Arc<FdTable>, Option<Handle<FsContext>>) {
        let fs_ctx = self.vfs.fs_contexts().share(thread, self.fs_ctx).ok();
        (Arc::clone(&self.fd_table), fs_ctx)
    }

    pub fn vfs(&self) -> &Arc<Vfs> {
        &self.vfs
    }

    pub fn fd_table(&self) -> &Arc<FdTable> {
        &self.fd_table
    }

    pub fn fs_ctx(&self) -> Handle<FsContext> {
        self.fs_ctx
    }

    /// Set the root `FsContext`'s working directory (an image's `working_dir`).
    pub fn chdir(&self, thread: &RegisteredThread, dir: &[u8]) -> Result<(), WardenError> {
        self.vfs
            .chdir(thread, self.fs_ctx, dir)
            .map_err(|e| fs_error(format!("chdir {}", show(dir)), e))
    }

    /// The `ExtentFs` root for [`RootSource::Image`]; its overlay holds the guest's copy-ups.
    pub fn extent_root(&self) -> Option<&ExtentFs> {
        self.extent_root.as_deref()
    }

    pub(crate) fn rvim(&self) -> Option<&RvimExtentImageSource> {
        self.rvim.as_deref()
    }

    pub(crate) fn export_root_at_exit(&self) -> bool {
        self.export_root_at_exit
    }

    /// Snapshot guard + live VFS/guestfs/proc capture handle for this sandbox.
    pub fn snapshot_guard(&self) -> FsSnapshotGuard {
        let base_fds = if self.guestfs_mount.is_valid() {
            let thread = self.vfs.quiescence().register();
            let pin = thread.pin();
            fd_state(&self.fd_table)
                .into_iter()
                .filter(|&(_, file, _)| {
                    self.vfs
                        .file_table()
                        .meta_lockfree(&pin, file)
                        .is_none_or(|m| m.mount != self.guestfs_mount)
                })
                .collect()
        } else {
            fd_state(&self.fd_table)
        };
        FsSnapshotGuard {
            tty: self.tty.is_some(),
            tty_pty_id: self.tty.as_ref().and_then(TtyConsole::pty_id),
            tty_quiesce: self.tty.as_ref().map(TtyConsole::snapshot_quiesce),
            has_volumes: self.volumes.is_some(),
            volumes: self.volumes.as_ref().map(|v| Arc::downgrade(&v.shared())),
            root_is_tmpfs: self.extent_root.is_none(),
            image: self
                .extent_root
                .as_ref()
                .zip(self.rvim.as_ref())
                .map(|(fs, src)| (Arc::downgrade(fs), Arc::clone(src))),
            vfs: Arc::downgrade(&self.vfs),
            fs_ctx: self.fs_ctx,
            base_ctx: self.vfs.fs_contexts().snapshot(self.fs_ctx).ok(),
            kernel: Weak::new(),
            fds: Arc::downgrade(&self.fd_table),
            base_fds,
            devfs_mount: self.devfs_mount,
            guestfs_mount: self.guestfs_mount,
            guestfs: Arc::downgrade(&self.guestfs),
            gpu_file_kind: self.gpu_file_kind,
            tmpfs: self
                .tmpfs
                .iter()
                .map(|t| (Arc::downgrade(t), tmpfs_usage(t)))
                .collect(),
            scaffold: mountpoints(self.export_root_at_exit),
        }
    }

    pub fn guestfs(&self) -> &Arc<GuestFs> {
        &self.guestfs
    }

    /// Live [`CgroupController`] mounted at `/sys/fs/cgroup`.
    pub fn cgroup_controller(&self) -> Option<&Arc<CgroupController>> {
        self.cgroup_controller.as_ref()
    }

    /// Host-to-guest nested cgroup v2 synchronization bridge, if a host `<job_cgroup>/guest`
    /// directory was configured or discovered.
    pub fn host_cgroup_bridge(&self) -> Option<&Arc<HostCgroupBridge>> {
        self.host_cgroup_bridge.as_ref()
    }

    /// Restore serialized `/run/rvisor` state (`GuestFsSnapshotState` bytes) into this
    /// fresh [`SandboxFs`] before firing `record_resume` / `on_clone_restore` (Issue #659):
    /// - Re-opens every saved `/run/rvisor/*` FD at its exact original FD number
    ///   (preserving `open_flags`, `O_CLOEXEC`, seek offset, and `dup()` sharing).
    /// - Restores `/run/rvisor/events` counters + per-open `seen_generation`,
    ///   `/run/rvisor/lifetime`, `/run/rvisor/signal` registrations, active
    ///   `/run/rvisor/hold` records, and `/run/rvisor/{snapshot,fork}` transaction state
    ///   (marking restored transaction FDs as already transacted in `AttrFileStore`).
    pub fn restore_guestfs_state(
        &self,
        thread: &RegisteredThread,
        thread_group: Handle<ThreadGroup>,
        tgid: u32,
        bytes: &[u8],
    ) -> Result<(), SnapshotError> {
        let state = GuestFsSnapshotState::decode_bytes(bytes).map_err(|e| {
            SnapshotError::InvalidManifest(format!("invalid guestfs snapshot state: {e}"))
        })?;

        // Reject any collision with already-open descriptors (such as console 0/1/2
        // or already-restored VFS FDs) before opening or installing anything.
        for saved_fd in &state.open_fds {
            if self.fd_table.get_fd_flags(saved_fd.fd).is_ok() {
                return Err(SnapshotError::InvalidManifest(format!(
                    "guestfs snapshot fd {} collides with an already-open descriptor",
                    saved_fd.fd
                )));
            }
        }

        let mut open_id_map: HashMap<u64, u64> = HashMap::new();
        let mut opened_files: HashMap<u64, Handle<FileDescription>> = HashMap::new();

        for saved_fd in &state.open_fds {
            if let Some(&existing_file) = opened_files.get(&saved_fd.desc_id) {
                let pinned_ok = {
                    let pin = thread.pin();
                    self.vfs.file_table().try_pin_external(&pin, existing_file)
                };
                if !pinned_ok {
                    return Err(SnapshotError::InvalidManifest(format!(
                        "failed to pin duplicated restored guestfs fd {}",
                        saved_fd.fd
                    )));
                }
                match self
                    .fd_table
                    .install_at(saved_fd.fd, existing_file, saved_fd.cloexec)
                {
                    Ok(replaced) => {
                        if let Some(prev) = replaced {
                            self.vfs.unpin_file(thread, PinnedFile(prev));
                        }
                    }
                    Err(errno) => {
                        self.vfs.unpin_file(thread, PinnedFile(existing_file));
                        return Err(SnapshotError::InvalidManifest(format!(
                            "failed to install duplicated guestfs fd {}: {errno:?}",
                            saved_fd.fd
                        )));
                    }
                }
                continue;
            }

            let full_path = if saved_fd.rel_path.is_empty() {
                b"/run/rvisor".to_vec()
            } else {
                format!("/run/rvisor/{}", saved_fd.rel_path).into_bytes()
            };
            let raw_flags = OpenFlags::from_bits(
                saved_fd.open_flags
                    & !(OpenFlags::CREAT.bits() | OpenFlags::EXCL.bits() | OpenFlags::TRUNC.bits()),
            );
            let pinned = self
                .vfs
                .open_file_description(thread, self.fs_ctx, &full_path, raw_flags, 0)
                .map_err(|errno| {
                    SnapshotError::InvalidManifest(format!(
                        "failed to reopen /run/rvisor/{} for fd {}: {errno:?}",
                        saved_fd.rel_path, saved_fd.fd
                    ))
                })?;

            let file_handle = pinned.handle();
            let maybe_new_attr_open_id = {
                let pin = thread.pin();
                self.vfs
                    .file_table()
                    .meta_lockfree(&pin, file_handle)
                    .map(|meta| {
                        if let Some(off) = self.vfs.file_table().offset_atomic(&pin, file_handle) {
                            off.store(saved_fd.offset, Ordering::Release);
                        }
                        let is_opath = raw_flags.contains(OpenFlags::PATH);
                        (meta.kind == FileKind::ATTR.0 && !is_opath).then_some(meta.backend_id)
                    })
            };
            let Some(new_attr_open_id) = maybe_new_attr_open_id else {
                self.vfs.unpin_file(thread, pinned);
                return Err(SnapshotError::InvalidManifest(format!(
                    "reopened guestfs fd {} missing FileDescMeta",
                    saved_fd.fd
                )));
            };

            if let Some(old_open_id) = saved_fd.attr_open_id {
                let Some(new_open_id) = new_attr_open_id else {
                    self.vfs.unpin_file(thread, pinned);
                    return Err(SnapshotError::InvalidManifest(format!(
                        "guestfs fd {} ({:?}) carries attr_open_id {} but did not reopen as non-O_PATH ATTR",
                        saved_fd.fd, saved_fd.rel_path, old_open_id
                    )));
                };
                open_id_map.insert(old_open_id, new_open_id);
            }

            match self
                .fd_table
                .install_at(saved_fd.fd, file_handle, saved_fd.cloexec)
            {
                Ok(replaced) => {
                    if let Some(prev) = replaced {
                        self.vfs.unpin_file(thread, PinnedFile(prev));
                    }
                }
                Err(errno) => {
                    self.vfs.unpin_file(thread, pinned);
                    return Err(SnapshotError::InvalidManifest(format!(
                        "failed to install restored guestfs fd {}: {errno:?}",
                        saved_fd.fd
                    )));
                }
            }

            opened_files.insert(saved_fd.desc_id, file_handle);
        }

        let restored_tx_open_ids = self
            .guestfs
            .restore_snapshot_state(&state, &open_id_map, |saved_tgid| {
                (saved_tgid == tgid).then_some(thread_group)
            })
            .map_err(|errno| {
                SnapshotError::InvalidManifest(format!(
                    "failed to restore guestfs state: {errno:?}"
                ))
            })?;
        for new_open_id in restored_tx_open_ids {
            self.vfs.attr_store().mark_transaction_done(new_open_id);
        }

        Ok(())
    }

    /// Live installed GPU proxy handle, if this sandbox attached GPUs.
    pub fn installed_gpus(&self) -> Option<&Arc<InstalledSandboxGpus>> {
        self.installed_gpus.as_ref()
    }

    /// Tracked GPU bytes (device VRAM + UVM) across attached GPUs, or `0` when none.
    pub fn tracked_gpu_bytes(&self) -> u64 {
        self.installed_gpus
            .as_ref()
            .map_or(0, |g| g.tracked_gpu_bytes())
    }

    /// Guest-visible `/run/rvisor/data` backend, if configured.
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

    /// Close every guest FD, publish and unmount any shared volumes, and release
    /// the root, the stdin wait queue and any `ExtentFs` file contents. Call after
    /// the address space is destroyed and before the `MmManager` is dropped.
    ///
    /// Returns a human-readable summary if a mounted shared volume failed its final
    /// publish (`sync_mount` or final close).
    pub fn teardown(mut self, thread: &RegisteredThread) -> Option<String> {
        let volume_sync_error = self.release(thread);
        // Unmapping the ~150 table regions takes about a millisecond; keep it off the
        // guest-exit path.
        let _ = thread::Builder::new()
            .name("warden-vfs-drop".into())
            .spawn(move || drop(self));
        volume_sync_error
    }

    fn release(&mut self, thread: &RegisteredThread) -> Option<String> {
        if !std::mem::take(&mut self.live) {
            return None;
        }
        if let Some(tty) = self.tty.take() {
            tty.shutdown(&self.vfs, thread);
        }
        self.console_output.drain_and_stop();
        self.stdout_waker = None;
        if let Some(volumes) = self.volumes.as_mut() {
            volumes.stop_recalls();
        }
        self.vfs.close_all_fds(thread, &self.fd_table);
        // A GPU file kept open by a socket queue is closed when the VFS is dropped.
        if let Some(gpus) = self.installed_gpus.take() {
            gpus.abandon_broker();
        }
        self.vfs.release_file_contents(thread);
        self.vfs.unpin_fs_context(thread, self.fs_ctx);
        let volume_sync_error = self
            .volumes
            .take()
            .and_then(|volumes| volumes.sync_and_unmount(&self.vfs, thread));
        if let Some(Err(errno)) = self.extent_root.as_ref().map(|efs| efs.unmount(thread)) {
            eprintln!("rvisor-warden: ExtentFs root unmount left mapped file contents: {errno:?}");
        }
        self.vfs
            .tasks()
            .wait_table()
            .destroy_queue(self.stdin_queue, thread);
        self.vfs
            .tasks()
            .wait_table()
            .destroy_queue(self.stdout_queue, thread);
        volume_sync_error
    }
}

impl Drop for SandboxFs {
    fn drop(&mut self) {
        if self.live {
            let thread = self.vfs.quiescence().register();
            self.release(&thread);
        }
    }
}

/// RAII rollback guard for [`RestoredVfsState`] returned by `VfsSnapshot::restore_with_mount_hooks`.
///
/// Closes every restored [`FdTable`] and releases the builder's initial refcount on every
/// restored [`FsContext`] if `SandboxFs::restore_with_image_root` returns early on error.
struct RestoredVfsRollback<'a> {
    vfs: Arc<Vfs>,
    thread: &'a RegisteredThread,
    restored: Option<RestoredVfsState>,
}

impl<'a> RestoredVfsRollback<'a> {
    fn new(vfs: Arc<Vfs>, thread: &'a RegisteredThread, restored: RestoredVfsState) -> Self {
        Self {
            vfs,
            thread,
            restored: Some(restored),
        }
    }

    fn state(&self) -> &RestoredVfsState {
        self.restored.as_ref().expect("RestoredVfsRollback armed")
    }

    fn disarm(mut self) -> RestoredVfsState {
        self.restored.take().expect("RestoredVfsRollback armed")
    }
}

impl Drop for RestoredVfsRollback<'_> {
    fn drop(&mut self) {
        if let Some(restored) = self.restored.take() {
            for (_, ft) in restored.fd_tables {
                self.vfs.close_all_fds(self.thread, &ft);
            }
            for (_, ctx_h) in restored.fs_contexts {
                self.vfs.unpin_fs_context(self.thread, ctx_h);
            }
        }
    }
}

/// Bridges `rvisor-warden-gpu`'s [`DeviceRegistry`] to `BackingRegistry`'s
/// host character-device table for guest `mmap()` of GPU device nodes.
struct BackingDeviceRegistry {
    #[cfg(target_os = "linux")]
    registry: Arc<BackingRegistry>,
}

impl DeviceRegistry for BackingDeviceRegistry {
    #[cfg(target_os = "linux")]
    fn register(&self, fd: OwnedFd) -> Result<u32, Errno> {
        self.registry.register_device(fd).map_err(|err| {
            err.raw_os_error()
                .filter(|&raw| raw > 0)
                .map_or(Errno::EINVAL, Errno)
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn register(&self, _fd: OwnedFd) -> Result<u32, Errno> {
        Err(Errno::ENOSYS)
    }

    #[cfg(target_os = "linux")]
    fn unregister(&self, device_id: u32) {
        let _ = self.registry.unregister_device(device_id);
    }

    #[cfg(not(target_os = "linux"))]
    fn unregister(&self, _device_id: u32) {}
}

/// Resolve a kernel [`RegionId`] in `registry` to a fresh [`OwnedFd`] and base
/// byte offset for `GpuioBrokerTransport::set_region_resolver` (`pin_backing` /
/// `MapTransient`). Private anonymous regions fail closed (`None`).
///
/// Delegates to [`BackingRegistry::dup_backing_fd`], which holds the registry
/// read lock across `fcntl(F_DUPFD_CLOEXEC)` so any underlying `OwnedFd` guard
/// remains alive during duplication with no `/proc/self/fd` reopen or TOCTOU
/// window.
#[cfg(target_os = "linux")]
fn resolve_backing_region(registry: &BackingRegistry, region: RegionId) -> Option<(OwnedFd, u64)> {
    registry.dup_backing_fd(region)
}

/// Manifest `table_entries` name for the `RVPT0002` multi-process/multi-thread
/// `TaskTreeSnapshot` blob.
/// Keep the lookup key stable so older payloads reach the RVPT magic check.
pub(crate) const RVPT_TABLE_NAME: &str = "task_tables_rvpt0001";
/// Manifest `fs_roots` mount path for the `RVFS0001` `VfsSnapshot` blob.
pub(crate) const RVFS_MOUNT_PATH: &str = "/";
/// Manifest `fs_roots` fs_kind for the `RVFS0001` `VfsSnapshot` blob.
pub(crate) const RVFS_FS_KIND: &str = "vfs_rvfs0001";
pub(crate) use rvisor_warden_snapshot::RVIM_FS_KIND;
/// Manifest `fs_roots` mount path for saved warden console state (`RVCD0002`).
pub(crate) const CONSOLE_FDS_MOUNT_PATH: &str = "/dev/console";
/// Manifest `fs_roots` fs_kind for saved warden console state (`RVCD0002`).
pub(crate) const CONSOLE_FDS_KIND: &str = "console_fds_v2";
/// Manifest `fs_roots` mount path for saved `/proc/<tgid>` process metadata (`RVPM0002`).
pub(crate) const PROC_META_MOUNT_PATH: &str = "/proc";
/// Manifest `fs_roots` fs_kind for saved `/proc/<tgid>` process metadata (`RVPM0002`).
pub(crate) const PROC_META_KIND: &str = "proc_meta_v2";

const CONSOLE_FD_MAGIC: [u8; 8] = *b"RVCD0002";
const PROC_META_MAGIC: [u8; 8] = *b"RVPM0002";
const MAX_SAVED_CONSOLE_FDS: usize = 65_536;
const MAX_SAVED_PROC_ENTRIES: usize = 65_536;
const MAX_SAVED_CMDLINE_ARGS: usize = 65_536;
const MAX_SAVED_VMA_ORIGINS: usize = 131_072;
const MAX_SAVED_STRING_LEN: usize = 1024 * 1024;

/// Whether the snapshotted sandbox had a warden-managed console terminal (`--tty`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ConsoleTtyState {
    #[default]
    None,
    /// Console terminal attached to the live PTY with this `pty_id` in `VfsSnapshot::ptys`.
    Live(u64),
    /// `--tty` sandbox whose console PTY master was already closed before snapshot.
    Closed,
}

/// Single saved warden console FD (`CONSOLE_KIND`) belonging to a captured `FdTable`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SavedConsoleFd {
    pub table_id: u32,
    pub fd: u32,
    pub desc_id: u32,
    pub stream: u64,
    pub status_flags: u32,
    pub cloexec: bool,
}

/// Serialized warden console state carried alongside `RVFS0001` (`console_fds_v2`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ConsoleFdSnapshot {
    pub console_tty: ConsoleTtyState,
    pub entries: Vec<SavedConsoleFd>,
}

impl ConsoleFdSnapshot {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(21 + self.entries.len() * 25);
        out.extend_from_slice(&CONSOLE_FD_MAGIC);
        match self.console_tty {
            ConsoleTtyState::None => out.push(0),
            ConsoleTtyState::Live(pty_id) => {
                out.push(1);
                out.extend_from_slice(&pty_id.to_le_bytes());
            }
            ConsoleTtyState::Closed => out.push(2),
        }
        out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for e in &self.entries {
            out.extend_from_slice(&e.table_id.to_le_bytes());
            out.extend_from_slice(&e.fd.to_le_bytes());
            out.extend_from_slice(&e.desc_id.to_le_bytes());
            out.extend_from_slice(&e.stream.to_le_bytes());
            out.extend_from_slice(&e.status_flags.to_le_bytes());
            out.push(u8::from(e.cloexec));
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut pos = 0usize;
        let take = |pos: &mut usize, n: usize| -> Result<&[u8], SnapshotError> {
            let end = pos
                .checked_add(n)
                .ok_or_else(|| SnapshotError::InvalidManifest("console_fds_v2 overflow".into()))?;
            if end > bytes.len() {
                return Err(SnapshotError::InvalidManifest(
                    "truncated console_fds_v2 blob".into(),
                ));
            }
            let slice = &bytes[*pos..end];
            *pos = end;
            Ok(slice)
        };
        if take(&mut pos, 8)? != CONSOLE_FD_MAGIC {
            return Err(SnapshotError::InvalidManifest(
                "invalid console_fds_v2 magic".into(),
            ));
        }
        let console_tty = match take(&mut pos, 1)?[0] {
            0 => ConsoleTtyState::None,
            1 => {
                let pty_id = u64::from_le_bytes(take(&mut pos, 8)?.try_into().unwrap());
                if pty_id == 0 || pty_id == u64::MAX {
                    return Err(SnapshotError::InvalidManifest(
                        "console_fds_v2 live console pty_id must be in 1..u64::MAX".into(),
                    ));
                }
                ConsoleTtyState::Live(pty_id)
            }
            2 => ConsoleTtyState::Closed,
            _ => {
                return Err(SnapshotError::InvalidManifest(
                    "invalid console_tty tag in console_fds_v2".into(),
                ));
            }
        };
        let count = u32::from_le_bytes(take(&mut pos, 4)?.try_into().unwrap()) as usize;
        if count > MAX_SAVED_CONSOLE_FDS
            || bytes.len().saturating_sub(pos) < count.saturating_mul(25)
        {
            return Err(SnapshotError::InvalidManifest(
                "console_fds_v2 count exceeds bounds".into(),
            ));
        }
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let table_id = u32::from_le_bytes(take(&mut pos, 4)?.try_into().unwrap());
            let fd = u32::from_le_bytes(take(&mut pos, 4)?.try_into().unwrap());
            let desc_id = u32::from_le_bytes(take(&mut pos, 4)?.try_into().unwrap());
            let stream = u64::from_le_bytes(take(&mut pos, 8)?.try_into().unwrap());
            let status_flags = u32::from_le_bytes(take(&mut pos, 4)?.try_into().unwrap());
            let cloexec = match take(&mut pos, 1)?[0] {
                0 => false,
                1 => true,
                _ => {
                    return Err(SnapshotError::InvalidManifest(
                        "invalid cloexec flag in console_fds_v2".into(),
                    ));
                }
            };
            entries.push(SavedConsoleFd {
                table_id,
                fd,
                desc_id,
                stream,
                status_flags,
                cloexec,
            });
        }
        if pos != bytes.len() {
            return Err(SnapshotError::InvalidManifest(
                "trailing bytes in console_fds_v2 blob".into(),
            ));
        }
        Ok(Self {
            console_tty,
            entries,
        })
    }
}

/// Single named VMA origin carried across snapshot/restore for `/proc/<tgid>/maps`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SavedVmaOrigin {
    pub start: u64,
    pub end: u64,
    pub file_offset: u64,
    pub dev: u64,
    pub ino: u64,
    pub path: String,
    pub deleted: bool,
}

/// Per-process `/proc/<tgid>/{comm,cmdline,exe,auxv,maps}` metadata carried across snapshot/restore.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SavedProcMeta {
    pub tgid: u32,
    pub comm: String,
    pub cmdline: Vec<String>,
    pub exe: Option<String>,
    pub auxv: Vec<u8>,
    pub vmas: Vec<SavedVmaOrigin>,
}

/// Serialized `/proc/<tgid>` process metadata (`proc_meta_v2`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProcMetaSnapshot {
    pub entries: Vec<SavedProcMeta>,
}

impl ProcMetaSnapshot {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&PROC_META_MAGIC);
        out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for e in &self.entries {
            out.extend_from_slice(&e.tgid.to_le_bytes());
            put_str(&mut out, &e.comm);
            out.extend_from_slice(&(e.cmdline.len() as u32).to_le_bytes());
            for arg in &e.cmdline {
                put_str(&mut out, arg);
            }
            match &e.exe {
                Some(exe) => {
                    out.push(1);
                    put_str(&mut out, exe);
                }
                None => out.push(0),
            }
            out.extend_from_slice(&(e.auxv.len() as u32).to_le_bytes());
            out.extend_from_slice(&e.auxv);
            out.extend_from_slice(&(e.vmas.len() as u32).to_le_bytes());
            for v in &e.vmas {
                out.extend_from_slice(&v.start.to_le_bytes());
                out.extend_from_slice(&v.end.to_le_bytes());
                out.extend_from_slice(&v.file_offset.to_le_bytes());
                out.extend_from_slice(&v.dev.to_le_bytes());
                out.extend_from_slice(&v.ino.to_le_bytes());
                out.push(u8::from(v.deleted));
                put_str(&mut out, &v.path);
            }
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut pos = 0usize;
        let take = |pos: &mut usize, n: usize| -> Result<&[u8], SnapshotError> {
            let end = pos
                .checked_add(n)
                .ok_or_else(|| SnapshotError::InvalidManifest("proc_meta_v2 overflow".into()))?;
            if end > bytes.len() {
                return Err(SnapshotError::InvalidManifest(
                    "truncated proc_meta_v2 blob".into(),
                ));
            }
            let slice = &bytes[*pos..end];
            *pos = end;
            Ok(slice)
        };
        let take_u32 = |pos: &mut usize| -> Result<u32, SnapshotError> {
            Ok(u32::from_le_bytes(take(pos, 4)?.try_into().unwrap()))
        };
        let take_u64 = |pos: &mut usize| -> Result<u64, SnapshotError> {
            Ok(u64::from_le_bytes(take(pos, 8)?.try_into().unwrap()))
        };
        let take_str = |pos: &mut usize| -> Result<String, SnapshotError> {
            let len = take_u32(pos)? as usize;
            if len > MAX_SAVED_STRING_LEN {
                return Err(SnapshotError::InvalidManifest(
                    "proc_meta_v2 string exceeds bound".into(),
                ));
            }
            let raw = take(pos, len)?;
            String::from_utf8(raw.to_vec()).map_err(|_| {
                SnapshotError::InvalidManifest("non-UTF-8 string in proc_meta_v2".into())
            })
        };

        if take(&mut pos, 8)? != PROC_META_MAGIC {
            return Err(SnapshotError::InvalidManifest(
                "invalid proc_meta_v2 magic".into(),
            ));
        }
        let count = take_u32(&mut pos)? as usize;
        if count > MAX_SAVED_PROC_ENTRIES {
            return Err(SnapshotError::InvalidManifest(
                "proc_meta_v2 entry count exceeds bound".into(),
            ));
        }
        let mut entries = Vec::with_capacity(count.min(256));
        for _ in 0..count {
            let tgid = take_u32(&mut pos)?;
            let comm = take_str(&mut pos)?;
            let argc = take_u32(&mut pos)? as usize;
            if argc > MAX_SAVED_CMDLINE_ARGS {
                return Err(SnapshotError::InvalidManifest(
                    "proc_meta_v2 cmdline argc exceeds bound".into(),
                ));
            }
            let mut cmdline = Vec::with_capacity(argc.min(256));
            for _ in 0..argc {
                cmdline.push(take_str(&mut pos)?);
            }
            let exe = match take(&mut pos, 1)?[0] {
                0 => None,
                1 => Some(take_str(&mut pos)?),
                _ => {
                    return Err(SnapshotError::InvalidManifest(
                        "invalid exe tag in proc_meta_v2".into(),
                    ));
                }
            };
            let auxv_len = take_u32(&mut pos)? as usize;
            if auxv_len > MAX_SAVED_STRING_LEN {
                return Err(SnapshotError::InvalidManifest(
                    "proc_meta_v2 auxv exceeds bound".into(),
                ));
            }
            let auxv = take(&mut pos, auxv_len)?.to_vec();
            let vma_count = take_u32(&mut pos)? as usize;
            if vma_count > MAX_SAVED_VMA_ORIGINS {
                return Err(SnapshotError::InvalidManifest(
                    "proc_meta_v2 vma count exceeds bound".into(),
                ));
            }
            let mut vmas = Vec::with_capacity(vma_count.min(256));
            for _ in 0..vma_count {
                let start = take_u64(&mut pos)?;
                let end = take_u64(&mut pos)?;
                let file_offset = take_u64(&mut pos)?;
                let dev = take_u64(&mut pos)?;
                let ino = take_u64(&mut pos)?;
                let deleted = match take(&mut pos, 1)?[0] {
                    0 => false,
                    1 => true,
                    _ => {
                        return Err(SnapshotError::InvalidManifest(
                            "invalid deleted flag in proc_meta_v2".into(),
                        ));
                    }
                };
                let path = take_str(&mut pos)?;
                vmas.push(SavedVmaOrigin {
                    start,
                    end,
                    file_offset,
                    dev,
                    ino,
                    path,
                    deleted,
                });
            }
            entries.push(SavedProcMeta {
                tgid,
                comm,
                cmdline,
                exe,
                auxv,
                vmas,
            });
        }
        if pos != bytes.len() {
            return Err(SnapshotError::InvalidManifest(
                "trailing bytes in proc_meta_v2 blob".into(),
            ));
        }
        Ok(Self { entries })
    }
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

/// Captured VFS, console FD, and `/proc` metadata blobs ready to attach to `FrozenSnapshot`.
pub(crate) struct CapturedVfsBlobs {
    pub rvfs_bytes: Vec<u8>,
    pub console_fds_bytes: Vec<u8>,
    pub proc_meta_bytes: Vec<u8>,
}

/// Live snapshot guard & VFS/guestfs/proc capture handle.
///
/// Mutable `TmpFs` mounts (`/`, `/tmp`, `/dev/shm`), `FsContext`s (`cwd`, `root`,
/// `umask`, controlling terminal), and open regular/pipe/eventfd/epoll/chardev/PTY FDs
/// are captured into `RVFS0001` (`manifest.fs_roots`), console state into
/// `console_fds_v2`, `/proc/<tgid>` metadata into `proc_meta_v2`, and `/run/rvisor/*`
/// FDs/state into `SnapshotManifest::guestfs_state`.
///
/// Still fails closed cleanly on genuinely uncaptured state:
/// - an image root without a durable RVIM source
/// - `mmap`-promoted `TmpFs` files (`mem_store().ever_paged()`)
/// - held advisory file locks (POSIX, OFD, or `flock`)
/// - unsupported open FDs (sockets, GPU device FDs, `/proc`/`/sys` FDs, etc.),
///   caught fail-closed by `VfsSnapshot::capture_filtered`.
#[derive(Clone)]
pub struct FsSnapshotGuard {
    tty: bool,
    tty_pty_id: Option<u64>,
    tty_quiesce: Option<TtySnapshotQuiesce>,
    has_volumes: bool,
    volumes: Option<Weak<MountedVolumesInner>>,
    root_is_tmpfs: bool,
    image: Option<(Weak<ExtentFs>, Arc<RvimExtentImageSource>)>,
    vfs: Weak<Vfs>,
    fs_ctx: Handle<FsContext>,
    base_ctx: Option<FsContextState>,
    pub(crate) kernel: Weak<rvisor_kernel_sys::Kernel>,
    fds: Weak<FdTable>,
    base_fds: Vec<(u32, Handle<FileDescription>, u32)>,
    devfs_mount: Handle<Mount>,
    guestfs_mount: Handle<Mount>,
    guestfs: Weak<GuestFs>,
    gpu_file_kind: Option<FileKind>,
    tmpfs: Vec<(Weak<TmpFs>, (u64, u64))>,
    scaffold: &'static [&'static [u8]],
}

impl FsSnapshotGuard {
    fn init_fds(&self, vfs: &Vfs, thread: &RegisteredThread) -> Option<Arc<FdTable>> {
        let tasks = vfs.tasks();
        if let Some(kernel) = self.kernel.upgrade() {
            let init = tasks.init_thread_group();
            let leader = tasks.thread_group_meta(thread, init)?.leader;
            return kernel.task_fd_table(leader).or_else(|| {
                tasks
                    .thread_group_tasks(init)?
                    .into_iter()
                    .find_map(|t| kernel.task_fd_table(t))
            });
        }
        tasks
            .thread_group_meta(thread, tasks.init_thread_group())
            .and_then(|meta| vfs.proc_files(meta.tgid))
            .or_else(|| self.fds.upgrade())
    }

    /// Return `true` when this sandbox has mounted shared volumes (static for its lifetime).
    pub(crate) const fn has_volumes(&self) -> bool {
        self.has_volumes
    }

    #[cfg(test)]
    pub(crate) fn detached_with_volumes() -> Self {
        let mut guard = Self::detached();
        guard.has_volumes = true;
        guard
    }

    /// Export the image overlay while guest tasks are stopped. The returned index
    /// directly references unchanged data in the base image.
    pub(crate) fn export_image(
        &self,
        thread: &RegisteredThread,
        store: &Arc<dyn rvisor_blob::BlobStore>,
    ) -> Result<Option<(rvisor_blob::BlobId, rvisor_warden_snapshot::ImageFileInodes)>, SnapshotError>
    {
        let Some((fs, base)) = &self.image else {
            return Ok(None);
        };
        let fs = fs
            .upgrade()
            .ok_or_else(|| SnapshotError::InvalidArgument("image filesystem is gone".into()))?;
        crate::rootfs::checkpoint_image_root(&fs, thread, base, store, self.scaffold)
            .map(Some)
            .map_err(|err| SnapshotError::InvalidArgument(format!("export image root: {err}")))
    }

    /// Pause the per-sandbox volume recall driver before quiescing volumes under STW.
    pub(crate) fn pause_volume_recalls(&self) -> Result<Option<RecallPauseGuard>, SnapshotError> {
        if !self.has_volumes {
            return Ok(None);
        }
        let vols = self
            .volumes
            .as_ref()
            .and_then(Weak::upgrade)
            .ok_or_else(|| {
                SnapshotError::InvalidArgument(
                    "live snapshot refused: the sandbox has mounted shared volumes".into(),
                )
            })?;
        vols.pause_recalls().map(Some).ok_or_else(|| {
            SnapshotError::InvalidArgument(
                "live snapshot refused: volume recalls did not pause in time".into(),
            )
        })
    }

    /// Under STW with recalls paused, refuse if any live task holds a lock, mapping, open FD,
    /// cwd, root, or local symlink on a volume mount; otherwise publish dirty state, release all
    /// idle leases, verify clean mount state, and return the manifest's volume-mounts entries.
    pub(crate) fn check_and_quiesce_volumes(
        &self,
        fs_contexts: &[(u32, Handle<FsContext>)],
        fd_tables: &[(u32, &FdTable)],
        mapped_file_contents: &[Handle<FileContent>],
    ) -> Result<Vec<VolumeMountManifestEntry>, SnapshotError> {
        if !self.has_volumes {
            return Ok(Vec::new());
        }
        let vols = self
            .volumes
            .as_ref()
            .and_then(Weak::upgrade)
            .ok_or_else(|| {
                SnapshotError::InvalidArgument(
                    "live snapshot refused: the sandbox has mounted shared volumes".into(),
                )
            })?;
        let vfs = self.vfs.upgrade().ok_or_else(|| {
            SnapshotError::InvalidArgument(
                "live snapshot refused: the sandbox filesystem is gone".into(),
            )
        })?;
        let thread = vfs.quiescence().register();
        let mounts = vols.mounts();

        // 1. Advisory locks on a volume mount (checked before open FDs so a held lock names the lock).
        for vol in mounts {
            if vfs.locks().any_in_space(vol.fs_id) {
                return Err(SnapshotError::InvalidArgument(format!(
                    "live snapshot refused: advisory lock held on volume mount {}",
                    vol.path
                )));
            }
        }

        // 2. Memory mappings of any volume file across all live address spaces.
        if !mapped_file_contents.is_empty() {
            let mapped_set: HashSet<Handle<FileContent>> =
                mapped_file_contents.iter().copied().collect();
            for vol in mounts {
                for fc in vol.volume_fs.filesystem().live_file_contents(&thread) {
                    if mapped_set.contains(&fc) {
                        return Err(SnapshotError::InvalidArgument(format!(
                            "live snapshot refused: memory mapping held on volume mount {}",
                            vol.path
                        )));
                    }
                }
            }
        }

        let by_mount: HashMap<Handle<Mount>, &crate::volume::MountedVolumeInfo> =
            mounts.iter().map(|m| (m.mount_handle, m)).collect();

        // 3. Open file descriptions of any kind across every live task's FD table.
        let init_fd_arc = self.init_fds(&vfs, &thread);
        let mut fallback_tables: Vec<(u32, &FdTable)> = Vec::new();
        let tables: &[(u32, &FdTable)] = if fd_tables.is_empty() {
            if let Some(ref ft) = init_fd_arc {
                fallback_tables.push((1, ft.as_ref()));
            }
            &fallback_tables
        } else {
            fd_tables
        };
        let pin = thread.pin();
        for &(_table_id, ft) in tables {
            for (fd, file, _fd_flags) in fd_state(ft) {
                let Some(meta) = vfs.file_table().meta_lockfree(&pin, file) else {
                    continue;
                };
                let Some(vol) = by_mount.get(&meta.mount) else {
                    continue;
                };
                let status_flags = vfs
                    .file_table()
                    .status_flags(&pin, file)
                    .unwrap_or(OpenFlags::RDONLY);
                let kind_desc = if status_flags.contains(OpenFlags::PATH) {
                    "open O_PATH file description"
                } else if meta.inode.is_valid() {
                    match vol
                        .volume_fs
                        .filesystem()
                        .stat_inode(meta.inode)
                        .map(|s| s.mode & S_IFMT)
                    {
                        Ok(S_IFDIR) => "open directory",
                        Ok(S_IFLNK) => "open symlink",
                        Ok(S_IFREG) => "open regular file",
                        _ => "open file",
                    }
                } else {
                    "open file"
                };
                return Err(SnapshotError::InvalidArgument(format!(
                    "live snapshot refused: {kind_desc} (fd {fd}) on volume mount {}",
                    vol.path
                )));
            }
        }

        // 4. Current working directory or root directory across every live task's FsContext.
        let mut fallback_ctxs = Vec::new();
        let ctxs: &[(u32, Handle<FsContext>)] = if fs_contexts.is_empty() && self.fs_ctx.is_valid()
        {
            fallback_ctxs.push((1, self.fs_ctx));
            &fallback_ctxs
        } else {
            fs_contexts
        };
        for &(_ctx_id, ctx) in ctxs {
            let Ok(snap) = vfs.fs_contexts().snapshot(ctx) else {
                continue;
            };
            if let Some(vol) = by_mount.get(&snap.cwd_mount) {
                return Err(SnapshotError::InvalidArgument(format!(
                    "live snapshot refused: current working directory on volume mount {}",
                    vol.path
                )));
            }
            if let Some(vol) = by_mount.get(&snap.root_mount) {
                return Err(SnapshotError::InvalidArgument(format!(
                    "live snapshot refused: root directory on volume mount {}",
                    vol.path
                )));
            }
        }

        // 5. Reject local symlinks, publish everything, release all idle leases, and verify clean state.
        vols.publish_and_release_clean()
            .map_err(SnapshotError::InvalidArgument)
    }

    /// Call with the guest stopped, checking memory-only snapshot invariants
    /// (no uncaptured open FD, `FsContext`, `TmpFs`, or advisory lock changes).
    pub fn check(&self) -> Result<(), SnapshotError> {
        match self.uncaptured_state(false, false, false) {
            None => Ok(()),
            Some(why) => Err(SnapshotError::InvalidArgument(format!(
                "live snapshot refused: {why}; snapshots do not capture files, fds or sockets yet"
            ))),
        }
    }

    /// Call with the guest stopped, applying snapshot-parts-aware rules:
    ///
    /// - When `parts` includes [`SnapshotParts::FILESYSTEM`], mutable `TmpFs` trees,
    ///   `FsContext` state (`cwd`/`root`/`umask`/ctty), PTYs (including `--tty`), and
    ///   supported open FDs are captured into `RVFS0001` (`VfsSnapshot`), so only
    ///   genuinely uncaptured state (an image root without a durable source,
    ///   `mmap`-promoted `TmpFs`, held advisory file locks) is rejected here and
    ///   unsupported FDs fail closed during `VfsSnapshot::capture_filtered`.
    /// - When `parts` does not include [`SnapshotParts::FILESYSTEM`], `--tty`, open FDs,
    ///   `FsContext`, and `TmpFs` remain strictly checked against the boot baseline,
    ///   exempting only `/run/rvisor`. Open GPU device nodes are refused whatever
    ///   `parts` holds.
    pub fn check_for_parts(&self, parts: SnapshotParts) -> Result<(), SnapshotError> {
        let allow_fs_capture = parts.contains(SnapshotParts::FILESYSTEM);
        // After `rvisor-gpu-checkpoint quiesce`, a checkpointed CUDA process holds no
        // `/dev/nvidia*` FDs; any that remain must refuse the snapshot.
        let allow_gpu_dev_fds = false;
        match self.uncaptured_state(allow_fs_capture, allow_gpu_dev_fds, false) {
            None => Ok(()),
            Some(why) => Err(SnapshotError::InvalidArgument(format!(
                "live snapshot refused: {why}"
            ))),
        }
    }

    /// Like [`Self::check_for_parts`], after mounted volumes have already been checked and quiesced.
    pub(crate) fn check_for_parts_allow_quiesced_volumes(
        &self,
        parts: SnapshotParts,
    ) -> Result<(), SnapshotError> {
        let allow_fs_capture = parts.contains(SnapshotParts::FILESYSTEM);
        match self.uncaptured_state(allow_fs_capture, false, true) {
            None => Ok(()),
            Some(why) => Err(SnapshotError::InvalidArgument(format!(
                "live snapshot refused: {why}"
            ))),
        }
    }

    /// Acquire the console pump's `io_lock` once under STW and apply any queued
    /// resize before task (`RVPT0002`) and VFS (`RVFS0001`) capture so the pump
    /// cannot mutate PTY state or queue signals between the two captures.
    pub(crate) fn quiesce_tty_for_snapshot(
        &self,
        thread: &RegisteredThread,
    ) -> Option<MutexGuard<'_, ()>> {
        let quiesce = self.tty_quiesce.as_ref()?;
        let vfs = self.vfs.upgrade();
        Some(quiesce.lock_and_flush_resize(vfs.as_deref(), thread))
    }

    /// Capture `RVFS0001` (`VfsSnapshot`), `console_fds_v2`, and `proc_meta_v2` while
    /// the guest is stopped under STW (with `quiesce_tty_for_snapshot` already held).
    /// Fails closed if any open FD is of an unsupported kind (sockets, non-exempted
    /// GPU device FDs, etc.).
    pub(crate) fn capture_vfs_and_proc_state(
        &self,
        fs_contexts: &[(u32, Handle<FsContext>)],
        fd_tables: &[(u32, &FdTable)],
        live_tgids: &[(u32, Handle<AddressSpace>)],
        allow_gpu_dev_fds: bool,
    ) -> Result<Option<CapturedVfsBlobs>, SnapshotError> {
        let Some(vfs) = self.vfs.upgrade() else {
            return Ok(None);
        };
        let thread = vfs.quiescence().register();

        // Fallback to init fs_ctx / fd_table if caller passed empty slices.
        let mut fallback_ctxs = Vec::new();
        let ctxs: &[(u32, Handle<FsContext>)] = if fs_contexts.is_empty() && self.fs_ctx.is_valid()
        {
            fallback_ctxs.push((1, self.fs_ctx));
            &fallback_ctxs
        } else {
            fs_contexts
        };
        let init_fd_arc = self.init_fds(&vfs, &thread);
        let mut fallback_tables: Vec<(u32, &FdTable)> = Vec::new();
        let tables: &[(u32, &FdTable)] = if fd_tables.is_empty() {
            if let Some(ref ft) = init_fd_arc {
                fallback_tables.push((1, ft.as_ref()));
            }
            &fallback_tables
        } else {
            fd_tables
        };

        let mut console_entries: Vec<SavedConsoleFd> = Vec::new();
        let mut console_desc_ids: HashMap<Handle<FileDescription>, u32> = HashMap::new();
        let mut next_console_desc_id: u32 = 1;
        let guestfs_mount = self.guestfs_mount;
        let devfs_mount = self.devfs_mount;
        let gpu_kind = if allow_gpu_dev_fds && devfs_mount.is_valid() {
            self.gpu_file_kind.map(FileKind::raw)
        } else {
            None
        };

        // Caller holds `quiesce_tty_for_snapshot` across both task and VFS capture.
        let mut external_master_ptys = Vec::new();
        let console_tty = if self.tty {
            match self.tty_pty_id.and_then(|id| {
                vfs.pty_registry()
                    .pty_console_state(id)
                    .filter(|&(_, master_open)| master_open)
                    .map(|_| id)
            }) {
                Some(id) => {
                    external_master_ptys.push(id);
                    ConsoleTtyState::Live(id)
                }
                None => ConsoleTtyState::Closed,
            }
        } else {
            ConsoleTtyState::None
        };

        let vfs_snap = VfsSnapshot::capture_with_options(
            &vfs,
            &thread,
            ctxs,
            tables,
            self.image.is_some(),
            &external_master_ptys,
            |table_id, fd, fh| {
                let pin = thread.pin();
                let Some(meta) = vfs.file_table().meta_lockfree(&pin, fh) else {
                    return false;
                };
                if guestfs_mount.is_valid() && meta.mount == guestfs_mount {
                    // Handled by `capture_guestfs_state` into `manifest.guestfs_state`.
                    return true;
                }
                if gpu_kind.is_some_and(|kind| meta.mount == devfs_mount && meta.kind == kind) {
                    // Handled by GPU snapshot capture when `SnapshotParts::GPU` is requested.
                    return true;
                }
                if meta.kind == CONSOLE_KIND.0 {
                    let status_flags = vfs
                        .file_table()
                        .status_flags(&pin, fh)
                        .unwrap_or(OpenFlags::RDONLY)
                        .bits();
                    let cloexec = tables
                        .iter()
                        .find(|&&(tid, _)| tid == table_id)
                        .and_then(|&(_, ft)| ft.get_fd_flags(fd).ok())
                        .is_some_and(|fl| (fl & FD_CLOEXEC) != 0);
                    let desc_id = *console_desc_ids.entry(fh).or_insert_with(|| {
                        let id = next_console_desc_id;
                        next_console_desc_id += 1;
                        id
                    });
                    console_entries.push(SavedConsoleFd {
                        table_id,
                        fd,
                        desc_id,
                        stream: meta.backend_id,
                        status_flags,
                        cloexec,
                    });
                    return true;
                }
                false
            },
        )
        .map_err(|err| SnapshotError::InvalidArgument(format!("live snapshot refused: {err}")))?;

        let proc_mem = vfs.proc_memory();
        let mut proc_entries = Vec::with_capacity(live_tgids.len());
        let mut sorted_tgids = live_tgids.to_vec();
        sorted_tgids.sort_unstable_by_key(|&(tgid, _)| tgid);
        sorted_tgids.dedup_by_key(|(tgid, _)| *tgid);
        for (tgid, space) in sorted_tgids {
            let mut vmas = Vec::new();
            if space.is_valid()
                && let Some(ref mem) = proc_mem
            {
                for named in mem.named_vmas(space) {
                    if let Some(orig) = named.origin.as_deref() {
                        let live_path = (orig.mount.is_valid() && orig.dentry.is_valid())
                            .then(|| {
                                vfs.mounts()
                                    .resolve_dentry_path(&thread, orig.mount, orig.dentry)
                            })
                            .flatten()
                            .unwrap_or_else(|| orig.path.to_string());
                        let deleted = orig.deleted
                            || (orig.mount.is_valid()
                                && orig.dentry.is_valid()
                                && vfs.is_dentry_unlinked(
                                    &thread,
                                    orig.mount,
                                    orig.dentry,
                                    &live_path,
                                    orig.dev,
                                    orig.ino,
                                ));
                        vmas.push(SavedVmaOrigin {
                            start: named.vma.start,
                            end: named.vma.end,
                            file_offset: named.vma.file_offset.saturating_add(orig.offset_bias),
                            dev: orig.dev,
                            ino: orig.ino,
                            path: live_path,
                            deleted,
                        });
                    } else if named.vma.kind == MappingKind::Brk {
                        vmas.push(SavedVmaOrigin {
                            start: named.vma.start,
                            end: named.vma.end,
                            file_offset: 0,
                            dev: 0,
                            ino: 0,
                            path: "[heap]".to_string(),
                            deleted: false,
                        });
                    }
                }
            }
            if let Some(info) = vfs.proc_processes().process_info(tgid) {
                proc_entries.push(SavedProcMeta {
                    tgid,
                    comm: info.comm,
                    cmdline: info.cmdline,
                    exe: info.exe,
                    auxv: info.auxv,
                    vmas,
                });
            } else if !vmas.is_empty() {
                proc_entries.push(SavedProcMeta {
                    tgid,
                    vmas,
                    ..SavedProcMeta::default()
                });
            }
        }

        Ok(Some(CapturedVfsBlobs {
            rvfs_bytes: vfs_snap.encode(),
            console_fds_bytes: ConsoleFdSnapshot {
                console_tty,
                entries: console_entries,
            }
            .encode(),
            proc_meta_bytes: ProcMetaSnapshot {
                entries: proc_entries,
            }
            .encode(),
        }))
    }

    /// Capture open `/run/rvisor/*` FDs, `/run/rvisor/signal` registrations, active
    /// `/run/rvisor/hold` records, and `/run/rvisor/{snapshot,fork}` transaction state
    /// while the guest is stopped under STW (Issue #659).
    ///
    /// Returns `Ok(None)` if the guestfs has no non-default state or open FDs to carry.
    pub fn capture_guestfs_state(
        &self,
        tasks: &TaskTables,
    ) -> Result<Option<Vec<u8>>, SnapshotError> {
        let (Some(vfs), Some(guestfs)) = (self.vfs.upgrade(), self.guestfs.upgrade()) else {
            return Ok(None);
        };
        if !self.guestfs_mount.is_valid() {
            return Ok(None);
        }

        let thread = vfs.quiescence().register();
        let Some(fds) = self.init_fds(&vfs, &thread) else {
            return Ok(None);
        };
        let guestfs_fs = guestfs.filesystem();
        let mut open_fds = Vec::new();
        let mut desc_ids: HashMap<Handle<FileDescription>, u64> = HashMap::new();
        let mut next_desc_id: u64 = 1;

        for (fd, file, fd_flags) in fd_state(&fds) {
            let (dentry, attr_open_id, open_flags, offset) = {
                let pin = thread.pin();
                let Some(meta) = vfs.file_table().meta_lockfree(&pin, file) else {
                    continue;
                };
                if meta.mount != self.guestfs_mount {
                    continue;
                }
                let flags = vfs
                    .file_table()
                    .status_flags(&pin, file)
                    .unwrap_or(OpenFlags::RDONLY);
                let open_flags = flags.bits();
                let offset = vfs.file_table().offset(&pin, file).unwrap_or(0);
                let attr_open_id = (meta.kind == FileKind::ATTR.0
                    && !flags.contains(OpenFlags::PATH))
                .then_some(meta.backend_id);
                (meta.dentry, attr_open_id, open_flags, offset)
            };

            let mut comps =
                guestfs_fs
                    .dentry_path_components(&thread, dentry)
                    .map_err(|errno| {
                        SnapshotError::InvalidArgument(format!(
                            "failed to resolve /run/rvisor path for fd {fd}: {errno:?}"
                        ))
                    })?;
            comps.reverse();
            let rel_path = comps
                .into_iter()
                .map(|c| {
                    String::from_utf8(c).map_err(|_| {
                        SnapshotError::InvalidArgument(format!(
                            "non-UTF-8 /run/rvisor path for fd {fd}"
                        ))
                    })
                })
                .collect::<Result<Vec<_>, _>>()?
                .join("/");

            let desc_id = *desc_ids.entry(file).or_insert_with(|| {
                let id = next_desc_id;
                next_desc_id += 1;
                id
            });

            open_fds.push(GuestFsOpenFd {
                fd,
                rel_path,
                open_flags,
                cloexec: (fd_flags & FD_CLOEXEC) != 0,
                offset,
                desc_id,
                attr_open_id,
            });
        }

        let state = guestfs.export_snapshot_state(open_fds, |tg| {
            tasks.thread_group_meta(&thread, tg).map(|m| m.tgid)
        });
        if state.is_empty() {
            Ok(None)
        } else {
            Ok(Some(state.encode_bytes()))
        }
    }

    fn uncaptured_state(
        &self,
        allow_fs_capture: bool,
        allow_gpu_dev_fds: bool,
        allow_quiesced_volumes: bool,
    ) -> Option<&'static str> {
        if self.tty && !allow_fs_capture {
            return Some("the sandbox has a terminal");
        }
        if self.has_volumes && !allow_quiesced_volumes {
            return Some("the sandbox has mounted shared volumes");
        }
        if !(self.root_is_tmpfs || allow_fs_capture && self.image.is_some()) {
            return Some("the root filesystem is not captured");
        }
        let Some(vfs) = self.vfs.upgrade() else {
            return Some("the sandbox filesystem is gone");
        };
        if !allow_fs_capture {
            let thread = vfs.quiescence().register();
            let Some(init) = self.init_fds(&vfs, &thread) else {
                return Some("the sandbox filesystem is gone");
            };
            // Restore puts every task on one table: the baseline plus the guestfs descriptors
            // captured from init's. Every table in use has to be that table's equal.
            let (live, boot) = match self.kernel.upgrade() {
                Some(kernel) => (kernel.fd_tables(), None),
                None => (Vec::new(), self.fds.upgrade()),
            };
            let init_fds = fd_state(&init);
            if live.iter().any(|fds| fd_state(fds) != init_fds) {
                return Some("guest changed its open fds");
            }
            for fds in boot.iter().chain([&init]) {
                let cur_fds = fd_state(fds);
                if cur_fds != self.base_fds {
                    // Exempt open FDs mounted on `/run/rvisor`: they are captured into
                    // `SnapshotManifest::guestfs_state` alongside `/run/rvisor/signal`
                    // registrations, active `/run/rvisor/hold` records, and pending transaction
                    // state, and restored at their exact original FD numbers on resume/clone (#659).
                    //
                    // When capturing `SnapshotParts::GPU`, also exempt open FDs referring to the
                    // specific registered GPU device nodes installed in `/dev` for this sandbox.
                    let gpu_kind = if allow_gpu_dev_fds && self.devfs_mount.is_valid() {
                        self.gpu_file_kind.map(FileKind::raw)
                    } else {
                        None
                    };
                    let allowed = (self.guestfs_mount.is_valid() || gpu_kind.is_some()) && {
                        let pin = thread.pin();
                        let filtered: Vec<_> = cur_fds
                            .into_iter()
                            .filter(|&(_, file, _)| {
                                vfs.file_table().meta_lockfree(&pin, file).is_none_or(|m| {
                                    let is_guestfs = self.guestfs_mount.is_valid()
                                        && m.mount == self.guestfs_mount;
                                    let is_gpu_dev = gpu_kind.is_some_and(|kind| {
                                        m.mount == self.devfs_mount && m.kind == kind
                                    });
                                    !(is_guestfs || is_gpu_dev)
                                })
                            })
                            .collect();
                        filtered == self.base_fds
                    };
                    if !allowed {
                        return Some("guest changed its open fds");
                    }
                }
            }
            if vfs.fs_contexts().snapshot(self.fs_ctx).ok() != self.base_ctx {
                return Some("guest changed its cwd, root, umask or controlling tty");
            }
            let unchanged = |(t, base): &(Weak<TmpFs>, _)| {
                t.upgrade().is_some_and(|t| tmpfs_usage(&t) == *base)
            };
            if !self.tmpfs.iter().all(unchanged) {
                return Some("guest changed a tmpfs");
            }
        }
        if vfs.mem_store().ever_paged() {
            return Some("guest mapped a tmpfs file");
        }
        if vfs.locks().any() {
            return Some("guest holds advisory file locks");
        }
        None
    }

    #[cfg(test)]
    pub(crate) fn detached() -> Self {
        Self {
            tty: false,
            tty_pty_id: None,
            tty_quiesce: None,
            has_volumes: false,
            volumes: None,
            root_is_tmpfs: true,
            image: None,
            vfs: Weak::new(),
            fs_ctx: Handle::INVALID,
            base_ctx: None,
            kernel: Weak::new(),
            fds: Weak::new(),
            base_fds: Vec::new(),
            devfs_mount: Handle::INVALID,
            guestfs_mount: Handle::INVALID,
            guestfs: Weak::new(),
            gpu_file_kind: None,
            tmpfs: Vec::new(),
            scaffold: &MOUNTPOINTS,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_tty_quiesce_for_test(
        vfs: &Arc<Vfs>,
        fs_ctx: Handle<FsContext>,
        fds: &Arc<FdTable>,
        tty_pty_id: u64,
        tty_quiesce: TtySnapshotQuiesce,
    ) -> Self {
        Self {
            tty: true,
            tty_pty_id: Some(tty_pty_id),
            tty_quiesce: Some(tty_quiesce),
            has_volumes: false,
            volumes: None,
            root_is_tmpfs: true,
            image: None,
            vfs: Arc::downgrade(vfs),
            fs_ctx,
            base_ctx: None,
            kernel: Weak::new(),
            fds: Arc::downgrade(fds),
            base_fds: Vec::new(),
            devfs_mount: Handle::INVALID,
            guestfs_mount: Handle::INVALID,
            guestfs: Weak::new(),
            gpu_file_kind: None,
            tmpfs: Vec::new(),
            scaffold: &MOUNTPOINTS,
        }
    }
}

fn fd_state(fds: &FdTable) -> Vec<(u32, Handle<FileDescription>, u32)> {
    fds.list_open_fds()
        .into_iter()
        .map(|(fd, file)| (fd, file, fds.get_fd_flags(fd).unwrap_or(0)))
        .collect()
}

fn tmpfs_usage(t: &TmpFs) -> (u64, u64) {
    let s = t.stats();
    (s.used_bytes, s.used_inodes)
}

fn fs_error(context: String, errno: Errno) -> WardenError {
    WardenError::Fs { context, errno }
}

fn fs_err(context: &'static str) -> impl Fn(Errno) -> WardenError {
    move |errno| fs_error(context.to_owned(), errno)
}

fn show(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

fn absolute(path: &[u8]) -> Vec<u8> {
    if path.first() == Some(&b'/') {
        path.to_vec()
    } else {
        [b"/".as_slice(), path].concat()
    }
}

#[cfg(unix)]
fn os_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    s.as_bytes().to_vec()
}

#[cfg(not(unix))]
fn os_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    s.to_string_lossy().into_owned().into_bytes()
}

#[cfg(unix)]
fn file_mode(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn file_mode(meta: &fs::Metadata) -> u32 {
    if meta.is_dir() { 0o755 } else { 0o644 }
}

#[cfg(unix)]
fn file_owner(meta: &fs::Metadata) -> (u32, u32) {
    use std::os::unix::fs::MetadataExt;
    (meta.uid(), meta.gid())
}

#[cfg(not(unix))]
fn file_owner(_meta: &fs::Metadata) -> (u32, u32) {
    (0, 0)
}

/// Whoever owns the `--rootfs` directory (the user who unpacked it) maps to root.
fn guest_owner((uid, gid): (u32, u32), (root_uid, root_gid): (u32, u32)) -> (u32, u32) {
    (
        if uid == root_uid { 0 } else { uid },
        if gid == root_gid { 0 } else { gid },
    )
}

fn mtime_ns(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as u64)
}

/// [`FileContentHost`] over a sandbox's `MmManager` that does not keep it alive,
/// so the runner still holds the last strong reference at teardown.
pub struct WeakMmHost<P: Platform + 'static>(pub Weak<MmManager<P>>);

impl<P: Platform + 'static> WeakMmHost<P> {
    fn mm(&self) -> Result<Arc<MmManager<P>>, Errno> {
        self.0.upgrade().ok_or(Errno::EIO)
    }
}

impl<P: Platform + 'static> FileContentHost for WeakMmHost<P> {
    fn create_file_content(
        &self,
        thread: &RegisteredThread,
        size: u64,
        backing: Option<Arc<dyn FileBacking>>,
    ) -> Result<Handle<FileContent>, Errno> {
        FileContentHost::create_file_content(&*self.mm()?, thread, size, backing)
    }

    fn read_file(
        &self,
        fc: Handle<FileContent>,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, Errno> {
        FileContentHost::read_file(&*self.mm()?, fc, offset, dst)
    }

    fn write_file(&self, fc: Handle<FileContent>, offset: u64, src: &[u8]) -> Result<usize, Errno> {
        FileContentHost::write_file(&*self.mm()?, fc, offset, src)
    }

    fn truncate_file(&self, fc: Handle<FileContent>, new_size: u64) -> Result<(), Errno> {
        FileContentHost::truncate_file(&*self.mm()?, fc, new_size)
    }

    fn file_size(&self, fc: Handle<FileContent>) -> Result<u64, Errno> {
        FileContentHost::file_size(&*self.mm()?, fc)
    }

    fn is_page_dirty_writable(&self, fc: Handle<FileContent>, file_page: u64) -> bool {
        self.mm()
            .is_ok_and(|mm| FileContentHost::is_page_dirty_writable(&*mm, fc, file_page))
    }

    fn has_dirty_pages(&self, fc: Handle<FileContent>) -> bool {
        self.mm()
            .is_ok_and(|mm| FileContentHost::has_dirty_pages(&*mm, fc))
    }

    fn resident_page_runs(&self, fc: Handle<FileContent>) -> Result<Vec<(u64, u64, bool)>, Errno> {
        FileContentHost::resident_page_runs(&*self.mm()?, fc)
    }

    fn destroy_file_content(
        &self,
        thread: &RegisteredThread,
        fc: Handle<FileContent>,
    ) -> Result<(), Errno> {
        match self.0.upgrade() {
            Some(mm) => FileContentHost::destroy_file_content(&*mm, thread, fc),
            None => Ok(()),
        }
    }

    fn release_file_content(&self, thread: &RegisteredThread, fc: Handle<FileContent>) {
        if let Some(mm) = self.0.upgrade() {
            FileContentHost::release_file_content(&*mm, thread, fc);
        }
    }
}

const CONSOLE_OUTPUT_BUFFER_CAP: usize = 64 * 1024;
const CONSOLE_ATOMIC_WRITE_MAX: usize = 4096;

/// Guest console: fd 0 reads the warden's stdin through [`StdinPump`], fd 1 goes
/// through [`ConsoleOutputPump`] to the `Host` console sink (warden stdout), fd 2 to
/// the same or, with [`SandboxFsConfig::stderr_passthrough`], straight to stderr.
struct ConsoleOps {
    waker: Arc<StdinWaker>,
    stdout_queue: Handle<WaitQueue>,
    output: Arc<ConsoleOutputPump>,
    stderr_passthrough: bool,
}

impl FileOps for ConsoleOps {
    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        if ctx.backend_id != STDIN || !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        self.waker.subscribe();
        stdin_pump().read(buf)
    }

    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        match ctx.backend_id {
            STDERR if self.stderr_passthrough => {
                let mut err = io::stderr().lock();
                let _ = err.write_all(data);
                let _ = err.flush();
                Ok(data.len())
            }
            STDOUT | STDERR => self
                .output
                .write(data, ctx.flags.contains(OpenFlags::NONBLOCK)),
            _ => Err(Errno::EBADF),
        }
    }

    fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
        match ctx.backend_id {
            STDIN => STDIN_PUMP
                .get()
                .map_or(PollEvents::empty(), StdinPump::readiness),
            STDERR if self.stderr_passthrough => PollEvents::OUT,
            STDOUT | STDERR => self.output.readiness(),
            _ => PollEvents::empty(),
        }
    }

    fn wait_queues(&self, ctx: &FileOpContext<'_>) -> Vec<Handle<WaitQueue>> {
        match ctx.backend_id {
            STDIN => {
                self.waker.subscribe();
                vec![self.waker.queue]
            }
            STDERR if self.stderr_passthrough => Vec::new(),
            STDOUT | STDERR => vec![self.stdout_queue],
            _ => Vec::new(),
        }
    }

    fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
        true
    }

    fn stat(&self, _ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        Ok(Stat {
            mode: S_IFCHR | 0o620,
            nlink: 1,
            rdev: makedev(5, 1),
            blksize: 1024,
            ..Stat::default()
        })
    }
}

struct StdoutWaker {
    tasks: Arc<TaskTables>,
    epoll: Arc<EpollRegistry>,
    queue: Handle<WaitQueue>,
}

impl StdoutWaker {
    fn wake(&self) {
        let thread = self.tasks.quiescence().register();
        let mut deferred = DeferredList::new();
        let _ = self.tasks.wait_table().notify(
            self.queue,
            (PollEvents::OUT | PollEvents::WRNORM).bits(),
            &thread,
            &mut deferred,
        );
        self.epoll.drain_deferred(&thread, &mut deferred);
    }
}

/// Bounded buffer between guest console writes and the host sink, drained by one host
/// thread, so a stalled reader of the warden's stdout blocks a guest write as an
/// interruptible guest wait and never a host thread that runs guest tasks.
pub(crate) struct ConsoleOutputPump {
    state: Mutex<ConsoleOutputState>,
    data_cv: Condvar,
    drained_cv: Condvar,
    waker: Weak<StdoutWaker>,
}

struct ConsoleOutputState {
    buf: Vec<u8>,
    closing: bool,
    discard: bool,
    exited: bool,
    notify_space: bool,
    thread: Option<JoinHandle<()>>,
}

impl ConsoleOutputPump {
    fn new(waker: Weak<StdoutWaker>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ConsoleOutputState {
                buf: Vec::new(),
                closing: false,
                discard: false,
                exited: false,
                notify_space: false,
                thread: None,
            }),
            data_cv: Condvar::new(),
            drained_cv: Condvar::new(),
            waker,
        })
    }

    fn lock(&self) -> MutexGuard<'_, ConsoleOutputState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(self: &Arc<Self>, data: &[u8], nonblock: bool) -> Result<usize, Errno> {
        if data.is_empty() {
            return Ok(0);
        }
        let mut st = self.lock();
        if st.discard || st.closing {
            return Ok(data.len());
        }
        let avail = CONSOLE_OUTPUT_BUFFER_CAP.saturating_sub(st.buf.len());
        // Keep short writes atomic (like PIPE_BUF) and avoid short blocking writes up to cap.
        let need = if data.len() <= CONSOLE_ATOMIC_WRITE_MAX {
            data.len()
        } else if nonblock {
            1
        } else {
            data.len().min(CONSOLE_OUTPUT_BUFFER_CAP)
        };
        if avail < need {
            st.notify_space = true;
            return Err(Errno::EAGAIN);
        }
        if st.thread.is_none() {
            let pump = Arc::clone(self);
            match thread::Builder::new()
                .name("warden-stdout".into())
                .spawn(move || pump.run())
            {
                Ok(handle) => {
                    st.buf.reserve(CONSOLE_OUTPUT_BUFFER_CAP);
                    st.thread = Some(handle);
                }
                Err(_) => {
                    drop(st);
                    host().write_console(data);
                    return Ok(data.len());
                }
            }
        }
        let n = data.len().min(avail);
        let was_empty = st.buf.is_empty();
        st.buf.extend_from_slice(&data[..n]);
        if CONSOLE_OUTPUT_BUFFER_CAP.saturating_sub(st.buf.len()) < CONSOLE_ATOMIC_WRITE_MAX {
            st.notify_space = true;
        }
        drop(st);
        if was_empty {
            self.data_cv.notify_one();
        }
        Ok(n)
    }

    fn readiness(&self) -> PollEvents {
        let mut st = self.lock();
        if st.discard || st.closing {
            return PollEvents::OUT;
        }
        let avail = CONSOLE_OUTPUT_BUFFER_CAP.saturating_sub(st.buf.len());
        if avail >= CONSOLE_ATOMIC_WRITE_MAX {
            PollEvents::OUT
        } else {
            st.notify_space = true;
            PollEvents::empty()
        }
    }

    pub(crate) fn discard(&self) {
        let mut st = self.lock();
        st.discard = true;
        st.buf.clear();
        let wake = std::mem::take(&mut st.notify_space);
        drop(st);
        self.data_cv.notify_all();
        self.drained_cv.notify_all();
        if wake && let Some(waker) = self.waker.upgrade() {
            waker.wake();
        }
    }

    pub(crate) fn drain_within(&self, limit: Duration) {
        let mut timed_out = false;
        let handle = {
            let mut st = self.lock();
            st.closing = true;
            if st.thread.is_none() {
                return;
            }
            if st.discard {
                st.buf.clear();
                let _ = st.thread.take();
                return;
            }
            self.data_cv.notify_all();
            let (mut st, _) = self
                .drained_cv
                .wait_timeout_while(st, limit, |st| !st.discard && !st.exited)
                .unwrap_or_else(PoisonError::into_inner);
            if st.discard {
                st.buf.clear();
                let _ = st.thread.take();
                None
            } else if st.exited {
                st.thread.take()
            } else {
                timed_out = true;
                let _ = st.thread.take();
                None
            }
        };
        if timed_out {
            self.discard();
        } else if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    pub(crate) fn drain_and_stop(&self) {
        let handle = {
            let mut st = self.lock();
            st.closing = true;
            if st.thread.is_none() {
                return;
            }
            if st.discard {
                st.buf.clear();
                let _ = st.thread.take();
                return;
            }
            self.data_cv.notify_all();
            st = self
                .drained_cv
                .wait_while(st, |st| !st.discard && !st.exited)
                .unwrap_or_else(PoisonError::into_inner);
            if st.discard {
                st.buf.clear();
                let _ = st.thread.take();
                None
            } else {
                st.thread.take()
            }
        };
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    fn run(&self) {
        let mut scratch = Vec::with_capacity(CONSOLE_OUTPUT_BUFFER_CAP);
        loop {
            let wake_writers = {
                let mut st = self.lock();
                loop {
                    if st.discard {
                        st.buf.clear();
                        st.exited = true;
                        drop(st);
                        self.drained_cv.notify_all();
                        return;
                    }
                    if !st.buf.is_empty() {
                        break;
                    }
                    if st.closing {
                        st.exited = true;
                        drop(st);
                        self.drained_cv.notify_all();
                        return;
                    }
                    st = self
                        .data_cv
                        .wait(st)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                std::mem::swap(&mut st.buf, &mut scratch);
                std::mem::take(&mut st.notify_space)
            };
            if wake_writers && let Some(waker) = self.waker.upgrade() {
                waker.wake();
            }
            host().write_console(&scratch);
            scratch.clear();
        }
    }
}

/// Told by the stdin pump thread when the warden's stdin has data or ended.
pub(crate) trait StdinWake: Send + Sync {
    fn wake(&self, events: PollEvents);
}

/// Subscribe to the process-wide stdin pump (starting it on first use).
pub(crate) fn stdin_subscribe(waker: Weak<dyn StdinWake>) {
    stdin_pump().lock().wakers.push(waker);
}

/// Take buffered stdin: `Ok(0)` at end of input, `EAGAIN` when there is none yet.
pub(crate) fn stdin_read(buf: &mut [u8]) -> Result<usize, Errno> {
    stdin_pump().read(buf)
}

/// Wakes one sandbox's stdin readers from the pump thread.
struct StdinWaker {
    tasks: Arc<TaskTables>,
    epoll: Arc<EpollRegistry>,
    queue: Handle<WaitQueue>,
    subscribed: AtomicBool,
}

impl StdinWaker {
    fn subscribe(self: &Arc<Self>) {
        if !self.subscribed.swap(true, Ordering::AcqRel) {
            stdin_subscribe(Arc::downgrade(self) as _);
        }
    }
}

impl StdinWake for StdinWaker {
    fn wake(&self, events: PollEvents) {
        let thread = self.tasks.quiescence().register();
        let mut deferred = DeferredList::new();
        let _ = self
            .tasks
            .wait_table()
            .notify(self.queue, events.bits(), &thread, &mut deferred);
        self.epoll.drain_deferred(&thread, &mut deferred);
    }
}

const STDIN_BUFFER_CAP: usize = 64 * 1024;

static STDIN_PUMP: OnceLock<StdinPump> = OnceLock::new();

/// Process-wide reader of the warden's stdin, started on the first guest read of
/// fd 0. The host read blocks on this thread only; guests wait interruptibly on
/// their stdin wait queue, so signals and stop-the-world still reach them.
struct StdinPump {
    state: Mutex<StdinState>,
    space: Condvar,
}

#[derive(Default)]
struct StdinState {
    buf: VecDeque<u8>,
    eof: bool,
    wakers: Vec<Weak<dyn StdinWake>>,
}

fn stdin_pump() -> &'static StdinPump {
    STDIN_PUMP.get_or_init(|| {
        let spawned = thread::Builder::new()
            .name("warden-stdin".into())
            .spawn(|| stdin_pump().run());
        StdinPump {
            state: Mutex::new(StdinState {
                eof: spawned.is_err(),
                ..StdinState::default()
            }),
            space: Condvar::new(),
        }
    })
}

impl StdinPump {
    fn lock(&self) -> MutexGuard<'_, StdinState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn read(&self, buf: &mut [u8]) -> Result<usize, Errno> {
        let mut st = self.lock();
        if st.buf.is_empty() {
            return if st.eof { Ok(0) } else { Err(Errno::EAGAIN) };
        }
        let n = buf.len().min(st.buf.len());
        for (dst, src) in buf.iter_mut().zip(st.buf.drain(..n)) {
            *dst = src;
        }
        drop(st);
        self.space.notify_one();
        Ok(n)
    }

    fn readiness(&self) -> PollEvents {
        let st = self.lock();
        match (st.buf.is_empty(), st.eof) {
            (false, _) => PollEvents::IN,
            (true, true) => PollEvents::IN | PollEvents::HUP,
            (true, false) => PollEvents::empty(),
        }
    }

    fn run(&self) {
        let mut chunk = vec![0u8; 16 * 1024];
        let mut stdin = io::stdin();
        loop {
            {
                let mut st = self.lock();
                while st.buf.len() >= STDIN_BUFFER_CAP {
                    st = self.space.wait(st).unwrap_or_else(PoisonError::into_inner);
                }
            }
            let n = match stdin.read(&mut chunk) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    crate::tty::wait_stdin();
                    continue;
                }
                Err(_) => 0,
            };
            let wakers: Vec<Arc<dyn StdinWake>> = {
                let mut st = self.lock();
                if n == 0 {
                    st.eof = true;
                } else {
                    st.buf.extend(&chunk[..n]);
                }
                st.wakers.retain(|w| w.strong_count() > 0);
                st.wakers.iter().filter_map(Weak::upgrade).collect()
            };
            let events = if n == 0 {
                PollEvents::IN | PollEvents::HUP
            } else {
                PollEvents::IN
            };
            for waker in wakers {
                waker.wake(events);
            }
            if n == 0 {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_kernel_fs::{
        F_OFD_SETLK, F_SETLK, F_UNLCK, F_WRLCK, Flock, LOCK_EX, LOCK_NB, LOCK_UN, SEEK_SET,
    };

    #[test]
    fn live_snapshot_of_a_sandbox_with_a_terminal_requires_filesystem_part() {
        let _ = crate::runtime::ensure_host_initialized();
        let quiescence = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
        let thread = quiescence.register();
        let fs = SandboxFs::build(
            &thread,
            &tasks,
            Arc::new(NoopContentHost),
            SandboxFsConfig {
                tty: Some(crate::tty::TtySize::default()),
                ..SandboxFsConfig::default()
            },
        )
        .expect("build SandboxFs with tty");
        let guard = fs.snapshot_guard();

        let err = guard.check().unwrap_err().to_string();
        assert!(err.contains("the sandbox has a terminal"), "{err}");
        let mem_err = guard
            .check_for_parts(SnapshotParts::MEMORY)
            .unwrap_err()
            .to_string();
        assert!(mem_err.contains("the sandbox has a terminal"), "{mem_err}");
        assert!(
            guard.check_for_parts(SnapshotParts::FS_AND_MEMORY).is_ok(),
            "FS_AND_MEMORY should allow a sandbox with a terminal"
        );
        assert!(
            guard.check_for_parts(SnapshotParts::FILESYSTEM).is_ok(),
            "FILESYSTEM should allow a sandbox with a terminal"
        );

        // Also verify `console_fds_v2` rejects the old `RVCD0001` format.
        let mut legacy = b"RVCD0001".to_vec();
        legacy.extend_from_slice(&0u32.to_le_bytes());
        assert!(ConsoleFdSnapshot::decode(&legacy).is_err());

        fs.teardown(&thread);
    }

    #[test]
    fn restore_cross_checks_console_tty_against_vfs_snapshot_masters() {
        let _ = crate::runtime::ensure_host_initialized();
        let quiescence = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
        let thread = quiescence.register();

        // Capture a real `--tty` sandbox snapshot (one live external-master console PTY).
        let fs_tty = SandboxFs::build(
            &thread,
            &tasks,
            Arc::new(NoopContentHost),
            SandboxFsConfig {
                tty: Some(crate::tty::TtySize::default()),
                ..SandboxFsConfig::default()
            },
        )
        .expect("build tty SandboxFs");
        let guard_tty = fs_tty.snapshot_guard();
        let tty_io = guard_tty.quiesce_tty_for_snapshot(&thread);
        let blobs_tty = guard_tty
            .capture_vfs_and_proc_state(&[], &[], &[(1, Handle::INVALID)], false)
            .expect("capture tty VFS")
            .expect("captured blobs");
        drop(tty_io);
        let live_vfs = VfsSnapshot::decode(&blobs_tty.rvfs_bytes).expect("decode live RVFS");
        let live_console =
            ConsoleFdSnapshot::decode(&blobs_tty.console_fds_bytes).expect("decode live console");
        let ConsoleTtyState::Live(live_pty_id) = live_console.console_tty else {
            panic!(
                "expected Live console_tty, got {:?}",
                live_console.console_tty
            );
        };
        fs_tty.teardown(&thread);

        // Capture a real non-tty sandbox with one guest-owned PTY pair (master + slave in guest FDs).
        let fs_plain = SandboxFs::build(
            &thread,
            &tasks,
            Arc::new(NoopContentHost),
            SandboxFsConfig::default(),
        )
        .expect("build plain SandboxFs");
        let m_fd = fs_plain
            .vfs()
            .open(
                &thread,
                fs_plain.fs_ctx(),
                fs_plain.fd_table(),
                b"/dev/ptmx",
                OpenFlags::RDWR | OpenFlags::NONBLOCK,
                0,
            )
            .expect("open guest /dev/ptmx");
        fs_plain
            .vfs()
            .pty_ioctl(
                &thread,
                fs_plain.fd_table(),
                m_fd,
                rvisor_kernel_fs::PtyIoctl::TiocSPtlck(false),
            )
            .expect("unlock guest pty");
        let _s_fd = fs_plain
            .vfs()
            .open(
                &thread,
                fs_plain.fs_ctx(),
                fs_plain.fd_table(),
                b"/dev/pts/0",
                OpenFlags::RDWR | OpenFlags::NONBLOCK,
                0,
            )
            .expect("open guest /dev/pts/0");
        let guard_plain = fs_plain.snapshot_guard();
        let blobs_plain = guard_plain
            .capture_vfs_and_proc_state(&[], &[], &[(1, Handle::INVALID)], false)
            .expect("capture plain VFS")
            .expect("captured plain blobs");
        let guest_pty_vfs =
            VfsSnapshot::decode(&blobs_plain.rvfs_bytes).expect("decode plain RVFS");
        let guest_pty_id = guest_pty_vfs.ptys[0].id;
        let plain_console = ConsoleFdSnapshot::decode(&blobs_plain.console_fds_bytes)
            .expect("decode plain console");
        assert_eq!(plain_console.console_tty, ConsoleTtyState::None);
        fs_plain.teardown(&thread);

        // Build a valid closed-master PTY snapshot (master_open == false, slave FDs still open).
        let mut closed_master_vfs = live_vfs.clone();
        closed_master_vfs.ptys[0].master_open = false;
        closed_master_vfs.ptys[0].hung_up = true;
        closed_master_vfs.ptys[0].pts_unpublished = true;

        // Build a snapshot with two open-master external PTYs (one matches Live(id), one orphaned).
        let mut extra_orphan_vfs = live_vfs.clone();
        let mut extra_pty = extra_orphan_vfs.ptys[0].clone();
        extra_pty.id = live_pty_id + 10;
        extra_pty.index = extra_orphan_vfs.ptys[0].index + 1;
        extra_pty.session = 0;
        extra_orphan_vfs.ptys.push(extra_pty);

        let try_restore = |vfs_snap: &VfsSnapshot, console: Option<&ConsoleFdSnapshot>| {
            let q = QuiescenceDomain::new();
            let t = Arc::new(TaskTables::new(Arc::clone(&q)).unwrap());
            let th = q.register();
            SandboxFs::build_from_vfs_snapshot(
                &th,
                &t,
                Arc::new(NoopContentHost),
                SandboxFsConfig::default(),
                vfs_snap,
                1,
                1,
                console,
            )
            .map(|(sb, restored)| {
                let has_tty = sb.tty.is_some();
                for (_, ctx_h) in restored.fs_contexts {
                    sb.vfs().unpin_fs_context(&th, ctx_h);
                }
                for (_, ft) in restored.fd_tables {
                    sb.vfs().close_all_fds(&th, &ft);
                }
                sb.teardown(&th);
                has_tty
            })
        };

        let make_console = |state| ConsoleFdSnapshot {
            console_tty: state,
            entries: Vec::new(),
        };

        // Refused cases:
        // 1. Live(id) naming a PTY missing from the VFS snapshot.
        assert!(matches!(
            try_restore(
                &live_vfs,
                Some(&make_console(ConsoleTtyState::Live(live_pty_id + 99)))
            ),
            Err(WardenError::Snapshot(SnapshotError::InvalidManifest(_)))
        ));
        // 2. Live(id) naming a PTY whose master_open is false.
        assert!(matches!(
            try_restore(
                &closed_master_vfs,
                Some(&make_console(ConsoleTtyState::Live(live_pty_id)))
            ),
            Err(WardenError::Snapshot(SnapshotError::InvalidManifest(_)))
        ));
        // 3. Live(id) whose PTY also has a guest PtyMaster description.
        assert!(matches!(
            try_restore(
                &guest_pty_vfs,
                Some(&make_console(ConsoleTtyState::Live(guest_pty_id)))
            ),
            Err(WardenError::Snapshot(SnapshotError::InvalidManifest(_)))
        ));
        // 4. Orphaned open master with ConsoleTtyState::None (both explicit and absent console blob).
        assert!(matches!(
            try_restore(&live_vfs, Some(&make_console(ConsoleTtyState::None))),
            Err(WardenError::Snapshot(SnapshotError::InvalidManifest(_)))
        ));
        assert!(matches!(
            try_restore(&live_vfs, None),
            Err(WardenError::Snapshot(SnapshotError::InvalidManifest(_)))
        ));
        // 5. Orphaned open master with ConsoleTtyState::Closed.
        assert!(matches!(
            try_restore(&live_vfs, Some(&make_console(ConsoleTtyState::Closed))),
            Err(WardenError::Snapshot(SnapshotError::InvalidManifest(_)))
        ));
        // 6. Extra orphaned open master alongside a valid Live(id).
        assert!(matches!(
            try_restore(
                &extra_orphan_vfs,
                Some(&make_console(ConsoleTtyState::Live(live_pty_id)))
            ),
            Err(WardenError::Snapshot(SnapshotError::InvalidManifest(_)))
        ));

        // Accepted cases (all three shapes: None, Closed, Live):
        assert!(
            !try_restore(&guest_pty_vfs, Some(&plain_console)).expect("accept None with guest PTY")
        );
        assert!(
            try_restore(
                &closed_master_vfs,
                Some(&make_console(ConsoleTtyState::Closed))
            )
            .expect("accept Closed with hung-up PTY")
        );
        assert!(try_restore(&live_vfs, Some(&live_console)).expect("accept Live console PTY"));
    }

    struct NoopContentHost;

    impl FileContentHost for NoopContentHost {
        fn create_file_content(
            &self,
            _thread: &RegisteredThread,
            _size: u64,
            _backing: Option<Arc<dyn FileBacking>>,
        ) -> Result<Handle<FileContent>, Errno> {
            Err(Errno::ENOSYS)
        }
        fn read_file(
            &self,
            _fc: Handle<FileContent>,
            _offset: u64,
            _dst: &mut [u8],
        ) -> Result<usize, Errno> {
            Err(Errno::ENOSYS)
        }
        fn write_file(
            &self,
            _fc: Handle<FileContent>,
            _offset: u64,
            _src: &[u8],
        ) -> Result<usize, Errno> {
            Err(Errno::ENOSYS)
        }
        fn truncate_file(&self, _fc: Handle<FileContent>, _new_size: u64) -> Result<(), Errno> {
            Err(Errno::ENOSYS)
        }
        fn file_size(&self, _fc: Handle<FileContent>) -> Result<u64, Errno> {
            Err(Errno::ENOSYS)
        }
        fn is_page_dirty_writable(&self, _fc: Handle<FileContent>, _file_page: u64) -> bool {
            false
        }
        fn has_dirty_pages(&self, _fc: Handle<FileContent>) -> bool {
            false
        }
        fn resident_page_runs(
            &self,
            _fc: Handle<FileContent>,
        ) -> Result<Vec<(u64, u64, bool)>, Errno> {
            Ok(Vec::new())
        }
        fn destroy_file_content(
            &self,
            _thread: &RegisteredThread,
            _fc: Handle<FileContent>,
        ) -> Result<(), Errno> {
            Ok(())
        }
        fn release_file_content(&self, _thread: &RegisteredThread, _fc: Handle<FileContent>) {}
    }

    #[test]
    fn snapshot_guard_refuses_held_file_locks_and_allows_after_unlock() {
        let _ = crate::runtime::ensure_host_initialized();
        let quiescence = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
        let mut thread = quiescence.register();
        let spawned = tasks
            .spawn_init_process(&thread, rvisor_kernel_task::TaskHandleSet::default())
            .unwrap();
        let fs = SandboxFs::build(
            &thread,
            &tasks,
            Arc::new(NoopContentHost),
            SandboxFsConfig::default(),
        )
        .unwrap();
        let guard = fs.snapshot_guard();
        assert!(guard.check().is_ok(), "clean boot state allows snapshot");

        // 1. POSIX record lock on console stdout (fd 1): no fd-table or tmpfs change.
        let mut wr = Flock {
            l_type: F_WRLCK,
            l_whence: SEEK_SET as i16,
            l_start: 0,
            l_len: 0,
            l_pid: 0,
        };
        let mut un = Flock {
            l_type: F_UNLCK,
            ..wr
        };
        fs.vfs()
            .fcntl_lock(
                fs.fd_table(),
                1,
                F_SETLK,
                &mut wr,
                1,
                &spawned.owner,
                &mut thread,
            )
            .unwrap();
        let err = guard.check().unwrap_err().to_string();
        assert!(
            err.contains("advisory file locks"),
            "expected lock refusal, got: {err}"
        );
        fs.vfs()
            .fcntl_lock(
                fs.fd_table(),
                1,
                F_SETLK,
                &mut un,
                1,
                &spawned.owner,
                &mut thread,
            )
            .unwrap();
        assert!(guard.check().is_ok(), "POSIX unlock restores eligibility");

        // 2. OFD record lock on fd 1.
        fs.vfs()
            .fcntl_lock(
                fs.fd_table(),
                1,
                F_OFD_SETLK,
                &mut wr,
                1,
                &spawned.owner,
                &mut thread,
            )
            .unwrap();
        let err = guard.check().unwrap_err().to_string();
        assert!(
            err.contains("advisory file locks"),
            "expected OFD lock refusal, got: {err}"
        );
        fs.vfs()
            .fcntl_lock(
                fs.fd_table(),
                1,
                F_OFD_SETLK,
                &mut un,
                1,
                &spawned.owner,
                &mut thread,
            )
            .unwrap();
        assert!(guard.check().is_ok(), "OFD unlock restores eligibility");

        // 3. flock(2) on fd 1.
        fs.vfs()
            .flock(
                fs.fd_table(),
                1,
                LOCK_EX | LOCK_NB,
                &spawned.owner,
                &mut thread,
            )
            .unwrap();
        let err = guard.check().unwrap_err().to_string();
        assert!(
            err.contains("advisory file locks"),
            "expected flock refusal, got: {err}"
        );
        fs.vfs()
            .flock(fs.fd_table(), 1, LOCK_UN, &spawned.owner, &mut thread)
            .unwrap();
        assert!(guard.check().is_ok(), "flock unlock restores eligibility");
    }

    #[test]
    fn memory_snapshot_checks_init_replacement_fd_table() {
        let _ = crate::runtime::ensure_host_initialized();
        let quiescence = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
        let thread = quiescence.register();
        let init = tasks
            .spawn_init_process(&thread, Default::default())
            .unwrap();
        let fs = SandboxFs::build(
            &thread,
            &tasks,
            Arc::new(NoopContentHost),
            SandboxFsConfig::default(),
        )
        .unwrap();
        let guard = fs.snapshot_guard();
        let active = fs.vfs().clone_fd_table(&thread, fs.fd_table()).unwrap();
        fs.vfs().register_proc_files(init.tgid, &active);
        let fd = active
            .dup_from(&thread, fs.vfs().file_table(), 1, 0, false)
            .unwrap();
        let err = guard.check_for_parts(SnapshotParts::MEMORY).unwrap_err();
        assert!(
            err.to_string().contains("guest changed its open fds"),
            "{err}"
        );
        fs.vfs().close(&thread, &active, fd).unwrap();
        guard.check_for_parts(SnapshotParts::MEMORY).unwrap();

        // The boot table, as a process that still shares it would change it.
        let fd = fs
            .fd_table()
            .dup_from(&thread, fs.vfs().file_table(), 1, 0, false)
            .unwrap();
        let err = guard.check_for_parts(SnapshotParts::MEMORY).unwrap_err();
        assert!(
            err.to_string().contains("guest changed its open fds"),
            "{err}"
        );
        fs.vfs().close(&thread, fs.fd_table(), fd).unwrap();
        guard.check_for_parts(SnapshotParts::MEMORY).unwrap();
        fs.vfs().close_all_fds(&thread, &active);
        fs.teardown(&thread);
    }

    #[test]
    fn guestfs_snapshot_dir_opath_and_dup_correlation() {
        let _ = crate::runtime::ensure_host_initialized();
        let quiescence = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
        let thread = quiescence.register();
        let spawned = tasks
            .spawn_init_process(&thread, rvisor_kernel_task::TaskHandleSet::default())
            .unwrap();
        let fs = SandboxFs::build(
            &thread,
            &tasks,
            Arc::new(NoopContentHost),
            SandboxFsConfig::default(),
        )
        .unwrap();
        let guard = fs.snapshot_guard();

        let active = fs.vfs().clone_fd_table(&thread, fs.fd_table()).unwrap();
        fs.vfs().register_proc_files(spawned.tgid, &active);
        let dir_root_fd = fs
            .vfs()
            .open(
                &thread,
                fs.fs_ctx(),
                &active,
                b"/run/rvisor",
                OpenFlags::RDONLY | OpenFlags::DIRECTORY,
                0,
            )
            .unwrap();
        let dir_meta_fd = fs
            .vfs()
            .open(
                &thread,
                fs.fs_ctx(),
                &active,
                b"/run/rvisor/meta",
                OpenFlags::RDONLY | OpenFlags::DIRECTORY | OpenFlags::CLOEXEC,
                0,
            )
            .unwrap();
        let opath_fd = fs
            .vfs()
            .open(
                &thread,
                fs.fs_ctx(),
                &active,
                b"/run/rvisor/events",
                OpenFlags::RDONLY | OpenFlags::PATH,
                0,
            )
            .unwrap();
        let hold_fd = fs
            .vfs()
            .open(
                &thread,
                fs.fs_ctx(),
                &active,
                b"/run/rvisor/hold",
                OpenFlags::RDWR,
                0,
            )
            .unwrap();
        let hold_dup_fd = active
            .dup_from(&thread, fs.vfs().file_table(), hold_fd, 0, true)
            .unwrap();

        let bytes = guard
            .capture_guestfs_state(&tasks)
            .expect("capture")
            .expect("non-empty guestfs state");
        fs.vfs().close_all_fds(&thread, &active);
        let decoded = GuestFsSnapshotState::decode_bytes(&bytes).expect("decode");
        assert_eq!(decoded.open_fds.len(), 5);

        let by_fd = |fd: u32| {
            decoded
                .open_fds
                .iter()
                .find(|e| e.fd == fd)
                .expect("fd present")
        };
        let e_root = by_fd(dir_root_fd);
        let e_meta = by_fd(dir_meta_fd);
        let e_opath = by_fd(opath_fd);
        let e_hold = by_fd(hold_fd);
        let e_hold_dup = by_fd(hold_dup_fd);

        assert_eq!(e_root.rel_path, "");
        assert_eq!(e_meta.rel_path, "meta");
        assert_eq!(e_opath.rel_path, "events");
        assert_eq!(e_hold.rel_path, "hold");
        assert_eq!(e_hold_dup.rel_path, "hold");

        // Independent DIR and O_PATH opens must have attr_open_id == None and distinct desc_ids.
        assert_eq!(e_root.attr_open_id, None);
        assert_eq!(e_meta.attr_open_id, None);
        assert_eq!(e_opath.attr_open_id, None);
        assert_ne!(e_root.desc_id, e_meta.desc_id);
        assert_ne!(e_root.desc_id, e_opath.desc_id);
        assert_ne!(e_meta.desc_id, e_opath.desc_id);
        assert_ne!(e_root.desc_id, e_hold.desc_id);
        assert_ne!(e_opath.desc_id, e_hold.desc_id);

        // True dup() of ATTR FD shares desc_id and attr_open_id while preserving per-FD cloexec.
        assert!(e_hold.attr_open_id.is_some());
        assert_eq!(e_hold.desc_id, e_hold_dup.desc_id);
        assert_eq!(e_hold.attr_open_id, e_hold_dup.attr_open_id);
        assert!(!e_hold.cloexec);
        assert!(e_hold_dup.cloexec);

        // Restore into a fresh SandboxFs and verify zero false aliasing and true dup() sharing.
        let fs2 = SandboxFs::build(
            &thread,
            &tasks,
            Arc::new(NoopContentHost),
            SandboxFsConfig::default(),
        )
        .unwrap();
        fs2.restore_guestfs_state(&thread, spawned.thread_group, 1, &bytes)
            .expect("restore");

        let open_map: HashMap<u32, Handle<FileDescription>> =
            fs2.fd_table().list_open_fds().into_iter().collect();
        let h_root = open_map[&dir_root_fd];
        let h_meta = open_map[&dir_meta_fd];
        let h_opath = open_map[&opath_fd];
        let h_hold = open_map[&hold_fd];
        let h_hold_dup = open_map[&hold_dup_fd];

        assert_ne!(h_root, h_meta, "independent dir FDs must not alias");
        assert_ne!(h_root, h_opath, "dir and O_PATH FDs must not alias");
        assert_ne!(h_meta, h_opath, "dir and O_PATH FDs must not alias");
        assert_ne!(h_opath, h_hold, "O_PATH and ATTR FDs must not alias");
        assert_eq!(
            h_hold, h_hold_dup,
            "dup()ed ATTR FDs must share one open file description"
        );

        assert_eq!(fs2.fd_table().get_fd_flags(dir_root_fd).unwrap(), 0);
        assert_eq!(
            fs2.fd_table().get_fd_flags(dir_meta_fd).unwrap(),
            FD_CLOEXEC
        );
        assert_eq!(fs2.fd_table().get_fd_flags(hold_fd).unwrap(), 0);
        assert_eq!(
            fs2.fd_table().get_fd_flags(hold_dup_fd).unwrap(),
            FD_CLOEXEC
        );

        let resolve_rel = |h: Handle<FileDescription>| -> String {
            let dentry = {
                let pin = thread.pin();
                fs2.vfs()
                    .file_table()
                    .meta_lockfree(&pin, h)
                    .unwrap()
                    .dentry
            };
            let mut comps = fs2
                .guestfs()
                .filesystem()
                .dentry_path_components(&thread, dentry)
                .unwrap();
            comps.reverse();
            comps
                .into_iter()
                .map(|c| String::from_utf8(c).unwrap())
                .collect::<Vec<_>>()
                .join("/")
        };
        assert_eq!(resolve_rel(h_root), "");
        assert_eq!(resolve_rel(h_meta), "meta");
        assert_eq!(resolve_rel(h_opath), "events");
        assert_eq!(resolve_rel(h_hold), "hold");

        let opath_flags = {
            let pin = thread.pin();
            fs2.vfs().file_table().status_flags(&pin, h_opath).unwrap()
        };
        assert!(opath_flags.contains(OpenFlags::PATH));
    }

    #[test]
    fn guestfs_restore_rejects_console_fd_collision_without_clobbering() {
        let _ = crate::runtime::ensure_host_initialized();
        let quiescence = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
        let thread = quiescence.register();
        let spawned = tasks
            .spawn_init_process(&thread, rvisor_kernel_task::TaskHandleSet::default())
            .unwrap();
        let fs = SandboxFs::build(
            &thread,
            &tasks,
            Arc::new(NoopContentHost),
            SandboxFsConfig::default(),
        )
        .unwrap();

        let orig_fd0 = fs
            .fd_table()
            .list_open_fds()
            .into_iter()
            .find(|&(fd, _)| fd == 0)
            .map(|(_, h)| h)
            .expect("console fd 0 open");

        let colliding = GuestFsSnapshotState {
            open_fds: vec![
                GuestFsOpenFd {
                    fd: 10,
                    rel_path: "meta".into(),
                    open_flags: (OpenFlags::RDONLY | OpenFlags::DIRECTORY).bits(),
                    cloexec: false,
                    offset: 0,
                    desc_id: 1,
                    attr_open_id: None,
                },
                GuestFsOpenFd {
                    fd: 0,
                    rel_path: "events".into(),
                    open_flags: OpenFlags::RDONLY.bits(),
                    cloexec: false,
                    offset: 0,
                    desc_id: 2,
                    attr_open_id: Some(1),
                },
            ],
            ..GuestFsSnapshotState::default()
        };

        let err = fs
            .restore_guestfs_state(&thread, spawned.thread_group, 1, &colliding.encode_bytes())
            .unwrap_err();
        assert!(
            matches!(err, SnapshotError::InvalidManifest(_)),
            "expected InvalidManifest on fd 0 collision, got: {err:?}"
        );

        // Console fd 0 must be untouched and fd 10 must not have been installed.
        let after: HashMap<u32, Handle<FileDescription>> =
            fs.fd_table().list_open_fds().into_iter().collect();
        assert_eq!(after.get(&0).copied(), Some(orig_fd0));
        assert!(!after.contains_key(&10));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn resolve_backing_region_handles_shared_memfd_private_file_and_fails_closed_on_anon() {
        use std::io::{Read, Seek, SeekFrom, Write};
        use std::os::fd::AsRawFd;

        use rvisor_kernel_core::Host;
        use rvisor_kernel_platform::{BackingEntry, LinuxHost, RegionKind};

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));

        // 1. SharedMemfd from LinuxHost::alloc_backing resolves RW with offset 0.
        let backing = host.alloc_backing(4096).expect("alloc_backing");
        let (owned_fd, offset) =
            resolve_backing_region(&registry, backing.id).expect("resolve SharedMemfd");
        assert_eq!(offset, 0);
        let mut memfd_file = fs::File::from(owned_fd);
        memfd_file.write_all(b"gpu-pin-ok").expect("write memfd");
        memfd_file.seek(SeekFrom::Start(0)).expect("seek memfd");
        let mut buf = [0u8; 10];
        memfd_file.read_exact(&mut buf).expect("read memfd");
        assert_eq!(&buf, b"gpu-pin-ok");
        host.release_region(backing.id).expect("release backing");

        // 2. PrivateFile resolves RO with its exact fd_offset.
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tmp_dir = std::env::temp_dir().join(format!(
            "rvisor-resolve-backing-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&tmp_dir).expect("create temp dir");
        struct DirGuard(PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _dir_guard = DirGuard(tmp_dir.clone());
        let tmp_path = tmp_dir.join("backing.bin");
        fs::write(&tmp_path, b"0123456789abcdef").expect("write temp file");
        let ro_file = fs::File::open(&tmp_path).expect("open temp file");
        let file_region = RegionId(BackingRegistry::next_id());
        registry.register(
            file_region,
            BackingEntry {
                fd: ro_file.as_raw_fd(),
                fd_offset: 6,
                base: 0,
                len: 10,
                kind: RegionKind::PrivateFile,
            },
        );
        let (resolved_fd, file_offset) =
            resolve_backing_region(&registry, file_region).expect("resolve PrivateFile");
        assert_eq!(file_offset, 6);
        let mut ro_check = fs::File::from(resolved_fd);
        ro_check.seek(SeekFrom::Start(file_offset)).expect("seek");
        let mut tail = [0u8; 4];
        ro_check.read_exact(&mut tail).expect("read PrivateFile");
        assert_eq!(&tail, b"6789");
        registry.unregister(file_region);
        drop(ro_file);

        // 3. PrivateAnon and unknown regions fail closed (None).
        let anon_region = RegionId(BackingRegistry::next_id());
        registry.register(
            anon_region,
            BackingEntry {
                fd: -1,
                fd_offset: 0,
                base: 0x1000,
                len: 4096,
                kind: RegionKind::PrivateAnon,
            },
        );
        assert!(resolve_backing_region(&registry, anon_region).is_none());
        registry.unregister(anon_region);
        assert!(resolve_backing_region(&registry, RegionId(u64::MAX)).is_none());
    }

    #[test]
    fn fs_snapshot_guard_refuses_all_parts_when_volumes_mounted() {
        let mut guard = FsSnapshotGuard::detached();
        guard.has_volumes = true;

        let err = guard.check().expect_err("check() must refuse volumes");
        assert!(
            matches!(err, SnapshotError::InvalidArgument(ref m) if m.contains("mounted shared volumes")),
            "unexpected error: {err:?}"
        );

        let all_combos = [
            SnapshotParts(0),
            SnapshotParts::FILESYSTEM,
            SnapshotParts::MEMORY,
            SnapshotParts::GPU,
            SnapshotParts::FS_AND_MEMORY,
            SnapshotParts(SnapshotParts::FILESYSTEM.0 | SnapshotParts::GPU.0),
            SnapshotParts(SnapshotParts::MEMORY.0 | SnapshotParts::GPU.0),
            SnapshotParts::ALL,
        ];
        for parts in all_combos {
            let err = guard
                .check_for_parts(parts)
                .expect_err("check_for_parts must refuse volumes");
            assert!(
                matches!(err, SnapshotError::InvalidArgument(ref m) if m.contains("mounted shared volumes")),
                "unexpected error for {parts:?}: {err:?}"
            );
        }
    }

    struct CountingReleaseHook(Arc<std::sync::atomic::AtomicUsize>);

    impl rvisor_kernel_fs::FileReleaseHook for CountingReleaseHook {
        fn on_file_release(&self, _thread: &RegisteredThread, _file: Handle<FileDescription>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn build_multi_table_vfs_snapshot(
        thread: &RegisteredThread,
        tasks: &Arc<TaskTables>,
        make_etc_regular_file: bool,
    ) -> VfsSnapshot {
        let src_fs = SandboxFs::build(
            thread,
            tasks,
            Arc::new(NoopContentHost),
            SandboxFsConfig::default(),
        )
        .expect("build source SandboxFs");
        let vfs = src_fs.vfs();

        if make_etc_regular_file {
            let etc_fd = vfs
                .open(
                    thread,
                    src_fs.fs_ctx(),
                    src_fs.fd_table(),
                    b"/etc",
                    OpenFlags::RDWR | OpenFlags::CREAT,
                    0o644,
                )
                .expect("create regular /etc");
            vfs.close(thread, src_fs.fd_table(), etc_fd).unwrap();
        }

        // Open a regular file in init's FD table (table 1).
        let _init_file = vfs
            .open(
                thread,
                src_fs.fs_ctx(),
                src_fs.fd_table(),
                b"/tmp/init.txt",
                OpenFlags::RDWR | OpenFlags::CREAT,
                0o644,
            )
            .expect("open /tmp/init.txt");

        // Create a second distinct FsContext (cwd = /tmp) and distinct FdTable (table 2)
        // holding a regular file, a pipe pair, and a PTY master.
        let extra_ctx = vfs
            .fs_contexts()
            .clone_context(thread, vfs.mounts(), src_fs.fs_ctx())
            .expect("clone extra fs context");
        vfs.chdir(thread, extra_ctx, b"/tmp")
            .expect("chdir extra ctx");
        let extra_fds = FdTable::with_default_limit();
        let _extra_file = vfs
            .open(
                thread,
                extra_ctx,
                &extra_fds,
                b"/tmp/extra.txt",
                OpenFlags::RDWR | OpenFlags::CREAT,
                0o644,
            )
            .expect("open /tmp/extra.txt");
        let (_pipe_r, _pipe_w) = vfs.create_pipe(thread, &extra_fds, 0).expect("pipe");
        let _ptmx = vfs
            .open(
                thread,
                extra_ctx,
                &extra_fds,
                b"/dev/ptmx",
                OpenFlags::RDWR,
                0,
            )
            .expect("open /dev/ptmx");

        let console_handles: HashSet<Handle<FileDescription>> = src_fs
            .fd_table()
            .list_open_fds()
            .into_iter()
            .filter_map(|(fd, h)| (fd <= 2).then_some(h))
            .collect();
        let snap = VfsSnapshot::capture_filtered(
            vfs,
            thread,
            &[(1, src_fs.fs_ctx()), (2, extra_ctx)],
            &[(1, src_fs.fd_table().as_ref()), (2, extra_fds.as_ref())],
            |_, _, h| console_handles.contains(&h),
        )
        .expect("capture VfsSnapshot");

        vfs.close_all_fds(thread, &extra_fds);
        vfs.unpin_fs_context(thread, extra_ctx);
        src_fs.teardown(thread);
        snap
    }

    #[test]
    fn restore_rollback_closes_all_tables_and_contexts_on_console_fd_install_failure() {
        let _ = crate::runtime::ensure_host_initialized();
        let quiescence = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
        let thread = quiescence.register();

        let snap = build_multi_table_vfs_snapshot(&thread, &tasks, false);

        // One valid console FD (actually installed) followed by one at MAX_FD_LIMIT
        // which fails `FdTable::install_at` after RVFS already returned its tables.
        let bad_console = ConsoleFdSnapshot {
            console_tty: ConsoleTtyState::None,
            entries: vec![
                SavedConsoleFd {
                    table_id: 1,
                    fd: 0,
                    desc_id: 1,
                    stream: STDIN,
                    status_flags: OpenFlags::RDONLY.bits(),
                    cloexec: false,
                },
                SavedConsoleFd {
                    table_id: 1,
                    fd: rvisor_kernel_fs::MAX_FD_LIMIT,
                    desc_id: 2,
                    stream: STDOUT,
                    status_flags: OpenFlags::WRONLY.bits(),
                    cloexec: false,
                },
            ],
        };

        let released = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut observed_vfs: Option<Arc<Vfs>> = None;
        let res = SandboxFs::restore_with_image_root(
            &thread,
            &tasks,
            Arc::new(NoopContentHost),
            None,
            SandboxFsConfig::default(),
            &snap,
            1,
            1,
            Some(&bad_console),
            |vfs| {
                vfs.file_table()
                    .register_release_hook(Arc::new(CountingReleaseHook(Arc::clone(&released))));
                observed_vfs = Some(Arc::clone(vfs));
            },
        );
        let err = match res {
            Ok(_) => panic!("expected console fd install_at failure"),
            Err(err) => err,
        };
        assert!(
            matches!(err, WardenError::Snapshot(SnapshotError::InvalidManifest(ref m)) if m.contains("install restored console fd")),
            "unexpected error: {err:?}"
        );

        let vfs = observed_vfs.expect("pre_restore_ops must observe restored Vfs");
        assert_eq!(
            vfs.file_table().stats().live_rows,
            0,
            "every restored FileDescription across all tables must be closed on rollback"
        );
        assert_eq!(
            vfs.fs_contexts().stats().live_rows,
            0,
            "every restored FsContext pin must be released on rollback"
        );
        // 1 init file + 1 extra file + 2 pipe ends + 1 ptmx + 1 installed console fd 0 + 1 failed console fd = 7.
        assert!(
            released.load(Ordering::Acquire) >= 6,
            "expected FileReleaseHook to fire for all restored FDs, got {}",
            released.load(Ordering::Acquire)
        );
        assert_eq!(rvisor_kernel_table::held_lock_count(), 0);
    }

    #[test]
    fn restore_rollback_closes_all_tables_and_contexts_on_post_sandbox_failure() {
        let _ = crate::runtime::ensure_host_initialized();
        let quiescence = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
        let thread = quiescence.register();

        // Regular file at `/etc` causes `install_resolv_conf` to fail with ENOTDIR
        // AFTER `SandboxFs` is constructed (where `SandboxFs::drop` alone only drains table 1).
        let snap = build_multi_table_vfs_snapshot(&thread, &tasks, true);

        let released = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut observed_vfs: Option<Arc<Vfs>> = None;
        let cfg = SandboxFsConfig {
            nic: Some(NicSource::Connect(PathBuf::from(
                "/nonexistent/rvisor-rollback-nic.sock",
            ))),
            ..SandboxFsConfig::default()
        };
        let res = SandboxFs::restore_with_image_root(
            &thread,
            &tasks,
            Arc::new(NoopContentHost),
            None,
            cfg,
            &snap,
            1,
            1,
            None,
            |vfs| {
                vfs.file_table()
                    .register_release_hook(Arc::new(CountingReleaseHook(Arc::clone(&released))));
                observed_vfs = Some(Arc::clone(vfs));
            },
        );
        let err = match res {
            Ok(_) => panic!("expected install_resolv_conf failure"),
            Err(err) => err,
        };
        assert!(
            matches!(err, WardenError::Fs { .. }),
            "unexpected error: {err:?}"
        );

        let vfs = observed_vfs.expect("pre_restore_ops must observe restored Vfs");
        assert_eq!(
            vfs.file_table().stats().live_rows,
            0,
            "every restored FileDescription across all tables must be closed on rollback"
        );
        assert_eq!(
            vfs.fs_contexts().stats().live_rows,
            0,
            "every restored FsContext pin must be released on rollback"
        );
        // 1 init file + 1 extra file + 2 pipe ends + 1 ptmx = 5.
        assert!(
            released.load(Ordering::Acquire) >= 5,
            "expected FileReleaseHook to fire for all restored FDs, got {}",
            released.load(Ordering::Acquire)
        );
        assert_eq!(rvisor_kernel_table::held_lock_count(), 0);
    }

    #[test]
    fn proc_meta_snapshot_roundtrip_and_rejects_truncated_and_hostile_blobs() {
        let snap = ProcMetaSnapshot {
            entries: vec![SavedProcMeta {
                tgid: 1,
                comm: "app".to_string(),
                cmdline: vec!["/bin/app".to_string(), "--flag".to_string()],
                exe: Some("/bin/app".to_string()),
                auxv: vec![1, 2, 3, 4],
                vmas: vec![SavedVmaOrigin {
                    start: 0x0040_0000,
                    end: 0x0040_2000,
                    file_offset: 0x1000,
                    dev: 0x0103,
                    ino: 42,
                    path: "/bin/app".to_string(),
                    deleted: false,
                }],
            }],
        };
        let encoded = snap.encode();
        assert_eq!(ProcMetaSnapshot::decode(&encoded).unwrap(), snap);

        // Every strict prefix must fail with InvalidManifest (truncated).
        for cut in 0..encoded.len() {
            assert!(
                matches!(
                    ProcMetaSnapshot::decode(&encoded[..cut]),
                    Err(SnapshotError::InvalidManifest(_))
                ),
                "prefix len {cut} should fail decode"
            );
        }

        // Trailing bytes must be rejected.
        let mut with_trailing = encoded.clone();
        with_trailing.push(0);
        assert!(matches!(
            ProcMetaSnapshot::decode(&with_trailing),
            Err(SnapshotError::InvalidManifest(_))
        ));

        // Bad magic (e.g. old RVPM0001) must be rejected.
        let mut bad_magic = encoded.clone();
        bad_magic[7] = b'1';
        assert!(matches!(
            ProcMetaSnapshot::decode(&bad_magic),
            Err(SnapshotError::InvalidManifest(_))
        ));

        // Hostile huge entry count.
        let mut huge_entries = Vec::from(PROC_META_MAGIC);
        huge_entries.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            ProcMetaSnapshot::decode(&huge_entries),
            Err(SnapshotError::InvalidManifest(_))
        ));

        // Hostile huge string length.
        let mut huge_str = Vec::from(PROC_META_MAGIC);
        huge_str.extend_from_slice(&1u32.to_le_bytes()); // 1 entry
        huge_str.extend_from_slice(&1u32.to_le_bytes()); // tgid = 1
        huge_str.extend_from_slice(&((MAX_SAVED_STRING_LEN as u32) + 1).to_le_bytes());
        assert!(matches!(
            ProcMetaSnapshot::decode(&huge_str),
            Err(SnapshotError::InvalidManifest(_))
        ));

        // Invalid exe tag (2).
        let mut bad_exe_tag = Vec::from(PROC_META_MAGIC);
        bad_exe_tag.extend_from_slice(&1u32.to_le_bytes()); // 1 entry
        bad_exe_tag.extend_from_slice(&1u32.to_le_bytes()); // tgid = 1
        put_str(&mut bad_exe_tag, "app");
        bad_exe_tag.extend_from_slice(&0u32.to_le_bytes()); // argc = 0
        bad_exe_tag.push(2); // invalid exe tag
        assert!(matches!(
            ProcMetaSnapshot::decode(&bad_exe_tag),
            Err(SnapshotError::InvalidManifest(_))
        ));

        // Invalid deleted flag (2) on a VMA entry.
        let mut bad_deleted = Vec::from(PROC_META_MAGIC);
        bad_deleted.extend_from_slice(&1u32.to_le_bytes()); // 1 entry
        bad_deleted.extend_from_slice(&1u32.to_le_bytes()); // tgid = 1
        put_str(&mut bad_deleted, "app");
        bad_deleted.extend_from_slice(&0u32.to_le_bytes()); // argc = 0
        bad_deleted.push(0); // exe = None
        bad_deleted.extend_from_slice(&0u32.to_le_bytes()); // auxv = 0
        bad_deleted.extend_from_slice(&1u32.to_le_bytes()); // vma_count = 1
        bad_deleted.extend_from_slice(&0x1000u64.to_le_bytes()); // start
        bad_deleted.extend_from_slice(&0x2000u64.to_le_bytes()); // end
        bad_deleted.extend_from_slice(&0u64.to_le_bytes()); // file_offset
        bad_deleted.extend_from_slice(&0u64.to_le_bytes()); // dev
        bad_deleted.extend_from_slice(&0u64.to_le_bytes()); // ino
        bad_deleted.push(2); // invalid deleted flag
        put_str(&mut bad_deleted, "/bin/app");
        assert!(matches!(
            ProcMetaSnapshot::decode(&bad_deleted),
            Err(SnapshotError::InvalidManifest(_))
        ));

        // Non-UTF-8 string.
        let mut bad_utf8 = Vec::from(PROC_META_MAGIC);
        bad_utf8.extend_from_slice(&1u32.to_le_bytes());
        bad_utf8.extend_from_slice(&1u32.to_le_bytes());
        bad_utf8.extend_from_slice(&2u32.to_le_bytes());
        bad_utf8.extend_from_slice(&[0xff, 0xfe]);
        assert!(matches!(
            ProcMetaSnapshot::decode(&bad_utf8),
            Err(SnapshotError::InvalidManifest(_))
        ));
    }
}
