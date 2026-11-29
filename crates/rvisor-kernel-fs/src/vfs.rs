//! Unified Virtual Filesystem façade ([`Vfs`]) tying together per-filesystem table
//! sets, [`MountTable`], lock-free path walk, [`FileDescriptionTable`], [`FdTable`],
//! [`FsContextTable`], [`FileOpsRegistry`], [`AttrFileStore`], and [`MemFileStore`].

use core::sync::atomic::Ordering;
use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{FileDescription, FsContext, Mount};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread, TableSet};

use crate::abi::{
    Dirent, MAXSYMLINKS, MountFlags, OpenFlags, PollEvents, S_IFDIR, S_IFLNK, S_IFREG, SeekFrom,
    Stat, is_dir, is_reg, is_symlink,
};
use crate::attr::AttrFileStore;
use crate::fd_table::FdTable;
use crate::file::{FileDescSpec, FileDescriptionTable, PinnedFile};
use crate::fs::{CreateInodeSpec, Filesystem, FsBudget, TableMemoryTracker};
use crate::fs_context::FsContextTable;
use crate::memfs::{DirectoryFileOps, MemFileStore, SymlinkFileOps};
use crate::mount::{MountTable, PathHandle, PinnedPath};
use crate::ops::{FileKind, FileOpContext, FileOps, FileOpsRegistry, ReadinessListener};
use crate::walk::{LookupFlags, WalkStats, lookup_parent, lookup_path};

/// Core sandbox Virtual Filesystem coordinator.
pub struct Vfs {
    quiescence: Arc<QuiescenceDomain>,
    core_tables: TableSet,
    mounts: MountTable,
    files: FileDescriptionTable,
    ops: FileOpsRegistry,
    fs_contexts: FsContextTable,
    memory_tracker: Arc<TableMemoryTracker>,
    mem_store: Arc<MemFileStore>,
    attr_store: Arc<AttrFileStore>,
    walk_stats: WalkStats,
}

impl Vfs {
    /// Construct a new [`Vfs`] sharing `quiescence`, with built-in [`FileOps`] registered
    /// for [`FileKind::REGULAR`], [`FileKind::DIRECTORY`], and [`FileKind::ATTR`].
    pub fn new(quiescence: Arc<QuiescenceDomain>) -> Result<Arc<Self>, HostError> {
        let core_tables = TableSet::new(Arc::clone(&quiescence));
        let mounts = MountTable::new(&core_tables)?;
        let files = FileDescriptionTable::new(&core_tables)?;
        let fs_contexts = FsContextTable::new(&core_tables)?;
        let ops = FileOpsRegistry::new();
        let mem_store = MemFileStore::new();
        let attr_store = AttrFileStore::new();

        ops.register(
            FileKind::REGULAR,
            Arc::clone(&mem_store) as Arc<dyn FileOps>,
        );
        ops.register(FileKind::DIRECTORY, Arc::new(DirectoryFileOps));
        ops.register(FileKind::SYMLINK, Arc::new(SymlinkFileOps));
        ops.register(FileKind::ATTR, Arc::clone(&attr_store) as Arc<dyn FileOps>);

        Ok(Arc::new(Self {
            quiescence,
            core_tables,
            mounts,
            files,
            ops,
            fs_contexts,
            memory_tracker: TableMemoryTracker::new(FsBudget::default()),
            mem_store,
            attr_store,
            walk_stats: WalkStats::default(),
        }))
    }

    // -----------------------------------------------------------------------
    // Subsystem accessors & cross-swath hooks
    // -----------------------------------------------------------------------

    #[inline]
    pub fn quiescence(&self) -> &Arc<QuiescenceDomain> {
        &self.quiescence
    }

    #[inline]
    pub fn core_tables(&self) -> &TableSet {
        &self.core_tables
    }

    #[inline]
    pub fn mounts(&self) -> &MountTable {
        &self.mounts
    }

    #[inline]
    pub fn file_table(&self) -> &FileDescriptionTable {
        &self.files
    }

    #[inline]
    pub fn ops_registry(&self) -> &FileOpsRegistry {
        &self.ops
    }

    #[inline]
    pub fn fs_contexts(&self) -> &FsContextTable {
        &self.fs_contexts
    }

    #[inline]
    pub fn memory_tracker(&self) -> &Arc<TableMemoryTracker> {
        &self.memory_tracker
    }

    #[inline]
    pub fn mem_store(&self) -> &Arc<MemFileStore> {
        &self.mem_store
    }

    #[inline]
    pub fn attr_store(&self) -> &Arc<AttrFileStore> {
        &self.attr_store
    }

    #[inline]
    pub fn walk_stats(&self) -> &WalkStats {
        &self.walk_stats
    }

    /// Register a [`FileOps`] handler for `kind` (used by `rvisor-kernel-net` for sockets
    /// and `rvisor-kernel-sys` for pipes, eventfd, epoll, PTYs, and devices).
    pub fn register_file_ops(&self, kind: FileKind, ops: Arc<dyn FileOps>) {
        self.ops.register(kind, ops);
    }

    // -----------------------------------------------------------------------
    // Mounts
    // -----------------------------------------------------------------------

    /// Install `root_fs` as the sandbox's root mount and register it for memory tracking.
    pub fn mount_root(
        &self,
        thread: &RegisteredThread,
        root_fs: Arc<Filesystem>,
        flags: MountFlags,
    ) -> Result<Handle<Mount>, Errno> {
        self.memory_tracker.register(&root_fs);
        self.mounts.mount_root(thread, root_fs, flags)
    }

    /// Mount `child_fs` at directory `mountpoint_path`.
    pub fn mount_at(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        mountpoint_path: &[u8],
        child_fs: Arc<Filesystem>,
        flags: MountFlags,
    ) -> Result<Handle<Mount>, Errno> {
        let target = self.lookup_path(
            thread,
            fs_ctx,
            mountpoint_path,
            LookupFlags::FOLLOW_LAST_SYMLINK | LookupFlags::MUST_BE_DIR,
        )?;
        self.memory_tracker.register(&child_fs);
        let res = self
            .mounts
            .mount(thread, target.mount, target.dentry, child_fs, flags);
        self.unpin_path(thread, target);
        res
    }

    /// Unmount the filesystem mounted at `mountpoint_path`.
    ///
    /// Note: drops our lookup pin on the mountpoint before invoking `MountTable::umount`
    /// so our own resolution does not cause a false `EBUSY`.
    pub fn umount_at(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        mountpoint_path: &[u8],
    ) -> Result<(), Errno> {
        let target = self.lookup_path(
            thread,
            fs_ctx,
            mountpoint_path,
            LookupFlags::FOLLOW_LAST_SYMLINK | LookupFlags::MUST_BE_DIR,
        )?;
        let mount_h = target.mount;
        let dentry_h = target.dentry;
        let is_mount_root = {
            let pin = thread.pin();
            self.mounts
                .meta_lockfree(&pin, mount_h)
                .is_some_and(|m| m.root_dentry == dentry_h)
        };
        self.unpin_path(thread, target);
        if !is_mount_root {
            return Err(Errno::EINVAL);
        }
        self.mounts.umount(thread, mount_h)
    }

    // -----------------------------------------------------------------------
    // FsContext helpers
    // -----------------------------------------------------------------------

    /// Create an initial [`FsContext`] rooted at the sandbox's root mount.
    pub fn create_root_fs_context(
        &self,
        thread: &RegisteredThread,
        umask: u32,
    ) -> Result<Handle<FsContext>, Errno> {
        let root_mount = self.mounts.root_mount();
        if !root_mount.is_valid() {
            return Err(Errno::ENOENT);
        }
        let root_fs = self
            .mounts
            .get_fs_for_thread(thread, root_mount)
            .ok_or(Errno::ENOENT)?;
        let ph = PathHandle {
            mount: root_mount,
            dentry: root_fs.root_dentry(),
            inode: root_fs.root_inode(),
        };
        let root = self.mounts.pin_path(thread, ph).ok_or(Errno::ENOENT)?;
        let cwd = match self.mounts.pin_path(thread, ph) {
            Some(c) => c,
            None => {
                self.mounts.unpin_path(thread, root);
                return Err(Errno::ENOENT);
            }
        };
        self.fs_contexts
            .create(thread, &self.mounts, root, cwd, umask)
    }

    /// Change working directory (`chdir`) for `fs_ctx`.
    pub fn chdir(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
    ) -> Result<(), Errno> {
        let target = self.lookup_path(
            thread,
            fs_ctx,
            path,
            LookupFlags::FOLLOW_LAST_SYMLINK | LookupFlags::MUST_BE_DIR,
        )?;
        self.fs_contexts
            .set_cwd(thread, &self.mounts, fs_ctx, target)
    }

    /// Change root directory (`chroot`) for `fs_ctx`.
    pub fn chroot(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
    ) -> Result<(), Errno> {
        let target = self.lookup_path(
            thread,
            fs_ctx,
            path,
            LookupFlags::FOLLOW_LAST_SYMLINK | LookupFlags::MUST_BE_DIR,
        )?;
        self.fs_contexts
            .set_root(thread, &self.mounts, fs_ctx, target)
    }

    /// Release one reference to `fs_ctx`.
    pub fn unpin_fs_context(&self, thread: &RegisteredThread, fs_ctx: Handle<FsContext>) {
        self.fs_contexts.unpin(thread, &self.mounts, fs_ctx);
    }

    // -----------------------------------------------------------------------
    // Path resolution
    // -----------------------------------------------------------------------

    /// Resolve `path` relative to `fs_ctx` (`root` / `cwd`) via the lock-free fast path
    /// with automatic pinned fallback.
    pub fn lookup_path(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        flags: LookupFlags,
    ) -> Result<PinnedPath, Errno> {
        let (root, cwd) = self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let res = lookup_path(
            &self.mounts,
            thread,
            root.as_handle(),
            cwd.as_handle(),
            path,
            flags,
            Some(&self.walk_stats),
        );
        self.mounts.unpin_path(thread, root);
        self.mounts.unpin_path(thread, cwd);
        res
    }

    /// Resolve `path` starting from explicit `root` and `start` handles.
    pub fn lookup_path_from(
        &self,
        thread: &RegisteredThread,
        root: PathHandle,
        start: PathHandle,
        path: &[u8],
        flags: LookupFlags,
    ) -> Result<PinnedPath, Errno> {
        lookup_path(
            &self.mounts,
            thread,
            root,
            start,
            path,
            flags,
            Some(&self.walk_stats),
        )
    }

    /// Release mount and dentry pins held by `pinned`.
    #[inline]
    pub fn unpin_path(&self, thread: &RegisteredThread, pinned: PinnedPath) {
        self.mounts.unpin_path(thread, pinned);
    }

    // -----------------------------------------------------------------------
    // Namespace mutations: mkdir, rmdir, unlink, symlink, readlink, link, rename
    // -----------------------------------------------------------------------

    pub fn mkdir(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        mode_perms: u32,
    ) -> Result<(), Errno> {
        let umask = self.fs_contexts.umask(fs_ctx)?;
        let (root, cwd) = self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let rp = lookup_parent(
            &self.mounts,
            thread,
            root.as_handle(),
            cwd.as_handle(),
            path,
            Some(&self.walk_stats),
        );
        self.mounts.unpin_path(thread, root);
        self.mounts.unpin_path(thread, cwd);
        let rp = rp?;

        let res = (|| {
            self.check_mount_writable(thread, rp.parent.mount)?;
            let fs = self
                .mounts
                .get_fs_for_thread(thread, rp.parent.mount)
                .ok_or(Errno::ENOENT)?;
            let spec = CreateInodeSpec::directory(mode_perms & !umask);
            let _ = fs.create_entry(thread, rp.parent.dentry, &rp.name, &spec, false)?;
            Ok(())
        })();
        self.unpin_path(thread, rp.parent);
        res
    }

    pub fn rmdir(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
    ) -> Result<(), Errno> {
        let (root, cwd) = self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let rp = lookup_parent(
            &self.mounts,
            thread,
            root.as_handle(),
            cwd.as_handle(),
            path,
            Some(&self.walk_stats),
        );
        self.mounts.unpin_path(thread, root);
        self.mounts.unpin_path(thread, cwd);
        let rp = rp?;

        let res = (|| {
            self.check_mount_writable(thread, rp.parent.mount)?;
            let fs = self
                .mounts
                .get_fs_for_thread(thread, rp.parent.mount)
                .ok_or(Errno::ENOENT)?;
            fs.rmdir(thread, rp.parent.dentry, &rp.name)
        })();
        self.unpin_path(thread, rp.parent);
        res
    }

    pub fn unlink(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
    ) -> Result<(), Errno> {
        let (root, cwd) = self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let rp = lookup_parent(
            &self.mounts,
            thread,
            root.as_handle(),
            cwd.as_handle(),
            path,
            Some(&self.walk_stats),
        );
        self.mounts.unpin_path(thread, root);
        self.mounts.unpin_path(thread, cwd);
        let rp = rp?;

        let res = (|| {
            if rp.trailing_slash {
                return Err(Errno::EISDIR);
            }
            self.check_mount_writable(thread, rp.parent.mount)?;
            let fs = self
                .mounts
                .get_fs_for_thread(thread, rp.parent.mount)
                .ok_or(Errno::ENOENT)?;
            fs.unlink(thread, rp.parent.dentry, &rp.name)
        })();
        self.unpin_path(thread, rp.parent);
        res
    }

    pub fn symlink(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        target: &[u8],
        linkpath: &[u8],
    ) -> Result<(), Errno> {
        if target.is_empty() {
            return Err(Errno::ENOENT);
        }
        let (root, cwd) = self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let rp = lookup_parent(
            &self.mounts,
            thread,
            root.as_handle(),
            cwd.as_handle(),
            linkpath,
            Some(&self.walk_stats),
        );
        self.mounts.unpin_path(thread, root);
        self.mounts.unpin_path(thread, cwd);
        let rp = rp?;

        let res = (|| {
            if rp.trailing_slash {
                return Err(Errno::EEXIST);
            }
            self.check_mount_writable(thread, rp.parent.mount)?;
            let fs = self
                .mounts
                .get_fs_for_thread(thread, rp.parent.mount)
                .ok_or(Errno::ENOENT)?;
            let spec = CreateInodeSpec::symlink(target.to_vec());
            let _ = fs.create_entry(thread, rp.parent.dentry, &rp.name, &spec, false)?;
            Ok(())
        })();
        self.unpin_path(thread, rp.parent);
        res
    }

    pub fn readlink(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
    ) -> Result<Vec<u8>, Errno> {
        let pinned = self.lookup_path(thread, fs_ctx, path, LookupFlags::EMPTY)?;
        let res = (|| {
            let fs = self
                .mounts
                .get_fs_for_thread(thread, pinned.mount)
                .ok_or(Errno::ENOENT)?;
            let pin = thread.pin();
            let mode = fs
                .inode_mode_lockfree(&pin, pinned.inode)
                .ok_or(Errno::ENOENT)?;
            if !is_symlink(mode) {
                return Err(Errno::EINVAL);
            }
            fs.readlink_lockfree(&pin, pinned.inode).ok_or(Errno::EIO)
        })();
        self.unpin_path(thread, pinned);
        res
    }

    pub fn link(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        oldpath: &[u8],
        newpath: &[u8],
    ) -> Result<(), Errno> {
        let target = self.lookup_path(thread, fs_ctx, oldpath, LookupFlags::EMPTY)?;
        let (root, cwd) = match self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)
        {
            Ok(p) => p,
            Err(e) => {
                self.unpin_path(thread, target);
                return Err(e);
            }
        };
        let rp = lookup_parent(
            &self.mounts,
            thread,
            root.as_handle(),
            cwd.as_handle(),
            newpath,
            Some(&self.walk_stats),
        );
        self.mounts.unpin_path(thread, root);
        self.mounts.unpin_path(thread, cwd);
        let rp = match rp {
            Ok(r) => r,
            Err(e) => {
                self.unpin_path(thread, target);
                return Err(e);
            }
        };

        let res = (|| {
            if rp.trailing_slash {
                return Err(Errno::ENOTDIR);
            }
            if target.mount != rp.parent.mount {
                return Err(Errno::EXDEV);
            }
            self.check_mount_writable(thread, rp.parent.mount)?;
            let fs = self
                .mounts
                .get_fs_for_thread(thread, rp.parent.mount)
                .ok_or(Errno::ENOENT)?;
            let _ = fs.link_inode(thread, rp.parent.dentry, &rp.name, target.inode, false)?;
            Ok(())
        })();
        self.unpin_path(thread, rp.parent);
        self.unpin_path(thread, target);
        res
    }

    /// Rename `oldpath` to `newpath` (rejecting cross-mount renames with `EXDEV`).
    pub fn rename(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        oldpath: &[u8],
        newpath: &[u8],
        flags: u32,
    ) -> Result<(), Errno> {
        let (root, cwd) = self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let old_rp = lookup_parent(
            &self.mounts,
            thread,
            root.as_handle(),
            cwd.as_handle(),
            oldpath,
            Some(&self.walk_stats),
        );
        let new_rp = match &old_rp {
            Ok(_) => lookup_parent(
                &self.mounts,
                thread,
                root.as_handle(),
                cwd.as_handle(),
                newpath,
                Some(&self.walk_stats),
            ),
            Err(e) => Err(*e),
        };
        self.mounts.unpin_path(thread, root);
        self.mounts.unpin_path(thread, cwd);

        let old_rp = old_rp?;
        let new_rp = match new_rp {
            Ok(r) => r,
            Err(e) => {
                self.unpin_path(thread, old_rp.parent);
                return Err(e);
            }
        };

        let res = (|| {
            if old_rp.parent.mount != new_rp.parent.mount {
                return Err(Errno::EXDEV);
            }
            self.check_mount_writable(thread, old_rp.parent.mount)?;
            let fs = self
                .mounts
                .get_fs_for_thread(thread, old_rp.parent.mount)
                .ok_or(Errno::ENOENT)?;
            fs.rename_with_slash(
                thread,
                old_rp.parent.dentry,
                &old_rp.name,
                new_rp.parent.dentry,
                &new_rp.name,
                flags,
                old_rp.trailing_slash,
                new_rp.trailing_slash,
            )
        })();
        self.unpin_path(thread, new_rp.parent);
        self.unpin_path(thread, old_rp.parent);
        res
    }

    pub fn stat(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
    ) -> Result<Stat, Errno> {
        self.stat_with_flags(thread, fs_ctx, path, LookupFlags::FOLLOW_LAST_SYMLINK)
    }

    pub fn lstat(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
    ) -> Result<Stat, Errno> {
        self.stat_with_flags(thread, fs_ctx, path, LookupFlags::EMPTY)
    }

    fn stat_with_flags(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        flags: LookupFlags,
    ) -> Result<Stat, Errno> {
        let pinned = self.lookup_path(thread, fs_ctx, path, flags)?;
        let res = self
            .mounts
            .get_fs_for_thread(thread, pinned.mount)
            .ok_or(Errno::ENOENT)
            .and_then(|fs| fs.stat_inode(pinned.inode));
        self.unpin_path(thread, pinned);
        res
    }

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

    /// Open `path` and return a [`PinnedFile`] (not yet installed in any `FdTable`).
    pub fn open_file_description(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        flags: OpenFlags,
        mode_perms: u32,
    ) -> Result<PinnedFile, Errno> {
        let nofollow = flags.contains(OpenFlags::NOFOLLOW);
        let follow_flags = if nofollow {
            LookupFlags::EMPTY
        } else {
            LookupFlags::FOLLOW_LAST_SYMLINK
        };

        let target = if flags.contains(OpenFlags::CREAT) && !flags.contains(OpenFlags::PATH) {
            let excl = flags.contains(OpenFlags::EXCL);
            if excl {
                self.create_for_open(thread, fs_ctx, path, mode_perms, true, nofollow)?
            } else {
                const MAX_CREAT_RETRIES: usize = 64;
                let mut resolved = None;
                for _ in 0..MAX_CREAT_RETRIES {
                    match self.lookup_path(thread, fs_ctx, path, follow_flags) {
                        Ok(existing) => {
                            resolved = Some(existing);
                            break;
                        }
                        Err(Errno::ENOENT) => {
                            match self
                                .create_for_open(thread, fs_ctx, path, mode_perms, false, nofollow)
                            {
                                Ok(created) => {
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
                    None => self.lookup_path(thread, fs_ctx, path, follow_flags)?,
                }
            }
        } else {
            self.lookup_path(thread, fs_ctx, path, follow_flags)?
        };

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

        if flags.contains(OpenFlags::NOFOLLOW)
            && is_symlink(meta.mode)
            && !flags.contains(OpenFlags::PATH)
        {
            self.unpin_path(thread, target);
            return Err(Errno::ELOOP);
        }
        if flags.contains(OpenFlags::DIRECTORY) && !is_dir(meta.mode) {
            self.unpin_path(thread, target);
            return Err(Errno::ENOTDIR);
        }
        if is_dir(meta.mode) && flags.is_writable() {
            self.unpin_path(thread, target);
            return Err(Errno::EISDIR);
        }
        if flags.is_writable()
            && let Err(e) = self.check_mount_writable(thread, target.mount)
        {
            self.unpin_path(thread, target);
            return Err(e);
        }

        let kind = FileKind::from_raw(meta.file_kind);
        if flags.contains(OpenFlags::TRUNC)
            && flags.is_writable()
            && is_reg(meta.mode)
            && kind == FileKind::REGULAR
        {
            let _ = self.mem_store.truncate(meta.backend_id, 0);
            let now = rvisor_kernel_core::host().realtime_nanos();
            let _ = fs.update_inode_meta(target.inode, |m| {
                m.size = 0;
                m.mtime_ns = now;
                m.ctime_ns = now;
            });
        }

        let (backend_id, backend_aux) = if kind == FileKind::ATTR {
            let open_id = self.attr_store.alloc_open();
            (open_id, meta.backend_id)
        } else {
            (meta.backend_id, 0)
        };

        // Transfer `target`'s mount + dentry pins into the new FileDescription.
        let spec = FileDescSpec {
            kind,
            flags,
            mount: target.mount,
            dentry: target.dentry,
            inode: target.inode,
            backend_id,
            backend_aux,
        };
        match self.files.alloc(thread, spec) {
            Ok(file_h) => {
                if kind == FileKind::ATTR
                    && let Err(e) = self.attr_store.notify_open(
                        file_h,
                        target.inode,
                        meta.ino,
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
                if kind == FileKind::ATTR {
                    // Clean up allocated attr open state on OOM.
                    self.attr_store.release_open(backend_id);
                }
                self.unpin_path(thread, target);
                Err(e)
            }
        }
    }

    fn create_for_open(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        mode_perms: u32,
        excl: bool,
        nofollow: bool,
    ) -> Result<PinnedPath, Errno> {
        let umask = self.fs_contexts.umask(fs_ctx)?;
        let (root, mut cur_start) =
            self.fs_contexts
                .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let mut cur_path = path.to_vec();
        let mut symlink_depth = 0usize;

        let res = loop {
            let rp = match lookup_parent(
                &self.mounts,
                thread,
                root.as_handle(),
                cur_start.as_handle(),
                &cur_path,
                Some(&self.walk_stats),
            ) {
                Ok(r) => r,
                Err(e) => break Err(e),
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
                        let (is_sym, sym_target) = {
                            let pin = thread.pin();
                            let inode_h = fs
                                .dentry_cold
                                .get(&pin, &fs.dentries, existing_dentry)
                                .map_or(Handle::INVALID, |c| c.inode.load(Ordering::Acquire));
                            let sym = fs
                                .inode_mode_lockfree(&pin, inode_h)
                                .is_some_and(is_symlink);
                            let tgt = if sym {
                                fs.readlink_lockfree(&pin, inode_h)
                            } else {
                                None
                            };
                            (sym, tgt)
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
                self.check_mount_writable(thread, rp.parent.mount)?;
                let backend_id = self.mem_store.alloc_buffer();
                let spec = CreateInodeSpec::regular(mode_perms & !umask, backend_id);
                let (child_dentry, child_inode) =
                    match fs.create_entry(thread, rp.parent.dentry, &rp.name, &spec, true) {
                        Ok(pair) => pair,
                        Err(e) => {
                            self.mem_store.remove_buffer(backend_id);
                            return Err(e);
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

    // -----------------------------------------------------------------------
    // File I/O dispatch through `FdTable` (lock-free `get_and_pin` -> `FileOps`)
    // -----------------------------------------------------------------------

    fn with_file_ops<R>(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        f: impl FnOnce(&dyn FileOps, &FileOpContext<'_>) -> Result<R, Errno>,
    ) -> Result<R, Errno> {
        struct UnpinGuard<'a> {
            vfs: &'a Vfs,
            thread: &'a RegisteredThread,
            pinned: Option<PinnedFile>,
        }
        impl Drop for UnpinGuard<'_> {
            fn drop(&mut self) {
                if let Some(pinned) = self.pinned.take() {
                    self.vfs.unpin_file(self.thread, pinned);
                }
            }
        }

        let pinned = fd_table.get_and_pin(thread, &self.files, fd)?;
        let handle = pinned.handle();
        let _unpin = UnpinGuard {
            vfs: self,
            thread,
            pinned: Some(pinned),
        };
        self.with_pinned_file_ops(thread, handle, f)
    }

    /// Dispatch a [`FileOps`] call directly on an already-pinned `Handle<FileDescription>`.
    pub fn with_pinned_file_ops<R>(
        &self,
        thread: &RegisteredThread,
        file: Handle<FileDescription>,
        f: impl FnOnce(&dyn FileOps, &FileOpContext<'_>) -> Result<R, Errno>,
    ) -> Result<R, Errno> {
        let (meta, flags, fs) = {
            let pin = thread.pin();
            let meta = self.files.meta_lockfree(&pin, file).ok_or(Errno::EBADF)?;
            let flags = self.files.status_flags(&pin, file).ok_or(Errno::EBADF)?;
            let fs = if meta.mount.is_valid() {
                self.mounts.get_fs_for_thread(thread, meta.mount)
            } else {
                None
            };
            (meta, flags, fs)
        };
        let kind = FileKind::from_raw(meta.kind);
        let ops = self.ops.get(kind).ok_or(Errno::ENOSYS)?;
        let pin = thread.pin();
        let offset = self.files.offset_atomic(&pin, file).ok_or(Errno::EBADF)?;
        let ctx = FileOpContext {
            thread,
            file,
            kind,
            flags,
            mount: meta.mount,
            dentry: meta.dentry,
            inode: meta.inode,
            backend_id: meta.backend_id,
            backend_aux: meta.backend_aux,
            offset,
            fs: fs.as_ref(),
        };
        f(ops.as_ref(), &ctx)
    }

    pub fn read(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        buf: &mut [u8],
    ) -> Result<usize, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            ops.read(ctx, buf)
        })
    }

    pub fn pread(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            ops.pread(ctx, offset, buf)
        })
    }

    pub fn write(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        data: &[u8],
    ) -> Result<usize, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            ops.write(ctx, data)
        })
    }

    pub fn pwrite(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            ops.pwrite(ctx, offset, data)
        })
    }

    pub fn lseek(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        whence: SeekFrom,
    ) -> Result<u64, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            ops.lseek(ctx, whence)
        })
    }

    pub fn fstat(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
    ) -> Result<Stat, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| ops.stat(ctx))
    }

    pub fn readdir(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        max_entries: usize,
    ) -> Result<Vec<Dirent>, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            ops.readdir(ctx, max_entries)
        })
    }

    pub fn poll_readiness(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
    ) -> Result<PollEvents, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| Ok(ops.poll_readiness(ctx)))
    }

    pub fn ioctl(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        cmd: u64,
        arg: u64,
    ) -> Result<u64, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            ops.ioctl(ctx, cmd, arg)
        })
    }

    pub fn register_waiter(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        listener: Arc<dyn ReadinessListener>,
    ) -> Result<u64, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            ops.register_waiter(ctx, listener)
        })
    }

    pub fn unregister_waiter(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        token: u64,
    ) -> Result<(), Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            ops.unregister_waiter(ctx, token);
            Ok(())
        })
    }

    // -----------------------------------------------------------------------
    // FD table lifecycle helpers (flush & release strictly outside FdTable lock)
    // -----------------------------------------------------------------------

    pub fn dup(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        old_fd: u32,
    ) -> Result<u32, Errno> {
        fd_table.dup_from(thread, &self.files, old_fd, 0, false)
    }

    pub fn dup2(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        old_fd: u32,
        new_fd: u32,
    ) -> Result<u32, Errno> {
        let (fd, replaced) = fd_table.dup2(thread, &self.files, old_fd, new_fd)?;
        if let Some(old_file) = replaced {
            let _ = self.files.flush(thread, &self.mounts, &self.ops, old_file);
            let _ = self
                .files
                .unpin_and_release(thread, &self.mounts, &self.ops, old_file);
        }
        Ok(fd)
    }

    pub fn dup3(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        old_fd: u32,
        new_fd: u32,
        flags: u32,
    ) -> Result<u32, Errno> {
        let (fd, replaced) = fd_table.dup3(thread, &self.files, old_fd, new_fd, flags)?;
        if let Some(old_file) = replaced {
            let _ = self.files.flush(thread, &self.mounts, &self.ops, old_file);
            let _ = self
                .files
                .unpin_and_release(thread, &self.mounts, &self.ops, old_file);
        }
        Ok(fd)
    }

    /// Close `fd`: removes it from `fd_table`, drops `LockLevel::FdTable`, runs
    /// `FileOps::flush` (propagating flush error to caller), then unpins/releases.
    pub fn close(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
    ) -> Result<(), Errno> {
        let file = fd_table.remove_fd(fd)?;
        let flush_res = self.files.flush(thread, &self.mounts, &self.ops, file);
        let _ = self
            .files
            .unpin_and_release(thread, &self.mounts, &self.ops, file);
        flush_res
    }

    /// Close all `FD_CLOEXEC` descriptors in `fd_table` (on `execve`).
    pub fn close_on_exec(&self, thread: &RegisteredThread, fd_table: &FdTable) -> usize {
        let files = fd_table.take_close_on_exec();
        let count = files.len();
        for f in files {
            let _ = self.files.flush(thread, &self.mounts, &self.ops, f);
            let _ = self
                .files
                .unpin_and_release(thread, &self.mounts, &self.ops, f);
        }
        count
    }

    /// Close all descriptors in `fd_table` (on process exit).
    pub fn close_all_fds(&self, thread: &RegisteredThread, fd_table: &FdTable) {
        let files = fd_table.drain_all();
        for f in files {
            let _ = self.files.flush(thread, &self.mounts, &self.ops, f);
            let _ = self
                .files
                .unpin_and_release(thread, &self.mounts, &self.ops, f);
        }
    }

    /// Clone `fd_table` for `fork(2)`.
    pub fn clone_fd_table(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
    ) -> Result<Arc<FdTable>, Errno> {
        fd_table.clone_table(thread, &self.files)
    }

    fn check_mount_writable(
        &self,
        thread: &RegisteredThread,
        mount: Handle<Mount>,
    ) -> Result<(), Errno> {
        let pin = thread.pin();
        let meta = self
            .mounts
            .meta_lockfree(&pin, mount)
            .ok_or(Errno::ENOENT)?;
        if MountFlags(meta.flags).contains(MountFlags::RDONLY) {
            return Err(Errno::EROFS);
        }
        Ok(())
    }
}

// Keep `S_IFDIR`, `S_IFLNK`, `S_IFREG` and `Ordering` clearly used / re-exported cleanly.
#[allow(dead_code)]
const _MODE_SANITY: (u32, u32, u32) = (S_IFREG, S_IFDIR, S_IFLNK);
#[allow(dead_code)]
const _ORDERING_SANITY: Ordering = Ordering::Acquire;
