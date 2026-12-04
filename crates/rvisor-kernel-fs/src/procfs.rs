//! `procfs` (`/proc`) virtual filesystem (Package W2), built on F1's [`Filesystem`],
//! [`FsBacking`], and [`AttrFileStore`] / [`AttrOps`] framework.
//!
//! # Features
//! - **System-wide attribute files:** `/proc/cpuinfo` (arch-aware `aarch64` / `x86_64`),
//!   `/proc/meminfo` (live [`ProcSystemStats`] + [`TableMemoryTracker`]), `/proc/uptime`
//!   (Rule H1 [`rvisor_kernel_core::host()`] monotonic clock), `/proc/version`,
//!   `/proc/stat`, `/proc/loadavg`, `/proc/mounts` (live [`crate::MountTable`]),
//!   and `/proc/filesystems`.
//! - **Dynamic per-process hierarchy:** `/proc/self` (dynamic symlink to caller's live
//!   TGID) and `/proc/<pid>/{stat,status,statm,comm,cmdline,exe,maps,fd/<n>,fdinfo/<n>,task/<tid>/{comm,stat,status},limits,mounts,cgroup,oom_score_adj}`
//!   backed by live [`TaskTables`], [`ProcProcessProvider`] and, for memory figures,
//!   the [`ProcMemory`] installed on the [`Vfs`].
//! - **Bounded cache & clean stale-PID invalidation:** dynamic `/proc/<pid>/*` entries
//!   revalidate against live [`TaskTables`] on every lookup (`-ENOENT` for stale/reaped
//!   PIDs and closed FDs), carry `evictable = true` under a configurable `FsBudget`, and
//!   cleanly unregister [`AttrFileStore`] nodes on eviction so high-churn process workloads
//!   never leak dentries or attribute nodes.

use core::cell::Cell;
use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::sync::{Arc, Mutex, RwLock, Weak};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{AddressSpace, FileDescription, Task, ThreadGroup};
use rvisor_kernel_frames::PAGE_SIZE;
use rvisor_kernel_mm::{MappingKind, NamedVmaInfo, VmaInfo};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{ClockId, TaskTables};

use crate::abi::{
    DT_DIR, DT_LNK, DT_REG, Dirent, MountFlags, S_IFDIR, S_IFLNK, S_IFREG, major, minor,
};
use crate::attr::{AttrContext, AttrFileStore, AttrOps, AttrReadMode, ReadOnlyAttr};
use crate::fd_table::FdTable;
use crate::fs::{
    BackingEntry, BackingMetaExtra, CreateInodeSpec, DENTRY_FLAG_DEAD, DENTRY_FLAG_UNLINKED,
    Filesystem, FilesystemConfig, FsBacking, FsBudget, MagicLink, Revalidated, TableMemoryTracker,
};
use crate::mount::MountInfo;
use crate::name::host_to_errno;
use crate::ops::FileKind;
use crate::vfs::Vfs;

/// Default maximum cached dentries in `procfs` before automatic unpinned eviction runs.
pub const DEFAULT_PROCFS_MAX_CACHED_DENTRIES: usize = 256;

/// Default Linux-compatible kernel banner returned by `/proc/version`.
pub const DEFAULT_PROC_VERSION: &str =
    "Linux version 6.6.0-rvisor (rvisor@sandbox) (rustc) #1 SMP PREEMPT_DYNAMIC\n";

// Static inode IDs in `procfs` root (1..1024 are never dynamically revalidated or evicted).
const PROC_ROOT_INO: u64 = 1;
const PROC_SELF_INO: u64 = 2;
const STATIC_INO_FIRST: u64 = 16;

// High-byte tag encoding for deterministic dynamic per-PID inodes.
const INO_TAG_SHIFT: u32 = 56;
const TAG_PID_DIR: u8 = 1;
const TAG_PID_FILE: u8 = 2;
const TAG_PID_FD_LINK: u8 = 3;
const TAG_TASK_DIR: u8 = 4;
const TAG_TASK_FILE: u8 = 5;
const TAG_PID_FDINFO: u8 = 6;

/// Maximum FD number representable without aliasing in `/proc/<pid>/fd/<n>` inode encoding.
pub const MAX_PROC_FD: u32 = (1 << 24) - 1;

/// Maximum PID/TID representable without aliasing in `/proc/<pid>/task/<tid>/*` inode encoding.
const MAX_PROC_TASK_ID: u32 = (1 << 26) - 1;

const PID_FILE_STAT: u16 = 1;
const PID_FILE_STATUS: u16 = 2;
const PID_FILE_COMM: u16 = 3;
const PID_FILE_CMDLINE: u16 = 4;
const PID_FILE_EXE: u16 = 5;
const PID_FILE_MAPS: u16 = 6;
const PID_FILE_FD_DIR: u16 = 7;
const PID_FILE_LIMITS: u16 = 8;
const PID_FILE_MOUNTS: u16 = 9;
const PID_FILE_CGROUP: u16 = 10;
const PID_FILE_OOM_SCORE_ADJ: u16 = 11;
const PID_FILE_AUXV: u16 = 12;
const PID_FILE_MOUNTINFO: u16 = 13;
const PID_FILE_TASK_DIR: u16 = 14;
const PID_FILE_FDINFO_DIR: u16 = 15;
const PID_FILE_STATM: u16 = 16;
const PID_FILE_KIND_COUNT: usize = 17;

const TASK_FILE_COMM: u16 = 1;
const TASK_FILE_STAT: u16 = 2;
const TASK_FILE_STATUS: u16 = 3;
const TASK_FILE_KIND_COUNT: usize = 4;

#[inline]
const fn encode_pid_dir(pid: u32) -> u64 {
    ((TAG_PID_DIR as u64) << INO_TAG_SHIFT) | (pid as u64)
}

#[inline]
const fn encode_pid_file(pid: u32, kind: u16) -> u64 {
    ((TAG_PID_FILE as u64) << INO_TAG_SHIFT) | ((pid as u64) << 16) | (kind as u64)
}

#[inline]
const fn encode_pid_fd_link(pid: u32, fd: u32) -> u64 {
    debug_assert!(fd <= MAX_PROC_FD);
    ((TAG_PID_FD_LINK as u64) << INO_TAG_SHIFT) | ((pid as u64) << 24) | ((fd as u64) & 0xFF_FFFF)
}

#[inline]
const fn encode_pid_fdinfo(pid: u32, fd: u32) -> u64 {
    ((TAG_PID_FDINFO as u64) << INO_TAG_SHIFT) | ((pid as u64) << 24) | ((fd as u64) & 0xFF_FFFF)
}

#[inline]
const fn encode_task_dir(pid: u32, tid: u32) -> u64 {
    debug_assert!(pid <= MAX_PROC_TASK_ID && tid <= MAX_PROC_TASK_ID);
    ((TAG_TASK_DIR as u64) << INO_TAG_SHIFT)
        | (((pid as u64) & 0x3FF_FFFF) << 26)
        | ((tid as u64) & 0x3FF_FFFF)
}

#[inline]
const fn encode_task_file(pid: u32, tid: u32, kind: u16) -> u64 {
    debug_assert!(pid <= MAX_PROC_TASK_ID && tid <= MAX_PROC_TASK_ID && kind < 16);
    ((TAG_TASK_FILE as u64) << INO_TAG_SHIFT)
        | (((pid as u64) & 0x3FF_FFFF) << 30)
        | (((tid as u64) & 0x3FF_FFFF) << 4)
        | ((kind as u64) & 0xF)
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum DecodedProcIno {
    Static,
    PidDir(u32),
    PidFile(u32, u16),
    PidFdLink(u32, u32),
    PidFdInfo(u32, u32),
    TaskDir(u32, u32),
    TaskFile(u32, u32, u16),
}

#[inline]
const fn decode_proc_ino(ino: u64) -> DecodedProcIno {
    let tag = (ino >> INO_TAG_SHIFT) as u8;
    match tag {
        TAG_PID_DIR => DecodedProcIno::PidDir((ino & 0xFFFF_FFFF) as u32),
        TAG_PID_FILE => {
            let pid = ((ino >> 16) & 0xFFFF_FFFF) as u32;
            let kind = (ino & 0xFFFF) as u16;
            DecodedProcIno::PidFile(pid, kind)
        }
        TAG_PID_FD_LINK | TAG_PID_FDINFO => {
            let pid = ((ino >> 24) & 0xFFFF_FFFF) as u32;
            let fd = (ino & 0xFF_FFFF) as u32;
            if tag == TAG_PID_FD_LINK {
                DecodedProcIno::PidFdLink(pid, fd)
            } else {
                DecodedProcIno::PidFdInfo(pid, fd)
            }
        }
        TAG_TASK_DIR => {
            let pid = ((ino >> 26) & 0x3FF_FFFF) as u32;
            let tid = (ino & 0x3FF_FFFF) as u32;
            DecodedProcIno::TaskDir(pid, tid)
        }
        TAG_TASK_FILE => {
            let pid = ((ino >> 30) & 0x3FF_FFFF) as u32;
            let tid = ((ino >> 4) & 0x3FF_FFFF) as u32;
            let kind = (ino & 0xF) as u16;
            DecodedProcIno::TaskFile(pid, tid, kind)
        }
        _ => DecodedProcIno::Static,
    }
}

fn parse_decimal_u32(name: &[u8]) -> Option<u32> {
    if name.is_empty() || name.len() > 10 {
        return None;
    }
    if name.len() > 1 && name[0] == b'0' {
        return None;
    }
    let mut val = 0u64;
    for &b in name {
        if !b.is_ascii_digit() {
            return None;
        }
        val = val * 10 + (b - b'0') as u64;
    }
    u32::try_from(val).ok()
}

fn parse_pid(name: &[u8]) -> Option<u32> {
    parse_decimal_u32(name).filter(|&p| p > 0)
}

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
    fn effective_vm_size_bytes(&self) -> u64 {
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

fn truncate_comm(raw: &str) -> String {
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

// ---------------------------------------------------------------------------
// Internal shared `ProcContext` & formatting helpers
// ---------------------------------------------------------------------------

/// Linux `arch/arm64/kernel/cpuinfo.c` `hwcap_str` names for the guest-visible
/// `AT_HWCAP` allowlist (`rvisor_kernel_arch::arm64::hwcap::GUEST`), in bit order.
const ARM64_HWCAP_FEATURES: &[(u64, &str)] = &[
    (rvisor_kernel_arch::arm64::hwcap::FP, "fp"),
    (rvisor_kernel_arch::arm64::hwcap::ASIMD, "asimd"),
    (rvisor_kernel_arch::arm64::hwcap::EVTSTRM, "evtstrm"),
    (rvisor_kernel_arch::arm64::hwcap::AES, "aes"),
    (rvisor_kernel_arch::arm64::hwcap::PMULL, "pmull"),
    (rvisor_kernel_arch::arm64::hwcap::SHA1, "sha1"),
    (rvisor_kernel_arch::arm64::hwcap::SHA2, "sha2"),
    (rvisor_kernel_arch::arm64::hwcap::CRC32, "crc32"),
    (rvisor_kernel_arch::arm64::hwcap::ATOMICS, "atomics"),
    (rvisor_kernel_arch::arm64::hwcap::FPHP, "fphp"),
    (rvisor_kernel_arch::arm64::hwcap::ASIMDHP, "asimdhp"),
    (rvisor_kernel_arch::arm64::hwcap::ASIMDRDM, "asimdrdm"),
    (rvisor_kernel_arch::arm64::hwcap::JSCVT, "jscvt"),
    (rvisor_kernel_arch::arm64::hwcap::FCMA, "fcma"),
    (rvisor_kernel_arch::arm64::hwcap::LRCPC, "lrcpc"),
    (rvisor_kernel_arch::arm64::hwcap::DCPOP, "dcpop"),
    (rvisor_kernel_arch::arm64::hwcap::SHA3, "sha3"),
    (rvisor_kernel_arch::arm64::hwcap::SM3, "sm3"),
    (rvisor_kernel_arch::arm64::hwcap::SM4, "sm4"),
    (rvisor_kernel_arch::arm64::hwcap::ASIMDDP, "asimddp"),
    (rvisor_kernel_arch::arm64::hwcap::SHA512, "sha512"),
    (rvisor_kernel_arch::arm64::hwcap::ASIMDFHM, "asimdfhm"),
    (rvisor_kernel_arch::arm64::hwcap::DIT, "dit"),
    (rvisor_kernel_arch::arm64::hwcap::USCAT, "uscat"),
    (rvisor_kernel_arch::arm64::hwcap::ILRCPC, "ilrcpc"),
    (rvisor_kernel_arch::arm64::hwcap::FLAGM, "flagm"),
];

/// Linux `arch/arm64/kernel/cpuinfo.c` `hwcap_str` names for the guest-visible
/// `AT_HWCAP2` allowlist (`rvisor_kernel_arch::arm64::hwcap2::GUEST`), in bit order.
const ARM64_HWCAP2_FEATURES: &[(u64, &str)] = &[
    (rvisor_kernel_arch::arm64::hwcap2::DCPODP, "dcpodp"),
    (rvisor_kernel_arch::arm64::hwcap2::FLAGM2, "flagm2"),
    (rvisor_kernel_arch::arm64::hwcap2::FRINT, "frint"),
    (rvisor_kernel_arch::arm64::hwcap2::I8MM, "i8mm"),
    (rvisor_kernel_arch::arm64::hwcap2::BF16, "bf16"),
    (rvisor_kernel_arch::arm64::hwcap2::DGH, "dgh"),
];

const _: () = {
    const fn table_mask(table: &[(u64, &str)]) -> u64 {
        let mut mask = 0u64;
        let mut prev = 0u64;
        let mut i = 0;
        while i < table.len() {
            let bit = table[i].0;
            assert!(bit.is_power_of_two());
            assert!(bit > prev);
            mask |= bit;
            prev = bit;
            i += 1;
        }
        mask
    }
    assert!(table_mask(ARM64_HWCAP_FEATURES) == rvisor_kernel_arch::arm64::hwcap::GUEST);
    assert!(table_mask(ARM64_HWCAP2_FEATURES) == rvisor_kernel_arch::arm64::hwcap2::GUEST);
};

struct ProcContext {
    num_cpus: u32,
    arch: ProcArch,
    arm64_hwcap: u64,
    arm64_hwcap2: u64,
    kernel_version: String,
    boot_monotonic_ns: u64,
    boot_realtime_secs: Option<u64>,
    tasks: Arc<TaskTables>,
    stats: Arc<dyn ProcSystemStats>,
    mounts: Option<Arc<dyn ProcMountsProvider>>,
    processes: Arc<dyn ProcProcessProvider>,
    vfs: Option<Weak<Vfs>>,
    current_tgid_fn: Option<CurrentTgidFn>,
}

impl ProcContext {
    fn is_pid_live(&self, pid: u32) -> bool {
        pid > 0 && self.tasks.find_thread_group_by_pid(pid).is_some()
    }

    fn find_task_in_group(
        &self,
        thread: &RegisteredThread,
        pid: u32,
        tid: u32,
    ) -> Option<Handle<Task>> {
        if pid == 0 || tid == 0 || pid > MAX_PROC_TASK_ID || tid > MAX_PROC_TASK_ID {
            return None;
        }
        let task = self.tasks.find_task_by_tid(tid)?;
        let meta = self.tasks.task_meta(thread, task)?;
        (meta.tgid == pid).then_some(task)
    }

    fn live_tids_in_group(&self, thread: &RegisteredThread, pid: u32) -> Option<Vec<u32>> {
        if pid == 0 || pid > MAX_PROC_TASK_ID {
            return None;
        }
        let tg = self.tasks.find_thread_group_by_pid(pid)?;
        let tasks = self.tasks.thread_group_tasks(tg)?;
        let mut tids = Vec::with_capacity(tasks.len());
        for task in tasks {
            if let Some(meta) = self.tasks.task_meta(thread, task)
                && meta.tid > 0
                && meta.tid <= MAX_PROC_TASK_ID
            {
                tids.push(meta.tid);
            }
        }
        tids.sort_unstable();
        tids.dedup();
        Some(tids)
    }

    fn task_comm_string(&self, pid: u32, task: Option<Handle<Task>>) -> String {
        if let Some(t) = task {
            let raw = self.tasks.comm(t);
            let len = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            if len > 0 {
                let s = String::from_utf8_lossy(&raw[..len]);
                return truncate_comm(&s);
            }
        }
        truncate_comm(&self.proc_info(pid).comm)
    }

    fn caller_tgid(&self) -> Option<u32> {
        if let Some(cb) = &self.current_tgid_fn
            && let Some(pid) = cb()
            && pid > 0
        {
            return Some(pid);
        }
        current_proc_tgid().filter(|&pid| pid > 0)
    }

    /// Linux `fs/proc/base.c:comm_write` requires `same_thread_group(current, target)`
    /// and returns `-EINVAL` otherwise (even as root). When a caller TGID is explicitly
    /// bound (via `current_tgid_fn` or `enter_proc_tgid`), reject cross-thread-group
    /// `comm` writes; when unbound (unit tests without a bound task context), stay
    /// permissive.
    fn check_same_thread_group_comm_write(&self, target_pid: u32) -> Result<(), Errno> {
        if let Some(caller) = self.caller_tgid()
            && caller != target_pid
        {
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    fn write_task_comm(
        &self,
        pid: u32,
        tid: u32,
        task: Handle<Task>,
        data: &[u8],
    ) -> Result<usize, Errno> {
        self.check_same_thread_group_comm_write(pid)?;
        let raw = data.split(|&b| b == 0).next().unwrap_or(data);
        let s = core::str::from_utf8(raw).map_err(|_| Errno::EINVAL)?;
        let comm = truncate_comm(s);
        self.tasks.set_comm(task, comm.as_bytes());
        if tid == pid {
            let _ = self.processes.set_comm(pid, comm);
        }
        Ok(data.len())
    }

    fn live_tgids(
        &self,
        thread: &RegisteredThread,
    ) -> Vec<(u32, rvisor_kernel_table::Handle<ThreadGroup>)> {
        let mut out = Vec::new();
        self.tasks.thread_groups_table().for_each_live(|tg| {
            if let Some(meta) = self.tasks.thread_group_meta(thread, tg)
                && meta.tgid != 0
            {
                out.push((meta.tgid, tg));
            }
        });
        out.sort_by_key(|&(tgid, _)| tgid);
        out.dedup_by_key(|&mut (tgid, _)| tgid);
        out
    }

    fn resolve_self_tgid(&self, thread: &RegisteredThread) -> u32 {
        if let Some(pid) = self.caller_tgid() {
            return pid;
        }
        let init_tg = self.tasks.init_thread_group();
        if init_tg.is_valid()
            && let Some(meta) = self.tasks.thread_group_meta(thread, init_tg)
            && meta.tgid > 0
        {
            return meta.tgid;
        }
        if let Some(&(first, _)) = self.live_tgids(thread).first() {
            return first;
        }
        1
    }

    fn proc_info(&self, pid: u32) -> ProcProcessInfo {
        self.processes.process_info(pid).unwrap_or_default()
    }

    /// Thread-group leader of process `pid`.
    fn leader(&self, thread: &RegisteredThread, pid: u32) -> Option<Handle<Task>> {
        let tg = self.tasks.find_thread_group_by_pid(pid)?;
        self.tasks
            .find_task_by_tid(pid)
            .or_else(|| Some(self.tasks.thread_group_meta(thread, tg)?.leader))
            .filter(|h| h.is_valid())
    }

    /// The leader's `comm` (set by `execve` and `PR_SET_NAME`), else the provider's.
    fn comm(&self, thread: &RegisteredThread, pid: u32) -> String {
        let raw = self
            .leader(thread, pid)
            .map(|t| self.tasks.comm(t))
            .unwrap_or_default();
        let len = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        if len == 0 {
            return truncate_comm(&self.proc_info(pid).comm);
        }
        truncate_comm(&String::from_utf8_lossy(&raw[..len]))
    }

    /// Live mappings of process `pid`, if a [`ProcMemory`] is installed.
    fn live_vmas(&self, thread: &RegisteredThread, pid: u32) -> Option<Vec<VmaInfo>> {
        let memory = self.vfs.as_ref()?.upgrade()?.proc_memory()?;
        let leader = self.leader(thread, pid)?;
        let space = self.tasks.task_handles(thread, leader)?.address_space;
        space.is_valid().then(|| memory.vmas(space))
    }

    /// Live named mappings of process `pid`, if a [`ProcMemory`] is installed.
    fn live_named_vmas(&self, thread: &RegisteredThread, pid: u32) -> Option<Vec<NamedVmaInfo>> {
        let memory = self.vfs.as_ref()?.upgrade()?.proc_memory()?;
        let leader = self.leader(thread, pid)?;
        let space = self.tasks.task_handles(thread, leader)?.address_space;
        space.is_valid().then(|| memory.named_vmas(space))
    }

    fn resolve_proc_vma<'a>(
        &self,
        thread: &RegisteredThread,
        named: &'a NamedVmaInfo,
        cache: &mut HashMap<(u64, u64, &'a str), (bool, Option<String>)>,
    ) -> ProcVmaInfo {
        let (deleted, live_path) = match named.origin.as_deref() {
            Some(orig) if orig.mount.is_valid() && orig.dentry.is_valid() => {
                let key = (orig.dev, orig.ino, orig.path.as_ref());
                let (del, path) = cache.entry(key).or_insert_with(|| {
                    let Some(vfs) = self.vfs.as_ref().and_then(Weak::upgrade) else {
                        return (orig.deleted, None);
                    };
                    let deleted = if orig.deleted {
                        true
                    } else {
                        vfs.is_dentry_unlinked(
                            thread,
                            orig.mount,
                            orig.dentry,
                            &orig.path,
                            orig.dev,
                            orig.ino,
                        )
                    };
                    let live_path =
                        vfs.mounts()
                            .resolve_dentry_path(thread, orig.mount, orig.dentry);
                    (deleted, live_path)
                });
                (*del, path.as_deref())
            }
            _ => (false, None),
        };
        ProcVmaInfo::from_named_vma_info_with_path(named, deleted, live_path)
    }

    fn vm_size_bytes(&self, thread: &RegisteredThread, pid: u32, info: &ProcProcessInfo) -> u64 {
        match self.live_vmas(thread, pid) {
            Some(vmas) => vmas.iter().map(|v| v.end - v.start).sum(),
            None => info.effective_vm_size_bytes(),
        }
    }

    fn fd_table(&self, pid: u32) -> Option<Arc<FdTable>> {
        self.vfs
            .as_ref()
            .and_then(Weak::upgrade)
            .and_then(|vfs| vfs.proc_files(pid))
            .or_else(|| self.proc_info(pid).fd_table)
    }

    /// Open file description behind `fd` of process `pid`.
    fn fd_file(&self, pid: u32, fd: u32) -> Option<Handle<FileDescription>> {
        let fd_table = self.fd_table(pid)?;
        fd_table
            .list_open_fds()
            .into_iter()
            .find_map(|(n, h)| (n == fd).then_some(h))
    }

    fn format_pid_statm(
        &self,
        thread: &RegisteredThread,
        pid: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), Errno> {
        let info = self.proc_info(pid);
        let page = PAGE_SIZE as u64;
        let size = self.vm_size_bytes(thread, pid, &info) / page;
        let resident = info.vm_rss_bytes / page;
        let _ = writeln!(out, "{size} {resident} 0 0 0 0 0");
        Ok(())
    }

    /// `/proc/<pid>/fdinfo/<fd>`: `pos`, `flags` (octal, with `O_LARGEFILE` and
    /// `O_CLOEXEC` as Linux reports them) and `mnt_id`.
    fn format_fdinfo(
        &self,
        thread: &RegisteredThread,
        pid: u32,
        fd: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), Errno> {
        let file = self.fd_file(pid, fd).ok_or(Errno::ENOENT)?;
        let vfs = self
            .vfs
            .as_ref()
            .and_then(Weak::upgrade)
            .ok_or(Errno::ENOENT)?;
        let cloexec = self
            .fd_table(pid)
            .and_then(|t| t.get_fd_flags(fd).ok())
            .is_some_and(|f| f & crate::abi::FD_CLOEXEC != 0);
        let (pos, flags, mount) = {
            let pin = thread.pin();
            let files = vfs.file_table();
            let meta = files.meta_lockfree(&pin, file).ok_or(Errno::ENOENT)?;
            let pos = files.offset(&pin, file).unwrap_or(0);
            let flags = files.status_flags(&pin, file).map_or(0, |f| f.bits());
            (pos, flags, meta.mount)
        };
        let flags = guest_open_flags(self.arch, flags | crate::abi::O_LARGEFILE)
            | if cloexec { crate::abi::O_CLOEXEC } else { 0 };
        let mnt_id = if mount.is_valid() {
            u64::from(mount.index) + 1
        } else {
            0
        };
        let _ = writeln!(out, "pos:\t{pos}\nflags:\t0{flags:o}\nmnt_id:\t{mnt_id}");
        Ok(())
    }

    fn list_open_fds(&self, thread: &RegisteredThread, pid: u32) -> Vec<(u32, String)> {
        let info = self.proc_info(pid);
        let mut map: BTreeMap<u32, String> = BTreeMap::new();
        if let Some(fd_table) = self.fd_table(pid) {
            let vfs_opt = self.vfs.as_ref().and_then(Weak::upgrade);
            for (fd, file_h) in fd_table.list_open_fds() {
                if fd > MAX_PROC_FD {
                    continue;
                }
                let target = match &vfs_opt {
                    Some(vfs) => describe_file_description(vfs, thread, file_h),
                    None => Some(format!("anon_inode:[fd-{fd}]")),
                };
                if let Some(target) = target {
                    map.insert(fd, target);
                }
            }
        }
        for (fd, target) in info.custom_fds {
            if fd <= MAX_PROC_FD {
                map.insert(fd, target);
            }
        }
        map.into_iter().collect()
    }

    fn resolve_fd_target(&self, thread: &RegisteredThread, pid: u32, fd: u32) -> Option<String> {
        if fd > MAX_PROC_FD {
            return None;
        }
        let info = self.proc_info(pid);
        if let Some(custom) = info.custom_fds.get(&fd) {
            return Some(custom.clone());
        }
        if let Some(fd_table) = self.fd_table(pid) {
            for (open_fd, file_h) in fd_table.list_open_fds() {
                if open_fd == fd {
                    let vfs_opt = self.vfs.as_ref().and_then(Weak::upgrade);
                    return match &vfs_opt {
                        Some(vfs) => describe_file_description(vfs, thread, file_h),
                        None => Some(format!("anon_inode:[fd-{fd}]")),
                    };
                }
            }
        }
        None
    }

    fn format_mounts(&self, thread: &RegisteredThread, out: &mut Vec<u8>) {
        self.format_mount_table(thread, out, false);
    }

    /// `/proc/<pid>/mounts` lines, or `/proc/<pid>/mountinfo` lines when `info`
    /// (mount ids are table indices; every mount is private and has its fs root at `/`).
    fn format_mount_table(&self, thread: &RegisteredThread, out: &mut Vec<u8>, info: bool) {
        let Some(provider) = &self.mounts else {
            return;
        };
        let mounts = provider.list_mounts(thread);
        let root_id = mounts.first().map_or(0, |m| m.mount.index);
        for m in mounts {
            let source = match m.fs_type {
                "proc" => "proc",
                "sysfs" => "sysfs",
                "cgroup2" => "cgroup2",
                "tmpfs" => "tmpfs",
                "devfs" => "devtmpfs",
                "devpts" => "devpts",
                other => other,
            };
            let mut opts = Vec::new();
            if m.flags.contains(MountFlags::RDONLY) {
                opts.push("ro");
            } else {
                opts.push("rw");
            }
            if m.flags.contains(MountFlags::NOSUID) {
                opts.push("nosuid");
            }
            if m.flags.contains(MountFlags::NODEV) {
                opts.push("nodev");
            }
            if m.flags.contains(MountFlags::NOEXEC) {
                opts.push("noexec");
            }
            opts.push("relatime");
            if info {
                let parent = if m.parent.is_valid() {
                    m.parent.index
                } else {
                    root_id
                };
                let _ = writeln!(
                    out,
                    "{} {} {}:{} / {} {} - {} {} {}",
                    m.mount.index,
                    parent,
                    major(m.dev),
                    minor(m.dev),
                    m.mountpoint,
                    opts.join(","),
                    m.fs_type,
                    source,
                    if m.flags.contains(MountFlags::RDONLY) {
                        "ro"
                    } else {
                        "rw"
                    }
                );
                continue;
            }
            let _ = writeln!(
                out,
                "{} {} {} {} 0 0",
                source,
                m.mountpoint,
                m.fs_type,
                opts.join(",")
            );
        }
    }

    fn write_arm64_features(&self, out: &mut Vec<u8>) {
        let hwcap = self.arm64_hwcap & rvisor_kernel_arch::arm64::hwcap::GUEST;
        let hwcap2 = self.arm64_hwcap2 & rvisor_kernel_arch::arm64::hwcap2::GUEST;
        let _ = write!(out, "Features\t:");
        for &(bit, name) in ARM64_HWCAP_FEATURES {
            if hwcap & bit != 0 {
                let _ = write!(out, " {name}");
            }
        }
        for &(bit, name) in ARM64_HWCAP2_FEATURES {
            if hwcap2 & bit != 0 {
                let _ = write!(out, " {name}");
            }
        }
        let _ = writeln!(out);
    }

    fn format_cpuinfo(&self, out: &mut Vec<u8>) {
        match self.arch {
            ProcArch::Aarch64 => {
                for cpu in 0..self.num_cpus {
                    let _ = writeln!(out, "processor\t: {cpu}");
                    let _ = writeln!(out, "BogoMIPS\t: 100.00");
                    self.write_arm64_features(out);
                    let _ = writeln!(out, "CPU implementer\t: 0x41");
                    let _ = writeln!(out, "CPU architecture: 8");
                    let _ = writeln!(out, "CPU variant\t: 0x0");
                    let _ = writeln!(out, "CPU part\t: 0xd0c");
                    let _ = writeln!(out, "CPU revision\t: 0");
                    let _ = writeln!(out);
                }
            }
            ProcArch::X86_64 => {
                for cpu in 0..self.num_cpus {
                    let _ = writeln!(out, "processor\t: {cpu}");
                    let _ = writeln!(out, "vendor_id\t: GenuineIntel");
                    let _ = writeln!(out, "cpu family\t: 6");
                    let _ = writeln!(out, "model\t\t: 85");
                    let _ = writeln!(out, "model name\t: rvisor Virtual CPU");
                    let _ = writeln!(out, "stepping\t: 7");
                    let _ = writeln!(out, "cpu MHz\t\t: 2400.000");
                    let _ = writeln!(out, "cache size\t: 16384 KB");
                    let _ = writeln!(out, "physical id\t: 0");
                    let _ = writeln!(out, "siblings\t: {}", self.num_cpus);
                    let _ = writeln!(out, "core id\t\t: {cpu}");
                    let _ = writeln!(out, "cpu cores\t: {}", self.num_cpus);
                    let _ = writeln!(
                        out,
                        "flags\t\t: fpu vme de pse tsc msr pae mce cx8 apic sep mtrr pge mca cmov pat pse36 clflush mmx fxsr sse sse2 ss ht syscall nx pdpe1gb rdtscp lm constant_tsc rep_good nopl xtopology cpuid tsc_known_freq pni pclmulqdq ssse3 fma cx16 sse4_1 sse4_2 x2apic movbe popcnt aes xsave avx f16c rdrand"
                    );
                    let _ = writeln!(out);
                }
            }
        }
    }

    fn format_meminfo(&self, out: &mut Vec<u8>) {
        let snap = self.stats.memory_snapshot();
        let kb = |bytes: u64| bytes / 1024;
        let mem_total = kb(snap.total_bytes);
        let mem_free = kb(snap.free_bytes);
        let mem_avail = kb(snap.available_bytes);
        let buffers = kb(snap.buffers_bytes);
        let cached = kb(snap.cached_bytes);
        let slab = kb(snap.slab_bytes);
        let swap_total = kb(snap.swap_total_bytes);
        let swap_free = kb(snap.swap_free_bytes);
        let active = mem_total.saturating_sub(mem_free);

        let _ = writeln!(out, "MemTotal:       {mem_total:>8} kB");
        let _ = writeln!(out, "MemFree:        {mem_free:>8} kB");
        let _ = writeln!(out, "MemAvailable:   {mem_avail:>8} kB");
        let _ = writeln!(out, "Buffers:        {buffers:>8} kB");
        let _ = writeln!(out, "Cached:         {cached:>8} kB");
        let _ = writeln!(out, "SwapCached:     {:>8} kB", 0);
        let _ = writeln!(out, "Active:         {active:>8} kB");
        let _ = writeln!(out, "Inactive:       {:>8} kB", 0);
        let _ = writeln!(out, "SwapTotal:      {swap_total:>8} kB");
        let _ = writeln!(out, "SwapFree:       {swap_free:>8} kB");
        let _ = writeln!(out, "Dirty:          {:>8} kB", 0);
        let _ = writeln!(out, "Writeback:      {:>8} kB", 0);
        let _ = writeln!(
            out,
            "AnonPages:      {:>8} kB",
            active.saturating_sub(cached.saturating_add(buffers).saturating_add(slab))
        );
        let _ = writeln!(out, "Mapped:         {:>8} kB", 0);
        let _ = writeln!(out, "Shmem:          {:>8} kB", 0);
        let _ = writeln!(out, "Slab:           {slab:>8} kB");
        let _ = writeln!(out, "SReclaimable:   {slab:>8} kB");
        let _ = writeln!(out, "SUnreclaim:     {:>8} kB", 0);
        let _ = writeln!(out, "CommitLimit:    {mem_total:>8} kB");
        let _ = writeln!(out, "Committed_AS:   {active:>8} kB");
    }

    fn format_uptime(&self, out: &mut Vec<u8>) {
        let now_ns = self.tasks.now_nanos(ClockId::Boottime);
        let elapsed_ns = now_ns.saturating_sub(self.boot_monotonic_ns);
        let total_cs = elapsed_ns / 10_000_000;
        let secs = total_cs / 100;
        let cs = total_cs % 100;
        let idle_cs = total_cs.saturating_mul(self.num_cpus as u64);
        let idle_secs = idle_cs / 100;
        let idle_rem = idle_cs % 100;
        let _ = writeln!(out, "{secs}.{cs:02} {idle_secs}.{idle_rem:02}");
    }

    fn format_stat(&self, thread: &RegisteredThread, out: &mut Vec<u8>) {
        let now_ns = self.tasks.now_nanos(ClockId::Boottime);
        let elapsed_ns = now_ns.saturating_sub(self.boot_monotonic_ns);
        let elapsed_ticks = elapsed_ns / 10_000_000;
        let total_idle = elapsed_ticks.saturating_mul(self.num_cpus as u64);
        let btime = self.boot_realtime_secs.unwrap_or_else(|| {
            let realtime_secs = self.tasks.now_nanos(ClockId::Realtime) / 1_000_000_000;
            let boottime_secs = elapsed_ns / 1_000_000_000;
            realtime_secs.saturating_sub(boottime_secs)
        });
        let _ = writeln!(out, "cpu  0 0 0 {total_idle} 0 0 0 0 0 0");
        for cpu in 0..self.num_cpus {
            let _ = writeln!(out, "cpu{cpu} 0 0 0 {elapsed_ticks} 0 0 0 0 0 0");
        }
        let _ = writeln!(out, "intr 0");
        let _ = writeln!(out, "ctxt {}", self.stats.context_switches());
        let _ = writeln!(out, "btime {btime}");
        let live_procs = self.live_tgids(thread).len() as u64;
        let processes = self.stats.total_forks().max(live_procs).max(1);
        let procs_running = (self.tasks.alive_tasks().len() as u64).max(1);
        let _ = writeln!(out, "processes {processes}");
        let _ = writeln!(out, "procs_running {procs_running}");
        let _ = writeln!(out, "procs_blocked 0");
    }

    fn format_loadavg(&self, thread: &RegisteredThread, out: &mut Vec<u8>) {
        let running = self.tasks.alive_tasks().len().max(1);
        let total_entities = running;
        let last_pid = self.live_tgids(thread).last().map_or(1, |&(pid, _)| pid);
        let _ = writeln!(out, "0.00 0.00 0.00 {running}/{total_entities} {last_pid}");
    }

    fn task_state_char_and_desc(
        &self,
        tg: rvisor_kernel_table::Handle<ThreadGroup>,
        task: Option<Handle<Task>>,
    ) -> (char, &'static str) {
        if self.tasks.thread_group_is_zombie(tg).unwrap_or(false) {
            return ('Z', "zombie");
        }
        let live = self.tasks.thread_group_live_tasks(tg).unwrap_or(0);
        if live == 0 {
            return ('Z', "zombie");
        }
        if self.tasks.is_group_stopped(tg) {
            return ('T', "stopped");
        }
        if let Some(t) = task
            && self.tasks.waiters().is_in_interruptible_wait(t)
        {
            return ('S', "sleeping");
        }
        ('R', "running")
    }

    /// Standard 52-field Linux `/proc/<pid>/stat` and `/proc/<pid>/task/<tid>/stat` formatter.
    fn format_task_stat(
        &self,
        thread: &RegisteredThread,
        pid: u32,
        tid: u32,
        task: Option<Handle<Task>>,
        out: &mut Vec<u8>,
    ) -> Result<(), Errno> {
        let tg = self
            .tasks
            .find_thread_group_by_pid(pid)
            .ok_or(Errno::ESRCH)?;
        let info = self.proc_info(pid);
        let comm = self.task_comm_string(pid, task);
        let (state_ch, _) = self.task_state_char_and_desc(tg, task);
        let ppid = self.tasks.thread_group_ppid(tg, thread).unwrap_or(0);
        let (pgid, sid) = self.tasks.thread_group_pgid_sid(tg).unwrap_or((pid, pid));
        let num_threads = self.tasks.thread_group_live_tasks(tg).unwrap_or(1).max(1);
        let exit_code = self.tasks.thread_group_wait_status(tg).unwrap_or(0);
        let vsize = self.vm_size_bytes(thread, pid, &info);
        let rss_pages = info.vm_rss_bytes / PAGE_SIZE as u64;
        let (tty_nr, tpgid) = self.task_controlling_tty_and_tpgid(thread, pid, task);

        // Exact 52 space-separated Linux fields (fields 1..=52).
        let _ = writeln!(
            out,
            "{tid} ({comm}) {state_ch} {ppid} {pgid} {sid} \
             {tty_nr} {tpgid} 4194304 0 0 0 0 0 0 0 0 20 0 {num_threads} \
             0 {starttime} {vsize} {rss_pages} {rsslim} \
             0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0 0 0 0 0 0 0 0 {exit_code}",
            starttime = info.starttime_ticks,
            rsslim = u64::MAX,
        );
        Ok(())
    }

    /// Resolve Linux `/proc/<pid>/stat` fields 7 (`tty_nr`, `new_encode_dev`) and 8 (`tpgid`).
    fn task_controlling_tty_and_tpgid(
        &self,
        thread: &RegisteredThread,
        pid: u32,
        task: Option<Handle<Task>>,
    ) -> (i32, i32) {
        let Some(t) = task.or_else(|| self.leader(thread, pid)) else {
            return (0, -1);
        };
        let Some(handles) = self.tasks.task_handles(thread, t) else {
            return (0, -1);
        };
        if !handles.fs_context.is_valid() {
            return (0, -1);
        }
        let Some(vfs) = self.vfs.as_ref().and_then(Weak::upgrade) else {
            return (0, -1);
        };
        let Some(pty_id) = vfs.controlling_tty(handles.fs_context).ok().flatten() else {
            return (0, -1);
        };
        let Some(pty) = vfs.pty_registry().get(pty_id) else {
            return (0, -1);
        };
        let index = pty.index();
        let (_, fg) = vfs.pty_registry().session(pty_id).unwrap_or((0, 0));
        let major = crate::pty::UNIX98_PTY_SLAVE_MAJOR;
        let tty_nr = ((major & 0xfff) << 8) | (index & 0xff) | ((index & !0xff) << 12);
        (tty_nr as i32, fg)
    }

    fn format_pid_stat(
        &self,
        thread: &RegisteredThread,
        pid: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), Errno> {
        self.format_task_stat(thread, pid, pid, self.leader(thread, pid), out)
    }

    fn format_task_status(
        &self,
        thread: &RegisteredThread,
        pid: u32,
        tid: u32,
        task: Option<Handle<Task>>,
        out: &mut Vec<u8>,
    ) -> Result<(), Errno> {
        let tg = self
            .tasks
            .find_thread_group_by_pid(pid)
            .ok_or(Errno::ESRCH)?;
        let info = self.proc_info(pid);
        let comm = self.task_comm_string(pid, task);
        let (state_ch, state_desc) = self.task_state_char_and_desc(tg, task);
        let ppid = self.tasks.thread_group_ppid(tg, thread).unwrap_or(0);
        let num_threads = self.tasks.thread_group_live_tasks(tg).unwrap_or(1).max(1);
        let fd_size = self.list_open_fds(thread, pid).len().max(64);
        let vm_size_kb = self.vm_size_bytes(thread, pid, &info) / 1024;
        let target_task = task.or_else(|| self.leader(thread, pid));
        let caps = target_task.map(|t| self.tasks.caps(t)).unwrap_or_default();
        let live_creds = target_task.and_then(|t| self.tasks.task_credentials_by_handle(thread, t));
        let uids = if info.uid != [0; 4] {
            info.uid
        } else if let Some(c) = live_creds {
            [c.ruid, c.euid, c.suid, c.fsuid]
        } else {
            info.uid
        };
        let gids = if info.gid != [0; 4] {
            info.gid
        } else if let Some(c) = live_creds {
            [c.rgid, c.egid, c.sgid, c.fsgid]
        } else {
            info.gid
        };
        let groups = target_task
            .map(|t| self.tasks.task_groups(t))
            .unwrap_or_default();
        let vm_rss_kb = info.vm_rss_bytes / 1024;

        let _ = writeln!(out, "Name:\t{comm}");
        let _ = writeln!(out, "Umask:\t0022");
        let _ = writeln!(out, "State:\t{state_ch} ({state_desc})");
        let _ = writeln!(out, "Tgid:\t{pid}");
        let _ = writeln!(out, "Ngid:\t0");
        let _ = writeln!(out, "Pid:\t{tid}");
        let _ = writeln!(out, "PPid:\t{ppid}");
        let _ = writeln!(out, "TracerPid:\t0");
        let _ = writeln!(
            out,
            "Uid:\t{}\t{}\t{}\t{}",
            uids[0], uids[1], uids[2], uids[3]
        );
        let _ = writeln!(
            out,
            "Gid:\t{}\t{}\t{}\t{}",
            gids[0], gids[1], gids[2], gids[3]
        );
        let _ = write!(out, "Groups:\t");
        for (idx, g) in groups.iter().enumerate() {
            if idx > 0 {
                let _ = write!(out, " ");
            }
            let _ = write!(out, "{g}");
        }
        let _ = writeln!(out);
        let _ = writeln!(out, "FDSize:\t{fd_size}");
        let _ = writeln!(out, "VmSize:\t{vm_size_kb:>8} kB");
        let _ = writeln!(out, "VmRSS:\t{vm_rss_kb:>8} kB");
        let _ = writeln!(out, "Threads:\t{num_threads}");
        let _ = writeln!(out, "SigQ:\t0/65536");
        let _ = writeln!(out, "SigPnd:\t{:016x}", info.sig_pending);
        let _ = writeln!(out, "ShdPnd:\t{:016x}", info.sig_shared_pending);
        let _ = writeln!(out, "SigBlk:\t{:016x}", info.sig_blocked);
        let _ = writeln!(out, "SigIgn:\t{:016x}", info.sig_ignored);
        let _ = writeln!(out, "SigCgt:\t{:016x}", info.sig_caught);
        let _ = writeln!(out, "CapInh:\t{:016x}", caps.inheritable);
        let _ = writeln!(out, "CapPrm:\t{:016x}", caps.permitted);
        let _ = writeln!(out, "CapEff:\t{:016x}", caps.effective);
        let _ = writeln!(out, "CapBnd:\t{:016x}", caps.bounding);
        let _ = writeln!(out, "CapAmb:\t{:016x}", caps.ambient);
        let _ = writeln!(out, "Seccomp:\t0");
        Ok(())
    }

    fn format_pid_status(
        &self,
        thread: &RegisteredThread,
        pid: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), Errno> {
        self.format_task_status(thread, pid, pid, self.leader(thread, pid), out)
    }

    fn format_pid_maps(
        &self,
        thread: &RegisteredThread,
        pid: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), Errno> {
        if !self.is_pid_live(pid) {
            return Err(Errno::ESRCH);
        }
        let vmas = match self.live_named_vmas(thread, pid) {
            Some(live) => {
                let mut cache: HashMap<(u64, u64, &str), (bool, Option<String>)> = HashMap::new();
                live.iter()
                    .map(|named| self.resolve_proc_vma(thread, named, &mut cache))
                    .collect()
            }
            None => self.proc_info(pid).vmas,
        };
        for v in &vmas {
            format_maps_line(v, out);
        }
        Ok(())
    }

    fn format_pid_limits(&self, pid: u32, out: &mut Vec<u8>) -> Result<(), Errno> {
        if !self.is_pid_live(pid) {
            return Err(Errno::ESRCH);
        }
        let lim = self.proc_info(pid).limits;
        let _ = writeln!(
            out,
            "{:<25} {:<20} {:<20} Units",
            "Limit", "Soft Limit", "Hard Limit"
        );
        let rows: [(&str, ProcRlimit, &str); 16] = [
            ("Max cpu time", lim.cpu, "seconds"),
            ("Max file size", lim.fsize, "bytes"),
            ("Max data size", lim.data, "bytes"),
            ("Max stack size", lim.stack, "bytes"),
            ("Max core file size", lim.core, "bytes"),
            ("Max resident set", lim.rss, "bytes"),
            ("Max processes", lim.nproc, "processes"),
            ("Max open files", lim.nofile, "files"),
            ("Max locked memory", lim.memlock, "bytes"),
            ("Max address space", lim.as_limit, "bytes"),
            ("Max file locks", lim.locks, "locks"),
            ("Max pending signals", lim.sigpending, "signals"),
            ("Max msgqueue size", lim.msgqueue, "bytes"),
            ("Max nice priority", lim.nice, ""),
            ("Max realtime priority", lim.rtprio, ""),
            ("Max realtime timeout", lim.rttime, "us"),
        ];
        for (name, r, units) in rows {
            let soft = match r.soft {
                Some(v) => v.to_string(),
                None => "unlimited".to_string(),
            };
            let hard = match r.hard {
                Some(v) => v.to_string(),
                None => "unlimited".to_string(),
            };
            if units.is_empty() {
                let _ = writeln!(out, "{name:<25} {soft:<20} {hard:<20}");
            } else {
                let _ = writeln!(out, "{name:<25} {soft:<20} {hard:<20} {units}");
            }
        }
        Ok(())
    }
}

/// Internal open flags use the x86-64 values; arm64 numbers four of them differently.
fn guest_open_flags(arch: ProcArch, flags: u32) -> u32 {
    const REMAP: [(u32, u32); 4] = [
        (0o040000, 0o200000),
        (0o100000, 0o400000),
        (0o200000, 0o040000),
        (0o400000, 0o100000),
    ];
    if arch == ProcArch::X86_64 {
        return flags;
    }
    REMAP.iter().fold(flags & !0o740000, |acc, &(x86, arm)| {
        if flags & x86 != 0 { acc | arm } else { acc }
    })
}

fn describe_file_description(
    vfs: &Vfs,
    thread: &RegisteredThread,
    file_h: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::FileDescription>,
) -> Option<String> {
    let meta = {
        let pin = thread.pin();
        vfs.file_table().meta_lockfree(&pin, file_h)?
    };
    let kind = FileKind::from_raw(meta.kind);
    if kind == FileKind::PTY_MASTER {
        return Some("/dev/ptmx".to_string());
    }
    if kind == FileKind::PTY_SLAVE {
        return Some(format!("/dev/pts/{}", meta.backend_aux));
    }
    if meta.mount.is_valid()
        && meta.dentry.is_valid()
        && let Some(mut path) = vfs
            .mounts()
            .resolve_dentry_path(thread, meta.mount, meta.dentry)
    {
        let is_deleted = vfs
            .mounts()
            .get_fs_for_thread(thread, meta.mount)
            .is_some_and(|fs| {
                let pin = thread.pin();
                fs.dentry_pin_word(&pin, meta.dentry)
                    .is_some_and(|w| (w & (DENTRY_FLAG_UNLINKED | DENTRY_FLAG_DEAD)) != 0)
            });
        if is_deleted {
            path.push_str(" (deleted)");
        }
        return Some(path);
    }
    Some(match kind {
        FileKind::PIPE => format!("pipe:[{}]", meta.backend_id),
        FileKind::EVENTFD => "anon_inode:[eventfd]".to_string(),
        FileKind::EPOLL => "anon_inode:[eventpoll]".to_string(),
        FileKind::TIMERFD => "anon_inode:[timerfd]".to_string(),
        FileKind::SIGNALFD => "anon_inode:[signalfd]".to_string(),
        FileKind::MEMFD => format!("/memfd:anon-{}", meta.backend_id),
        FileKind::UNIX_SOCKET | FileKind::INET_SOCKET | FileKind::NETLINK_SOCKET => {
            format!("socket:[{}]", file_h.to_u64().max(1))
        }
        _ => format!("anon_inode:[kind-{}]", meta.kind),
    })
}

// ---------------------------------------------------------------------------
// `AttrOps` implementations for system & per-PID virtual files
// ---------------------------------------------------------------------------

struct ThreadAwareReadOnlyAttr<F> {
    mode: u32,
    show_fn: F,
}

impl<F> ThreadAwareReadOnlyAttr<F>
where
    F: Fn(&RegisteredThread, &AttrContext, &mut Vec<u8>) -> Result<(), Errno>
        + Send
        + Sync
        + 'static,
{
    fn new(show_fn: F) -> Arc<Self> {
        Arc::new(Self {
            mode: 0o444,
            show_fn,
        })
    }
}

impl<F> AttrOps for ThreadAwareReadOnlyAttr<F>
where
    F: Fn(&RegisteredThread, &AttrContext, &mut Vec<u8>) -> Result<(), Errno>
        + Send
        + Sync
        + 'static,
{
    fn mode(&self) -> u32 {
        self.mode
    }

    fn read_mode(&self) -> AttrReadMode {
        AttrReadMode::FreshOnOffsetZero
    }

    fn show_with_thread(
        &self,
        thread: &RegisteredThread,
        ctx: &AttrContext,
        out: &mut Vec<u8>,
    ) -> Result<(), Errno> {
        (self.show_fn)(thread, ctx, out)
    }
}

struct PidAttrNode {
    ctx: Arc<ProcContext>,
    kind: u16,
}

impl AttrOps for PidAttrNode {
    fn mode(&self) -> u32 {
        match self.kind {
            PID_FILE_COMM | PID_FILE_OOM_SCORE_ADJ => 0o644,
            PID_FILE_AUXV => 0o400,
            _ => 0o444,
        }
    }

    fn read_mode(&self) -> AttrReadMode {
        AttrReadMode::FreshOnOffsetZero
    }

    fn show_with_thread(
        &self,
        thread: &RegisteredThread,
        attr_ctx: &AttrContext,
        out: &mut Vec<u8>,
    ) -> Result<(), Errno> {
        let DecodedProcIno::PidFile(pid, kind) = decode_proc_ino(attr_ctx.ino) else {
            return Err(Errno::ENOENT);
        };
        debug_assert_eq!(kind, self.kind);
        if !self.ctx.is_pid_live(pid) {
            return Err(Errno::ESRCH);
        }
        match self.kind {
            PID_FILE_STAT => self.ctx.format_pid_stat(thread, pid, out),
            PID_FILE_STATUS => self.ctx.format_pid_status(thread, pid, out),
            PID_FILE_COMM => {
                let _ = writeln!(out, "{}", self.ctx.comm(thread, pid));
                Ok(())
            }
            PID_FILE_STATM => self.ctx.format_pid_statm(thread, pid, out),
            PID_FILE_CMDLINE => {
                let cmdline = self.ctx.proc_info(pid).cmdline;
                for arg in cmdline {
                    out.extend_from_slice(arg.as_bytes());
                    out.push(0);
                }
                Ok(())
            }
            PID_FILE_MAPS => self.ctx.format_pid_maps(thread, pid, out),
            PID_FILE_AUXV => {
                if !self.ctx.is_pid_live(pid) {
                    return Err(Errno::ESRCH);
                }
                out.extend_from_slice(&self.ctx.proc_info(pid).auxv);
                Ok(())
            }
            PID_FILE_LIMITS => self.ctx.format_pid_limits(pid, out),
            PID_FILE_MOUNTS => {
                self.ctx.format_mounts(thread, out);
                Ok(())
            }
            PID_FILE_MOUNTINFO => {
                self.ctx.format_mount_table(thread, out, true);
                Ok(())
            }
            PID_FILE_CGROUP => {
                out.extend_from_slice(b"0::/\n");
                Ok(())
            }
            PID_FILE_OOM_SCORE_ADJ => {
                let adj = self.ctx.proc_info(pid).oom_score_adj;
                let _ = writeln!(out, "{adj}");
                Ok(())
            }
            _ => Err(Errno::ENOENT),
        }
    }

    fn store(&self, attr_ctx: &AttrContext, data: &[u8]) -> Result<usize, Errno> {
        let DecodedProcIno::PidFile(pid, kind) = decode_proc_ino(attr_ctx.ino) else {
            return Err(Errno::ENOENT);
        };
        debug_assert_eq!(kind, self.kind);
        if !self.ctx.is_pid_live(pid) {
            return Err(Errno::ESRCH);
        }
        match self.kind {
            PID_FILE_COMM => {
                self.ctx.check_same_thread_group_comm_write(pid)?;
                let raw = data.split(|&b| b == 0).next().unwrap_or(data);
                let s = core::str::from_utf8(raw).map_err(|_| Errno::EINVAL)?;
                let comm = truncate_comm(s);
                if self.ctx.tasks.find_thread_group_by_pid(pid).is_some()
                    && let Some(leader) = self.ctx.tasks.find_task_by_tid(pid)
                {
                    self.ctx.tasks.set_comm(leader, comm.as_bytes());
                    let _ = self.ctx.processes.set_comm(pid, comm);
                    return Ok(data.len());
                }
                self.ctx.processes.set_comm(pid, comm)?;
                Ok(data.len())
            }
            PID_FILE_OOM_SCORE_ADJ => {
                let s = core::str::from_utf8(data)
                    .map_err(|_| Errno::EINVAL)?
                    .trim();
                let val = s.parse::<i32>().map_err(|_| Errno::EINVAL)?;
                if !(-1000..=1000).contains(&val) {
                    return Err(Errno::EINVAL);
                }
                self.ctx.processes.set_oom_score_adj(pid, val)?;
                Ok(data.len())
            }
            _ => Err(Errno::EACCES),
        }
    }
}

/// `/proc/<pid>/fdinfo/<fd>`, decoding `(pid, fd)` from the inode number.
struct FdInfoAttrNode {
    ctx: Arc<ProcContext>,
}

impl AttrOps for FdInfoAttrNode {
    fn mode(&self) -> u32 {
        0o444
    }

    fn read_mode(&self) -> AttrReadMode {
        AttrReadMode::FreshOnOffsetZero
    }

    fn show_with_thread(
        &self,
        thread: &RegisteredThread,
        attr_ctx: &AttrContext,
        out: &mut Vec<u8>,
    ) -> Result<(), Errno> {
        let DecodedProcIno::PidFdInfo(pid, fd) = decode_proc_ino(attr_ctx.ino) else {
            return Err(Errno::ENOENT);
        };
        self.ctx.format_fdinfo(thread, pid, fd, out)
    }
}

struct TaskAttrNode {
    ctx: Arc<ProcContext>,
    kind: u16,
}

impl AttrOps for TaskAttrNode {
    fn mode(&self) -> u32 {
        match self.kind {
            TASK_FILE_COMM => 0o644,
            _ => 0o444,
        }
    }

    fn read_mode(&self) -> AttrReadMode {
        AttrReadMode::FreshOnOffsetZero
    }

    fn show_with_thread(
        &self,
        thread: &RegisteredThread,
        attr_ctx: &AttrContext,
        out: &mut Vec<u8>,
    ) -> Result<(), Errno> {
        let DecodedProcIno::TaskFile(pid, tid, kind) = decode_proc_ino(attr_ctx.ino) else {
            return Err(Errno::ENOENT);
        };
        debug_assert_eq!(kind, self.kind);
        let task = self
            .ctx
            .find_task_in_group(thread, pid, tid)
            .ok_or(Errno::ESRCH)?;
        match self.kind {
            TASK_FILE_COMM => {
                let comm = self.ctx.task_comm_string(pid, Some(task));
                let _ = writeln!(out, "{comm}");
                Ok(())
            }
            TASK_FILE_STAT => self.ctx.format_task_stat(thread, pid, tid, Some(task), out),
            TASK_FILE_STATUS => self
                .ctx
                .format_task_status(thread, pid, tid, Some(task), out),
            _ => Err(Errno::ENOENT),
        }
    }

    fn store_with_thread(
        &self,
        thread: &RegisteredThread,
        attr_ctx: &AttrContext,
        data: &[u8],
    ) -> Result<usize, Errno> {
        let DecodedProcIno::TaskFile(pid, tid, kind) = decode_proc_ino(attr_ctx.ino) else {
            return Err(Errno::ENOENT);
        };
        debug_assert_eq!(kind, self.kind);
        let task = self
            .ctx
            .find_task_in_group(thread, pid, tid)
            .ok_or(Errno::ESRCH)?;
        match self.kind {
            TASK_FILE_COMM => self.ctx.write_task_comm(pid, tid, task, data),
            _ => Err(Errno::EACCES),
        }
    }
}

// ---------------------------------------------------------------------------
// `FsBacking` implementation for dynamic `ProcFs`
// ---------------------------------------------------------------------------

struct ProcFsBacking {
    ctx: Arc<ProcContext>,
    store: Arc<AttrFileStore>,
    /// Static per-kind `AttrFileStore` node IDs registered ONCE for the 9 `/proc/<pid>/*`
    /// attribute files (indexed by `PID_FILE_*`), bounding `AttrFileStore` to O(1) and
    /// eliminating dynamic node registration races and leaks by construction.
    pid_attr_node_ids: [u64; PID_FILE_KIND_COUNT],
    fdinfo_node_id: u64,
    /// Static per-kind `AttrFileStore` node IDs registered ONCE for `/proc/<pid>/task/<tid>/*`
    /// attribute files (indexed by `TASK_FILE_*`).
    task_attr_node_ids: [u64; TASK_FILE_KIND_COUNT],
    /// All static `AttrFileStore` node IDs owned by this `ProcFs` (system-wide + per-PID +
    /// per-task kind handlers) for clean unregistration on `Drop`.
    static_nodes: Mutex<Vec<u64>>,
}

impl ProcFsBacking {
    fn register_static_node(&self, attr: Arc<dyn AttrOps>) -> u64 {
        let id = self.store.register_node(attr);
        self.static_nodes.lock().unwrap().push(id);
        id
    }
}

impl Drop for ProcFsBacking {
    fn drop(&mut self) {
        let static_ids: Vec<u64> = core::mem::take(&mut *self.static_nodes.lock().unwrap());
        for id in static_ids {
            self.store.unregister_node(id);
        }
    }
}

const PID_ATTR_KINDS: &[u16] = &[
    PID_FILE_STAT,
    PID_FILE_STATUS,
    PID_FILE_COMM,
    PID_FILE_CMDLINE,
    PID_FILE_MAPS,
    PID_FILE_LIMITS,
    PID_FILE_MOUNTS,
    PID_FILE_CGROUP,
    PID_FILE_OOM_SCORE_ADJ,
    PID_FILE_STATM,
    PID_FILE_AUXV,
    PID_FILE_MOUNTINFO,
];

const PID_DIR_ENTRIES: &[(&[u8], u16, u8)] = &[
    (b"stat", PID_FILE_STAT, DT_REG),
    (b"status", PID_FILE_STATUS, DT_REG),
    (b"comm", PID_FILE_COMM, DT_REG),
    (b"cmdline", PID_FILE_CMDLINE, DT_REG),
    (b"exe", PID_FILE_EXE, DT_LNK),
    (b"maps", PID_FILE_MAPS, DT_REG),
    (b"fd", PID_FILE_FD_DIR, DT_DIR),
    (b"limits", PID_FILE_LIMITS, DT_REG),
    (b"mounts", PID_FILE_MOUNTS, DT_REG),
    (b"cgroup", PID_FILE_CGROUP, DT_REG),
    (b"oom_score_adj", PID_FILE_OOM_SCORE_ADJ, DT_REG),
    (b"fdinfo", PID_FILE_FDINFO_DIR, DT_DIR),
    (b"statm", PID_FILE_STATM, DT_REG),
    (b"auxv", PID_FILE_AUXV, DT_REG),
    (b"mountinfo", PID_FILE_MOUNTINFO, DT_REG),
    (b"task", PID_FILE_TASK_DIR, DT_DIR),
];

const TASK_ATTR_KINDS: &[u16] = &[TASK_FILE_COMM, TASK_FILE_STAT, TASK_FILE_STATUS];

const TASK_DIR_ENTRIES: &[(&[u8], u16, u8)] = &[
    (b"comm", TASK_FILE_COMM, DT_REG),
    (b"stat", TASK_FILE_STAT, DT_REG),
    (b"status", TASK_FILE_STATUS, DT_REG),
];

impl FsBacking for ProcFsBacking {
    fn supports_lookup_miss(&self) -> bool {
        true
    }

    fn allows_namespace_mutations(&self) -> bool {
        false
    }

    fn needs_revalidate(&self) -> bool {
        true
    }

    fn revalidate(&self, thread: &RegisteredThread, ino: u64) -> Revalidated {
        let live = match decode_proc_ino(ino) {
            DecodedProcIno::Static => true,
            DecodedProcIno::PidDir(pid) | DecodedProcIno::PidFile(pid, _) => {
                self.ctx.is_pid_live(pid)
            }
            DecodedProcIno::PidFdLink(pid, fd) => {
                self.ctx.is_pid_live(pid) && self.ctx.resolve_fd_target(thread, pid, fd).is_some()
            }
            DecodedProcIno::PidFdInfo(pid, fd) => {
                self.ctx.is_pid_live(pid) && self.ctx.fd_file(pid, fd).is_some()
            }
            DecodedProcIno::TaskDir(pid, tid) | DecodedProcIno::TaskFile(pid, tid, _) => {
                self.ctx.find_task_in_group(thread, pid, tid).is_some()
            }
        };
        live.into()
    }

    fn has_dynamic_symlinks(&self) -> bool {
        true
    }

    fn dynamic_readlink(
        &self,
        thread: &RegisteredThread,
        ino: u64,
    ) -> Result<Option<Vec<u8>>, Errno> {
        if ino == PROC_SELF_INO {
            let tgid = self.ctx.resolve_self_tgid(thread);
            return Ok(Some(tgid.to_string().into_bytes()));
        }
        match decode_proc_ino(ino) {
            DecodedProcIno::PidFile(pid, PID_FILE_EXE) => {
                if !self.ctx.is_pid_live(pid) {
                    return Err(Errno::ENOENT);
                }
                let target = self
                    .ctx
                    .proc_info(pid)
                    .exe
                    .unwrap_or_else(|| "/init".to_string());
                Ok(Some(target.into_bytes()))
            }
            DecodedProcIno::PidFdLink(pid, fd) => {
                if !self.ctx.is_pid_live(pid) {
                    return Err(Errno::ENOENT);
                }
                let target = self
                    .ctx
                    .resolve_fd_target(thread, pid, fd)
                    .ok_or(Errno::ENOENT)?;
                Ok(Some(target.into_bytes()))
            }
            _ => Ok(None),
        }
    }

    fn magic_link(&self, thread: &RegisteredThread, ino: u64) -> Option<MagicLink> {
        let DecodedProcIno::PidFdLink(pid, fd) = decode_proc_ino(ino) else {
            return None;
        };
        if self.ctx.proc_info(pid).custom_fds.contains_key(&fd) {
            return None;
        }
        let file = self.ctx.fd_file(pid, fd)?;
        let vfs = self.ctx.vfs.as_ref()?.upgrade()?;
        let pin = thread.pin();
        let meta = vfs.file_table().meta_lockfree(&pin, file)?;
        Some(if meta.mount.is_valid() && meta.dentry.is_valid() {
            MagicLink::Path(meta.mount, meta.dentry)
        } else {
            MagicLink::File(file)
        })
    }

    fn lookup_with_thread(
        &self,
        thread: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
    ) -> Result<Option<(BackingEntry, BackingMetaExtra)>, Errno> {
        // Case 1: `/proc/<pid>`
        if parent_ino == PROC_ROOT_INO {
            let Some(pid) = parse_pid(name) else {
                return Ok(None);
            };
            if !self.ctx.is_pid_live(pid) {
                return Ok(None);
            }
            let entry = BackingEntry {
                ino: encode_pid_dir(pid),
                mode: S_IFDIR | 0o555,
                uid: 0,
                gid: 0,
                nlink: 2,
                size: 0,
                rdev: 0,
                file_kind: FileKind::DIRECTORY,
                backend_id: 0,
                symlink_target: None,
            };
            return Ok(Some((
                entry,
                BackingMetaExtra {
                    evictable: Some(true),
                    ..BackingMetaExtra::default()
                },
            )));
        }

        match decode_proc_ino(parent_ino) {
            // Case 2: `/proc/<pid>/<file>`
            DecodedProcIno::PidDir(pid) => {
                if !self.ctx.is_pid_live(pid) {
                    return Ok(None);
                }
                let Some(&(_, kind, _)) = PID_DIR_ENTRIES.iter().find(|&&(n, _, _)| n == name)
                else {
                    return Ok(None);
                };
                let ino = encode_pid_file(pid, kind);
                let entry = match kind {
                    PID_FILE_FD_DIR | PID_FILE_FDINFO_DIR => BackingEntry {
                        ino,
                        mode: S_IFDIR | 0o500,
                        uid: 0,
                        gid: 0,
                        nlink: 2,
                        size: 0,
                        rdev: 0,
                        file_kind: FileKind::DIRECTORY,
                        backend_id: 0,
                        symlink_target: None,
                    },
                    PID_FILE_TASK_DIR => BackingEntry {
                        ino,
                        mode: S_IFDIR | 0o555,
                        uid: 0,
                        gid: 0,
                        nlink: 2,
                        size: 0,
                        rdev: 0,
                        file_kind: FileKind::DIRECTORY,
                        backend_id: 0,
                        symlink_target: None,
                    },
                    PID_FILE_EXE => {
                        let target = self
                            .ctx
                            .proc_info(pid)
                            .exe
                            .unwrap_or_else(|| "/init".to_string());
                        BackingEntry {
                            ino,
                            mode: S_IFLNK | 0o777,
                            uid: 0,
                            gid: 0,
                            nlink: 1,
                            size: target.len() as u64,
                            rdev: 0,
                            file_kind: FileKind::SYMLINK,
                            backend_id: 0,
                            symlink_target: Some(target.into_bytes()),
                        }
                    }
                    _ => {
                        let node_id = self
                            .pid_attr_node_ids
                            .get(kind as usize)
                            .copied()
                            .unwrap_or(0);
                        if node_id == 0 {
                            return Ok(None);
                        }
                        let perms = match kind {
                            PID_FILE_COMM | PID_FILE_OOM_SCORE_ADJ => 0o644,
                            PID_FILE_AUXV => 0o400,
                            _ => 0o444,
                        };
                        BackingEntry {
                            ino,
                            mode: S_IFREG | perms,
                            uid: 0,
                            gid: 0,
                            nlink: 1,
                            size: 0,
                            rdev: 0,
                            file_kind: FileKind::ATTR,
                            backend_id: node_id,
                            symlink_target: None,
                        }
                    }
                };
                Ok(Some((
                    entry,
                    BackingMetaExtra {
                        evictable: Some(true),
                        ..BackingMetaExtra::default()
                    },
                )))
            }
            // Case 4: `/proc/<pid>/fdinfo/<n>`
            DecodedProcIno::PidFile(pid, PID_FILE_FDINFO_DIR) => {
                if !self.ctx.is_pid_live(pid) {
                    return Ok(None);
                }
                let Some(fd) = parse_decimal_u32(name).filter(|&fd| fd <= MAX_PROC_FD) else {
                    return Ok(None);
                };
                if self.ctx.fd_file(pid, fd).is_none() {
                    return Ok(None);
                }
                let entry = BackingEntry {
                    ino: encode_pid_fdinfo(pid, fd),
                    mode: S_IFREG | 0o444,
                    uid: 0,
                    gid: 0,
                    nlink: 1,
                    size: 0,
                    rdev: 0,
                    file_kind: FileKind::ATTR,
                    backend_id: self.fdinfo_node_id,
                    symlink_target: None,
                };
                Ok(Some((
                    entry,
                    BackingMetaExtra {
                        evictable: Some(true),
                        ..BackingMetaExtra::default()
                    },
                )))
            }
            // Case 3: `/proc/<pid>/fd/<n>`
            DecodedProcIno::PidFile(pid, PID_FILE_FD_DIR) => {
                if !self.ctx.is_pid_live(pid) {
                    return Ok(None);
                }
                let Some(fd) = parse_decimal_u32(name) else {
                    return Ok(None);
                };
                if fd > MAX_PROC_FD {
                    return Ok(None);
                }
                let Some(target) = self.ctx.resolve_fd_target(thread, pid, fd) else {
                    return Ok(None);
                };
                let entry = BackingEntry {
                    ino: encode_pid_fd_link(pid, fd),
                    mode: S_IFLNK | 0o700,
                    uid: 0,
                    gid: 0,
                    nlink: 1,
                    size: target.len() as u64,
                    rdev: 0,
                    file_kind: FileKind::SYMLINK,
                    backend_id: 0,
                    symlink_target: Some(target.into_bytes()),
                };
                Ok(Some((
                    entry,
                    BackingMetaExtra {
                        evictable: Some(true),
                        ..BackingMetaExtra::default()
                    },
                )))
            }
            // Case 4: `/proc/<pid>/task/<tid>`
            DecodedProcIno::PidFile(pid, PID_FILE_TASK_DIR) => {
                let Some(tid) = parse_pid(name) else {
                    return Ok(None);
                };
                if self.ctx.find_task_in_group(thread, pid, tid).is_none() {
                    return Ok(None);
                }
                let entry = BackingEntry {
                    ino: encode_task_dir(pid, tid),
                    mode: S_IFDIR | 0o555,
                    uid: 0,
                    gid: 0,
                    nlink: 2,
                    size: 0,
                    rdev: 0,
                    file_kind: FileKind::DIRECTORY,
                    backend_id: 0,
                    symlink_target: None,
                };
                Ok(Some((
                    entry,
                    BackingMetaExtra {
                        evictable: Some(true),
                        ..BackingMetaExtra::default()
                    },
                )))
            }
            // Case 5: `/proc/<pid>/task/<tid>/<file>`
            DecodedProcIno::TaskDir(pid, tid) => {
                if self.ctx.find_task_in_group(thread, pid, tid).is_none() {
                    return Ok(None);
                }
                let Some(&(_, kind, _)) = TASK_DIR_ENTRIES.iter().find(|&&(n, _, _)| n == name)
                else {
                    return Ok(None);
                };
                let node_id = self
                    .task_attr_node_ids
                    .get(kind as usize)
                    .copied()
                    .unwrap_or(0);
                if node_id == 0 {
                    return Ok(None);
                }
                let perms = match kind {
                    TASK_FILE_COMM => 0o644,
                    _ => 0o444,
                };
                let entry = BackingEntry {
                    ino: encode_task_file(pid, tid, kind),
                    mode: S_IFREG | perms,
                    uid: 0,
                    gid: 0,
                    nlink: 1,
                    size: 0,
                    rdev: 0,
                    file_kind: FileKind::ATTR,
                    backend_id: node_id,
                    symlink_target: None,
                };
                Ok(Some((
                    entry,
                    BackingMetaExtra {
                        evictable: Some(true),
                        ..BackingMetaExtra::default()
                    },
                )))
            }
            _ => Ok(None),
        }
    }

    fn readdir_entries(
        &self,
        thread: &RegisteredThread,
        dir_ino: u64,
        cached: &[Dirent],
    ) -> Result<Option<Vec<Dirent>>, Errno> {
        if dir_ino == PROC_ROOT_INO {
            // Keep static entries only (skip stale cached PID dirs) and append live PIDs.
            let mut out: Vec<Dirent> = cached
                .iter()
                .filter(|d| matches!(decode_proc_ino(d.ino), DecodedProcIno::Static))
                .cloned()
                .collect();
            let mut seen: HashSet<Vec<u8>> = out.iter().map(|d| d.name.clone()).collect();
            for (pid, _) in self.ctx.live_tgids(thread) {
                let name = pid.to_string().into_bytes();
                if seen.insert(name.clone()) {
                    out.push(Dirent {
                        ino: encode_pid_dir(pid),
                        d_type: DT_DIR,
                        name,
                    });
                }
            }
            return Ok(Some(out));
        }

        match decode_proc_ino(dir_ino) {
            DecodedProcIno::PidDir(pid) => {
                if !self.ctx.is_pid_live(pid) {
                    return Err(Errno::ENOENT);
                }
                let entries = PID_DIR_ENTRIES
                    .iter()
                    .map(|&(name, kind, d_type)| Dirent {
                        ino: encode_pid_file(pid, kind),
                        d_type,
                        name: name.to_vec(),
                    })
                    .collect();
                Ok(Some(entries))
            }
            DecodedProcIno::PidFile(pid, PID_FILE_FD_DIR) => {
                if !self.ctx.is_pid_live(pid) {
                    return Err(Errno::ENOENT);
                }
                let entries = self
                    .ctx
                    .list_open_fds(thread, pid)
                    .into_iter()
                    .map(|(fd, _)| Dirent {
                        ino: encode_pid_fd_link(pid, fd),
                        d_type: DT_LNK,
                        name: fd.to_string().into_bytes(),
                    })
                    .collect();
                Ok(Some(entries))
            }
            DecodedProcIno::PidFile(pid, PID_FILE_FDINFO_DIR) => {
                if !self.ctx.is_pid_live(pid) {
                    return Err(Errno::ENOENT);
                }
                let entries = self
                    .ctx
                    .fd_table(pid)
                    .map(|t| t.list_open_fds())
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|&(fd, _)| fd <= MAX_PROC_FD)
                    .map(|(fd, _)| Dirent {
                        ino: encode_pid_fdinfo(pid, fd),
                        d_type: DT_REG,
                        name: fd.to_string().into_bytes(),
                    })
                    .collect();
                Ok(Some(entries))
            }
            DecodedProcIno::PidFile(pid, PID_FILE_TASK_DIR) => {
                let Some(tids) = self.ctx.live_tids_in_group(thread, pid) else {
                    return Err(Errno::ENOENT);
                };
                let entries = tids
                    .into_iter()
                    .map(|tid| Dirent {
                        ino: encode_task_dir(pid, tid),
                        d_type: DT_DIR,
                        name: tid.to_string().into_bytes(),
                    })
                    .collect();
                Ok(Some(entries))
            }
            DecodedProcIno::TaskDir(pid, tid) => {
                if self.ctx.find_task_in_group(thread, pid, tid).is_none() {
                    return Err(Errno::ENOENT);
                }
                let entries = TASK_DIR_ENTRIES
                    .iter()
                    .map(|&(name, kind, d_type)| Dirent {
                        ino: encode_task_file(pid, tid, kind),
                        d_type,
                        name: name.to_vec(),
                    })
                    .collect();
                Ok(Some(entries))
            }
            _ => Ok(None),
        }
    }
}

struct NrOpenAttr {
    nr_open: Arc<AtomicU64>,
}

impl AttrOps for NrOpenAttr {
    fn mode(&self) -> u32 {
        0o644
    }

    fn show(&self, _ctx: &AttrContext, out: &mut Vec<u8>) -> Result<(), Errno> {
        let val = self.nr_open.load(Ordering::Relaxed);
        out.extend_from_slice(format!("{val}\n").as_bytes());
        Ok(())
    }

    fn store(&self, _ctx: &AttrContext, data: &[u8]) -> Result<usize, Errno> {
        let s = core::str::from_utf8(data).map_err(|_| Errno::EINVAL)?;
        let val: u64 = s.trim().parse().map_err(|_| Errno::EINVAL)?;
        if !(8..=u64::from(crate::fd_table::MAX_FD_LIMIT)).contains(&val) {
            return Err(Errno::EINVAL);
        }
        self.nr_open.store(val, Ordering::Relaxed);
        Ok(data.len())
    }
}

// ---------------------------------------------------------------------------
// Public `ProcFs` mountable filesystem façade
// ---------------------------------------------------------------------------

/// Mountable `procfs` (`/proc`) virtual filesystem.
pub struct ProcFs {
    fs: Arc<Filesystem>,
    default_stats: Option<Arc<DefaultProcSystemStats>>,
    default_registry: Option<Arc<ProcProcessRegistry>>,
}

impl ProcFs {
    /// Construct a new [`ProcFs`] wired to `tasks` and `store` (typically `vfs.tasks()` and `vfs.attr_store()`).
    pub fn new(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        tasks: Arc<TaskTables>,
        store: Arc<AttrFileStore>,
        config: ProcFsConfig,
    ) -> Result<Self, Errno> {
        let num_cpus = config.num_cpus.max(1);
        let boot_monotonic_ns = config.boot_monotonic_ns.unwrap_or(0);
        let boot_realtime_secs = config.boot_realtime_ns.map(|ns| ns / 1_000_000_000);

        let (stats, default_stats): (
            Arc<dyn ProcSystemStats>,
            Option<Arc<DefaultProcSystemStats>>,
        ) = match config.system_stats {
            Some(custom) => (custom, None),
            None => {
                let def =
                    DefaultProcSystemStats::new(config.total_memory_bytes, config.memory_tracker);
                (Arc::clone(&def) as Arc<dyn ProcSystemStats>, Some(def))
            }
        };

        let (processes, default_registry): (
            Arc<dyn ProcProcessProvider>,
            Option<Arc<ProcProcessRegistry>>,
        ) = match config.process_provider {
            Some(custom) => (custom, None),
            None => {
                let reg = config.process_registry.unwrap_or_default();
                (Arc::clone(&reg) as Arc<dyn ProcProcessProvider>, Some(reg))
            }
        };

        let mut kernel_version = config.kernel_version;
        if !kernel_version.ends_with('\n') {
            kernel_version.push('\n');
        }

        let ctx = Arc::new(ProcContext {
            num_cpus,
            arch: config.arch,
            arm64_hwcap: config.arm64_hwcap & rvisor_kernel_arch::arm64::hwcap::GUEST,
            arm64_hwcap2: config.arm64_hwcap2 & rvisor_kernel_arch::arm64::hwcap2::GUEST,
            kernel_version,
            boot_monotonic_ns,
            boot_realtime_secs,
            tasks,
            stats,
            mounts: config.mounts_provider,
            processes,
            vfs: config.vfs,
            current_tgid_fn: config.current_tgid_fn,
        });

        let mut pid_attr_node_ids = [0u64; PID_FILE_KIND_COUNT];
        let mut task_attr_node_ids = [0u64; TASK_FILE_KIND_COUNT];
        let mut initial_static_nodes =
            Vec::with_capacity(PID_ATTR_KINDS.len() + TASK_ATTR_KINDS.len() + 8);
        for &kind in PID_ATTR_KINDS {
            let node: Arc<dyn AttrOps> = Arc::new(PidAttrNode {
                ctx: Arc::clone(&ctx),
                kind,
            });
            let id = store.register_node(node);
            pid_attr_node_ids[kind as usize] = id;
            initial_static_nodes.push(id);
        }
        for &kind in TASK_ATTR_KINDS {
            let node: Arc<dyn AttrOps> = Arc::new(TaskAttrNode {
                ctx: Arc::clone(&ctx),
                kind,
            });
            let id = store.register_node(node);
            task_attr_node_ids[kind as usize] = id;
            initial_static_nodes.push(id);
        }

        let fdinfo_node_id = store.register_node(Arc::new(FdInfoAttrNode {
            ctx: Arc::clone(&ctx),
        }));
        initial_static_nodes.push(fdinfo_node_id);
        let backing = Arc::new(ProcFsBacking {
            ctx: Arc::clone(&ctx),
            store,
            pid_attr_node_ids,
            fdinfo_node_id,
            task_attr_node_ids,
            static_nodes: Mutex::new(initial_static_nodes),
        });

        let mut fs_cfg = FilesystemConfig::compact("proc");
        fs_cfg.budget = FsBudget {
            max_dentries: Some(config.max_cached_dentries.max(32)),
            max_bytes: None,
        };
        fs_cfg.default_evictable = false;

        let fs = Filesystem::new(
            quiescence,
            thread,
            fs_cfg,
            Some(Arc::clone(&backing) as Arc<dyn FsBacking>),
        )
        .map_err(host_to_errno)?;
        fs.ensure_next_ino_at_least(STATIC_INO_FIRST);
        let _ = fs.update_inode_meta(fs.root_inode(), |m| m.mode = S_IFDIR | 0o555);

        let root = fs.root_dentry();

        // Install static `/proc/self` dynamic symlink.
        let self_spec = CreateInodeSpec {
            mode: S_IFLNK | 0o777,
            uid: 0,
            gid: 0,
            rdev: 0,
            file_kind: FileKind::SYMLINK,
            backend_id: 0,
            size: 1,
            symlink_target: Some(b"1".to_vec()),
            evictable: Some(false),
            explicit_ino: Some(PROC_SELF_INO),
            content: Handle::INVALID,
        };
        let _ = fs.create_entry(thread, root, b"self", &self_spec, false)?;

        // Install static system-wide `/proc/*` attribute files.
        let add_static = |name: &[u8], attr: Arc<dyn AttrOps>| -> Result<(), Errno> {
            let node_id = backing.register_static_node(Arc::clone(&attr));
            let spec = CreateInodeSpec {
                mode: S_IFREG | (attr.mode() & 0o777),
                uid: 0,
                gid: 0,
                rdev: 0,
                file_kind: FileKind::ATTR,
                backend_id: node_id,
                size: 0,
                symlink_target: None,
                evictable: Some(false),
                explicit_ino: None,
                content: Handle::INVALID,
            };
            let _ = fs.create_entry(thread, root, name, &spec, false)?;
            Ok(())
        };

        {
            let c = Arc::clone(&ctx);
            add_static(
                b"cpuinfo",
                ReadOnlyAttr::new(move |_ac, out| {
                    c.format_cpuinfo(out);
                    Ok(())
                }),
            )?;
        }
        {
            let c = Arc::clone(&ctx);
            add_static(
                b"meminfo",
                ReadOnlyAttr::new(move |_ac, out| {
                    c.format_meminfo(out);
                    Ok(())
                }),
            )?;
        }
        {
            let c = Arc::clone(&ctx);
            add_static(
                b"uptime",
                ReadOnlyAttr::new(move |_ac, out| {
                    c.format_uptime(out);
                    Ok(())
                }),
            )?;
        }
        {
            let c = Arc::clone(&ctx);
            add_static(
                b"version",
                ReadOnlyAttr::new(move |_ac, out| {
                    out.extend_from_slice(c.kernel_version.as_bytes());
                    Ok(())
                }),
            )?;
        }
        {
            let c = Arc::clone(&ctx);
            add_static(
                b"stat",
                ThreadAwareReadOnlyAttr::new(move |t, _ac, out| {
                    c.format_stat(t, out);
                    Ok(())
                }),
            )?;
        }
        {
            let c = Arc::clone(&ctx);
            add_static(
                b"loadavg",
                ThreadAwareReadOnlyAttr::new(move |t, _ac, out| {
                    c.format_loadavg(t, out);
                    Ok(())
                }),
            )?;
        }
        {
            let c = Arc::clone(&ctx);
            add_static(
                b"mounts",
                ThreadAwareReadOnlyAttr::new(move |t, _ac, out| {
                    c.format_mounts(t, out);
                    Ok(())
                }),
            )?;
        }
        add_static(
            b"filesystems",
            ReadOnlyAttr::new(|_ac, out| {
                out.extend_from_slice(
                    b"nodev\ttmpfs\n\
                      nodev\tproc\n\
                      nodev\tsysfs\n\
                      nodev\tcgroup2\n\
                      nodev\tdevfs\n\
                      nodev\tdevpts\n\
                      nodev\tmemfs\n\
                      \textentfs\n",
                );
                Ok(())
            }),
        )?;

        // Install `/proc/sys/fs/nr_open` sysctl backed by the shared `AtomicU64`.
        let nr_open = config
            .nr_open
            .unwrap_or_else(|| Arc::new(AtomicU64::new(rvisor_kernel_task::NR_OPEN_MAX)));
        let dir_spec = CreateInodeSpec {
            mode: S_IFDIR | 0o555,
            uid: 0,
            gid: 0,
            rdev: 0,
            file_kind: FileKind::DIRECTORY,
            backend_id: 0,
            size: 0,
            symlink_target: None,
            evictable: Some(false),
            explicit_ino: None,
            content: Handle::INVALID,
        };
        let (sys_dir, _) = fs.create_entry(thread, root, b"sys", &dir_spec, false)?;
        let (sys_fs_dir, _) = fs.create_entry(thread, sys_dir, b"fs", &dir_spec, false)?;
        let nr_open_attr: Arc<dyn AttrOps> = Arc::new(NrOpenAttr { nr_open });
        let nr_open_node = backing.register_static_node(Arc::clone(&nr_open_attr));
        let nr_open_spec = CreateInodeSpec {
            mode: S_IFREG | (nr_open_attr.mode() & 0o777),
            uid: 0,
            gid: 0,
            rdev: 0,
            file_kind: FileKind::ATTR,
            backend_id: nr_open_node,
            size: 0,
            symlink_target: None,
            evictable: Some(false),
            explicit_ino: None,
            content: Handle::INVALID,
        };
        let _ = fs.create_entry(thread, sys_fs_dir, b"nr_open", &nr_open_spec, false)?;

        Ok(Self {
            fs,
            default_stats,
            default_registry,
        })
    }

    /// Underlying per-FS [`Filesystem`] to mount at `/proc` in [`crate::Vfs`].
    #[inline]
    pub fn filesystem(&self) -> Arc<Filesystem> {
        Arc::clone(&self.fs)
    }

    /// Default [`DefaultProcSystemStats`] handle if no custom `system_stats` was supplied.
    #[inline]
    pub fn default_stats(&self) -> Option<&Arc<DefaultProcSystemStats>> {
        self.default_stats.as_ref()
    }

    /// Default [`ProcProcessRegistry`] handle if no custom `process_provider` was supplied.
    #[inline]
    pub fn process_registry(&self) -> Option<&Arc<ProcProcessRegistry>> {
        self.default_registry.as_ref()
    }

    /// Number of currently registered dynamic per-PID `AttrFileStore` nodes (always `0`,
    /// since the 9 per-PID attribute kinds are statically registered once per `ProcFs`
    /// and decode `pid` from `AttrContext::ino`).
    #[inline]
    pub fn dynamic_attr_node_count(&self) -> usize {
        0
    }

    /// Explicitly run dentry eviction and memory reclamation on `procfs`.
    pub fn reclaim_stale(&self, thread: &mut RegisteredThread) {
        let _ = self.fs.evict_to_budget(thread);
    }
}

#[cfg(test)]
mod maps_format_tests {
    use super::*;
    use crate::abi::makedev;
    use rvisor_kernel_core::Prot;
    use rvisor_kernel_mm::{MappingFlags, VmaOrigin};

    fn vma(
        start: u64,
        end: u64,
        prot: Prot,
        flags: MappingFlags,
        kind: MappingKind,
        file_offset: u64,
    ) -> VmaInfo {
        VmaInfo {
            start,
            end,
            prot,
            flags,
            kind,
            file_offset,
            file_content: Handle::INVALID,
        }
    }

    fn format_one(named: &NamedVmaInfo, deleted: bool) -> String {
        let info = ProcVmaInfo::from_named_vma_info(named, deleted);
        let mut out = Vec::new();
        format_maps_line(&info, &mut out);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn maps_line_shapes_match_linux() {
        let ro_priv = Prot::READ;
        let rx_priv = Prot::READ.union(Prot::EXEC);
        let rw_priv = Prot::READ.union(Prot::WRITE);
        let rw_shared = MappingFlags::SHARED;
        let priv_flags = MappingFlags::PRIVATE;

        // Regular file with non-zero offset, major:minor, inode.
        let file_orig = Arc::new(VmaOrigin::new(
            "/usr/lib/libfoo.so.1",
            makedev(0x103, 1),
            67965,
            Handle::INVALID,
            Handle::INVALID,
            false,
        ));
        let line = format_one(
            &NamedVmaInfo {
                vma: vma(
                    0x7aa926935000,
                    0x7aa926936000,
                    rx_priv,
                    priv_flags,
                    MappingKind::File,
                    0x1000,
                ),
                origin: Some(Arc::clone(&file_orig)),
            },
            false,
        );
        assert_eq!(
            line,
            "7aa926935000-7aa926936000 r-xp 00001000 103:01 67965                     /usr/lib/libfoo.so.1\n"
        );
        assert_eq!(line.find("/usr/lib/libfoo.so.1"), Some(73));

        // Same file after unlink: appends " (deleted)" without duplicating it.
        let del_line = format_one(
            &NamedVmaInfo {
                vma: vma(
                    0x7aa926935000,
                    0x7aa926936000,
                    ro_priv,
                    priv_flags,
                    MappingKind::File,
                    0,
                ),
                origin: Some(file_orig),
            },
            true,
        );
        assert_eq!(
            del_line,
            "7aa926935000-7aa926936000 r--p 00000000 103:01 67965                     /usr/lib/libfoo.so.1 (deleted)\n"
        );

        // Device node mapping (e.g. /dev/nvidia-uvm) with offset.
        let dev_orig = Arc::new(VmaOrigin::new(
            "/dev/nvidia-uvm",
            makedev(0, 5),
            42,
            Handle::INVALID,
            Handle::INVALID,
            false,
        ));
        assert_eq!(
            format_one(
                &NamedVmaInfo {
                    vma: vma(
                        0x7f0000000000,
                        0x7f0000200000,
                        rw_priv,
                        rw_shared,
                        MappingKind::Device,
                        0x20000
                    ),
                    origin: Some(dev_orig),
                },
                false,
            ),
            "7f0000000000-7f0000200000 rw-s 00020000 00:05 42                         /dev/nvidia-uvm\n"
        );

        // /dev/zero private vs shared.
        let dz_priv = Arc::new(VmaOrigin::new(
            "/dev/zero",
            makedev(0, 5),
            6,
            Handle::INVALID,
            Handle::INVALID,
            false,
        ));
        assert_eq!(
            format_one(
                &NamedVmaInfo {
                    vma: vma(
                        0x10000000,
                        0x10002000,
                        rw_priv,
                        priv_flags,
                        MappingKind::Anonymous,
                        0
                    ),
                    origin: Some(dz_priv),
                },
                false,
            ),
            "10000000-10002000 rw-p 00000000 00:05 6                                  /dev/zero\n"
        );
        let dz_shared = Arc::new(VmaOrigin::new(
            "/dev/zero",
            makedev(0, 5),
            6,
            Handle::INVALID,
            Handle::INVALID,
            true,
        ));
        assert_eq!(
            format_one(
                &NamedVmaInfo {
                    vma: vma(
                        0x10002000,
                        0x10004000,
                        rw_priv,
                        rw_shared,
                        MappingKind::Anonymous,
                        0
                    ),
                    origin: Some(dz_shared),
                },
                false,
            ),
            "10002000-10004000 rw-s 00000000 00:05 6                                  /dev/zero (deleted)\n"
        );

        // /dev/shm and memfd.
        let shm = Arc::new(VmaOrigin::new(
            "/dev/shm/ring",
            makedev(0, 26),
            11,
            Handle::INVALID,
            Handle::INVALID,
            false,
        ));
        assert_eq!(
            format_one(
                &NamedVmaInfo {
                    vma: vma(
                        0x20000000,
                        0x20001000,
                        rw_priv,
                        rw_shared,
                        MappingKind::File,
                        0
                    ),
                    origin: Some(shm),
                },
                false,
            ),
            "20000000-20001000 rw-s 00000000 00:1a 11                                 /dev/shm/ring\n"
        );
        let memfd = Arc::new(VmaOrigin::new(
            "/memfd:jit",
            makedev(0, 1),
            99,
            Handle::INVALID,
            Handle::INVALID,
            true,
        ));
        assert_eq!(
            format_one(
                &NamedVmaInfo {
                    vma: vma(
                        0x20001000,
                        0x20002000,
                        rw_priv,
                        rw_shared,
                        MappingKind::File,
                        0
                    ),
                    origin: Some(memfd),
                },
                true,
            ),
            "20001000-20002000 rw-s 00000000 00:01 99                                 /memfd:jit (deleted)\n"
        );

        // Pseudo-names: [heap], [stack], [vvar], [vdso].
        assert_eq!(
            format_one(
                &NamedVmaInfo {
                    vma: vma(
                        0x00600000,
                        0x00621000,
                        rw_priv,
                        priv_flags,
                        MappingKind::Brk,
                        0
                    ),
                    origin: None,
                },
                false,
            ),
            "00600000-00621000 rw-p 00000000 00:00 0                                  [heap]\n"
        );
        assert_eq!(
            format_one(
                &NamedVmaInfo {
                    vma: vma(
                        0x7ffffffde000,
                        0x7ffffffff000,
                        rw_priv,
                        priv_flags,
                        MappingKind::Anonymous,
                        0
                    ),
                    origin: Some(VmaOrigin::stack()),
                },
                false,
            ),
            "7ffffffde000-7ffffffff000 rw-p 00000000 00:00 0                          [stack]\n"
        );
        assert_eq!(
            format_one(
                &NamedVmaInfo {
                    vma: vma(
                        0x7ffff7fc0000,
                        0x7ffff7fc4000,
                        ro_priv,
                        priv_flags,
                        MappingKind::Vvar,
                        0
                    ),
                    origin: None,
                },
                false,
            ),
            "7ffff7fc0000-7ffff7fc4000 r--p 00000000 00:00 0                          [vvar]\n"
        );
        assert_eq!(
            format_one(
                &NamedVmaInfo {
                    vma: vma(
                        0x7ffff7fc4000,
                        0x7ffff7fc6000,
                        rx_priv,
                        priv_flags,
                        MappingKind::Vdso,
                        0
                    ),
                    origin: None,
                },
                false,
            ),
            "7ffff7fc4000-7ffff7fc6000 r-xp 00000000 00:00 0                          [vdso]\n"
        );

        // Trampoline and anonymous mappings have empty names and no trailing spaces.
        assert_eq!(
            format_one(
                &NamedVmaInfo {
                    vma: vma(
                        0x7fffff000000,
                        0x7fffff001000,
                        rx_priv,
                        priv_flags,
                        MappingKind::Trampoline,
                        0
                    ),
                    origin: None,
                },
                false,
            ),
            "7fffff000000-7fffff001000 r-xp 00000000 00:00 0\n"
        );
        assert_eq!(
            format_one(
                &NamedVmaInfo {
                    vma: vma(
                        0x7f1234000000,
                        0x7f1234010000,
                        rw_priv,
                        priv_flags,
                        MappingKind::Anonymous,
                        0
                    ),
                    origin: None,
                },
                false,
            ),
            "7f1234000000-7f1234010000 rw-p 00000000 00:00 0\n"
        );

        // Newline in filename is escaped as \012.
        let nl = Arc::new(VmaOrigin::new(
            "/tmp/a\nb",
            makedev(0, 2),
            7,
            Handle::INVALID,
            Handle::INVALID,
            false,
        ));
        assert!(
            format_one(
                &NamedVmaInfo {
                    vma: vma(
                        0x30000000,
                        0x30001000,
                        ro_priv,
                        priv_flags,
                        MappingKind::File,
                        0
                    ),
                    origin: Some(nl),
                },
                false,
            )
            .ends_with(" /tmp/a\\012b\n")
        );
    }
}
