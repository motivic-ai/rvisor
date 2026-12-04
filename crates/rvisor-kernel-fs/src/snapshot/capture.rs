use super::{
    DirChildSnapshot, EpollInterestEntry, EpollSnapshot, EventFdSnapshot, FdEntrySnapshot,
    FdTableSnapshot, FsContextSnapshot, InodePayload, InodeSnapshot, MAX_OPAQUE_FILE_DATA_LEN,
    MountFsKind, MountSnapshot, OpenFileSnapshot, OpenFileTarget, PipeSnapshot,
    PtySignalEventSnapshot, PtySlaveOrigin, PtySlaveRecordSnapshot, PtySnapshot, VfsSnapshot,
    VfsSnapshotError,
};
use crate::abi::{FD_CLOEXEC, OpenFlags, S_ALLPERMS, is_dir, is_fifo, is_reg, is_symlink};
use crate::devfs::{
    CHAR_DEV_FULL, CHAR_DEV_NULL, CHAR_DEV_RANDOM, CHAR_DEV_TTY, CHAR_DEV_URANDOM, CHAR_DEV_ZERO,
};
use crate::fd_table::FdTable;
use crate::fs::Filesystem;
use crate::ops::FileKind;
use crate::pty::CapturedSlaveRecord;
use crate::vfs::Vfs;
use crate::walk::LookupFlags;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Dentry, FileDescription, FsContext, Inode, Mount};
use rvisor_kernel_table::{Handle, RegisteredThread, held_lock_count};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------

impl VfsSnapshot {
    /// Capture all mutable `TmpFs`/`MemFs` mounts, the supplied `fs_contexts`, and
    /// `fd_tables` (deduplicating shared `OpenFileDescription`s and capturing all
    /// referenced pipes, `EventFd`s, and `Epoll` instances).
    ///
    /// Must be invoked with zero VFS locks held (`held_lock_count() == 0`).
    pub fn capture(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_contexts: &[(u32, Handle<FsContext>)],
        fd_tables: &[(u32, &FdTable)],
    ) -> Result<Self, VfsSnapshotError> {
        Self::capture_filtered(vfs, thread, fs_contexts, fd_tables, |_, _, _| false)
    }

    /// Like [`Self::capture`], but skips any `(table_id, fd, file_handle)` for
    /// which `skip_fd` returns `true` (for example warden-managed console FDs or
    /// `/run/rvisor/*` guestfs FDs that are serialized by a companion state blob).
    pub fn capture_filtered(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_contexts: &[(u32, Handle<FsContext>)],
        fd_tables: &[(u32, &FdTable)],
        skip_fd: impl FnMut(u32, u32, Handle<FileDescription>) -> bool,
    ) -> Result<Self, VfsSnapshotError> {
        Self::capture_with_image_root(vfs, thread, fs_contexts, fd_tables, false, skip_fd)
    }

    /// Capture linked descriptors on an ExtentFs root when the caller also
    /// persists that root's contents. Other external mount types fail closed.
    pub fn capture_with_image_root(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_contexts: &[(u32, Handle<FsContext>)],
        fd_tables: &[(u32, &FdTable)],
        image_root: bool,
        skip_fd: impl FnMut(u32, u32, Handle<FileDescription>) -> bool,
    ) -> Result<Self, VfsSnapshotError> {
        Self::capture_with_options(
            vfs,
            thread,
            fs_contexts,
            fd_tables,
            image_root,
            &[],
            skip_fd,
        )
    }

    /// Capture VFS state with optional ExtentFs image root support and a list of
    /// live PTY ids whose master end is owned outside guest `fd_tables` (such as
    /// the warden's `--tty` console pty).
    pub fn capture_with_options(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_contexts: &[(u32, Handle<FsContext>)],
        fd_tables: &[(u32, &FdTable)],
        image_root: bool,
        external_master_ptys: &[u64],
        mut skip_fd: impl FnMut(u32, u32, Handle<FileDescription>) -> bool,
    ) -> Result<Self, VfsSnapshotError> {
        assert_eq!(
            held_lock_count(),
            0,
            "VfsSnapshot::capture must be called with zero kernel locks held"
        );

        // 1. Discover and sort mutable `TmpFs` / `MemFs` mounts deterministically.
        let mut live_mounts = vfs.mounts().list_mounts(thread);
        live_mounts.retain(|m| m.fs_type == "tmpfs" || m.fs_type == "memfs");
        live_mounts.sort_by(|a, b| {
            let ka = (
                a.mountpoint != "/",
                a.mountpoint.bytes().filter(|&c| c == b'/').count(),
                a.mountpoint.as_str(),
            );
            let kb = (
                b.mountpoint != "/",
                b.mountpoint.bytes().filter(|&c| c == b'/').count(),
                b.mountpoint.as_str(),
            );
            ka.cmp(&kb)
        });

        let mut mount_handle_to_idx: HashMap<Handle<Mount>, u32> = HashMap::new();
        let mut fs_id_to_mount_idx: HashMap<u64, u32> = HashMap::new();
        let mut mount_filesystems: Vec<Arc<Filesystem>> = Vec::with_capacity(live_mounts.len());
        let mut mount_inodes: Vec<BTreeMap<u64, InodeSnapshot>> =
            Vec::with_capacity(live_mounts.len());
        struct MountHeader {
            mountpoint: String,
            fs_kind: MountFsKind,
            mount_flags: u32,
            max_bytes: Option<u64>,
            max_inodes: Option<u64>,
            root_ino: u64,
        }
        let mut mount_headers: Vec<MountHeader> = Vec::with_capacity(live_mounts.len());

        for info in &live_mounts {
            let Some(fs) = vfs.mounts().get_fs_for_thread(thread, info.mount) else {
                continue;
            };
            let idx_u32 = mount_filesystems.len() as u32;
            let fs_kind = if info.fs_type == "tmpfs" {
                MountFsKind::TmpFs
            } else {
                MountFsKind::MemFs
            };
            let (max_bytes, max_inodes) = fs.tmpfs_limits().unwrap_or((None, None));
            let root_ino = fs.read_inode_meta(fs.root_inode())?.ino;
            let captured_map = capture_fs_tree(vfs, thread, &fs)?;

            mount_handle_to_idx.insert(info.mount, idx_u32);
            fs_id_to_mount_idx.insert(fs.id().raw(), idx_u32);
            mount_filesystems.push(fs);
            mount_inodes.push(captured_map);
            mount_headers.push(MountHeader {
                mountpoint: info.mountpoint.clone(),
                fs_kind,
                mount_flags: info.flags.bits(),
                max_bytes,
                max_inodes,
                root_ino,
            });
        }

        // 2. Capture FsContexts in deterministic `context_id` order.
        let mut sorted_ctxs: Vec<(u32, Handle<FsContext>)> = fs_contexts.to_vec();
        sorted_ctxs.sort_by_key(|(id, _)| *id);
        let mut captured_ctxs = Vec::with_capacity(sorted_ctxs.len());
        let mut seen_ctx_ids = HashSet::new();
        for (ctx_id, ctx_h) in sorted_ctxs {
            if !seen_ctx_ids.insert(ctx_id) {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "duplicate FsContext id {ctx_id}"
                )));
            }
            let st = vfs.fs_contexts().snapshot(ctx_h)?;
            let root_path = vfs
                .mounts()
                .resolve_dentry_path(thread, st.root_mount, st.root_dentry)
                .ok_or(VfsSnapshotError::Errno(Errno::ENOENT))?;
            let cwd_path = vfs
                .mounts()
                .resolve_dentry_path(thread, st.cwd_mount, st.cwd_dentry)
                .ok_or(VfsSnapshotError::Errno(Errno::ENOENT))?;
            captured_ctxs.push(FsContextSnapshot {
                context_id: ctx_id,
                cwd_path,
                root_path,
                umask: st.umask,
                ctty_pty_id: st.ctty_pty_id,
            });
        }

        // 2b. Snapshot all live PTYs from `PtyRegistry` in deterministic `id` order.
        let (pty_next_id, mut captured_ptys) = vfs.pty_registry().snapshot_all(thread);
        let mut pty_id_to_idx: HashMap<u64, u32> = HashMap::with_capacity(captured_ptys.len());
        for (i, p) in captured_ptys.iter().enumerate() {
            pty_id_to_idx.insert(p.id, i as u32);
        }
        let mut pty_master_ofds = vec![0u32; captured_ptys.len()];
        let mut pty_slave_ofds = vec![0u32; captured_ptys.len()];

        // 3. Capture FdTables + deduplicated OpenFileDescriptions + IPC objects.
        let mut sorted_tables: Vec<(u32, &FdTable)> = fd_tables.to_vec();
        sorted_tables.sort_by_key(|(id, _)| *id);

        let mut ofd_handle_to_id: HashMap<Handle<FileDescription>, u32> = HashMap::new();
        let mut pipe_id_to_idx: HashMap<u64, u32> = HashMap::new();
        let mut efd_id_to_idx: HashMap<u64, u32> = HashMap::new();
        let mut epoll_id_to_idx: HashMap<u64, u32> = HashMap::new();

        let mut pipes: Vec<PipeSnapshot> = Vec::new();
        let mut eventfds: Vec<EventFdSnapshot> = Vec::new();
        let mut captured_epolls: Vec<u64> = Vec::new();
        let mut open_files: Vec<OpenFileSnapshot> = Vec::new();
        let mut captured_fd_tables: Vec<FdTableSnapshot> = Vec::with_capacity(sorted_tables.len());
        let mut seen_table_ids = HashSet::new();

        for (table_id, fd_table) in sorted_tables {
            if !seen_table_ids.insert(table_id) {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "duplicate FdTable id {table_id}"
                )));
            }
            let nofile_limit = fd_table.nofile_limit();
            let open_fds = fd_table.list_open_fds();
            let mut entries = Vec::with_capacity(open_fds.len());

            for (fd, fh) in open_fds {
                if skip_fd(table_id, fd, fh) {
                    continue;
                }
                let fd_flags = fd_table.get_fd_flags(fd).unwrap_or(0) & FD_CLOEXEC;
                let ofd_id = if let Some(&existing) = ofd_handle_to_id.get(&fh) {
                    existing
                } else {
                    let (meta, status_flags, offset, inflight_count) = {
                        let pin = thread.pin();
                        let meta = vfs
                            .file_table()
                            .meta_lockfree(&pin, fh)
                            .ok_or(VfsSnapshotError::Errno(Errno::EBADF))?;
                        let status_flags = vfs
                            .file_table()
                            .status_flags(&pin, fh)
                            .ok_or(VfsSnapshotError::Errno(Errno::EBADF))?;
                        let offset = vfs
                            .file_table()
                            .offset(&pin, fh)
                            .ok_or(VfsSnapshotError::Errno(Errno::EBADF))?;
                        let counts = vfs
                            .file_table()
                            .pin_counts(&pin, fh)
                            .ok_or(VfsSnapshotError::Errno(Errno::EBADF))?;
                        (meta, status_flags, offset, counts.inflight_count)
                    };

                    let kind = FileKind::from_raw(meta.kind);
                    if inflight_count != 0 {
                        return Err(VfsSnapshotError::UnsupportedFileKind {
                            kind,
                            fd: Some(fd),
                            detail: "open file description is in flight via SCM_RIGHTS".to_owned(),
                        });
                    }
                    let target = match kind {
                        FileKind::EXTENT_FILE | FileKind::DIRECTORY | FileKind::SYMLINK
                            if image_root && meta.mount == vfs.mounts().root_mount() =>
                        {
                            let fs = vfs
                                .mounts()
                                .get_fs_for_thread(thread, meta.mount)
                                .filter(|fs| fs.fs_type() == "extentfs")
                                .ok_or(VfsSnapshotError::Errno(Errno::ENOENT))?;
                            let components = fs.dentry_path_components(thread, meta.dentry)?;
                            let mut path = vec![b'/'];
                            for (i, component) in components.iter().rev().enumerate() {
                                if i != 0 {
                                    path.push(b'/');
                                }
                                path.extend(component);
                            }
                            let ctx = vfs.create_root_fs_context(thread, 0)?;
                            let found = vfs.lookup_path(thread, ctx, &path, LookupFlags::EMPTY);
                            vfs.unpin_fs_context(thread, ctx);
                            let linked = found.is_ok_and(|p| {
                                let same = p.mount == meta.mount && p.inode == meta.inode;
                                vfs.unpin_path(thread, p);
                                same
                            });
                            if !linked {
                                return Err(VfsSnapshotError::UnsupportedFileKind {
                                    kind,
                                    fd: Some(fd),
                                    detail: "image inode no longer reachable at its open path"
                                        .into(),
                                });
                            }
                            OpenFileTarget::ImagePath {
                                path,
                                file_kind: meta.kind,
                            }
                        }
                        FileKind::REGULAR | FileKind::DIRECTORY | FileKind::SYMLINK => {
                            let Some(&mount_idx) = mount_handle_to_idx.get(&meta.mount) else {
                                return Err(VfsSnapshotError::UnsupportedFileKind {
                                    kind,
                                    fd: Some(fd),
                                    detail: "open file is not on a captured TmpFs/MemFs mount"
                                        .to_owned(),
                                });
                            };
                            let fs = &mount_filesystems[mount_idx as usize];
                            let ino_meta = fs.read_inode_meta(meta.inode)?;
                            // If unlinked-but-open, the inode wasn't reached by the directory walk;
                            // capture it now so restore recreates and unlinks it with nlink == 0.
                            if let std::collections::btree_map::Entry::Vacant(e) =
                                mount_inodes[mount_idx as usize].entry(ino_meta.ino)
                            {
                                let snap =
                                    capture_single_inode(vfs, thread, fs, meta.inode, ino_meta)?;
                                e.insert(snap);
                            }
                            OpenFileTarget::MountInode {
                                mount_idx,
                                ino: ino_meta.ino,
                                file_kind: meta.kind,
                            }
                        }
                        FileKind::CHAR_DEV => {
                            if !is_supported_char_dev(meta.backend_id) {
                                return Err(VfsSnapshotError::UnsupportedFileKind {
                                    kind,
                                    fd: Some(fd),
                                    detail: format!(
                                        "unsupported character device tag {}",
                                        meta.backend_id
                                    ),
                                });
                            }
                            let path = if meta.mount.is_valid() && meta.dentry.is_valid() {
                                vfs.mounts()
                                    .resolve_dentry_path(thread, meta.mount, meta.dentry)
                                    .unwrap_or_default()
                            } else {
                                String::new()
                            };
                            OpenFileTarget::CharDev {
                                path,
                                char_dev_tag: meta.backend_id,
                            }
                        }
                        FileKind::PIPE => {
                            let pipe_idx = if let Some(&idx) = pipe_id_to_idx.get(&meta.backend_id)
                            {
                                idx
                            } else {
                                let pstate = vfs
                                    .pipe_store()
                                    .snapshot_pipe(meta.backend_id)
                                    .ok_or(VfsSnapshotError::Errno(Errno::EBADF))?;
                                let fifo_target = match pstate.fifo_key {
                                    None => None,
                                    Some((fs_id, ino)) => {
                                        let Some(&m_idx) = fs_id_to_mount_idx.get(&fs_id) else {
                                            return Err(VfsSnapshotError::UnsupportedFileKind {
                                                kind,
                                                fd: Some(fd),
                                                detail:
                                                    "open FIFO is not on a captured TmpFs/MemFs mount"
                                                        .to_owned(),
                                            });
                                        };
                                        // Ensure unlinked-but-open FIFO inode is also captured.
                                        if !mount_inodes[m_idx as usize].contains_key(&ino)
                                            && meta.inode.is_valid()
                                        {
                                            let fs = &mount_filesystems[m_idx as usize];
                                            let ino_meta = fs.read_inode_meta(meta.inode)?;
                                            let snap = capture_single_inode(
                                                vfs, thread, fs, meta.inode, ino_meta,
                                            )?;
                                            mount_inodes[m_idx as usize].insert(ino, snap);
                                        }
                                        Some((m_idx, ino))
                                    }
                                };
                                let idx = pipes.len() as u32;
                                pipes.push(PipeSnapshot {
                                    capacity: u32::try_from(pstate.capacity).map_err(|_| {
                                        VfsSnapshotError::Corrupt(
                                            "pipe capacity overflows u32".to_owned(),
                                        )
                                    })?,
                                    data: pstate.data,
                                    fifo_target,
                                    r_counter: pstate.r_counter,
                                    w_counter: pstate.w_counter,
                                });
                                pipe_id_to_idx.insert(meta.backend_id, idx);
                                idx
                            };
                            let fifo_mount_inode = if meta.mount.is_valid()
                                && meta.inode.is_valid()
                                && let Some(&m_idx) = mount_handle_to_idx.get(&meta.mount)
                            {
                                let fs = &mount_filesystems[m_idx as usize];
                                let ino_meta = fs.read_inode_meta(meta.inode)?;
                                if let std::collections::btree_map::Entry::Vacant(e) =
                                    mount_inodes[m_idx as usize].entry(ino_meta.ino)
                                {
                                    let snap = capture_single_inode(
                                        vfs, thread, fs, meta.inode, ino_meta,
                                    )?;
                                    e.insert(snap);
                                }
                                Some((m_idx, ino_meta.ino))
                            } else {
                                None
                            };
                            OpenFileTarget::Pipe {
                                pipe_idx,
                                backend_aux: meta.backend_aux,
                                fifo_mount_inode,
                            }
                        }
                        FileKind::EVENTFD => {
                            let eventfd_idx =
                                if let Some(&idx) = efd_id_to_idx.get(&meta.backend_id) {
                                    idx
                                } else {
                                    let (counter, semaphore) = vfs
                                        .eventfd_store()
                                        .snapshot_eventfd(meta.backend_id)
                                        .ok_or(VfsSnapshotError::Errno(Errno::EBADF))?;
                                    let idx = eventfds.len() as u32;
                                    eventfds.push(EventFdSnapshot { counter, semaphore });
                                    efd_id_to_idx.insert(meta.backend_id, idx);
                                    idx
                                };
                            OpenFileTarget::EventFd { eventfd_idx }
                        }
                        FileKind::EPOLL => {
                            let epoll_idx =
                                if let Some(&idx) = epoll_id_to_idx.get(&meta.backend_id) {
                                    idx
                                } else {
                                    let idx = captured_epolls.len() as u32;
                                    captured_epolls.push(meta.backend_id);
                                    epoll_id_to_idx.insert(meta.backend_id, idx);
                                    idx
                                };
                            OpenFileTarget::Epoll { epoll_idx }
                        }
                        FileKind::PTY_MASTER => {
                            if status_flags.contains(OpenFlags::PATH) {
                                return Err(VfsSnapshotError::UnsupportedFileKind {
                                    kind,
                                    fd: Some(fd),
                                    detail: "O_PATH PTY master descriptor is not supported"
                                        .to_owned(),
                                });
                            }
                            let Some(&pty_idx) = pty_id_to_idx.get(&meta.backend_id) else {
                                return Err(VfsSnapshotError::UnsupportedFileKind {
                                    kind,
                                    fd: Some(fd),
                                    detail: format!(
                                        "PTY master references missing pty_id {}",
                                        meta.backend_id
                                    ),
                                });
                            };
                            pty_master_ofds[pty_idx as usize] =
                                pty_master_ofds[pty_idx as usize].saturating_add(1);
                            OpenFileTarget::PtyMaster { pty_idx }
                        }
                        FileKind::PTY_SLAVE => {
                            if status_flags.contains(OpenFlags::PATH) {
                                return Err(VfsSnapshotError::UnsupportedFileKind {
                                    kind,
                                    fd: Some(fd),
                                    detail: "O_PATH PTY slave descriptor is not supported"
                                        .to_owned(),
                                });
                            }
                            let Some(&pty_idx) = pty_id_to_idx.get(&meta.backend_id) else {
                                return Err(VfsSnapshotError::UnsupportedFileKind {
                                    kind,
                                    fd: Some(fd),
                                    detail: format!(
                                        "PTY slave references missing pty_id {}",
                                        meta.backend_id
                                    ),
                                });
                            };
                            let origin = if !meta.mount.is_valid() || !meta.inode.is_valid() {
                                PtySlaveOrigin::Peer
                            } else if let Some(fs) =
                                vfs.mounts().get_fs_for_thread(thread, meta.mount)
                                && let Ok(ino_meta) = fs.read_inode_meta(meta.inode)
                            {
                                if ino_meta.file_kind == FileKind::CHAR_DEV.raw()
                                    && ino_meta.backend_id == CHAR_DEV_TTY
                                {
                                    PtySlaveOrigin::DevTty
                                } else {
                                    // Preserve chmod/chown from an unlinked `/dev/pts/<n>` inode.
                                    if captured_ptys[pty_idx as usize].pts_unpublished
                                        && let Ok(st) = fs.stat_inode(meta.inode)
                                    {
                                        captured_ptys[pty_idx as usize].pts_mode =
                                            st.mode & S_ALLPERMS;
                                        captured_ptys[pty_idx as usize].pts_uid = st.uid;
                                        captured_ptys[pty_idx as usize].pts_gid = st.gid;
                                    }
                                    PtySlaveOrigin::PtsNode
                                }
                            } else {
                                PtySlaveOrigin::PtsNode
                            };
                            pty_slave_ofds[pty_idx as usize] =
                                pty_slave_ofds[pty_idx as usize].saturating_add(1);
                            OpenFileTarget::PtySlave { pty_idx, origin }
                        }
                        other => {
                            if status_flags.contains(OpenFlags::PATH) {
                                return Err(VfsSnapshotError::UnsupportedFileKind {
                                    kind: other,
                                    fd: Some(fd),
                                    detail: format!(
                                        "O_PATH descriptor for file kind {:?} is not supported",
                                        other
                                    ),
                                });
                            }
                            let Some(ops) = vfs.ops_registry().get(other) else {
                                return Err(VfsSnapshotError::UnsupportedFileKind {
                                    kind: other,
                                    fd: Some(fd),
                                    detail: format!("unsupported file kind {:?}", other),
                                });
                            };
                            let data = ops
                                .snapshot_capture(meta.backend_id, meta.backend_aux)
                                .map_err(|detail| VfsSnapshotError::UnsupportedFileKind {
                                    kind: other,
                                    fd: Some(fd),
                                    detail,
                                })?;
                            if data.is_empty() || data.len() > MAX_OPAQUE_FILE_DATA_LEN {
                                return Err(VfsSnapshotError::Corrupt(format!(
                                    "captured file kind {} state length {} out of bounds",
                                    other.raw(),
                                    data.len()
                                )));
                            }
                            OpenFileTarget::Opaque {
                                file_kind: other.raw(),
                                data,
                            }
                        }
                    };

                    let new_ofd_id = open_files.len() as u32;
                    open_files.push(OpenFileSnapshot {
                        status_flags: status_flags.bits(),
                        offset,
                        target,
                    });
                    ofd_handle_to_id.insert(fh, new_ofd_id);
                    new_ofd_id
                };

                entries.push(FdEntrySnapshot {
                    fd,
                    ofd_id,
                    fd_flags,
                });
            }

            captured_fd_tables.push(FdTableSnapshot {
                table_id,
                nofile_limit,
                entries,
            });
        }

        // 4. Snapshot Epoll interests after all OFDs have been assigned IDs.
        let mut epolls = Vec::with_capacity(captured_epolls.len());
        for ep_id in captured_epolls {
            let raw_interests = vfs
                .epoll_registry()
                .snapshot_interests(ep_id)
                .ok_or(VfsSnapshotError::Errno(Errno::EBADF))?;
            let mut interests = Vec::with_capacity(raw_interests.len());
            for it in raw_interests {
                let Some(&target_ofd_id) = ofd_handle_to_id.get(&it.file) else {
                    return Err(VfsSnapshotError::UnsupportedFileKind {
                        kind: FileKind::EPOLL,
                        fd: Some(it.fd),
                        detail: "epoll interest target is not open in any captured FdTable"
                            .to_owned(),
                    });
                };
                interests.push(EpollInterestEntry {
                    target_fd: it.fd,
                    target_ofd_id,
                    events: it.events,
                    user_data: it.data,
                    disabled: it.disabled,
                });
            }
            epolls.push(EpollSnapshot { interests });
        }

        // 4b. Verify every live PTY's master/slave ownership is fully accounted for.
        let mut ptys = Vec::with_capacity(captured_ptys.len());
        for (i, p) in captured_ptys.into_iter().enumerate() {
            let is_external = external_master_ptys.contains(&p.id);
            let master_count = pty_master_ofds[i];
            let slave_count = pty_slave_ofds[i];
            if p.master_open {
                let expected_master = u32::from(!is_external);
                if master_count != expected_master {
                    return Err(VfsSnapshotError::UnsupportedFileKind {
                        kind: FileKind::PTY_MASTER,
                        fd: None,
                        detail: format!(
                            "live PTY {} (/dev/pts/{}) has uncaptured or duplicate master descriptor (captured {master_count}, expected {expected_master})",
                            p.id, p.index
                        ),
                    });
                }
            } else if master_count != 0 {
                return Err(VfsSnapshotError::UnsupportedFileKind {
                    kind: FileKind::PTY_MASTER,
                    fd: None,
                    detail: format!(
                        "closed PTY {} (/dev/pts/{}) still referenced by {master_count} master descriptor(s)",
                        p.id, p.index
                    ),
                });
            }
            if slave_count != p.slave_open_count {
                return Err(VfsSnapshotError::UnsupportedFileKind {
                    kind: FileKind::PTY_SLAVE,
                    fd: None,
                    detail: format!(
                        "live PTY {} (/dev/pts/{}) has uncaptured slave descriptors (captured {slave_count}, live {})",
                        p.id, p.index, p.slave_open_count
                    ),
                });
            }
            ptys.push(PtySnapshot {
                id: p.id,
                index: p.index,
                locked: p.locked,
                master_open: p.master_open,
                hung_up: p.hung_up,
                pts_unpublished: p.pts_unpublished,
                slave_ever_opened: p.slave_ever_opened,
                session: p.session,
                fg_pgrp: p.fg_pgrp,
                packet_mode: p.packet_mode,
                pkt_status: p.pkt_status,
                pts_mode: p.pts_mode & S_ALLPERMS,
                pts_uid: p.pts_uid,
                pts_gid: p.pts_gid,
                termios: p.termios.to_linux_bytes(),
                winsize: p.winsize.to_linux_bytes(),
                out_col: p.out_col as u64,
                canon_line: p.canon_line,
                slave_ready: p
                    .slave_ready
                    .into_iter()
                    .map(|rec| match rec {
                        CapturedSlaveRecord::Line(v) => PtySlaveRecordSnapshot::Line(v),
                        CapturedSlaveRecord::Raw(v) => PtySlaveRecordSnapshot::Raw(v),
                        CapturedSlaveRecord::Eof => PtySlaveRecordSnapshot::Eof,
                    })
                    .collect(),
                master_read_buf: p.master_read_buf,
                pending_signals: p
                    .pending_signals
                    .into_iter()
                    .map(|ev| PtySignalEventSnapshot {
                        pty_index: ev.pty_index,
                        pgrp: ev.pgrp,
                        signo: ev.signo,
                    })
                    .collect(),
            });
        }

        // 5. Finalize sorted mount snapshots.
        let mut mounts = Vec::with_capacity(mount_headers.len());
        for (hdr, ino_map) in mount_headers.into_iter().zip(mount_inodes) {
            mounts.push(MountSnapshot {
                mountpoint: hdr.mountpoint,
                fs_kind: hdr.fs_kind,
                mount_flags: hdr.mount_flags,
                max_bytes: hdr.max_bytes,
                max_inodes: hdr.max_inodes,
                root_ino: hdr.root_ino,
                inodes: ino_map.into_values().collect(),
            });
        }

        // 6. Record device numbers for all live mounts so `st_dev` survives restore.
        let mut mount_devs: Vec<(String, u64)> = vfs
            .mounts()
            .list_mounts(thread)
            .into_iter()
            .filter(|m| m.dev != 0)
            .map(|m| (m.mountpoint, m.dev))
            .collect();
        mount_devs.sort();

        Ok(Self {
            mounts,
            fs_contexts: captured_ctxs,
            pipes,
            eventfds,
            epolls,
            pty_next_id,
            ptys,
            open_files,
            fd_tables: captured_fd_tables,
            mount_devs,
        })
    }
}

pub(super) fn is_supported_char_dev(tag: u64) -> bool {
    matches!(
        tag,
        CHAR_DEV_NULL | CHAR_DEV_ZERO | CHAR_DEV_FULL | CHAR_DEV_RANDOM | CHAR_DEV_URANDOM
    )
}

fn capture_fs_tree(
    vfs: &Vfs,
    thread: &RegisteredThread,
    fs: &Filesystem,
) -> Result<BTreeMap<u64, InodeSnapshot>, VfsSnapshotError> {
    let mut inodes: BTreeMap<u64, InodeSnapshot> = BTreeMap::new();
    let mut dir_queue: VecDeque<(Handle<Dentry>, u64)> = VecDeque::new();

    let root_d = fs.root_dentry();
    let root_i = fs.root_inode();
    let root_meta = fs.read_inode_meta(root_i)?;
    inodes.insert(
        root_meta.ino,
        InodeSnapshot {
            ino: root_meta.ino,
            mode: root_meta.mode,
            uid: root_meta.uid,
            gid: root_meta.gid,
            rdev: root_meta.rdev,
            atime_ns: root_meta.atime_ns,
            mtime_ns: root_meta.mtime_ns,
            ctime_ns: root_meta.ctime_ns,
            payload: InodePayload::Directory {
                children: Vec::new(),
            },
        },
    );
    dir_queue.push_back((root_d, root_meta.ino));

    while let Some((dir_dentry, dir_ino)) = dir_queue.pop_front() {
        let mut raw_children = fs.list_children_dentries(thread, dir_dentry)?;
        raw_children.sort_by(|a, b| a.0.cmp(&b.0));

        let mut dir_children = Vec::with_capacity(raw_children.len());
        for (name, child_dentry, child_inode) in raw_children {
            let meta = fs.read_inode_meta(child_inode)?;
            dir_children.push(DirChildSnapshot {
                name,
                ino: meta.ino,
            });
            if let std::collections::btree_map::Entry::Vacant(e) = inodes.entry(meta.ino) {
                let snap = capture_single_inode(vfs, thread, fs, child_inode, meta)?;
                let is_directory = matches!(snap.payload, InodePayload::Directory { .. });
                e.insert(snap);
                if is_directory {
                    dir_queue.push_back((child_dentry, meta.ino));
                }
            }
        }

        if let Some(dir_snap) = inodes.get_mut(&dir_ino)
            && let InodePayload::Directory { children } = &mut dir_snap.payload
        {
            *children = dir_children;
        }
    }

    Ok(inodes)
}

fn capture_single_inode(
    vfs: &Vfs,
    thread: &RegisteredThread,
    fs: &Filesystem,
    inode: Handle<Inode>,
    meta: crate::fs::InodeMeta,
) -> Result<InodeSnapshot, VfsSnapshotError> {
    let payload = if is_dir(meta.mode) {
        InodePayload::Directory {
            children: Vec::new(),
        }
    } else if is_reg(meta.mode) {
        let (data, paged) = vfs.mem_store().snapshot_file_bytes(meta.backend_id)?;
        InodePayload::Regular { data, paged }
    } else if is_symlink(meta.mode) {
        let target = fs.readlink_inode(thread, inode)?;
        InodePayload::Symlink { target }
    } else if is_fifo(meta.mode) {
        InodePayload::Fifo
    } else {
        InodePayload::Special
    };

    Ok(InodeSnapshot {
        ino: meta.ino,
        mode: meta.mode,
        uid: meta.uid,
        gid: meta.gid,
        rdev: meta.rdev,
        atime_ns: meta.atime_ns,
        mtime_ns: meta.mtime_ns,
        ctime_ns: meta.ctime_ns,
        payload,
    })
}
