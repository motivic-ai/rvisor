use super::{Vfs, child_mode, child_uid, root_exists};
use crate::abi::{
    S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFMT, S_IFREG, S_IFSOCK, S_ISVTX, Stat, is_dir,
    is_symlink,
};
use crate::fd_table::FdTable;
use crate::fs::CreateInodeSpec;
use crate::mount::{PathHandle, PinnedPath};
use crate::ops::FileKind;
use crate::perm::{DacCred, MAY_EXEC, MAY_WRITE};
use crate::walk::{
    LookupFlags, lookup_parent, lookup_parent_with_cred, lookup_path, lookup_path_with_cred,
};
use crate::watch::{FsWatchEventKind, join_watch_path};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{FsContext, Mount};
use rvisor_kernel_table::{Handle, RegisteredThread};

impl Vfs {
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

    /// Resolve `path` relative to `fs_ctx` enforcing intermediate directory search
    /// permissions for `cred` when [`LookupFlags::CHECK_DAC_SEARCH`] is set.
    pub fn lookup_path_with_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        flags: LookupFlags,
        cred: DacCred,
    ) -> Result<PinnedPath, Errno> {
        let (root, cwd) = self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let res = lookup_path_with_cred(
            &self.mounts,
            thread,
            root.as_handle(),
            cwd.as_handle(),
            path,
            flags,
            cred,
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
        self.mkdir_with_cred(thread, fs_ctx, path, mode_perms, DacCred::ROOT)
    }

    pub fn mkdir_with_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        mode_perms: u32,
        cred: DacCred,
    ) -> Result<(), Errno> {
        let umask = self.fs_contexts.umask(fs_ctx)?;
        let (root, cwd) = self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let rp = lookup_parent_with_cred(
            &self.mounts,
            thread,
            root.as_handle(),
            cwd.as_handle(),
            path,
            cred.lookup_flags(),
            cred,
            Some(&self.walk_stats),
        );
        self.mounts.unpin_path(thread, root);
        self.mounts.unpin_path(thread, cwd);
        let rp = rp.map_err(root_exists)?;

        let res = (|| {
            let fs = self
                .mounts
                .get_fs_for_thread(thread, rp.parent.mount)
                .ok_or(Errno::ENOENT)?;
            self.check_namespace_mutable(thread, rp.parent.mount, &fs)?;
            // Linux `do_mkdirat`: check EEXIST (after parent MAY_EXEC) before parent MAY_WRITE.
            if !cred.cap_dac_override {
                if child_mode(thread, &fs, rp.parent.dentry, &rp.name).is_ok() {
                    return Err(Errno::EEXIST);
                }
                let pmeta = fs.read_inode_meta(rp.parent.inode)?;
                cred.check_inode(pmeta.mode, pmeta.uid, pmeta.gid, MAY_WRITE | MAY_EXEC)?;
            }
            let mut spec = CreateInodeSpec::directory(mode_perms & !umask);
            spec.uid = cred.fsuid;
            spec.gid = cred.fsgid;
            let _ = fs.create_entry(thread, rp.parent.dentry, &rp.name, &spec, false)?;
            Ok(())
        })();
        if res.is_ok() {
            self.emit_watch_parent_child(
                thread,
                rp.parent.mount,
                rp.parent.dentry,
                &rp.name,
                FsWatchEventKind::Created,
                true,
            );
        }
        self.unpin_path(thread, rp.parent);
        res
    }

    pub fn rmdir(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
    ) -> Result<(), Errno> {
        self.rmdir_with_cred(thread, fs_ctx, path, DacCred::ROOT)
    }

    pub fn rmdir_with_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        cred: DacCred,
    ) -> Result<(), Errno> {
        let (root, cwd) = self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let rp = lookup_parent_with_cred(
            &self.mounts,
            thread,
            root.as_handle(),
            cwd.as_handle(),
            path,
            cred.lookup_flags(),
            cred,
            Some(&self.walk_stats),
        );
        self.mounts.unpin_path(thread, root);
        self.mounts.unpin_path(thread, cwd);
        let rp = rp?;

        let res = (|| {
            let fs = self
                .mounts
                .get_fs_for_thread(thread, rp.parent.mount)
                .ok_or(Errno::ENOENT)?;
            self.check_namespace_mutable(thread, rp.parent.mount, &fs)?;
            if !cred.cap_dac_override || !cred.cap_fowner {
                let pmeta = fs.read_inode_meta(rp.parent.inode)?;
                if !cred.cap_dac_override {
                    cred.check_inode(pmeta.mode, pmeta.uid, pmeta.gid, MAY_WRITE | MAY_EXEC)?;
                }
                if !cred.cap_fowner
                    && (pmeta.mode & S_ISVTX) != 0
                    && let Ok(entry_uid) = child_uid(thread, &fs, rp.parent.dentry, &rp.name)
                {
                    cred.check_sticky(pmeta.mode, pmeta.uid, entry_uid)?;
                }
            }
            fs.rmdir(thread, rp.parent.dentry, &rp.name)
        })();
        if res.is_ok() {
            self.emit_watch_parent_child(
                thread,
                rp.parent.mount,
                rp.parent.dentry,
                &rp.name,
                FsWatchEventKind::Deleted,
                true,
            );
        }
        self.unpin_path(thread, rp.parent);
        res
    }

    pub fn unlink(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
    ) -> Result<(), Errno> {
        self.unlink_with_cred(thread, fs_ctx, path, DacCred::ROOT)
    }

    pub fn unlink_with_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        cred: DacCred,
    ) -> Result<(), Errno> {
        let (root, cwd) = self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let rp = lookup_parent_with_cred(
            &self.mounts,
            thread,
            root.as_handle(),
            cwd.as_handle(),
            path,
            cred.lookup_flags(),
            cred,
            Some(&self.walk_stats),
        );
        self.mounts.unpin_path(thread, root);
        self.mounts.unpin_path(thread, cwd);
        let rp = match rp {
            Ok(rp) => rp,
            Err(Errno::EBUSY) => return Err(Errno::EISDIR),
            Err(e) => return Err(e),
        };

        let res = (|| {
            if rp.name == b"." || rp.name == b".." {
                return Err(Errno::EISDIR);
            }
            let fs = self
                .mounts
                .get_fs_for_thread(thread, rp.parent.mount)
                .ok_or(Errno::ENOENT)?;
            if rp.trailing_slash {
                let mode = child_mode(thread, &fs, rp.parent.dentry, &rp.name)?;
                return Err(if is_dir(mode) {
                    Errno::EISDIR
                } else {
                    Errno::ENOTDIR
                });
            }
            self.check_namespace_mutable(thread, rp.parent.mount, &fs)?;
            if !cred.cap_dac_override || !cred.cap_fowner {
                let pmeta = fs.read_inode_meta(rp.parent.inode)?;
                if !cred.cap_dac_override {
                    cred.check_inode(pmeta.mode, pmeta.uid, pmeta.gid, MAY_WRITE | MAY_EXEC)?;
                }
                if !cred.cap_fowner
                    && (pmeta.mode & S_ISVTX) != 0
                    && let Ok(entry_uid) = child_uid(thread, &fs, rp.parent.dentry, &rp.name)
                {
                    cred.check_sticky(pmeta.mode, pmeta.uid, entry_uid)?;
                }
            }
            fs.unlink(thread, rp.parent.dentry, &rp.name)
        })();
        if res.is_ok() {
            self.emit_watch_parent_child(
                thread,
                rp.parent.mount,
                rp.parent.dentry,
                &rp.name,
                FsWatchEventKind::Deleted,
                false,
            );
        }
        self.unpin_path(thread, rp.parent);
        res
    }

    /// `mknod(2)`: create a regular file, FIFO, socket or device node; `mode` carries the
    /// type (`0` means regular) and permissions (masked by the umask).
    pub fn mknod(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        mode: u32,
        rdev: u64,
    ) -> Result<(), Errno> {
        self.mknod_with_cred(thread, fs_ctx, path, mode, rdev, DacCred::ROOT)
    }

    pub fn mknod_with_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        mode: u32,
        rdev: u64,
        cred: DacCred,
    ) -> Result<(), Errno> {
        let file_type = match mode & S_IFMT {
            0 => S_IFREG,
            t @ (S_IFREG | S_IFIFO | S_IFSOCK | S_IFCHR | S_IFBLK) => t,
            S_IFDIR => return Err(Errno::EPERM),
            _ => return Err(Errno::EINVAL),
        };
        let perms = mode & 0o7777 & !self.fs_contexts.umask(fs_ctx)?;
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
        let rp = rp.map_err(root_exists)?;

        let res = (|| {
            let fs = self
                .mounts
                .get_fs_for_thread(thread, rp.parent.mount)
                .ok_or(Errno::ENOENT)?;
            if rp.trailing_slash {
                child_mode(thread, &fs, rp.parent.dentry, &rp.name)?;
                return Err(Errno::EEXIST);
            }
            self.check_namespace_mutable(thread, rp.parent.mount, &fs)?;
            let parent = rp.parent.dentry;
            if file_type == S_IFREG {
                if let Some((mut spec, fc)) = fs.prepare_regular_file(thread, perms)? {
                    spec.uid = cred.fsuid;
                    spec.gid = cred.fsgid;
                    if let Err(e) = fs.create_entry(thread, parent, &rp.name, &spec, false) {
                        fs.abort_regular_file(thread, &spec, fc);
                        return Err(e);
                    }
                    return Ok(());
                }
                let backend_id = self.mem_store.alloc_buffer();
                let mut spec = CreateInodeSpec::regular(perms, backend_id);
                spec.uid = cred.fsuid;
                spec.gid = cred.fsgid;
                match fs.create_entry(thread, parent, &rp.name, &spec, true) {
                    Ok((child_dentry, child_inode)) => {
                        if fs.has_backing_mutations()
                            && let Ok(meta) = fs.read_inode_meta(child_inode)
                            && (meta.file_kind != FileKind::REGULAR.raw()
                                || meta.backend_id != backend_id)
                        {
                            self.mem_store.remove_buffer(thread, backend_id);
                        }
                        fs.unpin_dentry(thread, child_dentry);
                    }
                    Err(e) => {
                        self.mem_store.remove_buffer(thread, backend_id);
                        return Err(e);
                    }
                }
                return Ok(());
            }
            let rdev = if matches!(file_type, S_IFCHR | S_IFBLK) {
                rdev
            } else {
                0
            };
            let mut spec = CreateInodeSpec::special(file_type | perms, rdev);
            spec.uid = cred.fsuid;
            spec.gid = cred.fsgid;
            fs.create_entry(thread, parent, &rp.name, &spec, false)
                .map(|_| ())
        })();
        if res.is_ok() {
            self.emit_watch_parent_child(
                thread,
                rp.parent.mount,
                rp.parent.dentry,
                &rp.name,
                FsWatchEventKind::Created,
                false,
            );
        }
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
        self.symlink_with_cred(thread, fs_ctx, target, linkpath, DacCred::ROOT)
    }

    pub fn symlink_with_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        target: &[u8],
        linkpath: &[u8],
        cred: DacCred,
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
        let rp = rp.map_err(root_exists)?;

        let res = (|| {
            if rp.trailing_slash {
                return Err(Errno::EEXIST);
            }
            let fs = self
                .mounts
                .get_fs_for_thread(thread, rp.parent.mount)
                .ok_or(Errno::ENOENT)?;
            self.check_namespace_mutable(thread, rp.parent.mount, &fs)?;
            let mut spec = CreateInodeSpec::symlink(target.to_vec());
            spec.uid = cred.fsuid;
            spec.gid = cred.fsgid;
            let _ = fs.create_entry(thread, rp.parent.dentry, &rp.name, &spec, false)?;
            Ok(())
        })();
        if res.is_ok() {
            self.emit_watch_parent_child(
                thread,
                rp.parent.mount,
                rp.parent.dentry,
                &rp.name,
                FsWatchEventKind::Created,
                false,
            );
        }
        self.unpin_path(thread, rp.parent);
        res
    }

    pub fn readlink(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
    ) -> Result<Vec<u8>, Errno> {
        self.readlink_with_cred(thread, fs_ctx, path, DacCred::ROOT)
    }

    /// `readlink(2)` enforcing DAC directory search permissions for `cred`.
    pub fn readlink_with_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        cred: DacCred,
    ) -> Result<Vec<u8>, Errno> {
        let pinned = self.lookup_path_with_cred(thread, fs_ctx, path, cred.lookup_flags(), cred)?;
        let res = (|| {
            let fs = self
                .mounts
                .get_fs_for_thread(thread, pinned.mount)
                .ok_or(Errno::ENOENT)?;
            let is_sym = {
                let pin = thread.pin();
                fs.inode_mode_lockfree(&pin, pinned.inode)
                    .ok_or(Errno::ENOENT)
                    .map(is_symlink)?
            };
            if !is_sym {
                return Err(Errno::EINVAL);
            }
            fs.readlink_inode(thread, pinned.inode)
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
        self.link_at(thread, fs_ctx, None, oldpath, None, newpath, false)
    }

    /// `linkat(2)`: `old_dir` / `new_dir` (caller-pinned) replace `cwd` as the start of
    /// relative paths; `follow` resolves a trailing symlink in `oldpath` (`AT_SYMLINK_FOLLOW`).
    #[allow(clippy::too_many_arguments)]
    pub fn link_at(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        old_dir: Option<PathHandle>,
        oldpath: &[u8],
        new_dir: Option<PathHandle>,
        newpath: &[u8],
        follow: bool,
    ) -> Result<(), Errno> {
        let (root, cwd) = self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let lookup_flags = if follow {
            LookupFlags::FOLLOW_LAST_SYMLINK
        } else {
            LookupFlags::EMPTY
        };
        let target = self.lookup_path_from(
            thread,
            root.as_handle(),
            old_dir.unwrap_or(cwd.as_handle()),
            oldpath,
            lookup_flags,
        );
        let rp = match &target {
            Ok(_) => lookup_parent(
                &self.mounts,
                thread,
                root.as_handle(),
                new_dir.unwrap_or(cwd.as_handle()),
                newpath,
                Some(&self.walk_stats),
            ),
            Err(e) => Err(*e),
        };
        self.mounts.unpin_path(thread, root);
        self.mounts.unpin_path(thread, cwd);
        let target = target?;
        let rp = match rp {
            Ok(r) => r,
            Err(e) => {
                self.unpin_path(thread, target);
                return Err(root_exists(e));
            }
        };

        let res = (|| {
            if rp.trailing_slash {
                return Err(Errno::ENOTDIR);
            }
            if target.mount != rp.parent.mount {
                return Err(Errno::EXDEV);
            }
            let fs = self
                .mounts
                .get_fs_for_thread(thread, rp.parent.mount)
                .ok_or(Errno::ENOENT)?;
            self.check_namespace_mutable(thread, rp.parent.mount, &fs)?;
            let _ = fs.link_inode(thread, rp.parent.dentry, &rp.name, target.inode, false)?;
            Ok(())
        })();
        if res.is_ok() {
            self.emit_watch_parent_child(
                thread,
                rp.parent.mount,
                rp.parent.dentry,
                &rp.name,
                FsWatchEventKind::Created,
                false,
            );
        }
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
        self.rename_at(thread, fs_ctx, None, oldpath, None, newpath, flags)
    }

    /// `renameat2(2)`: `old_dir` / `new_dir` (caller-pinned) replace `cwd` as the start
    /// of relative paths.
    #[allow(clippy::too_many_arguments)]
    pub fn rename_at(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        old_dir: Option<PathHandle>,
        oldpath: &[u8],
        new_dir: Option<PathHandle>,
        newpath: &[u8],
        flags: u32,
    ) -> Result<(), Errno> {
        self.rename_at_with_cred(
            thread,
            fs_ctx,
            old_dir,
            oldpath,
            new_dir,
            newpath,
            flags,
            DacCred::ROOT,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn rename_at_with_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        old_dir: Option<PathHandle>,
        oldpath: &[u8],
        new_dir: Option<PathHandle>,
        newpath: &[u8],
        flags: u32,
        cred: DacCred,
    ) -> Result<(), Errno> {
        let (root, cwd) = self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let extra = cred.lookup_flags();
        let old_rp = lookup_parent_with_cred(
            &self.mounts,
            thread,
            root.as_handle(),
            old_dir.unwrap_or(cwd.as_handle()),
            oldpath,
            extra,
            cred,
            Some(&self.walk_stats),
        );
        let new_rp = match &old_rp {
            Ok(_) => lookup_parent_with_cred(
                &self.mounts,
                thread,
                root.as_handle(),
                new_dir.unwrap_or(cwd.as_handle()),
                newpath,
                extra,
                cred,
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
                return Err(if flags & crate::abi::RENAME_NOREPLACE != 0 {
                    root_exists(e)
                } else {
                    e
                });
            }
        };

        let mut did_rename = false;
        let mut renamed_is_dir = false;
        let res = (|| {
            // Linux `do_renameat2`: `.` and `..` final components fail before mount
            // writability / `EXDEV` checks (`EEXIST` for `newpath` with `RENAME_NOREPLACE`,
            // `EBUSY` otherwise).
            if old_rp.name == b"." || old_rp.name == b".." {
                return Err(Errno::EBUSY);
            }
            if new_rp.name == b"." || new_rp.name == b".." {
                return Err(if flags & crate::abi::RENAME_NOREPLACE != 0 {
                    Errno::EEXIST
                } else {
                    Errno::EBUSY
                });
            }
            if old_rp.parent.mount != new_rp.parent.mount {
                return Err(Errno::EXDEV);
            }
            let fs = self
                .mounts
                .get_fs_for_thread(thread, old_rp.parent.mount)
                .ok_or(Errno::ENOENT)?;
            if !cred.cap_dac_override || !cred.cap_fowner {
                let old_meta = fs.read_inode_meta(old_rp.parent.inode)?;
                if !cred.cap_dac_override {
                    cred.check_inode(
                        old_meta.mode,
                        old_meta.uid,
                        old_meta.gid,
                        MAY_WRITE | MAY_EXEC,
                    )?;
                }
                if !cred.cap_fowner
                    && (old_meta.mode & S_ISVTX) != 0
                    && let Ok(src_uid) = child_uid(thread, &fs, old_rp.parent.dentry, &old_rp.name)
                {
                    cred.check_sticky(old_meta.mode, old_meta.uid, src_uid)?;
                }
                let new_meta = if new_rp.parent.inode != old_rp.parent.inode {
                    let m = fs.read_inode_meta(new_rp.parent.inode)?;
                    if !cred.cap_dac_override {
                        cred.check_inode(m.mode, m.uid, m.gid, MAY_WRITE | MAY_EXEC)?;
                    }
                    m
                } else {
                    old_meta
                };
                if !cred.cap_fowner
                    && (flags & crate::abi::RENAME_NOREPLACE) == 0
                    && (new_meta.mode & S_ISVTX) != 0
                    && let Ok(dst_uid) = child_uid(thread, &fs, new_rp.parent.dentry, &new_rp.name)
                {
                    cred.check_sticky(new_meta.mode, new_meta.uid, dst_uid)?;
                }
            }
            // Same-dentry no-op rename succeeds before read-only / non-mutable FS checks
            // (matches Linux `/sys` where `rename(p, p)` returns 0).
            if flags == 0
                && old_rp.parent.dentry == new_rp.parent.dentry
                && old_rp.name == new_rp.name
            {
                let mode = child_mode(thread, &fs, old_rp.parent.dentry, &old_rp.name)?;
                if (old_rp.trailing_slash || new_rp.trailing_slash) && !is_dir(mode) {
                    return Err(Errno::ENOTDIR);
                }
                return Ok(());
            }
            self.check_namespace_mutable(thread, old_rp.parent.mount, &fs)?;
            fs.rename_with_slash(
                thread,
                old_rp.parent.dentry,
                &old_rp.name,
                new_rp.parent.dentry,
                &new_rp.name,
                flags,
                old_rp.trailing_slash,
                new_rp.trailing_slash,
            )?;
            did_rename = true;
            if self.watches.has_watchers() {
                renamed_is_dir =
                    child_mode(thread, &fs, new_rp.parent.dentry, &new_rp.name).is_ok_and(is_dir);
            }
            Ok(())
        })();
        if res.is_ok()
            && did_rename
            && self.watches.has_watchers()
            && let (Some(old_parent), Some(new_parent)) = (
                self.mounts
                    .resolve_dentry_path(thread, old_rp.parent.mount, old_rp.parent.dentry),
                self.mounts
                    .resolve_dentry_path(thread, new_rp.parent.mount, new_rp.parent.dentry),
            )
        {
            let src_path = join_watch_path(&old_parent, &old_rp.name);
            let dst_path = join_watch_path(&new_parent, &new_rp.name);
            self.watches.emit(
                FsWatchEventKind::Renamed,
                dst_path,
                Some(src_path),
                renamed_is_dir,
            );
        }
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
        self.stat_with_cred(thread, fs_ctx, path, DacCred::ROOT)
    }

    pub fn stat_with_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        cred: DacCred,
    ) -> Result<Stat, Errno> {
        self.stat_with_flags_cred(
            thread,
            fs_ctx,
            path,
            LookupFlags::FOLLOW_LAST_SYMLINK | cred.lookup_flags(),
            cred,
        )
    }

    pub fn lstat(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
    ) -> Result<Stat, Errno> {
        self.lstat_with_cred(thread, fs_ctx, path, DacCred::ROOT)
    }

    pub fn lstat_with_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        cred: DacCred,
    ) -> Result<Stat, Errno> {
        self.stat_with_flags_cred(thread, fs_ctx, path, cred.lookup_flags(), cred)
    }

    fn stat_with_flags_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        flags: LookupFlags,
        cred: DacCred,
    ) -> Result<Stat, Errno> {
        let pinned = self.lookup_path_with_cred(thread, fs_ctx, path, flags, cred)?;
        let res = self
            .mounts
            .get_fs_for_thread(thread, pinned.mount)
            .ok_or(Errno::ENOENT)
            .and_then(|fs| fs.stat_inode(pinned.inode));
        self.unpin_path(thread, pinned);
        res
    }

    /// `stat` plus `statx` mount attributes ([`Self::mount_attrs`]) of `path`.
    pub fn stat_with_mount(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        follow: bool,
    ) -> Result<(Stat, Option<(u64, bool)>), Errno> {
        self.stat_with_mount_cred(thread, fs_ctx, path, follow, DacCred::ROOT)
    }

    /// `stat` plus `statx` mount attributes enforcing DAC directory search for `cred`.
    pub fn stat_with_mount_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        follow: bool,
        cred: DacCred,
    ) -> Result<(Stat, Option<(u64, bool)>), Errno> {
        let flags = if follow {
            LookupFlags::FOLLOW_LAST_SYMLINK
        } else {
            LookupFlags::EMPTY
        } | cred.lookup_flags();
        let pinned = self.lookup_path_with_cred(thread, fs_ctx, path, flags, cred)?;
        let res = self
            .mounts
            .get_fs_for_thread(thread, pinned.mount)
            .ok_or(Errno::ENOENT)
            .and_then(|fs| fs.stat_inode(pinned.inode))
            .map(|st| (st, self.mount_attrs(thread, pinned.mount, pinned.dentry)));
        self.unpin_path(thread, pinned);
        res
    }

    /// `fstat` plus `statx` mount attributes ([`Self::mount_attrs`]) of `fd`.
    pub fn fstat_with_mount(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
    ) -> Result<(Stat, Option<(u64, bool)>), Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            let st = ops.stat(ctx)?;
            let attrs = ctx
                .mount
                .is_valid()
                .then(|| self.mount_attrs(thread, ctx.mount, ctx.dentry))
                .flatten();
            Ok((st, attrs))
        })
    }

    /// `(stx_mnt_id, STATX_ATTR_MOUNT_ROOT)` for `dentry` reached through `mount`.
    pub fn mount_attrs(
        &self,
        thread: &RegisteredThread,
        mount: Handle<Mount>,
        dentry: Handle<rvisor_kernel_core::kind::Dentry>,
    ) -> Option<(u64, bool)> {
        let pin = thread.pin();
        let meta = self.mounts.meta_lockfree(&pin, mount)?;
        Some((u64::from(mount.index) + 1, meta.root_dentry == dentry))
    }
}
