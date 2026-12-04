use super::{
    InodePayload, InodeSnapshot, MountFsKind, MountSnapshot, OpenFileTarget, PtySlaveOrigin,
    PtySlaveRecordSnapshot, RestoredVfsState, VfsSnapshot, VfsSnapshotError,
};
use crate::abi::{FD_CLOEXEC, MountFlags, OpenFlags, S_ALLPERMS, S_IFMT, is_chr};
use crate::devfs::CHAR_DEV_TTY;
use crate::epoll::EpollEvent;
use crate::fd_table::FdTable;
use crate::file::FileDescSpec;
use crate::fs::{CreateInodeSpec, Filesystem, FsId};
use crate::memfs::MemFs;
use crate::mount::PathHandle;
use crate::ops::FileKind;
use crate::pipe::{PIPE_END_READ, PIPE_END_WRITE};
use crate::pty::{CapturedPtyState, CapturedSlaveRecord, PtySignalEvent, Termios, Winsize};
use crate::tmpfs::{TmpFs, TmpFsConfig};
use crate::vfs::Vfs;
use crate::walk::LookupFlags;
use core::sync::atomic::Ordering;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Dentry, FileDescription, FsContext, Inode, Mount};
use rvisor_kernel_table::{Handle, RegisteredThread, held_lock_count};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Restore
// ---------------------------------------------------------------------------

struct RestoredMount {
    mount: Handle<Mount>,
    fs: Arc<Filesystem>,
    /// Original snapshot `ino` -> `(representative dentry, restored inode handle)`.
    ino_map: HashMap<u64, (Handle<Dentry>, Handle<Inode>)>,
}

struct PendingUnlink {
    fs: Arc<Filesystem>,
    name: Vec<u8>,
    is_dir: bool,
}

/// RAII rollback guard for `MemFileStore` buffers (and any promoted F3 `FileContent`
/// frames) allocated while building a single mount in `restore_mount_fs`.
struct BufferRollbackGuard<'a> {
    vfs: &'a Vfs,
    thread: &'a RegisteredThread,
    backend_ids: Vec<u64>,
    armed: bool,
}

impl<'a> BufferRollbackGuard<'a> {
    fn new(vfs: &'a Vfs, thread: &'a RegisteredThread) -> Self {
        Self {
            vfs,
            thread,
            backend_ids: Vec::new(),
            armed: true,
        }
    }

    fn disarm_into_ids(mut self) -> Vec<u64> {
        self.armed = false;
        core::mem::take(&mut self.backend_ids)
    }
}

impl Drop for BufferRollbackGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        for backend_id in self.backend_ids.drain(..) {
            let _ = self.vfs.mem_store().remove_buffer(self.thread, backend_id);
        }
        debug_assert_eq!(
            held_lock_count(),
            0,
            "BufferRollbackGuard drop must leave zero kernel locks held"
        );
    }
}

/// RAII rollback guard for `VfsSnapshot::restore`: on any mid-restore error, releases
/// all partially-restored `FsContext`s, `FdTable`s, `OpenFileDescription`s (dropping
/// builder pins), pipes, `EventFd`s, `Epoll`s, temporary root context, child mounts,
/// and `MemFileStore` / F3 `FileContent` buffers with zero leaked frames or locks.
struct RestoreRollbackGuard<'a> {
    vfs: &'a Arc<Vfs>,
    thread: &'a RegisteredThread,
    restored_mounts: Vec<RestoredMount>,
    mount_by_path: HashMap<String, Handle<Mount>>,
    allocated_buffers: Vec<u64>,
    temp_root_ctx: Option<Handle<FsContext>>,
    restored_pipe_ids: Vec<u64>,
    restored_efd_ids: Vec<u64>,
    restored_epoll_ids: Vec<u64>,
    restored_pty_ids: Vec<u64>,
    restored_ofds: Vec<Handle<FileDescription>>,
    fd_tables: HashMap<u32, Arc<FdTable>>,
    fs_contexts: HashMap<u32, Handle<FsContext>>,
    armed: bool,
}

impl<'a> RestoreRollbackGuard<'a> {
    fn new(vfs: &'a Arc<Vfs>, thread: &'a RegisteredThread, snap: &VfsSnapshot) -> Self {
        Self {
            vfs,
            thread,
            restored_mounts: Vec::with_capacity(snap.mounts.len()),
            mount_by_path: HashMap::with_capacity(snap.mounts.len()),
            allocated_buffers: Vec::new(),
            temp_root_ctx: None,
            restored_pipe_ids: Vec::with_capacity(snap.pipes.len()),
            restored_efd_ids: Vec::with_capacity(snap.eventfds.len()),
            restored_epoll_ids: Vec::with_capacity(snap.epolls.len()),
            restored_pty_ids: Vec::with_capacity(snap.ptys.len()),
            restored_ofds: Vec::with_capacity(snap.open_files.len()),
            fd_tables: HashMap::with_capacity(snap.fd_tables.len()),
            fs_contexts: HashMap::with_capacity(snap.fs_contexts.len()),
            armed: true,
        }
    }

    fn finish(mut self) -> RestoredVfsState {
        if let Some(ctx) = self.temp_root_ctx.take() {
            self.vfs.unpin_fs_context(self.thread, ctx);
        }
        self.armed = false;
        RestoredVfsState {
            fs_contexts: core::mem::take(&mut self.fs_contexts),
            fd_tables: core::mem::take(&mut self.fd_tables),
            mounts: core::mem::take(&mut self.mount_by_path),
        }
    }
}

impl Drop for RestoreRollbackGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        for (_, ctx_h) in self.fs_contexts.drain() {
            self.vfs.unpin_fs_context(self.thread, ctx_h);
        }
        for (_, tbl) in self.fd_tables.drain() {
            self.vfs.close_all_fds(self.thread, &tbl);
        }
        for fh in self.restored_ofds.drain(..) {
            self.vfs.file_table().unpin_and_release(
                self.thread,
                self.vfs.mounts(),
                self.vfs.ops_registry(),
                fh,
            );
        }
        for ep_id in self.restored_epoll_ids.drain(..) {
            self.vfs
                .epoll_registry()
                .release_instance(ep_id, self.thread);
        }
        for efd_id in self.restored_efd_ids.drain(..) {
            self.vfs.eventfd_store().destroy(efd_id, self.thread);
        }
        for pipe_id in self.restored_pipe_ids.drain(..) {
            self.vfs.pipe_store().destroy_pipe(pipe_id, self.thread);
        }
        for pty_id in self.restored_pty_ids.drain(..) {
            self.vfs.pty_registry().rollback_pty(pty_id, self.thread);
        }
        if let Some(ctx) = self.temp_root_ctx.take() {
            self.vfs.unpin_fs_context(self.thread, ctx);
        }
        for rm in self.restored_mounts.drain(..).rev() {
            let _ = self.vfs.mounts().umount(self.thread, rm.mount);
        }
        for backend_id in self.allocated_buffers.drain(..) {
            let _ = self.vfs.mem_store().remove_buffer(self.thread, backend_id);
        }
        debug_assert_eq!(
            held_lock_count(),
            0,
            "RestoreRollbackGuard drop must leave zero kernel locks held"
        );
    }
}

impl VfsSnapshot {
    /// Restore this snapshot into `vfs`.
    ///
    /// Mounts captured `TmpFs`/`MemFs` trees, recreates all inodes (including hard links,
    /// F3 paged files, and unlinked-but-open inodes), restores deduplicated
    /// `OpenFileDescription`s, pipes, `EventFd`s, `Epoll` interests, `FdTable`s, and
    /// `FsContext`s.
    ///
    /// Must be invoked with zero VFS locks held (`held_lock_count() == 0`).
    pub fn restore(
        &self,
        vfs: &Arc<Vfs>,
        thread: &RegisteredThread,
    ) -> Result<RestoredVfsState, VfsSnapshotError> {
        self.restore_with_post_root(vfs, thread, |_, _| Ok(()))
    }

    /// Like [`Self::restore`], invoking `after_root` immediately after the `/`
    /// mount is attached and before child mounts (such as `/dev/shm` and `/tmp`),
    /// `CharDev` lookups, and `FsContext` path lookups run.
    ///
    /// This lets the warden mount virtual filesystems (`/dev`, `/dev/pts`, `/proc`,
    /// `/sys`, `/sys/fs/cgroup`, `/run/rvisor`) onto the restored `/` root before
    /// `/dev/shm` is mounted over `/dev/shm` and `/dev/null` FDs are re-resolved.
    pub fn restore_with_post_root(
        &self,
        vfs: &Arc<Vfs>,
        thread: &RegisteredThread,
        after_root: impl FnOnce(&Arc<Vfs>, &RegisteredThread) -> Result<(), VfsSnapshotError>,
    ) -> Result<RestoredVfsState, VfsSnapshotError> {
        self.restore_with_mount_hooks(vfs, thread, after_root, |_, _, _| Ok(()))
    }

    /// Like [`Self::restore_with_post_root`], additionally invoking `before_objects`
    /// after all snapshot mounts are attached and before `FsContext`s and `FdTable`s
    /// are restored.
    pub fn restore_with_mount_hooks(
        &self,
        vfs: &Arc<Vfs>,
        thread: &RegisteredThread,
        after_root: impl FnOnce(&Arc<Vfs>, &RegisteredThread) -> Result<(), VfsSnapshotError>,
        before_objects: impl FnOnce(
            &Arc<Vfs>,
            &RegisteredThread,
            Handle<FsContext>,
        ) -> Result<(), VfsSnapshotError>,
    ) -> Result<RestoredVfsState, VfsSnapshotError> {
        assert_eq!(
            held_lock_count(),
            0,
            "VfsSnapshot::restore must be called with zero kernel locks held"
        );
        self.validate()?;

        let mut guard = RestoreRollbackGuard::new(vfs, thread, self);
        let mut pending_unlinks: Vec<PendingUnlink> = Vec::new();
        let mut after_root = Some(after_root);

        // 1. Restore mounts & inode graphs (holding unlinked-but-open temp names until OFDs pin them).
        for mount_snap in &self.mounts {
            let (fs, ino_map, mut unlinks, backend_ids) =
                restore_mount_fs(vfs, thread, mount_snap)?;
            guard.allocated_buffers.extend(backend_ids);
            pending_unlinks.append(&mut unlinks);

            let mount_h = if mount_snap.mountpoint == "/" {
                if vfs.mounts().root_mount().is_valid() {
                    return Err(VfsSnapshotError::Errno(Errno::EBUSY));
                }
                let h =
                    vfs.mount_root(thread, Arc::clone(&fs), MountFlags(mount_snap.mount_flags))?;
                if let Some(hook) = after_root.take() {
                    hook(vfs, thread)?;
                }
                h
            } else {
                if let Some(hook) = after_root.take() {
                    hook(vfs, thread)?;
                }
                let root_ctx = match guard.temp_root_ctx {
                    Some(c) => c,
                    None => {
                        let c = vfs.create_root_fs_context(thread, 0)?;
                        guard.temp_root_ctx = Some(c);
                        c
                    }
                };
                ensure_mountpoint_dir(vfs, thread, root_ctx, &mount_snap.mountpoint)?;
                vfs.mount_at(
                    thread,
                    root_ctx,
                    mount_snap.mountpoint.as_bytes(),
                    Arc::clone(&fs),
                    MountFlags(mount_snap.mount_flags),
                )?
            };

            guard
                .mount_by_path
                .insert(mount_snap.mountpoint.clone(), mount_h);
            guard.restored_mounts.push(RestoredMount {
                mount: mount_h,
                fs,
                ino_map,
            });
        }
        if let Some(hook) = after_root.take() {
            hook(vfs, thread)?;
        }

        // Ensure we have a temporary root FsContext if needed for path lookups.
        if guard.temp_root_ctx.is_none() && vfs.mounts().root_mount().is_valid() {
            guard.temp_root_ctx = Some(vfs.create_root_fs_context(thread, 0)?);
        }

        if let Some(root_ctx) = guard.temp_root_ctx {
            before_objects(vfs, thread, root_ctx)?;
        }

        // Restore persisted `FsId` device numbers onto all matching live mounts
        // (including `/`, `/dev`, `/tmp`, `/dev/shm`, `ExtentFs`, and mounted volumes)
        // so `st_dev` and `/proc/<pid>/maps` `major:minor` stay stable across restore.
        self.apply_mount_devs(vfs, thread);

        self.restore_objects(&mut guard, pending_unlinks)?;
        Ok(guard.finish())
    }

    fn apply_mount_devs(&self, vfs: &Vfs, thread: &RegisteredThread) {
        if self.mount_devs.is_empty() {
            return;
        }
        let mut dev_by_path: HashMap<&str, u64> = HashMap::with_capacity(self.mount_devs.len());
        let mut claimed: HashSet<u64> = HashSet::with_capacity(self.mount_devs.len());
        let mut max_dev = 0u64;
        for (path, dev) in &self.mount_devs {
            if *dev == 0 || *dev == u64::MAX {
                continue;
            }
            dev_by_path.insert(path.as_str(), *dev);
            claimed.insert(*dev);
            max_dev = max_dev.max(*dev);
        }
        if max_dev != 0 {
            FsId::reserve_at_least(FsId(max_dev));
        }
        for m in vfs.mounts().list_mounts(thread) {
            let Some(fs) = vfs.mounts().get_fs_for_thread(thread, m.mount) else {
                continue;
            };
            if let Some(&dev) = dev_by_path.get(m.mountpoint.as_str()) {
                fs.set_id(FsId(dev));
            } else if claimed.contains(&fs.id().0) {
                // Reassign any uncaptured live mount whose auto-assigned FsId collides
                // with a restored mount's claimed FsId so every live mount keeps a unique st_dev.
                let fresh = FsId::next();
                fs.set_id(fresh);
                claimed.insert(fresh.0);
            }
        }
    }

    fn restore_objects(
        &self,
        guard: &mut RestoreRollbackGuard<'_>,
        pending_unlinks: Vec<PendingUnlink>,
    ) -> Result<(), VfsSnapshotError> {
        let vfs = guard.vfs;
        let thread = guard.thread;

        // 2. Restore Pipes with exact open reader/writer end counts derived from open_files.
        let mut pipe_counts: Vec<(u32, u32)> = vec![(0, 0); self.pipes.len()];
        for ofd in &self.open_files {
            if let OpenFileTarget::Pipe {
                pipe_idx,
                backend_aux,
                ..
            } = ofd.target
            {
                let end = backend_aux & 3;
                let entry = &mut pipe_counts[pipe_idx as usize];
                if end != PIPE_END_WRITE {
                    entry.0 = entry.0.saturating_add(1);
                }
                if end != PIPE_END_READ {
                    entry.1 = entry.1.saturating_add(1);
                }
            }
        }

        for (i, psnap) in self.pipes.iter().enumerate() {
            let (readers, writers) = pipe_counts[i];
            if readers == 0 && writers == 0 {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pipe {i} has zero open reader/writer file descriptions"
                )));
            }
            let fifo_key = match psnap.fifo_target {
                None => None,
                Some((m_idx, orig_ino)) => {
                    let rm = &guard.restored_mounts[m_idx as usize];
                    let &(_, inode_h) = rm.ino_map.get(&orig_ino).ok_or_else(|| {
                        VfsSnapshotError::Corrupt(format!(
                            "missing FIFO inode {orig_ino} on mount {m_idx}"
                        ))
                    })?;
                    let new_ino = rm.fs.read_inode_meta(inode_h)?.ino;
                    Some((rm.fs.id().raw(), new_ino))
                }
            };
            let new_id = vfs.pipe_store().restore_pipe(
                thread,
                psnap.capacity as usize,
                &psnap.data,
                fifo_key,
                readers,
                writers,
                psnap.r_counter,
                psnap.w_counter,
            )?;
            guard.restored_pipe_ids.push(new_id);
        }

        // 3. Restore EventFds.
        for esnap in &self.eventfds {
            let id = vfs
                .eventfd_store()
                .restore(thread, esnap.counter, esnap.semaphore)?;
            guard.restored_efd_ids.push(id);
        }

        // 4. Create empty Epoll instances (interests are wired after OFDs exist).
        for _ in &self.epolls {
            let id = vfs.epoll_registry().create(thread)?;
            guard.restored_epoll_ids.push(id);
        }

        // 4b. Restore live PTYs with their exact ids and `/dev/pts/<index>` numbers.
        let mut min_next_id = self.pty_next_id.max(1);
        for ctx in &self.fs_contexts {
            if ctx.ctty_pty_id != 0 {
                let next = ctx
                    .ctty_pty_id
                    .checked_add(1)
                    .ok_or(VfsSnapshotError::Errno(Errno::ENOSPC))?;
                min_next_id = min_next_id.max(next);
            }
        }
        for psnap in &self.ptys {
            let next = psnap
                .id
                .checked_add(1)
                .ok_or(VfsSnapshotError::Errno(Errno::ENOSPC))?;
            min_next_id = min_next_id.max(next);
            let state = CapturedPtyState {
                id: psnap.id,
                index: psnap.index,
                locked: psnap.locked,
                master_open: psnap.master_open,
                hung_up: psnap.hung_up,
                pts_unpublished: psnap.pts_unpublished,
                slave_open_count: 0,
                slave_ever_opened: psnap.slave_ever_opened,
                session: psnap.session,
                fg_pgrp: psnap.fg_pgrp,
                packet_mode: psnap.packet_mode,
                pkt_status: psnap.pkt_status,
                pts_mode: psnap.pts_mode & S_ALLPERMS,
                pts_uid: psnap.pts_uid,
                pts_gid: psnap.pts_gid,
                termios: Termios::from_linux_bytes(&psnap.termios),
                winsize: Winsize::from_linux_bytes(&psnap.winsize),
                out_col: psnap.out_col as usize,
                canon_line: psnap.canon_line.clone(),
                slave_ready: psnap
                    .slave_ready
                    .iter()
                    .map(|rec| match rec {
                        PtySlaveRecordSnapshot::Line(v) => CapturedSlaveRecord::Line(v.clone()),
                        PtySlaveRecordSnapshot::Raw(v) => CapturedSlaveRecord::Raw(v.clone()),
                        PtySlaveRecordSnapshot::Eof => CapturedSlaveRecord::Eof,
                    })
                    .collect(),
                master_read_buf: psnap.master_read_buf.clone(),
                pending_signals: psnap
                    .pending_signals
                    .iter()
                    .map(|ev| PtySignalEvent {
                        pty_index: ev.pty_index,
                        pgrp: ev.pgrp,
                        signo: ev.signo,
                    })
                    .collect(),
            };
            vfs.pty_registry().restore_pty(thread, state)?;
            guard.restored_pty_ids.push(psnap.id);
        }
        vfs.pty_registry().advance_next_id(min_next_id);

        // 5. Restore deduplicated OpenFileDescriptions (each starts with external_pins = 1).
        for ofd in &self.open_files {
            let flags = OpenFlags::from_bits(ofd.status_flags);
            if let OpenFileTarget::ImagePath { path, file_kind } = &ofd.target {
                let ctx = guard
                    .temp_root_ctx
                    .ok_or(VfsSnapshotError::Errno(Errno::ENOENT))?;
                let p = vfs.lookup_path(thread, ctx, path, LookupFlags::EMPTY)?;
                let matches = p.mount == vfs.mounts().root_mount()
                    && vfs
                        .mounts()
                        .get_fs_for_thread(thread, p.mount)
                        .filter(|fs| fs.fs_type() == "extentfs")
                        .and_then(|fs| fs.read_inode_meta(p.inode).ok())
                        .is_some_and(|m| m.file_kind == *file_kind);
                if !matches {
                    vfs.unpin_path(thread, p);
                    return Err(VfsSnapshotError::Corrupt(
                        "image descriptor target changed".into(),
                    ));
                }
                let fh = vfs
                    .open_pinned_path(thread, ctx, p, OpenFlags::from_bits(flags.status_bits()))?
                    .0;
                if let Some(offset) = vfs.file_table().offset_atomic(&thread.pin(), fh) {
                    offset.store(ofd.offset, Ordering::Release);
                }
                guard.restored_ofds.push(fh);
                continue;
            }
            let (spec, pinned_path, attached_pty_slave) = match &ofd.target {
                OpenFileTarget::ImagePath { .. } => unreachable!("image opened above"),
                OpenFileTarget::MountInode {
                    mount_idx,
                    ino,
                    file_kind,
                } => {
                    let rm = &guard.restored_mounts[*mount_idx as usize];
                    let &(dentry_h, inode_h) = rm.ino_map.get(ino).ok_or_else(|| {
                        VfsSnapshotError::Corrupt(format!(
                            "missing inode {ino} on mount {mount_idx}"
                        ))
                    })?;
                    let ino_meta = rm.fs.read_inode_meta(inode_h)?;
                    let pinned = vfs
                        .mounts()
                        .pin_path(
                            thread,
                            PathHandle {
                                mount: rm.mount,
                                dentry: dentry_h,
                                inode: inode_h,
                            },
                        )
                        .ok_or(VfsSnapshotError::Errno(Errno::ENOENT))?;
                    let spec = FileDescSpec {
                        kind: FileKind::from_raw(*file_kind),
                        flags,
                        mount: pinned.mount,
                        dentry: pinned.dentry,
                        inode: pinned.inode,
                        backend_id: ino_meta.backend_id,
                        backend_aux: 0,
                    };
                    (spec, Some(pinned), None)
                }
                OpenFileTarget::CharDev { path, char_dev_tag } => {
                    let mut mount = Handle::INVALID;
                    let mut dentry = Handle::INVALID;
                    let mut inode = Handle::INVALID;
                    let mut pinned_opt = None;
                    if !path.is_empty()
                        && let Some(ctx) = guard.temp_root_ctx
                        && let Ok(pinned) = vfs.lookup_path(
                            thread,
                            ctx,
                            path.as_bytes(),
                            LookupFlags::FOLLOW_LAST_SYMLINK,
                        )
                    {
                        let ok = vfs
                            .mounts()
                            .get_fs_for_thread(thread, pinned.mount)
                            .and_then(|fs| fs.read_inode_meta(pinned.inode).ok())
                            .is_some_and(|m| is_chr(m.mode));
                        if ok {
                            mount = pinned.mount;
                            dentry = pinned.dentry;
                            inode = pinned.inode;
                            pinned_opt = Some(pinned);
                        } else {
                            vfs.unpin_path(thread, pinned);
                        }
                    }
                    let spec = FileDescSpec {
                        kind: FileKind::CHAR_DEV,
                        flags,
                        mount,
                        dentry,
                        inode,
                        backend_id: *char_dev_tag,
                        backend_aux: 0,
                    };
                    (spec, pinned_opt, None)
                }
                OpenFileTarget::Pipe {
                    pipe_idx,
                    backend_aux,
                    fifo_mount_inode,
                } => {
                    let (mount, dentry, inode, pinned_opt) = match fifo_mount_inode {
                        Some((m_idx, ino)) => {
                            let rm = &guard.restored_mounts[*m_idx as usize];
                            let &(dentry_h, inode_h) = rm.ino_map.get(ino).ok_or_else(|| {
                                VfsSnapshotError::Corrupt(format!(
                                    "missing FIFO inode {ino} on mount {m_idx}"
                                ))
                            })?;
                            let pinned = vfs
                                .mounts()
                                .pin_path(
                                    thread,
                                    PathHandle {
                                        mount: rm.mount,
                                        dentry: dentry_h,
                                        inode: inode_h,
                                    },
                                )
                                .ok_or(VfsSnapshotError::Errno(Errno::ENOENT))?;
                            (pinned.mount, pinned.dentry, pinned.inode, Some(pinned))
                        }
                        None => (Handle::INVALID, Handle::INVALID, Handle::INVALID, None),
                    };
                    let spec = FileDescSpec {
                        kind: FileKind::PIPE,
                        flags,
                        mount,
                        dentry,
                        inode,
                        backend_id: guard.restored_pipe_ids[*pipe_idx as usize],
                        backend_aux: *backend_aux,
                    };
                    (spec, pinned_opt, None)
                }
                OpenFileTarget::EventFd { eventfd_idx } => (
                    FileDescSpec {
                        kind: FileKind::EVENTFD,
                        flags,
                        mount: Handle::INVALID,
                        dentry: Handle::INVALID,
                        inode: Handle::INVALID,
                        backend_id: guard.restored_efd_ids[*eventfd_idx as usize],
                        backend_aux: 0,
                    },
                    None,
                    None,
                ),
                OpenFileTarget::Epoll { epoll_idx } => (
                    FileDescSpec {
                        kind: FileKind::EPOLL,
                        flags,
                        mount: Handle::INVALID,
                        dentry: Handle::INVALID,
                        inode: Handle::INVALID,
                        backend_id: guard.restored_epoll_ids[*epoll_idx as usize],
                        backend_aux: 0,
                    },
                    None,
                    None,
                ),
                OpenFileTarget::PtyMaster { pty_idx } => {
                    let psnap = &self.ptys[*pty_idx as usize];
                    let pinned = vfs.try_pin_ptmx(thread);
                    let (mount, dentry, inode) = match pinned {
                        Some(ref p) => (p.mount, p.dentry, p.inode),
                        None => (Handle::INVALID, Handle::INVALID, Handle::INVALID),
                    };
                    (
                        FileDescSpec {
                            kind: FileKind::PTY_MASTER,
                            flags,
                            mount,
                            dentry,
                            inode,
                            backend_id: psnap.id,
                            backend_aux: psnap.index as u64,
                        },
                        pinned,
                        None,
                    )
                }
                OpenFileTarget::PtySlave { pty_idx, origin } => {
                    let psnap = &self.ptys[*pty_idx as usize];
                    let pinned = match (origin, guard.temp_root_ctx) {
                        (PtySlaveOrigin::PtsNode, Some(rctx)) => {
                            let path = format!("/dev/pts/{}", psnap.index);
                            vfs.lookup_path(
                                thread,
                                rctx,
                                path.as_bytes(),
                                LookupFlags::FOLLOW_LAST_SYMLINK,
                            )
                            .ok()
                            .and_then(|p| {
                                let ok = vfs
                                    .mounts()
                                    .get_fs_for_thread(thread, p.mount)
                                    .and_then(|fs| fs.read_inode_meta(p.inode).ok())
                                    .is_some_and(|m| {
                                        m.file_kind == FileKind::PTY_SLAVE.raw()
                                            && m.backend_id == psnap.id
                                    });
                                if ok {
                                    Some(p)
                                } else {
                                    vfs.unpin_path(thread, p);
                                    None
                                }
                            })
                        }
                        (PtySlaveOrigin::DevTty, Some(rctx)) => vfs
                            .lookup_path(
                                thread,
                                rctx,
                                b"/dev/tty",
                                LookupFlags::FOLLOW_LAST_SYMLINK,
                            )
                            .ok()
                            .and_then(|p| {
                                let ok = vfs
                                    .mounts()
                                    .get_fs_for_thread(thread, p.mount)
                                    .and_then(|fs| fs.read_inode_meta(p.inode).ok())
                                    .is_some_and(|m| {
                                        m.file_kind == FileKind::CHAR_DEV.raw()
                                            && m.backend_id == CHAR_DEV_TTY
                                    });
                                if ok {
                                    Some(p)
                                } else {
                                    vfs.unpin_path(thread, p);
                                    None
                                }
                            }),
                        _ => None,
                    };
                    if let Err(e) = vfs.pty_registry().attach_restored_slave(psnap.id) {
                        if let Some(p) = pinned {
                            vfs.unpin_path(thread, p);
                        }
                        return Err(e.into());
                    }
                    let (mount, dentry, inode) = match pinned {
                        Some(ref p) => (p.mount, p.dentry, p.inode),
                        None => (Handle::INVALID, Handle::INVALID, Handle::INVALID),
                    };
                    (
                        FileDescSpec {
                            kind: FileKind::PTY_SLAVE,
                            flags,
                            mount,
                            dentry,
                            inode,
                            backend_id: psnap.id,
                            backend_aux: psnap.index as u64,
                        },
                        pinned,
                        Some(psnap.id),
                    )
                }
                OpenFileTarget::Opaque { file_kind, data } => {
                    let kind = FileKind::from_raw(*file_kind);
                    let Some(ops) = vfs.ops_registry().get(kind) else {
                        return Err(VfsSnapshotError::UnsupportedFileKind {
                            kind,
                            fd: None,
                            detail: format!("no FileOps registered for file kind {}", kind.raw()),
                        });
                    };
                    let (backend_id, backend_aux) = ops
                        .snapshot_restore(thread, data)
                        .map_err(VfsSnapshotError::Corrupt)?;
                    let spec = FileDescSpec {
                        kind,
                        flags,
                        mount: Handle::INVALID,
                        dentry: Handle::INVALID,
                        inode: Handle::INVALID,
                        backend_id,
                        backend_aux,
                    };
                    match vfs.file_table().alloc(thread, spec) {
                        Ok(fh) => {
                            {
                                let pin = thread.pin();
                                if let Some(off) = vfs.file_table().offset_atomic(&pin, fh) {
                                    off.store(ofd.offset, Ordering::Release);
                                }
                            }
                            guard.restored_ofds.push(fh);
                            ops.snapshot_restored(thread, fh, backend_id, backend_aux);
                            continue;
                        }
                        Err(e) => {
                            ops.abort_open(thread, backend_id, backend_aux);
                            return Err(e.into());
                        }
                    }
                }
            };

            let fh = match vfs.file_table().alloc(thread, spec) {
                Ok(fh) => fh,
                Err(e) => {
                    if let Some(pty_id) = attached_pty_slave {
                        vfs.pty_registry().detach_restored_slave(pty_id);
                    }
                    if let Some(p) = pinned_path {
                        vfs.unpin_path(thread, p);
                    }
                    return Err(e.into());
                }
            };
            {
                let pin = thread.pin();
                if let Some(off) = vfs.file_table().offset_atomic(&pin, fh) {
                    off.store(ofd.offset, Ordering::Release);
                }
            }
            guard.restored_ofds.push(fh);
        }

        // 6. Remove temporary names for unlinked-but-open inodes (now pinned by their OFDs so nlink == 0).
        for u in pending_unlinks {
            if u.is_dir {
                u.fs.rmdir(thread, u.fs.root_dentry(), &u.name)?;
            } else {
                u.fs.unlink(thread, u.fs.root_dentry(), &u.name)?;
            }
        }

        // 7. Re-register all Epoll interests now that all target OFDs are live.
        for (ep_idx, ep_snap) in self.epolls.iter().enumerate() {
            let ep_id = guard.restored_epoll_ids[ep_idx];
            for entry in &ep_snap.interests {
                let target_fh = guard.restored_ofds[entry.target_ofd_id as usize];
                vfs.epoll_registry().restore_interest(
                    vfs,
                    thread,
                    ep_id,
                    entry.target_fd,
                    target_fh,
                    EpollEvent {
                        events: entry.events,
                        data: entry.user_data,
                    },
                    entry.disabled,
                )?;
            }
        }

        // 8. Rebuild FdTables, taking +1 external pin per installed FD slot.
        for tbl_snap in &self.fd_tables {
            let fd_table = FdTable::new(tbl_snap.nofile_limit);
            // Insert before populating so rollback closes any partially-installed FDs on error.
            guard
                .fd_tables
                .insert(tbl_snap.table_id, Arc::clone(&fd_table));
            for entry in &tbl_snap.entries {
                let fh = guard.restored_ofds[entry.ofd_id as usize];
                {
                    let pin = thread.pin();
                    if !vfs.file_table().try_pin_external(&pin, fh) {
                        return Err(VfsSnapshotError::Errno(Errno::EBADF));
                    }
                }
                let cloexec = (entry.fd_flags & FD_CLOEXEC) != 0;
                if let Err(e) = fd_table.install_at(entry.fd, fh, cloexec) {
                    vfs.file_table().unpin_and_release(
                        thread,
                        vfs.mounts(),
                        vfs.ops_registry(),
                        fh,
                    );
                    return Err(e.into());
                }
            }
        }

        // 9. Drop the temporary +1 builder pin on every restored OFD so pin counts equal exact FD refs.
        for fh in guard.restored_ofds.drain(..) {
            vfs.file_table()
                .unpin_and_release(thread, vfs.mounts(), vfs.ops_registry(), fh);
        }

        // 10. Restore FsContexts.
        if !self.fs_contexts.is_empty() {
            let rctx = guard
                .temp_root_ctx
                .ok_or(VfsSnapshotError::Errno(Errno::ENOENT))?;
            for ctx_snap in &self.fs_contexts {
                let root_p = vfs.lookup_path(
                    thread,
                    rctx,
                    ctx_snap.root_path.as_bytes(),
                    LookupFlags::FOLLOW_LAST_SYMLINK | LookupFlags::MUST_BE_DIR,
                )?;
                let cwd_p = match vfs.lookup_path(
                    thread,
                    rctx,
                    ctx_snap.cwd_path.as_bytes(),
                    LookupFlags::FOLLOW_LAST_SYMLINK | LookupFlags::MUST_BE_DIR,
                ) {
                    Ok(p) => p,
                    Err(e) => {
                        vfs.unpin_path(thread, root_p);
                        return Err(e.into());
                    }
                };
                let ctx_h = vfs.fs_contexts().create(
                    thread,
                    vfs.mounts(),
                    root_p,
                    cwd_p,
                    ctx_snap.umask,
                )?;
                if ctx_snap.ctty_pty_id != 0 {
                    let _ = vfs
                        .fs_contexts()
                        .set_controlling_tty(ctx_h, Some(ctx_snap.ctty_pty_id));
                }
                guard.fs_contexts.insert(ctx_snap.context_id, ctx_h);
            }
        }

        Ok(())
    }
}

fn ensure_mountpoint_dir(
    vfs: &Vfs,
    thread: &RegisteredThread,
    root_ctx: Handle<FsContext>,
    mountpoint: &str,
) -> Result<(), VfsSnapshotError> {
    if let Ok(p) = vfs.lookup_path(
        thread,
        root_ctx,
        mountpoint.as_bytes(),
        LookupFlags::FOLLOW_LAST_SYMLINK | LookupFlags::MUST_BE_DIR,
    ) {
        vfs.unpin_path(thread, p);
        return Ok(());
    }
    let mut cur = String::new();
    for comp in mountpoint.split('/').filter(|s| !s.is_empty()) {
        cur.push('/');
        cur.push_str(comp);
        match vfs.mkdir(thread, root_ctx, cur.as_bytes(), 0o755) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

#[allow(clippy::type_complexity)]
fn restore_mount_fs(
    vfs: &Vfs,
    thread: &RegisteredThread,
    mount_snap: &MountSnapshot,
) -> Result<
    (
        Arc<Filesystem>,
        HashMap<u64, (Handle<Dentry>, Handle<Inode>)>,
        Vec<PendingUnlink>,
        Vec<u64>,
    ),
    VfsSnapshotError,
> {
    let by_ino: HashMap<u64, &InodeSnapshot> =
        mount_snap.inodes.iter().map(|i| (i.ino, i)).collect();
    let root_snap = by_ino.get(&mount_snap.root_ino).ok_or_else(|| {
        VfsSnapshotError::Corrupt(format!("missing root inode {}", mount_snap.root_ino))
    })?;

    let mut buf_guard = BufferRollbackGuard::new(vfs, thread);

    let fs = match mount_snap.fs_kind {
        MountFsKind::TmpFs => {
            let cfg = TmpFsConfig {
                max_bytes: mount_snap.max_bytes,
                max_inodes: mount_snap.max_inodes,
                root_mode: root_snap.mode & S_ALLPERMS,
            };
            TmpFs::new(
                Arc::clone(vfs.quiescence()),
                thread,
                cfg,
                Arc::clone(vfs.mem_store()),
            )?
            .filesystem()
        }
        MountFsKind::MemFs => MemFs::new(
            Arc::clone(vfs.quiescence()),
            thread,
            Arc::clone(vfs.mem_store()),
        )?
        .filesystem(),
    };

    let mut ino_map: HashMap<u64, (Handle<Dentry>, Handle<Inode>)> =
        HashMap::with_capacity(mount_snap.inodes.len());
    ino_map.insert(mount_snap.root_ino, (fs.root_dentry(), fs.root_inode()));

    // Collect root child names so temporary names for unlinked inodes never collide.
    let mut root_names: HashSet<Vec<u8>> = HashSet::new();
    if let InodePayload::Directory { children } = &root_snap.payload {
        for c in children {
            root_names.insert(c.name.clone());
        }
    }

    // BFS over directory tree: create first link via create_entry, additional links via link_inode.
    let mut queue: VecDeque<u64> = VecDeque::new();
    queue.push_back(mount_snap.root_ino);

    while let Some(dir_ino) = queue.pop_front() {
        let dir_snap = by_ino[&dir_ino];
        let parent_dentry = ino_map[&dir_ino].0;
        let InodePayload::Directory { children } = &dir_snap.payload else {
            continue;
        };

        for child in children {
            if let Some(&(_, existing_inode)) = ino_map.get(&child.ino) {
                let _ = fs.link_inode(thread, parent_dentry, &child.name, existing_inode, false)?;
                continue;
            }
            let child_snap = by_ino[&child.ino];
            let (child_d, child_i) = create_restored_inode(
                vfs,
                thread,
                &fs,
                parent_dentry,
                &child.name,
                child_snap,
                &mut buf_guard.backend_ids,
            )?;
            ino_map.insert(child.ino, (child_d, child_i));
            if matches!(child_snap.payload, InodePayload::Directory { .. }) {
                queue.push_back(child.ino);
            }
        }
    }

    // Restore unlinked-but-open inodes at unique temporary root entries; removed after OFDs pin them.
    let mut pending_unlinks: Vec<PendingUnlink> = Vec::new();
    let mut orphan_seq: u64 = 0;
    for inode_snap in &mount_snap.inodes {
        if ino_map.contains_key(&inode_snap.ino) {
            continue;
        }
        let temp_name = loop {
            let cand = format!(".__rvfs_unlinked_{orphan_seq}").into_bytes();
            orphan_seq += 1;
            if root_names.insert(cand.clone()) {
                break cand;
            }
        };
        let (d, i) = create_restored_inode(
            vfs,
            thread,
            &fs,
            fs.root_dentry(),
            &temp_name,
            inode_snap,
            &mut buf_guard.backend_ids,
        )?;
        ino_map.insert(inode_snap.ino, (d, i));
        pending_unlinks.push(PendingUnlink {
            fs: Arc::clone(&fs),
            name: temp_name,
            is_dir: matches!(inode_snap.payload, InodePayload::Directory { .. }),
        });
    }

    // Restore exact mode/uid/gid/timestamps on every inode AFTER all child mutations.
    let mut max_ino = mount_snap.root_ino;
    for inode_snap in &mount_snap.inodes {
        max_ino = max_ino.max(inode_snap.ino);
        if let Some(&(_, inode_h)) = ino_map.get(&inode_snap.ino) {
            fs.update_inode_meta(inode_h, |m| {
                m.mode = (m.mode & S_IFMT) | (inode_snap.mode & S_ALLPERMS);
                m.uid = inode_snap.uid;
                m.gid = inode_snap.gid;
                m.atime_ns = inode_snap.atime_ns;
                m.mtime_ns = inode_snap.mtime_ns;
                m.ctime_ns = inode_snap.ctime_ns;
            })?;
        }
    }
    fs.advance_next_ino_past(max_ino);

    let backend_ids = buf_guard.disarm_into_ids();
    Ok((fs, ino_map, pending_unlinks, backend_ids))
}

fn create_restored_inode(
    vfs: &Vfs,
    thread: &RegisteredThread,
    fs: &Filesystem,
    parent: Handle<Dentry>,
    name: &[u8],
    snap: &InodeSnapshot,
    allocated_buffers: &mut Vec<u64>,
) -> Result<(Handle<Dentry>, Handle<Inode>), VfsSnapshotError> {
    let perms = snap.mode & S_ALLPERMS;
    match &snap.payload {
        InodePayload::Directory { .. } => {
            let mut spec = CreateInodeSpec::directory(perms);
            spec.explicit_ino = Some(snap.ino);
            Ok(fs.create_entry(thread, parent, name, &spec, false)?)
        }
        InodePayload::Regular { data, paged } => {
            let len_i64 = i64::try_from(data.len()).map_err(|_| Errno::EFBIG)?;
            fs.adjust_bytes(len_i64)?;
            let backend_id = vfs.mem_store().alloc_buffer();
            let mut spec = CreateInodeSpec::regular(perms, backend_id);
            spec.size = data.len() as u64;
            spec.explicit_ino = Some(snap.ino);
            let res = vfs
                .mem_store()
                .write_initial(backend_id, data)
                .and_then(|()| fs.create_entry(thread, parent, name, &spec, false));
            let (d, i) = match res {
                Ok(pair) => pair,
                Err(e) => {
                    let _ = vfs.mem_store().remove_buffer(thread, backend_id);
                    let _ = fs.adjust_bytes(-len_i64);
                    return Err(e.into());
                }
            };
            allocated_buffers.push(backend_id);
            if *paged && vfs.mem_store().has_content_host() {
                let _ = vfs.mem_store().file_content(thread, backend_id, fs, i)?;
            }
            Ok((d, i))
        }
        InodePayload::Symlink { target } => {
            let mut spec = CreateInodeSpec::symlink(target.clone());
            spec.explicit_ino = Some(snap.ino);
            Ok(fs.create_entry(thread, parent, name, &spec, false)?)
        }
        InodePayload::Fifo | InodePayload::Special => {
            let mut spec = CreateInodeSpec::special(snap.mode, snap.rdev);
            spec.explicit_ino = Some(snap.ino);
            Ok(fs.create_entry(thread, parent, name, &spec, false)?)
        }
    }
}
