use super::context::ProcContext;
use super::types::truncate_comm;
use super::{
    DecodedProcIno, MAX_PROC_FD, PID_FILE_AUXV, PID_FILE_CGROUP, PID_FILE_CMDLINE, PID_FILE_COMM,
    PID_FILE_EXE, PID_FILE_FD_DIR, PID_FILE_FDINFO_DIR, PID_FILE_KIND_COUNT, PID_FILE_LIMITS,
    PID_FILE_MAPS, PID_FILE_MOUNTINFO, PID_FILE_MOUNTS, PID_FILE_OOM_SCORE_ADJ, PID_FILE_STAT,
    PID_FILE_STATM, PID_FILE_STATUS, PID_FILE_TASK_DIR, PROC_ROOT_INO, PROC_SELF_INO,
    TASK_FILE_COMM, TASK_FILE_KIND_COUNT, TASK_FILE_STAT, TASK_FILE_STATUS, decode_proc_ino,
    encode_pid_dir, encode_pid_fd_link, encode_pid_fdinfo, encode_pid_file, encode_task_dir,
    encode_task_file, parse_decimal_u32, parse_pid,
};
use crate::abi::{DT_DIR, DT_LNK, DT_REG, Dirent, S_IFDIR, S_IFLNK, S_IFREG};
use crate::attr::{AttrContext, AttrFileStore, AttrOps, AttrReadMode};
use crate::fs::{BackingEntry, BackingMetaExtra, FsBacking, MagicLink, Revalidated};
use crate::ops::FileKind;
use core::sync::atomic::{AtomicU64, Ordering};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_table::RegisteredThread;
use std::collections::HashSet;
use std::io::Write;
use std::sync::{Arc, Mutex};

pub(super) struct ThreadAwareReadOnlyAttr<F> {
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
    pub(super) fn new(show_fn: F) -> Arc<Self> {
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

pub(super) struct PidAttrNode {
    pub(super) ctx: Arc<ProcContext>,
    pub(super) kind: u16,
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
pub(super) struct FdInfoAttrNode {
    pub(super) ctx: Arc<ProcContext>,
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

pub(super) struct TaskAttrNode {
    pub(super) ctx: Arc<ProcContext>,
    pub(super) kind: u16,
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

pub(super) struct ProcFsBacking {
    pub(super) ctx: Arc<ProcContext>,
    pub(super) store: Arc<AttrFileStore>,
    /// Static per-kind `AttrFileStore` node IDs registered ONCE for the 9 `/proc/<pid>/*`
    /// attribute files (indexed by `PID_FILE_*`), bounding `AttrFileStore` to O(1) and
    /// eliminating dynamic node registration races and leaks by construction.
    pub(super) pid_attr_node_ids: [u64; PID_FILE_KIND_COUNT],
    pub(super) fdinfo_node_id: u64,
    /// Static per-kind `AttrFileStore` node IDs registered ONCE for `/proc/<pid>/task/<tid>/*`
    /// attribute files (indexed by `TASK_FILE_*`).
    pub(super) task_attr_node_ids: [u64; TASK_FILE_KIND_COUNT],
    /// All static `AttrFileStore` node IDs owned by this `ProcFs` (system-wide + per-PID +
    /// per-task kind handlers) for clean unregistration on `Drop`.
    pub(super) static_nodes: Mutex<Vec<u64>>,
}

impl ProcFsBacking {
    pub(super) fn register_static_node(&self, attr: Arc<dyn AttrOps>) -> u64 {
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

pub(super) const PID_ATTR_KINDS: &[u16] = &[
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

pub(super) const TASK_ATTR_KINDS: &[u16] = &[TASK_FILE_COMM, TASK_FILE_STAT, TASK_FILE_STATUS];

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

pub(super) struct NrOpenAttr {
    pub(super) nr_open: Arc<AtomicU64>,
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
