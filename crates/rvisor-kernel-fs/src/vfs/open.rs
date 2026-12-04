use super::{Vfs, child_mode, root_exists};
use crate::abi::{
    MAXSYMLINKS, O_ACCMODE, O_APPEND, O_NONBLOCK, O_RDONLY, O_WRONLY, OpenFlags, is_blk, is_chr,
    is_dir, is_fifo, is_reg, is_sock, is_symlink,
};
use crate::devfs::{CHAR_DEV_PTMX, CHAR_DEV_TTY, char_dev_for_rdev};
use crate::fd_table::FdTable;
use crate::file::{FileDescSpec, PinnedFile};
use crate::fs::{BackingSetattr, CreateInodeSpec, MagicLink};
use crate::mount::PinnedPath;
use crate::ops::FileKind;
use crate::perm::{DacCred, MAY_EXEC, MAY_READ, MAY_WRITE};
use crate::pipe::{PIPE_END_BOTH, PIPE_END_READ, PIPE_END_WRITE};
use crate::walk::{LookupFlags, lookup_parent_with_cred};
use crate::watch::FsWatchEventKind;
use core::sync::atomic::Ordering;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::host;
use rvisor_kernel_core::kind::{FileDescription, FsContext, Task};
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread};

enum OpenTarget {
    Path(PinnedPath, FileDescSpec, u64, Option<u64>),
    Reopened(PinnedFile),
}

impl Vfs {
    // -----------------------------------------------------------------------
    // Opening files & anonymous FileDescriptions (sockets / pipes / eventfd)
    // -----------------------------------------------------------------------

    /// Open `path` and install the new [`FileDescription`] into `fd_table`.
    pub fn open(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        fd_table: &FdTable,
        path: &[u8],
        flags: OpenFlags,
        mode_perms: u32,
    ) -> Result<u32, Errno> {
        let file = self.open_file_description(thread, fs_ctx, path, flags, mode_perms)?;
        let cloexec = flags.contains(OpenFlags::CLOEXEC);
        match fd_table.alloc_fd(file.handle(), cloexec) {
            Ok(fd) => Ok(fd),
            Err(e) => {
                self.unpin_file(thread, file);
                Err(e)
            }
        }
    }

    /// `open` of a magic link to a file without a path (`/proc/self/fd/<n>` of a pipe,
    /// socket or anonymous inode). Sockets and anonymous inodes cannot be reopened (`ENXIO`).
    /// A pipe gets a new description of the end the access mode asks for; a custom kind
    /// (the warden console) goes through its [`FileOps::on_open`].
    fn reopen_pathless(
        &self,
        thread: &RegisteredThread,
        file: Handle<FileDescription>,
        flags: OpenFlags,
    ) -> Result<PinnedFile, Errno> {
        let meta = {
            let pin = thread.pin();
            self.files.meta_lockfree(&pin, file).ok_or(Errno::ENOENT)?
        };
        let kind = FileKind(meta.kind);
        let status = OpenFlags::from_bits(flags.bits() & (O_ACCMODE | O_NONBLOCK | O_APPEND));
        if kind == FileKind::PIPE {
            let end = match flags.bits() & O_ACCMODE {
                O_RDONLY => PIPE_END_READ,
                O_WRONLY => PIPE_END_WRITE,
                _ => PIPE_END_BOTH,
            };
            self.pipes.open_end(meta.backend_id, end, thread)?;
            return self
                .create_anon_file(thread, kind, status, meta.backend_id, end)
                .inspect_err(|_| self.pipes.release_end(meta.backend_id, end, thread));
        }
        if kind.raw() >= FileKind::CUSTOM_BASE
            && let Some(ops) = self.ops.get(kind)
        {
            let (id, aux) = ops.on_open(thread, meta.backend_id, status)?;
            return self
                .create_anon_file(thread, kind, status, id, aux)
                .inspect_err(|_| ops.abort_open(thread, id, aux));
        }
        Err(Errno::ENXIO)
    }

    /// `open(2)` for a task: like [`Self::open`], but a blocking FIFO open waits for the
    /// other end (`EINTR` on a signal, `ERESTARTNOINTR` on stop-the-world, either way with
    /// nothing left to undo).
    #[allow(clippy::too_many_arguments)]
    pub fn open_waiting(
        &self,
        thread: &mut RegisteredThread,
        owner: &PrivateOwner<Task>,
        fs_ctx: Handle<FsContext>,
        fd_table: &FdTable,
        path: &[u8],
        flags: OpenFlags,
        mode_perms: u32,
    ) -> Result<u32, Errno> {
        self.open_waiting_with_cred(
            thread,
            owner,
            fs_ctx,
            fd_table,
            path,
            flags,
            mode_perms,
            DacCred::ROOT,
        )
    }

    /// `open(2)` for a task enforcing DAC permissions for `cred`.
    #[allow(clippy::too_many_arguments)]
    pub fn open_waiting_with_cred(
        &self,
        thread: &mut RegisteredThread,
        owner: &PrivateOwner<Task>,
        fs_ctx: Handle<FsContext>,
        fd_table: &FdTable,
        path: &[u8],
        flags: OpenFlags,
        mode_perms: u32,
        cred: DacCred,
    ) -> Result<u32, Errno> {
        let (target, spec, ino, fifo_wait) =
            match self.open_target(thread, fs_ctx, path, flags, mode_perms, cred)? {
                OpenTarget::Path(target, spec, ino, fifo_wait) => (target, spec, ino, fifo_wait),
                OpenTarget::Reopened(file) => {
                    return self.install_opened(thread, fd_table, file, flags);
                }
            };
        if let Some(seen) = fifo_wait
            && let Err(e) =
                self.pipes
                    .wait_fifo_partner(spec.backend_id, spec.backend_aux, seen, owner, thread)
        {
            self.unpin_path(thread, target);
            return Err(e);
        }
        let file = self.alloc_opened(thread, target, spec, ino)?;
        self.install_opened(thread, fd_table, file, flags)
    }

    fn install_opened(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        file: PinnedFile,
        flags: OpenFlags,
    ) -> Result<u32, Errno> {
        match fd_table.alloc_fd(file.handle(), flags.contains(OpenFlags::CLOEXEC)) {
            Ok(fd) => Ok(fd),
            Err(e) => {
                self.unpin_file(thread, file);
                Err(e)
            }
        }
    }

    /// Open `path` and return a [`PinnedFile`] (not yet installed in any `FdTable`).
    /// A blocking FIFO open does not wait for its partner here; see [`Self::open_waiting`].
    pub fn open_file_description(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        flags: OpenFlags,
        mode_perms: u32,
    ) -> Result<PinnedFile, Errno> {
        self.open_file_description_with_cred(thread, fs_ctx, path, flags, mode_perms, DacCred::ROOT)
    }

    /// Open `path` enforcing DAC permissions for `cred` and return a [`PinnedFile`].
    pub fn open_file_description_with_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        flags: OpenFlags,
        mode_perms: u32,
        cred: DacCred,
    ) -> Result<PinnedFile, Errno> {
        match self.open_target(thread, fs_ctx, path, flags, mode_perms, cred)? {
            OpenTarget::Path(target, spec, ino, _) => self.alloc_opened(thread, target, spec, ino),
            OpenTarget::Reopened(file) => Ok(file),
        }
    }

    /// Resolve, check and prepare an open: the pinned target, the description to allocate,
    /// the inode number, and the partner counter a blocking FIFO open must wait on.
    fn open_target(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        flags: OpenFlags,
        mode_perms: u32,
        cred: DacCred,
    ) -> Result<OpenTarget, Errno> {
        let nofollow = flags.contains(OpenFlags::NOFOLLOW);
        let follow_flags = if nofollow {
            LookupFlags::EMPTY
        } else {
            LookupFlags::FOLLOW_LAST_SYMLINK
        } | cred.lookup_flags();

        let mut newly_created = false;
        let target = if flags.contains(OpenFlags::CREAT) && !flags.contains(OpenFlags::PATH) {
            let excl = flags.contains(OpenFlags::EXCL);
            if excl {
                newly_created = true;
                self.create_for_open(thread, fs_ctx, path, mode_perms, true, nofollow, cred)?
            } else {
                const MAX_CREAT_RETRIES: usize = 64;
                let mut resolved = None;
                for _ in 0..MAX_CREAT_RETRIES {
                    match self.lookup_path_with_cred(thread, fs_ctx, path, follow_flags, cred) {
                        Ok(existing) => {
                            resolved = Some(existing);
                            break;
                        }
                        Err(Errno::ENOENT) => {
                            match self.create_for_open(
                                thread, fs_ctx, path, mode_perms, false, nofollow, cred,
                            ) {
                                Ok(created) => {
                                    newly_created = true;
                                    resolved = Some(created);
                                    break;
                                }
                                Err(Errno::EEXIST) => {
                                    // Concurrent creator won (or dangling-symlink target appeared):
                                    // retry lookup/open cleanly.
                                    continue;
                                }
                                Err(e) => return Err(e),
                            }
                        }
                        Err(e) => return Err(e),
                    }
                }
                match resolved {
                    Some(p) => p,
                    None => self.lookup_path_with_cred(thread, fs_ctx, path, follow_flags, cred)?,
                }
            }
        } else {
            self.lookup_path_with_cred(thread, fs_ctx, path, follow_flags, cred)?
        };
        if newly_created {
            self.emit_watch_dentry(
                thread,
                target.mount,
                target.dentry,
                FsWatchEventKind::Created,
                false,
            );
        }
        self.open_target_pinned(thread, fs_ctx, target, flags, cred, newly_created)
    }

    /// Open the file at an already resolved `target`, whose pins move into the new
    /// [`FileDescription`] (`execveat` of an `O_PATH` descriptor). Like
    /// [`Self::open_file_description`], a blocking FIFO open does not wait.
    pub fn open_pinned_path(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        target: PinnedPath,
        flags: OpenFlags,
    ) -> Result<PinnedFile, Errno> {
        match self.open_target_pinned(thread, fs_ctx, target, flags, DacCred::ROOT, false)? {
            OpenTarget::Path(target, spec, ino, _) => self.alloc_opened(thread, target, spec, ino),
            OpenTarget::Reopened(file) => Ok(file),
        }
    }

    fn open_target_pinned(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        target: PinnedPath,
        flags: OpenFlags,
        cred: DacCred,
        newly_created: bool,
    ) -> Result<OpenTarget, Errno> {
        let fs = match self.mounts.get_fs_for_thread(thread, target.mount) {
            Some(f) => f,
            None => {
                self.unpin_path(thread, target);
                return Err(Errno::ENOENT);
            }
        };
        let meta = match fs.read_inode_meta(target.inode) {
            Ok(m) => m,
            Err(e) => {
                self.unpin_path(thread, target);
                return Err(e);
            }
        };

        let is_path = flags.contains(OpenFlags::PATH);
        let truncates = flags.contains(OpenFlags::TRUNC) && !is_path;
        let check = if is_dir(meta.mode) && flags.contains(OpenFlags::CREAT) && !is_path {
            Err(Errno::EISDIR)
        } else if flags.contains(OpenFlags::DIRECTORY) && !is_dir(meta.mode) {
            Err(Errno::ENOTDIR)
        } else if flags.contains(OpenFlags::NOFOLLOW) && is_symlink(meta.mode) && !is_path {
            Err(Errno::ELOOP)
        } else if is_dir(meta.mode) && (flags.is_writable() || truncates) {
            Err(Errno::EISDIR)
        } else if is_dir(meta.mode) && flags.contains(OpenFlags::DIRECT) && !is_path {
            Err(Errno::EINVAL)
        } else if is_path {
            Ok(())
        } else if is_blk(meta.mode) || is_sock(meta.mode) {
            Err(Errno::ENXIO)
        } else {
            Ok(())
        };
        if let Err(e) = check {
            self.unpin_path(thread, target);
            return Err(e);
        }
        if !is_path && !newly_created {
            let mut perm_mask = match flags.bits() & O_ACCMODE {
                O_RDONLY => MAY_READ,
                O_WRONLY => MAY_WRITE,
                2 => MAY_READ | MAY_WRITE, // O_RDWR
                _ => 0,                    // O_WRONLY | O_RDWR: neither read nor write
            };
            if truncates {
                perm_mask |= MAY_WRITE;
            }
            if let Err(e) = cred.check_inode(meta.mode, meta.uid, meta.gid, perm_mask) {
                self.unpin_path(thread, target);
                return Err(e);
            }
        }
        if is_symlink(meta.mode)
            && !is_path
            && let Some(MagicLink::File(file)) = fs.magic_link(thread, target.inode)
        {
            self.unpin_path(thread, target);
            return self
                .reopen_pathless(thread, file, flags)
                .map(OpenTarget::Reopened);
        }
        if (flags.is_writable() || (truncates && is_reg(meta.mode)))
            && !is_chr(meta.mode)
            && !is_fifo(meta.mode)
            && !is_sock(meta.mode)
            && let Err(e) = self.check_mount_writable(thread, target.mount)
        {
            self.unpin_path(thread, target);
            return Err(e);
        }

        let mut kind = FileKind::from_raw(meta.file_kind);
        let mut meta = meta;
        if kind == FileKind::CHAR_DEV && is_chr(meta.mode) && meta.backend_id == 0 && !is_path {
            meta.backend_id = char_dev_for_rdev(meta.rdev);
            if meta.backend_id == 0 {
                self.unpin_path(thread, target);
                return Err(Errno::ENXIO);
            }
        }
        if truncates && is_reg(meta.mode) {
            if fs.has_backing_mutations()
                && let Err(e) = fs.setattr_in_backing(
                    thread,
                    target.inode,
                    &BackingSetattr {
                        size: Some(0),
                        ..BackingSetattr::default()
                    },
                )
            {
                self.unpin_path(thread, target);
                return Err(e);
            }
            match fs.truncate_inode(thread, target.inode, 0) {
                Ok(true) => {
                    fs.set_dentry_evictable(thread, target.dentry, false);
                }
                Ok(false) => {
                    if kind == FileKind::REGULAR {
                        let _ = self
                            .mem_store
                            .truncate_with_fs(meta.backend_id, 0, Some(&fs));
                        let now = host().realtime_nanos();
                        let _ = fs.update_inode_meta(target.inode, |m| {
                            m.size = self.mem_store.file_size(meta.backend_id).unwrap_or(0);
                            m.mtime_ns = now;
                            m.ctime_ns = now;
                        });
                    } else if fs.has_backing_mutations() && kind.raw() >= FileKind::CUSTOM_BASE {
                        let now = host().realtime_nanos();
                        let _ = fs.update_inode_meta(target.inode, |m| {
                            m.size = 0;
                            m.mtime_ns = now;
                            m.ctime_ns = now;
                        });
                    }
                }
                Err(e) => {
                    self.unpin_path(thread, target);
                    return Err(e);
                }
            }
            if !newly_created {
                self.emit_watch_dentry(
                    thread,
                    target.mount,
                    target.dentry,
                    FsWatchEventKind::Modified,
                    false,
                );
            }
        }

        let mut fifo_wait = None;
        let (backend_id, backend_aux) = if flags.contains(OpenFlags::PATH) {
            (meta.backend_id, 0)
        } else if is_fifo(meta.mode) {
            let end = match flags.access_mode() {
                O_RDONLY => PIPE_END_READ,
                O_WRONLY => PIPE_END_WRITE,
                _ => PIPE_END_BOTH,
            };
            let nonblock = flags.contains(OpenFlags::NONBLOCK);
            match self
                .pipes
                .fifo_open(thread, (fs.id().0, meta.ino), end, nonblock)
            {
                Ok(open) => {
                    kind = FileKind::PIPE;
                    fifo_wait = open.wait_for_partner;
                    (open.pipe_id, open.backend_aux)
                }
                Err(e) => {
                    self.unpin_path(thread, target);
                    return Err(e);
                }
            }
        } else if kind == FileKind::ATTR {
            let open_id = self.attr_store.alloc_open();
            (open_id, meta.backend_id)
        } else if kind == FileKind::CHAR_DEV && meta.backend_id == CHAR_DEV_PTMX {
            match self.ptys.open_ptmx(thread) {
                Ok((pty_id, pty_idx)) => {
                    kind = FileKind::PTY_MASTER;
                    (pty_id, pty_idx as u64)
                }
                Err(e) => {
                    self.unpin_path(thread, target);
                    return Err(e);
                }
            }
        } else if kind == FileKind::CHAR_DEV && meta.backend_id == CHAR_DEV_TTY {
            let ctty = match self.fs_contexts.controlling_tty(fs_ctx) {
                Ok(Some(id)) => id,
                Ok(None) => {
                    self.unpin_path(thread, target);
                    return Err(Errno::ENXIO);
                }
                Err(e) => {
                    self.unpin_path(thread, target);
                    return Err(e);
                }
            };
            match self.ptys.open_slave(ctty, true) {
                Ok(pty_idx) => {
                    kind = FileKind::PTY_SLAVE;
                    (ctty, pty_idx as u64)
                }
                Err(e) => {
                    self.unpin_path(thread, target);
                    return Err(e);
                }
            }
        } else if kind == FileKind::PTY_SLAVE {
            match self.ptys.open_slave(meta.backend_id, false) {
                Ok(pty_idx) => (meta.backend_id, pty_idx as u64),
                Err(e) => {
                    self.unpin_path(thread, target);
                    return Err(e);
                }
            }
        } else if kind.raw() >= FileKind::CUSTOM_BASE {
            let Some(ops) = self.ops.get(kind) else {
                self.unpin_path(thread, target);
                return Err(Errno::ENXIO);
            };
            match ops.on_open(thread, meta.backend_id, flags) {
                Ok(ids) => ids,
                Err(e) => {
                    self.unpin_path(thread, target);
                    return Err(e);
                }
            }
        } else {
            (meta.backend_id, 0)
        };

        let spec = FileDescSpec {
            kind,
            flags,
            mount: target.mount,
            dentry: target.dentry,
            inode: target.inode,
            backend_id,
            backend_aux,
        };
        Ok(OpenTarget::Path(target, spec, meta.ino, fifo_wait))
    }

    /// Allocate the description prepared by [`Self::open_target`], transferring
    /// `target`'s mount + dentry pins into it.
    fn alloc_opened(
        &self,
        thread: &RegisteredThread,
        target: PinnedPath,
        spec: FileDescSpec,
        ino: u64,
    ) -> Result<PinnedFile, Errno> {
        let FileDescSpec {
            kind,
            flags,
            backend_id,
            backend_aux,
            ..
        } = spec;
        match self.files.alloc(thread, spec) {
            Ok(file_h) => {
                if kind == FileKind::ATTR
                    && !flags.contains(OpenFlags::PATH)
                    && let Err(e) = self.attr_store.notify_open(
                        file_h,
                        target.inode,
                        ino,
                        flags,
                        backend_id,
                        backend_aux,
                    )
                {
                    self.unpin_file(thread, PinnedFile(file_h));
                    return Err(e);
                }
                Ok(PinnedFile(file_h))
            }
            Err(e) => {
                if !flags.contains(OpenFlags::PATH) {
                    if kind == FileKind::ATTR {
                        self.attr_store.release_open(backend_id);
                    } else if kind == FileKind::PTY_MASTER {
                        self.ptys.release_master(backend_id, thread);
                    } else if kind == FileKind::PTY_SLAVE {
                        self.ptys.release_slave(backend_id, thread);
                    } else if kind == FileKind::PIPE {
                        self.pipes.release_end(backend_id, backend_aux, thread);
                    } else if kind.raw() >= FileKind::CUSTOM_BASE
                        && let Some(ops) = self.ops.get(kind)
                    {
                        ops.abort_open(thread, backend_id, backend_aux);
                    }
                }
                self.unpin_path(thread, target);
                Err(e)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create_for_open(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        mode_perms: u32,
        excl: bool,
        nofollow: bool,
        cred: DacCred,
    ) -> Result<PinnedPath, Errno> {
        let umask = self.fs_contexts.umask(fs_ctx)?;
        let (root, mut cur_start) =
            self.fs_contexts
                .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let mut cur_path = path.to_vec();
        let mut symlink_depth = 0usize;

        let res = loop {
            let rp = match lookup_parent_with_cred(
                &self.mounts,
                thread,
                root.as_handle(),
                cur_start.as_handle(),
                &cur_path,
                cred.lookup_flags(),
                cred,
                Some(&self.walk_stats),
            ) {
                Ok(r) => r,
                Err(e) => break Err(root_exists(e)),
            };

            if rp.trailing_slash {
                self.unpin_path(thread, rp.parent);
                break Err(Errno::EISDIR);
            }

            let Some(fs) = self.mounts.get_fs_for_thread(thread, rp.parent.mount) else {
                self.unpin_path(thread, rp.parent);
                break Err(Errno::ENOENT);
            };

            // For `O_CREAT` without `O_EXCL` and without `O_NOFOLLOW`, follow a dangling
            // symlink chain and create the final target instead of returning `EEXIST`.
            if !excl && !nofollow {
                match fs.lookup_child_pinned(thread, rp.parent.dentry, &rp.name) {
                    Ok(existing_dentry) => {
                        let (inode_h, is_sym) = {
                            let pin = thread.pin();
                            let inode_h = fs
                                .dentry_cold
                                .get(&pin, &fs.dentries, existing_dentry)
                                .map_or(Handle::INVALID, |c| c.inode.load(Ordering::Acquire));
                            let sym = fs
                                .inode_mode_lockfree(&pin, inode_h)
                                .is_some_and(is_symlink);
                            (inode_h, sym)
                        };
                        let sym_target = if is_sym {
                            fs.readlink_inode(thread, inode_h).ok()
                        } else {
                            None
                        };
                        fs.unpin_dentry(thread, existing_dentry);
                        if is_sym {
                            symlink_depth += 1;
                            if symlink_depth > MAXSYMLINKS {
                                self.unpin_path(thread, rp.parent);
                                break Err(Errno::ELOOP);
                            }
                            let Some(target) = sym_target else {
                                self.unpin_path(thread, rp.parent);
                                break Err(Errno::ENOENT);
                            };
                            if target.is_empty() {
                                self.unpin_path(thread, rp.parent);
                                break Err(Errno::ENOENT);
                            }
                            if target[0] == b'/' {
                                self.unpin_path(thread, rp.parent);
                            } else {
                                let old_start = core::mem::replace(&mut cur_start, rp.parent);
                                self.unpin_path(thread, old_start);
                            }
                            cur_path = target;
                            continue;
                        }
                        // Target now exists as a non-symlink (concurrent creator won): signal
                        // `EEXIST` so the outer `O_CREAT` loop retries `lookup_path`.
                        self.unpin_path(thread, rp.parent);
                        break Err(Errno::EEXIST);
                    }
                    Err(Errno::ENOENT) => {}
                    Err(e) => {
                        self.unpin_path(thread, rp.parent);
                        break Err(e);
                    }
                }
            }

            let create_res = (|| {
                self.check_namespace_mutable(thread, rp.parent.mount, &fs)?;
                if !cred.cap_dac_override {
                    if excl && child_mode(thread, &fs, rp.parent.dentry, &rp.name).is_ok() {
                        return Err(Errno::EEXIST);
                    }
                    let pmeta = fs.read_inode_meta(rp.parent.inode)?;
                    cred.check_inode(pmeta.mode, pmeta.uid, pmeta.gid, MAY_WRITE | MAY_EXEC)?;
                }
                let (child_dentry, child_inode) = if let Some((mut spec, fc)) =
                    fs.prepare_regular_file(thread, mode_perms & !umask)?
                {
                    spec.uid = cred.fsuid;
                    spec.gid = cred.fsgid;
                    match fs.create_entry(thread, rp.parent.dentry, &rp.name, &spec, true) {
                        Ok(pair) => pair,
                        Err(e) => {
                            fs.abort_regular_file(thread, &spec, fc);
                            return Err(e);
                        }
                    }
                } else {
                    let backend_id = self.mem_store.alloc_buffer();
                    let mut spec = CreateInodeSpec::regular(mode_perms & !umask, backend_id);
                    spec.uid = cred.fsuid;
                    spec.gid = cred.fsgid;
                    match fs.create_entry(thread, rp.parent.dentry, &rp.name, &spec, true) {
                        Ok((child_dentry, child_inode)) => {
                            if fs.has_backing_mutations()
                                && let Ok(meta) = fs.read_inode_meta(child_inode)
                                && (meta.file_kind != FileKind::REGULAR.raw()
                                    || meta.backend_id != backend_id)
                            {
                                self.mem_store.remove_buffer(thread, backend_id);
                            }
                            (child_dentry, child_inode)
                        }
                        Err(e) => {
                            self.mem_store.remove_buffer(thread, backend_id);
                            return Err(e);
                        }
                    }
                };
                let pin_ok = {
                    let pin = thread.pin();
                    self.mounts.try_pin_mount(&pin, rp.parent.mount)
                };
                if !pin_ok {
                    fs.unpin_dentry(thread, child_dentry);
                    return Err(Errno::ENOENT);
                }
                Ok(PinnedPath {
                    mount: rp.parent.mount,
                    dentry: child_dentry,
                    inode: child_inode,
                })
            })();
            self.unpin_path(thread, rp.parent);
            break create_res;
        };

        self.mounts.unpin_path(thread, cur_start);
        self.mounts.unpin_path(thread, root);
        res
    }

    /// Create an anonymous (mountless) [`FileDescription`] for sockets (`AF_UNIX`, `AF_INET`,
    /// `AF_NETLINK`), pipes, eventfd, epoll, or PTYs (Issue #13 seam).
    pub fn create_anon_file(
        &self,
        thread: &RegisteredThread,
        kind: FileKind,
        flags: OpenFlags,
        backend_id: u64,
        backend_aux: u64,
    ) -> Result<PinnedFile, Errno> {
        let spec = FileDescSpec {
            kind,
            flags,
            mount: Handle::INVALID,
            dentry: Handle::INVALID,
            inode: Handle::INVALID,
            backend_id,
            backend_aux,
        };
        self.files.alloc(thread, spec).map(PinnedFile)
    }

    /// Create an anonymous [`FileDescription`] and install it into `fd_table`.
    pub fn create_anon_fd(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        kind: FileKind,
        flags: OpenFlags,
        backend_id: u64,
        backend_aux: u64,
    ) -> Result<u32, Errno> {
        let file = self.create_anon_file(thread, kind, flags, backend_id, backend_aux)?;
        let cloexec = flags.contains(OpenFlags::CLOEXEC);
        match fd_table.alloc_fd(file.handle(), cloexec) {
            Ok(fd) => Ok(fd),
            Err(e) => {
                self.unpin_file(thread, file);
                Err(e)
            }
        }
    }

    /// Unpin a [`PinnedFile`] and run final teardown if total refs drop to zero.
    pub fn unpin_file(&self, thread: &RegisteredThread, file: PinnedFile) {
        let _ = self
            .files
            .unpin_and_release(thread, &self.mounts, &self.ops, file.handle());
    }

    /// Drop a poll pin taken with [`FileDescriptionTable::try_pin_poll`] and run final
    /// teardown if it was the last reference.
    pub fn unpin_file_poll(&self, thread: &RegisteredThread, file: Handle<FileDescription>) {
        self.files
            .unpin_poll_and_release(thread, &self.mounts, &self.ops, file);
    }
}
