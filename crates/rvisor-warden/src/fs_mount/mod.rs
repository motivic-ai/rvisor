//! Per-sandbox VFS: the root filesystem ([`RootSource`]), the standard mounts
//! (`/dev`, `/dev/pts`, `/dev/shm`, `/proc`, `/sys`, `/sys/fs/cgroup`, `/tmp`,
//! `/run/rvisor`) and guest FDs 0/1/2 bound to the warden's stdin and console,
//! or to a guest terminal ([`crate::tty`]) when the config asks for one. A sandbox
//! whose root is exported at exit has no mount at `/tmp`: it stays part of the root.

mod build;
mod console;
mod restore;
mod snapshot_guard;
mod wire;

#[cfg(test)]
mod tests;

use std::fmt;
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Duration;

use rvisor_blob::VolumeMountSpec;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::Platform;
#[cfg(target_os = "linux")]
use rvisor_kernel_core::RegionId;
use rvisor_kernel_core::kind::{FileContent, FileDescription, FsContext, Mount, WaitQueue};
use rvisor_kernel_fs::{
    CgroupController, ExtentFs, ExtentFsConfig, ExtentImageSource, FdTable, FileContentHost,
    FileKind, FileOps, MountFlags, ProcProcessRegistry, TmpFs, Vfs,
};
use rvisor_kernel_mm::{FileBacking, MmManager};
#[cfg(target_os = "linux")]
use rvisor_kernel_platform::BackingRegistry;
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskTables;
use rvisor_protocol::{JobId, JobTier, PlacementEpoch};
use rvisor_warden_data::{DataFile, DataScope, LeaseGuardian, WorkerRelayDataFile};
use rvisor_warden_gpu::chardev::DeviceRegistry;
use rvisor_warden_gpu::sandbox::{InstalledSandboxGpus, SandboxGpus};
use rvisor_warden_guestfs::{GuestFs, GuestFsConfig};

use crate::bucket::{MountedBuckets, WardenBucketMountSpec};
use crate::cgroup::HostCgroupBridge;
use crate::error::WardenError;
use crate::pager_session::WardenPagerBlobStore;
use crate::rootfs::RvimExtentImageSource;
use crate::services::NicSource;
use crate::tty::{TtyConsole, TtySize};
use crate::volume::MountedVolumes;

use self::console::StdoutWaker;

pub(crate) use self::console::{ConsoleOutputPump, StdinWake, stdin_read, stdin_subscribe};
pub use self::snapshot_guard::FsSnapshotGuard;
pub(crate) use self::wire::{
    CONSOLE_FDS_KIND, CONSOLE_FDS_MOUNT_PATH, PROC_META_KIND, PROC_META_MOUNT_PATH, RVFS_FS_KIND,
    RVFS_MOUNT_PATH, RVIM_FS_KIND, RVPT_TABLE_NAME,
};
pub use self::wire::{
    ConsoleFdSnapshot, ConsoleTtyState, ProcMetaSnapshot, SavedConsoleFd, SavedProcMeta,
    SavedVmaOrigin,
};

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
    /// Guest user specification (`<uid|user>[:<gid|group>]`), overriding the image config's `user`.
    pub user: Option<String>,
    /// Shared volumes mounted over the sandbox's pager session on cold boot (`--volume`).
    pub volume_mounts: Vec<VolumeMountSpec>,
    /// Cloud buckets mounted over the sandbox's pager session (`--bucket`).
    pub bucket_mounts: Vec<WardenBucketMountSpec>,
    /// Pager session shared with image blob reads for volume RPC relay, extent I/O, and external bucket RPCs.
    pub volume_pager: Option<Arc<WardenPagerBlobStore>>,
    /// Placement epoch passed to `SharedVolumeMount` when mounting `volume_mounts`.
    pub volume_placement_epoch: PlacementEpoch,
    /// When `true` on restore, hold the guestfs `record_resume` / `record_clone` event
    /// on [`crate::runtime::RunningSandbox`] until the caller invokes
    /// [`crate::runtime::RunningSandbox::fire_pending_restore_event`] (used for GPU
    /// checkpoint resume so a failed resume never fires a restore hook).
    pub defer_restore_event: bool,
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
            user: None,
            volume_mounts: Vec::new(),
            bucket_mounts: Vec::new(),
            volume_pager: None,
            volume_placement_epoch: PlacementEpoch(1),
            defer_restore_event: false,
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
/// (`--nic-socket`). Sets `search rvisor.internal` so bare mesh aliases resolve
/// through `rvisor-worker-switch`'s DNS proxy (`100.64.0.53` IPv4 /
/// `fd00:7276:2::53` IPv6) with default `ndots` (#1591).
pub const DEFAULT_NIC_RESOLV_CONF: &[u8] =
    b"search rvisor.internal\nnameserver 100.64.0.53\nnameserver fd00:7276:2::53\n";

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
    guestfs_mount: Handle<Mount>,
    data_file: Option<WardenDataFile>,
    installed_gpus: Option<Arc<InstalledSandboxGpus>>,
    cgroup_controller: Option<Arc<CgroupController>>,
    host_cgroup_bridge: Option<Arc<HostCgroupBridge>>,
    volumes: Option<MountedVolumes>,
    buckets: Option<MountedBuckets>,
    live: bool,
}

impl Drop for SandboxFs {
    fn drop(&mut self) {
        if self.live {
            let thread = self.vfs.quiescence().register();
            self.release(&thread);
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
