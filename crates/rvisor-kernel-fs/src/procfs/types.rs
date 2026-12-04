use super::{DEFAULT_PROC_VERSION, DEFAULT_PROCFS_MAX_CACHED_DENTRIES, MAX_PROC_FD};
use crate::abi::{major, minor};
use crate::fd_table::FdTable;
use crate::fs::TableMemoryTracker;
use crate::mount::MountInfo;
use crate::vfs::Vfs;
use core::cell::Cell;
use core::sync::atomic::{AtomicU64, Ordering};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_mm::{MappingKind, NamedVmaInfo, VmaInfo};
use rvisor_kernel_table::{Handle, RegisteredThread};
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::sync::{Arc, RwLock, Weak};

// ---------------------------------------------------------------------------
// Thread-local current TGID context for `/proc/self`
// ---------------------------------------------------------------------------

thread_local! {
    static CURRENT_PROC_TGID: Cell<Option<u32>> = const { Cell::new(None) };
}

/// RAII guard restoring the previous thread-local `/proc/self` TGID on drop.
pub struct ProcTgidGuard {
    prev: Option<u32>,
}

impl Drop for ProcTgidGuard {
    fn drop(&mut self) {
        CURRENT_PROC_TGID.with(|c| c.set(self.prev));
    }
}

/// Set the calling thread's current TGID for `/proc/self` resolution until the returned
/// [`ProcTgidGuard`] is dropped.
pub fn enter_proc_tgid(tgid: u32) -> ProcTgidGuard {
    let prev = CURRENT_PROC_TGID.with(|c| c.replace(Some(tgid)));
    ProcTgidGuard { prev }
}

/// Execute `f` with the calling thread's `/proc/self` TGID bound to `tgid`.
pub fn with_proc_tgid<R>(tgid: u32, f: impl FnOnce() -> R) -> R {
    let _guard = enter_proc_tgid(tgid);
    f()
}

/// Return the calling thread's currently bound `/proc/self` TGID, if any.
pub fn current_proc_tgid() -> Option<u32> {
    CURRENT_PROC_TGID.with(Cell::get)
}

// ---------------------------------------------------------------------------
// Architecture, system stats, mounts, and per-process metadata seams
// ---------------------------------------------------------------------------

/// Guest CPU architecture reported by `/proc/cpuinfo`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum ProcArch {
    #[cfg_attr(target_arch = "aarch64", default)]
    Aarch64,
    #[cfg_attr(not(target_arch = "aarch64"), default)]
    X86_64,
}

/// Live memory accounting snapshot formatted into `/proc/meminfo`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ProcMemorySnapshot {
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub available_bytes: u64,
    pub buffers_bytes: u64,
    pub cached_bytes: u64,
    pub slab_bytes: u64,
    pub swap_total_bytes: u64,
    pub swap_free_bytes: u64,
}

/// Provider trait for live sandbox-wide memory and scheduler counters (`/proc/meminfo`, `/proc/stat`).
pub trait ProcSystemStats: Send + Sync {
    fn memory_snapshot(&self) -> ProcMemorySnapshot;

    fn total_forks(&self) -> u64 {
        0
    }

    fn context_switches(&self) -> u64 {
        0
    }
}

/// Default atomic [`ProcSystemStats`] implementation integrating an optional
/// [`TableMemoryTracker`] for live kernel filesystem slab accounting.
pub struct DefaultProcSystemStats {
    total_memory_bytes: AtomicU64,
    used_memory_bytes: AtomicU64,
    cached_bytes: AtomicU64,
    buffers_bytes: AtomicU64,
    total_forks: AtomicU64,
    context_switches: AtomicU64,
    memory_tracker: Option<Arc<TableMemoryTracker>>,
}

impl DefaultProcSystemStats {
    /// Construct a new stats provider with `total_memory_bytes` (e.g. `512 * 1024 * 1024`).
    pub fn new(
        total_memory_bytes: u64,
        memory_tracker: Option<Arc<TableMemoryTracker>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            total_memory_bytes: AtomicU64::new(total_memory_bytes),
            used_memory_bytes: AtomicU64::new(0),
            cached_bytes: AtomicU64::new(0),
            buffers_bytes: AtomicU64::new(0),
            total_forks: AtomicU64::new(0),
            context_switches: AtomicU64::new(0),
            memory_tracker,
        })
    }

    pub fn set_total_memory_bytes(&self, bytes: u64) {
        self.total_memory_bytes.store(bytes, Ordering::Release);
    }

    pub fn set_used_memory_bytes(&self, bytes: u64) {
        self.used_memory_bytes.store(bytes, Ordering::Release);
    }

    pub fn set_cached_bytes(&self, bytes: u64) {
        self.cached_bytes.store(bytes, Ordering::Release);
    }

    pub fn set_buffers_bytes(&self, bytes: u64) {
        self.buffers_bytes.store(bytes, Ordering::Release);
    }

    pub fn inc_forks(&self, delta: u64) {
        self.total_forks.fetch_add(delta, Ordering::Relaxed);
    }

    pub fn inc_context_switches(&self, delta: u64) {
        self.context_switches.fetch_add(delta, Ordering::Relaxed);
    }
}

impl ProcSystemStats for DefaultProcSystemStats {
    fn memory_snapshot(&self) -> ProcMemorySnapshot {
        let total = self.total_memory_bytes.load(Ordering::Acquire);
        let used = self.used_memory_bytes.load(Ordering::Acquire);
        let cached = self.cached_bytes.load(Ordering::Acquire);
        let buffers = self.buffers_bytes.load(Ordering::Acquire);
        let slab = self
            .memory_tracker
            .as_ref()
            .map_or(0, |t| t.total_stats().total_bytes() as u64);
        let accounted = used
            .saturating_add(slab)
            .saturating_add(cached)
            .saturating_add(buffers);
        let free = total.saturating_sub(accounted);
        let available = free
            .saturating_add(cached)
            .saturating_add(buffers)
            .min(total);
        ProcMemorySnapshot {
            total_bytes: total,
            free_bytes: free,
            available_bytes: available,
            buffers_bytes: buffers,
            cached_bytes: cached,
            slab_bytes: slab,
            swap_total_bytes: 0,
            swap_free_bytes: 0,
        }
    }

    fn total_forks(&self) -> u64 {
        self.total_forks.load(Ordering::Acquire)
    }

    fn context_switches(&self) -> u64 {
        self.context_switches.load(Ordering::Acquire)
    }
}

/// Provider trait enumerating live mounts for `/proc/mounts` and `/proc/<pid>/mounts`.
pub trait ProcMountsProvider: Send + Sync {
    fn list_mounts(&self, thread: &RegisteredThread) -> Vec<MountInfo>;
}

/// Weak-referenced [`ProcMountsProvider`] backed by a live [`Vfs`]'s [`crate::MountTable`].
pub struct VfsMountsProvider {
    vfs: Weak<Vfs>,
}

impl VfsMountsProvider {
    pub fn new(vfs: &Arc<Vfs>) -> Arc<Self> {
        Arc::new(Self {
            vfs: Arc::downgrade(vfs),
        })
    }
}

impl ProcMountsProvider for VfsMountsProvider {
    fn list_mounts(&self, thread: &RegisteredThread) -> Vec<MountInfo> {
        self.vfs
            .upgrade()
            .map_or_else(Vec::new, |v| v.mounts().list_mounts(thread))
    }
}

/// Single VMA entry formatted into `/proc/<pid>/maps`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcVmaInfo {
    pub start: u64,
    pub end: u64,
    pub read: bool,
    pub write: bool,
    pub exec: bool,
    pub shared: bool,
    pub offset: u64,
    pub dev_major: u32,
    pub dev_minor: u32,
    pub ino: u64,
    pub pathname: Option<String>,
}

impl ProcVmaInfo {
    /// Convert a live `rvisor-kernel-mm` [`VmaInfo`] snapshot into a [`ProcVmaInfo`] line.
    pub fn from_vma_info(
        vma: &VmaInfo,
        dev_major: u32,
        dev_minor: u32,
        ino: u64,
        pathname: Option<String>,
    ) -> Self {
        Self {
            start: vma.start,
            end: vma.end,
            read: vma.prot.read(),
            write: vma.prot.write(),
            exec: vma.prot.exec(),
            shared: vma.flags.is_shared(),
            offset: vma.file_offset,
            dev_major,
            dev_minor,
            ino,
            pathname,
        }
    }

    /// Convert a live [`NamedVmaInfo`] (plus live unlink status) into a [`ProcVmaInfo`] line.
    pub fn from_named_vma_info(named: &NamedVmaInfo, deleted: bool) -> Self {
        Self::from_named_vma_info_with_path(named, deleted, None)
    }

    /// Convert a live [`NamedVmaInfo`] into a [`ProcVmaInfo`] line, optionally using a
    /// freshly reconstructed `live_path` (e.g. after a `rename(2)`).
    pub fn from_named_vma_info_with_path(
        named: &NamedVmaInfo,
        deleted: bool,
        live_path: Option<&str>,
    ) -> Self {
        let vma = &named.vma;
        if let Some(orig) = named.origin.as_deref() {
            let base_path = live_path.unwrap_or(orig.path.as_ref());
            let pathname = if (orig.deleted || deleted) && !base_path.ends_with(" (deleted)") {
                format!("{base_path} (deleted)")
            } else {
                base_path.to_string()
            };
            let mut info = Self::from_vma_info(
                vma,
                major(orig.dev),
                minor(orig.dev),
                orig.ino,
                Some(pathname),
            );
            info.offset = vma.file_offset.saturating_add(orig.offset_bias);
            return info;
        }
        let pseudo = match vma.kind {
            MappingKind::Brk => Some("[heap]".to_string()),
            MappingKind::Vdso => Some("[vdso]".to_string()),
            MappingKind::Vvar => Some("[vvar]".to_string()),
            MappingKind::Trampoline
            | MappingKind::Anonymous
            | MappingKind::File
            | MappingKind::Device
            | MappingKind::ElfLoad
            | MappingKind::PrivateExtent => None,
        };
        Self::from_vma_info(vma, 0, 0, 0, pseudo)
    }
}

/// Format a single `/proc/<pid>/maps` line, escaping newlines in pathnames as `\012`.
pub fn format_maps_line(v: &ProcVmaInfo, out: &mut Vec<u8>) {
    let r = if v.read { 'r' } else { '-' };
    let w = if v.write { 'w' } else { '-' };
    let x = if v.exec { 'x' } else { '-' };
    let s = if v.shared { 's' } else { 'p' };
    match &v.pathname {
        Some(path) if !path.is_empty() => {
            let prefix = format!(
                "{:08x}-{:08x} {r}{w}{x}{s} {:08x} {:02x}:{:02x} {}",
                v.start, v.end, v.offset, v.dev_major, v.dev_minor, v.ino
            );
            let pad = 73usize.saturating_sub(prefix.len()).max(1);
            out.extend_from_slice(prefix.as_bytes());
            for _ in 0..pad {
                out.push(b' ');
            }
            for &b in path.as_bytes() {
                if b == b'\n' {
                    out.extend_from_slice(b"\\012");
                } else {
                    out.push(b);
                }
            }
            out.push(b'\n');
        }
        _ => {
            let _ = writeln!(
                out,
                "{:08x}-{:08x} {r}{w}{x}{s} {:08x} {:02x}:{:02x} {}",
                v.start, v.end, v.offset, v.dev_major, v.dev_minor, v.ino
            );
        }
    }
}

/// Live view of guest address spaces, installed with [`Vfs::set_proc_memory`] by the
/// layer that owns the memory manager.
pub trait ProcMemory: Send + Sync {
    /// Current mappings of `space`, in address order.
    fn vmas(&self, space: Handle<AddressSpace>) -> Vec<VmaInfo>;

    /// Current mappings of `space` paired with their [`rvisor_kernel_mm::VmaOrigin`] metadata.
    fn named_vmas(&self, space: Handle<AddressSpace>) -> Vec<NamedVmaInfo> {
        self.vmas(space)
            .into_iter()
            .map(|vma| NamedVmaInfo { vma, origin: None })
            .collect()
    }
}

/// Soft/hard resource limit pair (`None` represents `unlimited` / `RLIM_INFINITY`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ProcRlimit {
    pub soft: Option<u64>,
    pub hard: Option<u64>,
}

impl ProcRlimit {
    pub const UNLIMITED: Self = Self {
        soft: None,
        hard: None,
    };

    pub const fn new(soft: Option<u64>, hard: Option<u64>) -> Self {
        Self { soft, hard }
    }
}

/// Standard 16 Linux resource limits displayed by `/proc/<pid>/limits`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcLimits {
    pub cpu: ProcRlimit,
    pub fsize: ProcRlimit,
    pub data: ProcRlimit,
    pub stack: ProcRlimit,
    pub core: ProcRlimit,
    pub rss: ProcRlimit,
    pub nproc: ProcRlimit,
    pub nofile: ProcRlimit,
    pub memlock: ProcRlimit,
    pub as_limit: ProcRlimit,
    pub locks: ProcRlimit,
    pub sigpending: ProcRlimit,
    pub msgqueue: ProcRlimit,
    pub nice: ProcRlimit,
    pub rtprio: ProcRlimit,
    pub rttime: ProcRlimit,
}

impl ProcLimits {
    /// Convert a `TaskTables` `[RLimit; RLIM_NLIMITS]` array into [`ProcLimits`]
    /// for `/proc/<pid>/limits`.
    pub fn from_rlimits(
        rlimits: &[rvisor_kernel_task::RLimit; rvisor_kernel_task::RLIM_NLIMITS],
    ) -> Self {
        let to_proc = |r: rvisor_kernel_task::RLimit| ProcRlimit {
            soft: (r.cur != rvisor_kernel_task::RLIM_INFINITY).then_some(r.cur),
            hard: (r.max != rvisor_kernel_task::RLIM_INFINITY).then_some(r.max),
        };
        Self {
            cpu: to_proc(rlimits[0]),
            fsize: to_proc(rlimits[1]),
            data: to_proc(rlimits[2]),
            stack: to_proc(rlimits[3]),
            core: to_proc(rlimits[4]),
            rss: to_proc(rlimits[5]),
            nproc: to_proc(rlimits[6]),
            nofile: to_proc(rlimits[7]),
            memlock: to_proc(rlimits[8]),
            as_limit: to_proc(rlimits[9]),
            locks: to_proc(rlimits[10]),
            sigpending: to_proc(rlimits[11]),
            msgqueue: to_proc(rlimits[12]),
            nice: to_proc(rlimits[13]),
            rtprio: to_proc(rlimits[14]),
            rttime: to_proc(rlimits[15]),
        }
    }
}

impl Default for ProcLimits {
    fn default() -> Self {
        Self {
            cpu: ProcRlimit::UNLIMITED,
            fsize: ProcRlimit::UNLIMITED,
            data: ProcRlimit::UNLIMITED,
            stack: ProcRlimit::new(Some(8 * 1024 * 1024), None),
            core: ProcRlimit::new(Some(0), None),
            rss: ProcRlimit::UNLIMITED,
            nproc: ProcRlimit::new(Some(4096), Some(4096)),
            nofile: ProcRlimit::new(Some(1024), Some(1_048_576)),
            memlock: ProcRlimit::new(Some(65536), Some(65536)),
            as_limit: ProcRlimit::UNLIMITED,
            locks: ProcRlimit::UNLIMITED,
            sigpending: ProcRlimit::new(Some(65536), Some(65536)),
            msgqueue: ProcRlimit::new(Some(819_200), Some(819_200)),
            nice: ProcRlimit::new(Some(0), Some(0)),
            rtprio: ProcRlimit::new(Some(0), Some(0)),
            rttime: ProcRlimit::UNLIMITED,
        }
    }
}

/// Optional rich per-process metadata supplementing [`TaskTables`] for `/proc/<pid>/*`.
#[derive(Clone)]
pub struct ProcProcessInfo {
    /// Short task name (up to 15 chars, displayed in `comm`, `stat`, and `status`).
    pub comm: String,
    /// Command-line arguments (emitted NUL-separated in `/proc/<pid>/cmdline`).
    pub cmdline: Vec<String>,
    /// Executable path returned by `readlink("/proc/<pid>/exe")`.
    pub exe: Option<String>,
    /// Virtual memory mappings formatted in `/proc/<pid>/maps`.
    pub vmas: Vec<ProcVmaInfo>,
    /// Optional live [`FdTable`] inspected for `/proc/<pid>/fd/<n>`.
    pub fd_table: Option<Arc<FdTable>>,
    /// Explicit FD symlink overrides (`fd -> target string`, e.g. `"/dev/pts/0"` or `"pipe:[7]"`).
    pub custom_fds: BTreeMap<u32, String>,
    /// Resource limits displayed by `/proc/<pid>/limits`.
    pub limits: ProcLimits,
    /// OOM score adjustment (`-1000..=1000`, default `0`).
    pub oom_score_adj: i32,
    /// Credentials `[ruid, euid, suid, fsuid]`.
    pub uid: [u32; 4],
    /// Credentials `[rgid, egid, sgid, fsgid]`.
    pub gid: [u32; 4],
    /// Virtual memory size in bytes (`0` auto-derives sum of `vmas`).
    pub vm_size_bytes: u64,
    /// Resident set size in bytes.
    pub vm_rss_bytes: u64,
    /// Signal masks reported in `/proc/<pid>/status`.
    pub sig_pending: u64,
    pub sig_shared_pending: u64,
    pub sig_blocked: u64,
    pub sig_ignored: u64,
    pub sig_caught: u64,
    /// Process start time in clock ticks (field 22 of `/proc/<pid>/stat`).
    pub starttime_ticks: u64,
    /// `/proc/<pid>/auxv`: the `Elf64_auxv_t` pairs the process was started with,
    /// `AT_NULL` included.
    pub auxv: Vec<u8>,
}

impl Default for ProcProcessInfo {
    fn default() -> Self {
        Self {
            comm: "rvisor".to_string(),
            cmdline: Vec::new(),
            exe: None,
            vmas: Vec::new(),
            fd_table: None,
            custom_fds: BTreeMap::new(),
            limits: ProcLimits::default(),
            oom_score_adj: 0,
            uid: [0; 4],
            gid: [0; 4],
            vm_size_bytes: 0,
            vm_rss_bytes: 0,
            sig_pending: 0,
            sig_shared_pending: 0,
            sig_blocked: 0,
            sig_ignored: 0,
            sig_caught: 0,
            starttime_ticks: 0,
            auxv: Vec::new(),
        }
    }
}

impl ProcProcessInfo {
    pub(super) fn effective_vm_size_bytes(&self) -> u64 {
        if self.vm_size_bytes != 0 {
            return self.vm_size_bytes;
        }
        self.vmas.iter().fold(0u64, |acc, v| {
            acc.saturating_add(v.end.saturating_sub(v.start))
        })
    }
}

/// Provider trait supplying optional per-process metadata (`cmdline`, `exe`, `maps`, `fd`,
/// `limits`, `oom_score_adj`) for `/proc/<pid>/*`.
pub trait ProcProcessProvider: Send + Sync {
    fn process_info(&self, pid: u32) -> Option<ProcProcessInfo>;

    fn set_comm(&self, _pid: u32, _comm: String) -> Result<(), Errno> {
        Err(Errno::EACCES)
    }

    fn set_oom_score_adj(&self, _pid: u32, _value: i32) -> Result<(), Errno> {
        Err(Errno::EACCES)
    }
}

/// Thread-safe in-memory [`ProcProcessProvider`] registry ready for warden/syscall layers.
#[derive(Default)]
pub struct ProcProcessRegistry {
    entries: RwLock<HashMap<u32, ProcProcessInfo>>,
}

impl ProcProcessRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn upsert(&self, pid: u32, info: ProcProcessInfo) {
        self.entries.write().unwrap().insert(pid, info);
    }

    pub fn update(&self, pid: u32, f: impl FnOnce(&mut ProcProcessInfo)) {
        let mut guard = self.entries.write().unwrap();
        let entry = guard.entry(pid).or_default();
        f(entry);
    }

    pub fn set_comm(&self, pid: u32, comm: impl Into<String>) {
        self.update(pid, |e| e.comm = truncate_comm(&comm.into()));
    }

    pub fn set_cmdline(&self, pid: u32, cmdline: Vec<String>) {
        self.update(pid, |e| e.cmdline = cmdline);
    }

    pub fn set_exe(&self, pid: u32, exe: impl Into<String>) {
        self.update(pid, |e| e.exe = Some(exe.into()));
    }

    pub fn set_vmas(&self, pid: u32, vmas: Vec<ProcVmaInfo>) {
        self.update(pid, |e| e.vmas = vmas);
    }

    pub fn set_fd_table(&self, pid: u32, fd_table: Arc<FdTable>) {
        self.update(pid, |e| e.fd_table = Some(fd_table));
    }

    pub fn set_custom_fd(&self, pid: u32, fd: u32, target: impl Into<String>) -> Result<(), Errno> {
        if fd > MAX_PROC_FD {
            return Err(Errno::EINVAL);
        }
        self.update(pid, |e| {
            e.custom_fds.insert(fd, target.into());
        });
        Ok(())
    }

    pub fn remove_custom_fd(&self, pid: u32, fd: u32) {
        if let Some(entry) = self.entries.write().unwrap().get_mut(&pid) {
            entry.custom_fds.remove(&fd);
        }
    }

    pub fn set_limits(&self, pid: u32, limits: ProcLimits) {
        self.update(pid, |e| e.limits = limits);
    }

    pub fn set_vm_stats(&self, pid: u32, vm_size_bytes: u64, vm_rss_bytes: u64) {
        self.update(pid, |e| {
            e.vm_size_bytes = vm_size_bytes;
            e.vm_rss_bytes = vm_rss_bytes;
        });
    }

    pub fn set_ids(&self, pid: u32, uid: [u32; 4], gid: [u32; 4]) {
        self.update(pid, |e| {
            e.uid = uid;
            e.gid = gid;
        });
    }

    pub fn set_sig_masks(
        &self,
        pid: u32,
        pending: u64,
        shared_pending: u64,
        blocked: u64,
        ignored: u64,
        caught: u64,
    ) {
        self.update(pid, |e| {
            e.sig_pending = pending;
            e.sig_shared_pending = shared_pending;
            e.sig_blocked = blocked;
            e.sig_ignored = ignored;
            e.sig_caught = caught;
        });
    }

    pub fn remove(&self, pid: u32) {
        self.entries.write().unwrap().remove(&pid);
    }
}

impl ProcProcessProvider for ProcProcessRegistry {
    fn process_info(&self, pid: u32) -> Option<ProcProcessInfo> {
        self.entries.read().unwrap().get(&pid).cloned()
    }

    fn set_comm(&self, pid: u32, comm: String) -> Result<(), Errno> {
        self.update(pid, |e| e.comm = truncate_comm(&comm));
        Ok(())
    }

    fn set_oom_score_adj(&self, pid: u32, value: i32) -> Result<(), Errno> {
        if !(-1000..=1000).contains(&value) {
            return Err(Errno::EINVAL);
        }
        self.update(pid, |e| e.oom_score_adj = value);
        Ok(())
    }
}

pub(super) fn truncate_comm(raw: &str) -> String {
    // Truncate at any embedded newline/CR/NUL so `/proc/<pid>/stat` and `/proc/<pid>/status`
    // can never be injected with forged lines or fields.
    let first_line = raw.split(['\n', '\r', '\0']).next().unwrap_or("");
    let mut out = String::new();
    for ch in first_line.chars() {
        if out.len() + ch.len_utf8() > 15 {
            break;
        }
        out.push(ch);
    }
    if out.is_empty() {
        "rvisor".to_string()
    } else {
        out
    }
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Callback returning the calling task's current TGID for `/proc/self`.
pub type CurrentTgidFn = Arc<dyn Fn() -> Option<u32> + Send + Sync>;

/// Configuration for constructing a [`ProcFs`] mount.
#[derive(Clone)]
pub struct ProcFsConfig {
    /// Configured vCPU count reported in `/proc/cpuinfo` and `/proc/stat` (clamped `>= 1`).
    pub num_cpus: u32,
    /// Guest architecture reported in `/proc/cpuinfo`.
    pub arch: ProcArch,
    /// Guest-visible arm64 `AT_HWCAP` bits rendered into `/proc/cpuinfo` `Features:`.
    /// Only bits in [`rvisor_kernel_arch::arm64::hwcap::GUEST`] are ever emitted.
    pub arm64_hwcap: u64,
    /// Guest-visible arm64 `AT_HWCAP2` bits rendered into `/proc/cpuinfo` `Features:`.
    /// Only bits in [`rvisor_kernel_arch::arm64::hwcap2::GUEST`] are ever emitted.
    pub arm64_hwcap2: u64,
    /// Total guest memory bytes (used when `system_stats` is `None`).
    pub total_memory_bytes: u64,
    /// Kernel banner reported by `/proc/version`.
    pub kernel_version: String,
    /// Optional monotonic boot timestamp override (`None` uses rebased `CLOCK_BOOTTIME` directly).
    pub boot_monotonic_ns: Option<u64>,
    /// Optional realtime boot timestamp override (`None` derives `btime` from rebased `CLOCK_REALTIME - CLOCK_BOOTTIME`).
    pub boot_realtime_ns: Option<u64>,
    /// Maximum cached dentries in `procfs` before automatic unpinned eviction runs.
    pub max_cached_dentries: usize,
    /// Optional live [`ProcSystemStats`] provider (defaults to [`DefaultProcSystemStats`]).
    pub system_stats: Option<Arc<dyn ProcSystemStats>>,
    /// Optional [`TableMemoryTracker`] used by default [`DefaultProcSystemStats`].
    pub memory_tracker: Option<Arc<TableMemoryTracker>>,
    /// Optional live [`ProcMountsProvider`] (auto-wired by [`Vfs::mount_procfs`]).
    pub mounts_provider: Option<Arc<dyn ProcMountsProvider>>,
    /// Optional [`ProcProcessProvider`] supplying per-PID `cmdline`, `exe`, `maps`, `fd`, `limits`.
    pub process_provider: Option<Arc<dyn ProcProcessProvider>>,
    /// Registry to use (and return from [`ProcFs::process_registry`]) when
    /// `process_provider` is `None`; a fresh one if this is `None` too.
    pub process_registry: Option<Arc<ProcProcessRegistry>>,
    /// Optional weak handle to [`Vfs`] for resolving mounted file paths in `/proc/<pid>/fd/<n>`.
    pub vfs: Option<Weak<Vfs>>,
    /// Optional callback overriding thread-local [`current_proc_tgid`] for `/proc/self`.
    pub current_tgid_fn: Option<CurrentTgidFn>,
    /// Shared `fs.nr_open` sysctl (`/proc/sys/fs/nr_open`, auto-wired by [`Vfs::mount_procfs`]).
    pub nr_open: Option<Arc<AtomicU64>>,
}

impl Default for ProcFsConfig {
    fn default() -> Self {
        Self {
            num_cpus: 1,
            arch: ProcArch::default(),
            arm64_hwcap: 0,
            arm64_hwcap2: 0,
            total_memory_bytes: 512 * 1024 * 1024,
            kernel_version: DEFAULT_PROC_VERSION.to_string(),
            boot_monotonic_ns: None,
            boot_realtime_ns: None,
            max_cached_dentries: DEFAULT_PROCFS_MAX_CACHED_DENTRIES,
            system_stats: None,
            memory_tracker: None,
            mounts_provider: None,
            process_provider: None,
            process_registry: None,
            vfs: None,
            current_tgid_fn: None,
            nr_open: None,
        }
    }
}
