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

mod backing;
mod context;
#[cfg(test)]
mod tests;
mod types;

use rvisor_kernel_core::HostError;

use crate::abi::{S_IFDIR, S_IFLNK, S_IFREG};
use crate::attr::{AttrFileStore, AttrOps, ReadOnlyAttr};
use crate::fs::{CreateInodeSpec, Filesystem, FilesystemConfig, FsBacking, FsBudget};
use crate::ops::FileKind;
use backing::{
    FdInfoAttrNode, NrOpenAttr, PID_ATTR_KINDS, PidAttrNode, ProcFsBacking, TASK_ATTR_KINDS,
    TaskAttrNode, ThreadAwareReadOnlyAttr,
};
use context::ProcContext;
use core::sync::atomic::AtomicU64;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskTables;
use std::sync::{Arc, Mutex};

pub use types::{
    CurrentTgidFn, DefaultProcSystemStats, ProcArch, ProcFsConfig, ProcLimits, ProcMemory,
    ProcMemorySnapshot, ProcMountsProvider, ProcProcessInfo, ProcProcessProvider,
    ProcProcessRegistry, ProcRlimit, ProcSystemStats, ProcTgidGuard, ProcVmaInfo,
    VfsMountsProvider, current_proc_tgid, enter_proc_tgid, format_maps_line, with_proc_tgid,
};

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
        .map_err(HostError::to_errno)?;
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

    /// Explicitly run dentry eviction and memory reclamation on `procfs`.
    pub fn reclaim_stale(&self, thread: &mut RegisteredThread) {
        let _ = self.fs.evict_to_budget(thread);
    }
}
