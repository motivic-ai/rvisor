use super::Vfs;
use crate::abi::{OpenFlags, S_ALLPERMS, S_IFMT, UtimeSpec, is_dir, is_reg};
use crate::devfs::CHAR_DEV_ZERO;
use crate::fd_table::FdTable;
use crate::fs::{BackingSetattr, DENTRY_FLAG_DEAD, DENTRY_FLAG_UNLINKED, Filesystem};
use crate::mount::PathHandle;
use crate::ops::FileKind;
use crate::perm::{DacCred, MAY_WRITE, clear_suid_sgid_bits};
use crate::walk::LookupFlags;
use crate::watch::FsWatchEventKind;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::host;
use rvisor_kernel_core::kind::{Dentry, FileContent, FsContext, Mount};
use rvisor_kernel_mm::VmaOrigin;
use rvisor_kernel_table::{Handle, RegisteredThread};

impl Vfs {
    // -----------------------------------------------------------------------
    // Metadata mutations: truncate / ftruncate, chmod / fchmod, utimens / futimens
    // -----------------------------------------------------------------------

    /// Truncate or extend the regular file at `path` to `new_len` bytes.
    pub fn truncate(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        new_len: u64,
    ) -> Result<(), Errno> {
        self.truncate_with_cred(thread, fs_ctx, path, new_len, DacCred::ROOT)
    }

    /// Truncate or extend `path` enforcing DAC permissions and `CAP_FSETID` setuid clearing.
    pub fn truncate_with_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        new_len: u64,
        cred: DacCred,
    ) -> Result<(), Errno> {
        let target = self.lookup_path_with_cred(
            thread,
            fs_ctx,
            path,
            LookupFlags::FOLLOW_LAST_SYMLINK | cred.lookup_flags(),
            cred,
        )?;
        let res = (|| {
            let fs = self
                .mounts
                .get_fs_for_thread(thread, target.mount)
                .ok_or(Errno::ENOENT)?;
            let meta = fs.read_inode_meta(target.inode)?;
            if is_dir(meta.mode) {
                return Err(Errno::EISDIR);
            }
            if !is_reg(meta.mode) {
                return Err(Errno::EINVAL);
            }
            self.check_mount_writable(thread, target.mount)?;
            cred.check_inode(meta.mode, meta.uid, meta.gid, MAY_WRITE)?;
            let kill_suid = !cred.cap_fsetid;
            let kind = FileKind::from_raw(meta.file_kind);
            if fs.has_backing_mutations() {
                let truncatable_kind = kind == FileKind::REGULAR
                    || kind == FileKind::EXTENT_FILE
                    || kind.raw() >= FileKind::CUSTOM_BASE;
                if !truncatable_kind {
                    return Err(Errno::EINVAL);
                }
                fs.setattr_in_backing(
                    thread,
                    target.inode,
                    &BackingSetattr {
                        size: Some(new_len),
                        ..BackingSetattr::default()
                    },
                )?;
            }
            if fs.truncate_inode(thread, target.inode, new_len)? {
                if kill_suid {
                    let _ = fs.update_inode_meta(target.inode, |m| {
                        m.mode = clear_suid_sgid_bits(m.mode);
                    });
                }
                fs.set_dentry_evictable(thread, target.dentry, false);
                return Ok(());
            }
            if kind == FileKind::REGULAR {
                self.mem_store
                    .truncate_with_fs(meta.backend_id, new_len, Some(&fs))?;
                let now = host().realtime_nanos();
                return fs.update_inode_meta(target.inode, |m| {
                    m.size = self.mem_store.file_size(meta.backend_id).unwrap_or(new_len);
                    if kill_suid {
                        m.mode = clear_suid_sgid_bits(m.mode);
                    }
                    m.mtime_ns = now;
                    m.ctime_ns = now;
                });
            }
            if fs.has_backing_mutations() && kind.raw() >= FileKind::CUSTOM_BASE {
                let now = host().realtime_nanos();
                return fs.update_inode_meta(target.inode, |m| {
                    m.size = new_len;
                    if kill_suid {
                        m.mode = clear_suid_sgid_bits(m.mode);
                    }
                    m.mtime_ns = now;
                    m.ctime_ns = now;
                });
            }
            Err(Errno::EINVAL)
        })();
        if res.is_ok() {
            self.emit_watch_dentry(
                thread,
                target.mount,
                target.dentry,
                FsWatchEventKind::Modified,
                false,
            );
        }
        self.unpin_path(thread, target);
        res
    }

    /// Truncate or extend the open regular file `fd` to `new_len` bytes (`ftruncate`).
    pub fn ftruncate(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        new_len: u64,
    ) -> Result<(), Errno> {
        self.ftruncate_with_cred(thread, fd_table, fd, new_len, DacCred::ROOT)
    }

    /// Truncate or extend open regular file `fd`, clearing setuid/setgid unless `CAP_FSETID`.
    pub fn ftruncate_with_cred(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        new_len: u64,
        cred: DacCred,
    ) -> Result<(), Errno> {
        let kill_suid = !cred.cap_fsetid;
        self.with_pinned_fd_meta(thread, fd_table, fd, |_handle, meta, flags, _off, fs| {
            let res = (|| {
                if !flags.is_writable() {
                    return Err(Errno::EINVAL);
                }
                let fs = fs.ok_or(Errno::EINVAL)?;
                let kind = FileKind::from_raw(meta.kind);
                if !is_reg(fs.read_inode_meta(meta.inode)?.mode) {
                    return Err(Errno::EINVAL);
                }
                if meta.mount.is_valid() {
                    self.check_mount_writable(thread, meta.mount)?;
                }
                if fs.has_backing_mutations() {
                    let truncatable_kind = kind == FileKind::REGULAR
                        || kind == FileKind::EXTENT_FILE
                        || kind.raw() >= FileKind::CUSTOM_BASE;
                    if !truncatable_kind {
                        return Err(Errno::EINVAL);
                    }
                    fs.setattr_in_backing(
                        thread,
                        meta.inode,
                        &BackingSetattr {
                            size: Some(new_len),
                            ..BackingSetattr::default()
                        },
                    )?;
                }
                if fs.truncate_inode(thread, meta.inode, new_len)? {
                    if kill_suid {
                        let _ = fs.update_inode_meta(meta.inode, |m| {
                            m.mode = clear_suid_sgid_bits(m.mode);
                        });
                    }
                    if meta.dentry.is_valid() {
                        fs.set_dentry_evictable(thread, meta.dentry, false);
                    }
                    return Ok(());
                }
                if kind == FileKind::REGULAR {
                    self.mem_store
                        .truncate_with_fs(meta.backend_id, new_len, Some(fs))?;
                    let now = host().realtime_nanos();
                    return fs.update_inode_meta(meta.inode, |m| {
                        m.size = self.mem_store.file_size(meta.backend_id).unwrap_or(new_len);
                        if kill_suid {
                            m.mode = clear_suid_sgid_bits(m.mode);
                        }
                        m.mtime_ns = now;
                        m.ctime_ns = now;
                    });
                }
                if fs.has_backing_mutations() && kind.raw() >= FileKind::CUSTOM_BASE {
                    let now = host().realtime_nanos();
                    return fs.update_inode_meta(meta.inode, |m| {
                        m.size = new_len;
                        if kill_suid {
                            m.mode = clear_suid_sgid_bits(m.mode);
                        }
                        m.mtime_ns = now;
                        m.ctime_ns = now;
                    });
                }
                Err(Errno::EINVAL)
            })();
            if res.is_ok() {
                self.emit_watch_dentry(
                    thread,
                    meta.mount,
                    meta.dentry,
                    FsWatchEventKind::Modified,
                    false,
                );
            }
            res
        })
    }

    /// Update permission mode bits on `path` (`chmod`, preserving `S_IFMT`).
    pub fn chmod(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        mode_perms: u32,
    ) -> Result<(), Errno> {
        let target = self.lookup_path(thread, fs_ctx, path, LookupFlags::FOLLOW_LAST_SYMLINK)?;
        let res = (|| {
            self.check_mount_writable(thread, target.mount)?;
            let fs = self
                .mounts
                .get_fs_for_thread(thread, target.mount)
                .ok_or(Errno::ENOENT)?;
            if fs.has_backing_mutations() {
                let cur_mode = fs.read_inode_meta(target.inode)?.mode;
                let new_mode = (cur_mode & S_IFMT) | (mode_perms & S_ALLPERMS);
                fs.setattr_in_backing(
                    thread,
                    target.inode,
                    &BackingSetattr {
                        mode: Some(new_mode),
                        ..BackingSetattr::default()
                    },
                )?;
            }
            let now = host().realtime_nanos();
            let (updated_pts, target_is_dir) = fs.update_inode_meta(target.inode, |m| {
                m.mode = (m.mode & S_IFMT) | (mode_perms & S_ALLPERMS);
                m.ctime_ns = now;
                (
                    (m.file_kind == FileKind::PTY_SLAVE.raw()).then_some((
                        m.backend_id,
                        m.mode & S_ALLPERMS,
                        m.uid,
                        m.gid,
                    )),
                    is_dir(m.mode),
                )
            })?;
            if let Some((pty_id, mode, uid, gid)) = updated_pts {
                self.ptys.set_pts_metadata(pty_id, mode, uid, gid);
            }
            fs.notify_metadata_changed(thread, Some(target.dentry), target.inode);
            Ok(target_is_dir)
        })();
        if let Ok(target_is_dir) = res {
            self.emit_watch_dentry(
                thread,
                target.mount,
                target.dentry,
                FsWatchEventKind::AttrChanged,
                target_is_dir,
            );
        }
        self.unpin_path(thread, target);
        res.map(|_| ())
    }

    /// Update permission mode bits on open descriptor `fd` (`fchmod`).
    pub fn fchmod(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        mode_perms: u32,
    ) -> Result<(), Errno> {
        self.with_pinned_fd_meta(thread, fd_table, fd, |_handle, meta, flags, _off, fs| {
            if flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            if meta.mount.is_valid() {
                self.check_mount_writable(thread, meta.mount)?;
            }
            let fs = fs.ok_or(Errno::EINVAL)?;
            if fs.has_backing_mutations() {
                let cur_mode = fs.read_inode_meta(meta.inode)?.mode;
                let new_mode = (cur_mode & S_IFMT) | (mode_perms & S_ALLPERMS);
                fs.setattr_in_backing(
                    thread,
                    meta.inode,
                    &BackingSetattr {
                        mode: Some(new_mode),
                        ..BackingSetattr::default()
                    },
                )?;
            }
            let now = host().realtime_nanos();
            let (updated_pts, target_is_dir) = fs.update_inode_meta(meta.inode, |m| {
                m.mode = (m.mode & S_IFMT) | (mode_perms & S_ALLPERMS);
                m.ctime_ns = now;
                (
                    (m.file_kind == FileKind::PTY_SLAVE.raw()).then_some((
                        m.backend_id,
                        m.mode & S_ALLPERMS,
                        m.uid,
                        m.gid,
                    )),
                    is_dir(m.mode),
                )
            })?;
            if let Some((pty_id, mode, uid, gid)) = updated_pts {
                self.ptys.set_pts_metadata(pty_id, mode, uid, gid);
            }
            fs.notify_metadata_changed(
                thread,
                meta.dentry.is_valid().then_some(meta.dentry),
                meta.inode,
            );
            self.emit_watch_dentry(
                thread,
                meta.mount,
                meta.dentry,
                FsWatchEventKind::AttrChanged,
                target_is_dir,
            );
            Ok(())
        })
    }

    /// Update owner `uid` and/or `gid` on `path` (`chown` / `lchown`).
    pub fn chown(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        uid: Option<u32>,
        gid: Option<u32>,
        follow_symlink: bool,
    ) -> Result<(), Errno> {
        let flags = if follow_symlink {
            LookupFlags::FOLLOW_LAST_SYMLINK
        } else {
            LookupFlags::EMPTY
        };
        let target = self.lookup_path(thread, fs_ctx, path, flags)?;
        let res = (|| {
            self.check_mount_writable(thread, target.mount)?;
            let fs = self
                .mounts
                .get_fs_for_thread(thread, target.mount)
                .ok_or(Errno::ENOENT)?;
            if fs.has_backing_mutations() {
                fs.setattr_in_backing(
                    thread,
                    target.inode,
                    &BackingSetattr {
                        uid,
                        gid,
                        ..BackingSetattr::default()
                    },
                )?;
            }
            let now = host().realtime_nanos();
            let (updated_pts, target_is_dir) = fs.update_inode_meta(target.inode, |m| {
                if let Some(u) = uid {
                    m.uid = u;
                }
                if let Some(g) = gid {
                    m.gid = g;
                }
                if uid.is_some() || gid.is_some() {
                    m.mode = clear_suid_sgid_bits(m.mode);
                    m.ctime_ns = now;
                }
                (
                    (m.file_kind == FileKind::PTY_SLAVE.raw()).then_some((
                        m.backend_id,
                        m.mode & S_ALLPERMS,
                        m.uid,
                        m.gid,
                    )),
                    is_dir(m.mode),
                )
            })?;
            if let Some((pty_id, mode, uid, gid)) = updated_pts {
                self.ptys.set_pts_metadata(pty_id, mode, uid, gid);
            }
            fs.notify_metadata_changed(thread, Some(target.dentry), target.inode);
            Ok(target_is_dir)
        })();
        if let Ok(target_is_dir) = res {
            self.emit_watch_dentry(
                thread,
                target.mount,
                target.dentry,
                FsWatchEventKind::AttrChanged,
                target_is_dir,
            );
        }
        self.unpin_path(thread, target);
        res.map(|_| ())
    }

    /// Update owner `uid` and/or `gid` on open descriptor `fd` (`fchown`).
    pub fn fchown(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> Result<(), Errno> {
        self.with_pinned_fd_meta(thread, fd_table, fd, |_handle, meta, flags, _off, fs| {
            if flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            if meta.mount.is_valid() {
                self.check_mount_writable(thread, meta.mount)?;
            }
            let fs = fs.ok_or(Errno::EINVAL)?;
            if fs.has_backing_mutations() {
                fs.setattr_in_backing(
                    thread,
                    meta.inode,
                    &BackingSetattr {
                        uid,
                        gid,
                        ..BackingSetattr::default()
                    },
                )?;
            }
            let now = host().realtime_nanos();
            let (updated_pts, target_is_dir) = fs.update_inode_meta(meta.inode, |m| {
                if let Some(u) = uid {
                    m.uid = u;
                }
                if let Some(g) = gid {
                    m.gid = g;
                }
                if uid.is_some() || gid.is_some() {
                    m.mode = clear_suid_sgid_bits(m.mode);
                    m.ctime_ns = now;
                }
                (
                    (m.file_kind == FileKind::PTY_SLAVE.raw()).then_some((
                        m.backend_id,
                        m.mode & S_ALLPERMS,
                        m.uid,
                        m.gid,
                    )),
                    is_dir(m.mode),
                )
            })?;
            if let Some((pty_id, mode, uid, gid)) = updated_pts {
                self.ptys.set_pts_metadata(pty_id, mode, uid, gid);
            }
            fs.notify_metadata_changed(
                thread,
                meta.dentry.is_valid().then_some(meta.dentry),
                meta.inode,
            );
            self.emit_watch_dentry(
                thread,
                meta.mount,
                meta.dentry,
                FsWatchEventKind::AttrChanged,
                target_is_dir,
            );
            Ok(())
        })
    }

    /// Update `atime` and/or `mtime` on `path` (`utimensat`).
    pub fn utimens(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        atime: UtimeSpec,
        mtime: UtimeSpec,
        follow_symlink: bool,
    ) -> Result<(), Errno> {
        let flags = if follow_symlink {
            LookupFlags::FOLLOW_LAST_SYMLINK
        } else {
            LookupFlags::EMPTY
        };
        let target = self.lookup_path(thread, fs_ctx, path, flags)?;
        let res = (|| {
            self.check_mount_writable(thread, target.mount)?;
            let fs = self
                .mounts
                .get_fs_for_thread(thread, target.mount)
                .ok_or(Errno::ENOENT)?;
            if fs.has_backing_mutations() {
                fs.setattr_in_backing(
                    thread,
                    target.inode,
                    &BackingSetattr {
                        atime,
                        mtime,
                        ..BackingSetattr::default()
                    },
                )?;
            }
            let target_is_dir = apply_utimens(&fs, target.inode, atime, mtime)?;
            fs.notify_metadata_changed(thread, Some(target.dentry), target.inode);
            Ok(target_is_dir)
        })();
        if let Ok(target_is_dir) = res {
            self.emit_watch_dentry(
                thread,
                target.mount,
                target.dentry,
                FsWatchEventKind::AttrChanged,
                target_is_dir,
            );
        }
        self.unpin_path(thread, target);
        res.map(|_| ())
    }

    /// Update `atime` and/or `mtime` on open descriptor `fd` (`futimens`).
    pub fn futimens(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        atime: UtimeSpec,
        mtime: UtimeSpec,
    ) -> Result<(), Errno> {
        self.with_pinned_fd_meta(thread, fd_table, fd, |_handle, meta, flags, _off, fs| {
            if flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            if meta.mount.is_valid() {
                self.check_mount_writable(thread, meta.mount)?;
            }
            let fs = fs.ok_or(Errno::EINVAL)?;
            if fs.has_backing_mutations() {
                fs.setattr_in_backing(
                    thread,
                    meta.inode,
                    &BackingSetattr {
                        atime,
                        mtime,
                        ..BackingSetattr::default()
                    },
                )?;
            }
            let target_is_dir = apply_utimens(fs, meta.inode, atime, mtime)?;
            fs.notify_metadata_changed(
                thread,
                meta.dentry.is_valid().then_some(meta.dentry),
                meta.inode,
            );
            self.emit_watch_dentry(
                thread,
                meta.mount,
                meta.dentry,
                FsWatchEventKind::AttrChanged,
                target_is_dir,
            );
            Ok(())
        })
    }

    /// Return the `rvisor-kernel-mm` `Handle<FileContent>` attached to the open descriptor `fd`
    /// (for `mmap(2)`). A `MemFs` / `TmpFs` file moves into the content host here, on its
    /// first `mmap`, if the VFS has one ([`Self::with_content_host`]).
    pub fn file_content_for_fd(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
    ) -> Result<Option<Handle<FileContent>>, Errno> {
        self.with_file_ops(thread, fd_table, fd, |_ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            let Some(fs) = ctx.fs else {
                return Ok(None);
            };
            let fc = fs.file_content_of(&thread.pin(), ctx.inode);
            if fc.is_none() && ctx.kind == FileKind::REGULAR {
                return self
                    .mem_store
                    .file_content(thread, ctx.backend_id, fs, ctx.inode);
            }
            Ok(fc)
        })
    }

    /// Build [`VmaOrigin`] metadata for an open descriptor being mapped via `mmap(2)`
    /// or `execve(2)`.
    pub fn vma_origin_for_fd(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        shared: bool,
        override_path: Option<&str>,
    ) -> Result<Option<VmaOrigin>, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            let st = ops.stat(ctx).ok().or_else(|| {
                let fs = ctx.fs?;
                ctx.inode
                    .is_valid()
                    .then(|| fs.stat_inode(ctx.inode).ok())?
            });
            let (dev, ino) = st.map_or((0, 0), |s| (s.dev, s.ino));
            let has_dentry = ctx.mount.is_valid() && ctx.dentry.is_valid();
            let resolved_path = override_path.map(str::to_string).or_else(|| {
                has_dentry
                    .then(|| {
                        self.mounts
                            .resolve_dentry_path(thread, ctx.mount, ctx.dentry)
                    })
                    .flatten()
            });

            if ctx.kind == FileKind::MEMFD {
                let path =
                    resolved_path.unwrap_or_else(|| format!("/memfd:anon-{}", ctx.backend_id));
                return Ok(Some(VmaOrigin::new(
                    path,
                    dev,
                    ino,
                    Handle::INVALID,
                    Handle::INVALID,
                    true,
                )));
            }

            let is_dev_zero = ctx.kind == FileKind::CHAR_DEV && ctx.backend_id == CHAR_DEV_ZERO;
            if is_dev_zero && shared {
                let path = resolved_path.unwrap_or_else(|| "/dev/zero".to_string());
                return Ok(Some(VmaOrigin::new(
                    path,
                    dev,
                    ino,
                    Handle::INVALID,
                    Handle::INVALID,
                    true,
                )));
            }

            let path = if is_dev_zero {
                resolved_path.unwrap_or_else(|| "/dev/zero".to_string())
            } else {
                let Some(path) = resolved_path else {
                    return Ok(None);
                };
                path
            };

            // Only track live `(mount, dentry)` when `override_path` was not used, so
            // live path reconstruction on rename never clobbers an explicit `DeviceMapping::path`.
            let track_dentry = has_dentry && override_path.is_none();
            let deleted = track_dentry
                && ctx.fs.is_some_and(|fs| {
                    let pin = thread.pin();
                    fs.dentry_pin_word(&pin, ctx.dentry)
                        .is_none_or(|w| (w & (DENTRY_FLAG_UNLINKED | DENTRY_FLAG_DEAD)) != 0)
                });
            Ok(Some(VmaOrigin::new(
                path,
                dev,
                ino,
                if track_dentry {
                    ctx.mount
                } else {
                    Handle::INVALID
                },
                if track_dentry {
                    ctx.dentry
                } else {
                    Handle::INVALID
                },
                deleted,
            )))
        })
    }

    /// Build [`VmaOrigin`] metadata by resolving `path` through `fs_ctx` (used for
    /// cold-booted in-memory ELF images mirrored into the rootfs).
    pub fn vma_origin_for_path(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
    ) -> Option<VmaOrigin> {
        let pinned = self
            .lookup_path(thread, fs_ctx, path, LookupFlags::FOLLOW_LAST_SYMLINK)
            .ok()?;
        let res = (|| {
            let fs = self.mounts.get_fs_for_thread(thread, pinned.mount)?;
            let st = fs.stat_inode(pinned.inode).ok()?;
            let resolved = self
                .mounts
                .resolve_dentry_path(thread, pinned.mount, pinned.dentry)?;
            let deleted = {
                let pin = thread.pin();
                fs.dentry_pin_word(&pin, pinned.dentry)
                    .is_none_or(|w| (w & (DENTRY_FLAG_UNLINKED | DENTRY_FLAG_DEAD)) != 0)
            };
            Some(VmaOrigin::new(
                resolved,
                st.dev,
                st.ino,
                pinned.mount,
                pinned.dentry,
                deleted,
            ))
        })();
        self.unpin_path(thread, pinned);
        res
    }

    /// Return `true` if `dentry` on `mount` has been unlinked since it was recorded.
    pub fn is_dentry_unlinked(
        &self,
        thread: &RegisteredThread,
        mount: Handle<Mount>,
        dentry: Handle<Dentry>,
        path: &str,
        dev: u64,
        ino: u64,
    ) -> bool {
        if !mount.is_valid() || !dentry.is_valid() {
            return false;
        }
        let Some(fs) = self.mounts.get_fs_for_thread(thread, mount) else {
            return true;
        };
        {
            let pin = thread.pin();
            if let Some(word) = fs.dentry_pin_word(&pin, dentry) {
                return (word & (DENTRY_FLAG_UNLINKED | DENTRY_FLAG_DEAD)) != 0;
            }
        }
        // Dentry slot was freed (either unlinked + closed, or evicted from a read-through
        // cache): re-check `path` from root without following the final symlink.
        let root_mount = self.mounts.root_mount();
        if !root_mount.is_valid() {
            return true;
        }
        let Some(root_fs) = self.mounts.get_fs_for_thread(thread, root_mount) else {
            return true;
        };
        let root = PathHandle {
            mount: root_mount,
            dentry: root_fs.root_dentry(),
            inode: root_fs.root_inode(),
        };
        let Ok(pinned) =
            self.lookup_path_from(thread, root, root, path.as_bytes(), LookupFlags::EMPTY)
        else {
            return true;
        };
        let same = self
            .mounts
            .get_fs_for_thread(thread, pinned.mount)
            .and_then(|f| f.stat_inode(pinned.inode).ok())
            .is_some_and(|st| st.dev == dev && st.ino == ino);
        self.unpin_path(thread, pinned);
        !same
    }
}

fn apply_utimens(
    fs: &Filesystem,
    inode: Handle<rvisor_kernel_core::kind::Inode>,
    atime: UtimeSpec,
    mtime: UtimeSpec,
) -> Result<bool, Errno> {
    let now = host().realtime_nanos();
    fs.update_inode_meta(inode, |m| {
        match atime {
            UtimeSpec::Omit => {}
            UtimeSpec::Now => m.atime_ns = now,
            UtimeSpec::Set(ts) => m.atime_ns = ts,
        }
        match mtime {
            UtimeSpec::Omit => {}
            UtimeSpec::Now => m.mtime_ns = now,
            UtimeSpec::Set(ts) => m.mtime_ns = ts,
        }
        if !matches!((atime, mtime), (UtimeSpec::Omit, UtimeSpec::Omit)) {
            m.ctime_ns = now;
        }
        is_dir(m.mode)
    })
}
