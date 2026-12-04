//! Core zero-fork direct filesystem CRUD and watch operations over [`Vfs`].

use super::stream::{AtomicCommit, DirectReadStream, DirectWriteStream};
use super::types::{
    DirectDirEntry, DirectFileKind, DirectFsOptions, DirectMkdirOptions, DirectMvOptions,
    DirectRmOptions, DirectStat, DirectWatchOptions, DirectWriteOptions, validate_direct_path,
};
use crate::abi::{OpenFlags, RENAME_NOREPLACE, is_dir, is_symlink};
use crate::fd_table::FdTable;
use crate::perm::{DacCred, MAY_EXEC, MAY_READ};
use crate::vfs::Vfs;
use crate::walk::LookupFlags;
use crate::watch::{FsWatchSubscription, normalize_watch_path};
use core::sync::atomic::{AtomicU64, Ordering};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use std::sync::Arc;

/// Maximum directory nesting depth for recursive `rm`.
const MAX_RM_DEPTH: usize = 128;
/// Chunk size used by [`DirectFsHandle::read_all`].
const READ_ALL_CHUNK: usize = 16 * 1024;
/// Maximum `O_EXCL` temp-name collision retries for atomic writes.
const MAX_ATOMIC_TEMP_RETRIES: usize = 16;

static NEXT_ATOMIC_SEQ: AtomicU64 = AtomicU64::new(1);

/// In-process, zero-fork handle to a sandbox's [`Vfs`].
///
/// Every path is resolved against a fresh root [`FsContext`] (`umask = 0`,
/// `root == cwd == /`) so relative paths stay inside `/` and `..` cannot escape
/// the sandbox root.
#[derive(Clone)]
pub struct DirectFsHandle {
    vfs: Arc<Vfs>,
    domain: Arc<QuiescenceDomain>,
    default_cred: DacCred,
}

impl DirectFsHandle {
    /// Construct a handle bound to `vfs` and `domain` using `default_cred` when
    /// `as_root == false`.
    pub fn new(vfs: Arc<Vfs>, domain: Arc<QuiescenceDomain>, default_cred: DacCred) -> Self {
        Self {
            vfs,
            domain,
            default_cred,
        }
    }

    /// Underlying [`Vfs`] reference.
    #[inline]
    pub fn vfs(&self) -> &Arc<Vfs> {
        &self.vfs
    }

    /// Default [`DacCred`] used when `as_root == false`.
    #[inline]
    pub fn default_cred(&self) -> DacCred {
        self.default_cred
    }

    #[inline]
    fn cred(&self, as_root: bool) -> DacCred {
        if as_root {
            DacCred::ROOT
        } else {
            self.default_cred
        }
    }

    fn with_root_ctx<R>(
        &self,
        f: impl FnOnce(&RegisteredThread, Handle<FsContext>) -> Result<R, Errno>,
    ) -> Result<R, Errno> {
        let thread = self.domain.register();
        let fs_ctx = self.vfs.create_root_fs_context(&thread, 0)?;
        let res = f(&thread, fs_ctx);
        self.vfs.unpin_fs_context(&thread, fs_ctx);
        res
    }

    /// Open a sandbox file for O(1)-memory streaming reads.
    pub fn open_read(&self, path: &str, opts: DirectFsOptions) -> Result<DirectReadStream, Errno> {
        let path_bytes = validate_direct_path(path)?;
        let cred = self.cred(opts.as_root);
        self.with_root_ctx(|thread, fs_ctx| {
            let pinned = self.vfs.open_file_description_with_cred(
                thread,
                fs_ctx,
                path_bytes,
                OpenFlags::RDONLY,
                0,
                cred,
            )?;
            let fd_table = FdTable::new(4);
            let fd = match fd_table.alloc_fd(pinned.handle(), false) {
                Ok(fd) => fd,
                Err(e) => {
                    self.vfs.unpin_file(thread, pinned);
                    return Err(e);
                }
            };
            match self.vfs.fstat(thread, &fd_table, fd) {
                Ok(st) if is_dir(st.mode) => {
                    self.vfs.close_all_fds(thread, &fd_table);
                    return Err(Errno::EISDIR);
                }
                Ok(_) => {}
                Err(e) => {
                    self.vfs.close_all_fds(thread, &fd_table);
                    return Err(e);
                }
            }
            Ok(DirectReadStream::new(
                Arc::clone(&self.vfs),
                Arc::clone(&self.domain),
                fd_table,
                fd,
            ))
        })
    }

    /// Read up to `max_bytes` from `path` into memory (`Err(Errno::EFBIG)` if larger).
    pub fn read_all(
        &self,
        path: &str,
        max_bytes: usize,
        opts: DirectFsOptions,
    ) -> Result<Vec<u8>, Errno> {
        let mut stream = self.open_read(path, opts)?;
        let mut out = Vec::new();
        let mut chunk = [0u8; READ_ALL_CHUNK];
        loop {
            let n = stream.read_chunk(&mut chunk)?;
            if n == 0 {
                return Ok(out);
            }
            if n > max_bytes.saturating_sub(out.len()) {
                return Err(Errno::EFBIG);
            }
            out.extend_from_slice(&chunk[..n]);
        }
    }

    /// Open a sandbox file for O(1)-memory streaming writes.
    ///
    /// When `opts.atomic == true`, bytes are written to a unique hidden sibling
    /// temporary file and atomically renamed over `path` on [`DirectWriteStream::finish`].
    pub fn open_write(
        &self,
        path: &str,
        opts: DirectWriteOptions,
    ) -> Result<DirectWriteStream, Errno> {
        let path_bytes = validate_direct_path(path)?;
        let cred = self.cred(opts.as_root);
        let mode = opts.mode & 0o7777;
        self.with_root_ctx(|thread, fs_ctx| {
            if !opts.atomic {
                if opts.create_parents
                    && let Some(parent) = parent_dir_for_create(path)
                {
                    self.mkdir_parents_locked(thread, fs_ctx, &parent, 0o755, cred)?;
                }
                let pinned = self.vfs.open_file_description_with_cred(
                    thread,
                    fs_ctx,
                    path_bytes,
                    OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
                    mode,
                    cred,
                )?;
                let fd_table = FdTable::new(4);
                let fd = match fd_table.alloc_fd(pinned.handle(), false) {
                    Ok(fd) => fd,
                    Err(e) => {
                        self.vfs.unpin_file(thread, pinned);
                        return Err(e);
                    }
                };
                return Ok(DirectWriteStream::new(
                    Arc::clone(&self.vfs),
                    Arc::clone(&self.domain),
                    fd_table,
                    fd,
                    None,
                ));
            }

            if path.ends_with('/') {
                return Err(Errno::EISDIR);
            }
            let (parent_dir, _file_name) = split_parent_and_name(path)?;
            if opts.create_parents && parent_dir != "/" {
                self.mkdir_parents_locked(thread, fs_ctx, &parent_dir, 0o755, cred)?;
            }
            let mut created = None;
            for _ in 0..MAX_ATOMIC_TEMP_RETRIES {
                let seq = NEXT_ATOMIC_SEQ.fetch_add(1, Ordering::Relaxed);
                let temp_path = if parent_dir == "/" {
                    format!("/.rvisor-directfs-{seq}.tmp")
                } else {
                    format!("{parent_dir}/.rvisor-directfs-{seq}.tmp")
                };
                match self.vfs.open_file_description_with_cred(
                    thread,
                    fs_ctx,
                    temp_path.as_bytes(),
                    OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::EXCL,
                    mode,
                    cred,
                ) {
                    Ok(pinned) => {
                        created = Some((pinned, temp_path));
                        break;
                    }
                    Err(Errno::EEXIST) => continue,
                    Err(e) => return Err(e),
                }
            }
            let Some((pinned, temp_path)) = created else {
                return Err(Errno::EEXIST);
            };
            let fd_table = FdTable::new(4);
            let fd = match fd_table.alloc_fd(pinned.handle(), false) {
                Ok(fd) => fd,
                Err(e) => {
                    self.vfs.unpin_file(thread, pinned);
                    let _ = self
                        .vfs
                        .unlink_with_cred(thread, fs_ctx, temp_path.as_bytes(), cred);
                    return Err(e);
                }
            };
            Ok(DirectWriteStream::new(
                Arc::clone(&self.vfs),
                Arc::clone(&self.domain),
                fd_table,
                fd,
                Some(AtomicCommit {
                    temp_path,
                    target_path: path.to_owned(),
                    cred,
                }),
            ))
        })
    }

    /// Convenience wrapper that writes `data` to `path` and commits/closes cleanly.
    pub fn write_all(
        &self,
        path: &str,
        data: &[u8],
        opts: DirectWriteOptions,
    ) -> Result<(), Errno> {
        let mut stream = self.open_write(path, opts)?;
        stream.write_all_bytes(data)?;
        stream.finish()
    }

    /// Return metadata for `path`, following a trailing symlink.
    pub fn stat(&self, path: &str, opts: DirectFsOptions) -> Result<DirectStat, Errno> {
        let path_bytes = validate_direct_path(path)?;
        let cred = self.cred(opts.as_root);
        self.with_root_ctx(|thread, fs_ctx| {
            let st = self.vfs.stat_with_cred(thread, fs_ctx, path_bytes, cred)?;
            Ok(DirectStat::from_vfs_stat(st, None))
        })
    }

    /// Return metadata for `path` without following a trailing symlink.
    pub fn lstat(&self, path: &str, opts: DirectFsOptions) -> Result<DirectStat, Errno> {
        let path_bytes = validate_direct_path(path)?;
        let cred = self.cred(opts.as_root);
        self.with_root_ctx(|thread, fs_ctx| {
            let st = self.vfs.lstat_with_cred(thread, fs_ctx, path_bytes, cred)?;
            let symlink_target = if is_symlink(st.mode) {
                self.vfs
                    .readlink_with_cred(thread, fs_ctx, path_bytes, cred)
                    .ok()
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
            } else {
                None
            };
            Ok(DirectStat::from_vfs_stat(st, symlink_target))
        })
    }

    /// List entries of directory `path` (excluding `.` and `..`), enforcing
    /// `MAY_READ | MAY_EXEC` under the selected credentials.
    pub fn ls(&self, path: &str, opts: DirectFsOptions) -> Result<Vec<DirectDirEntry>, Errno> {
        let path_bytes = validate_direct_path(path)?;
        let cred = self.cred(opts.as_root);
        self.with_root_ctx(|thread, fs_ctx| {
            let dir_st = self.vfs.stat_with_cred(thread, fs_ctx, path_bytes, cred)?;
            if !is_dir(dir_st.mode) {
                return Err(Errno::ENOTDIR);
            }
            cred.check_inode(dir_st.mode, dir_st.uid, dir_st.gid, MAY_READ | MAY_EXEC)?;

            let pinned = self.vfs.open_file_description_with_cred(
                thread,
                fs_ctx,
                path_bytes,
                OpenFlags::RDONLY | OpenFlags::DIRECTORY | OpenFlags::NOFOLLOW,
                0,
                cred,
            )?;
            let fd_table = FdTable::new(4);
            let fd = match fd_table.alloc_fd(pinned.handle(), false) {
                Ok(fd) => fd,
                Err(e) => {
                    self.vfs.unpin_file(thread, pinned);
                    return Err(e);
                }
            };

            let mut entries = Vec::new();
            let base = path.trim_end_matches('/');
            let res = (|| {
                loop {
                    let batch = self.vfs.readdir(thread, &fd_table, fd, 128)?;
                    if batch.is_empty() {
                        break;
                    }
                    for dent in batch {
                        if dent.name == b"." || dent.name == b".." {
                            continue;
                        }
                        let name = String::from_utf8_lossy(&dent.name).into_owned();
                        let child_path = if base.is_empty() {
                            format!("/{name}")
                        } else {
                            format!("{base}/{name}")
                        };
                        match self
                            .vfs
                            .lstat_with_cred(thread, fs_ctx, child_path.as_bytes(), cred)
                        {
                            Ok(st) => entries.push(DirectDirEntry {
                                name,
                                kind: DirectFileKind::from_mode(st.mode),
                                ino: st.ino,
                                size: st.size,
                                mode: st.mode,
                                mtime_ns: st.mtime_ns as i64,
                            }),
                            Err(_) => entries.push(DirectDirEntry {
                                name,
                                kind: DirectFileKind::from_dtype(dent.d_type),
                                ino: dent.ino,
                                size: 0,
                                mode: 0,
                                mtime_ns: 0,
                            }),
                        }
                    }
                }
                Ok(())
            })();
            self.vfs.close_all_fds(thread, &fd_table);
            res?;
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(entries)
        })
    }

    /// Create directory `path` (and missing parents when `opts.parents == true`).
    pub fn mkdir(&self, path: &str, opts: DirectMkdirOptions) -> Result<(), Errno> {
        let path_bytes = validate_direct_path(path)?;
        let cred = self.cred(opts.as_root);
        let mode = opts.mode & 0o7777;
        self.with_root_ctx(|thread, fs_ctx| {
            if !opts.parents {
                return self
                    .vfs
                    .mkdir_with_cred(thread, fs_ctx, path_bytes, mode, cred);
            }
            self.mkdir_parents_locked(thread, fs_ctx, path, mode, cred)
        })
    }

    fn mkdir_parents_locked(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &str,
        mode: u32,
        cred: DacCred,
    ) -> Result<(), Errno> {
        let mut cur = String::new();
        for comp in path.split('/') {
            if comp.is_empty() || comp == "." {
                continue;
            }
            cur.push('/');
            cur.push_str(comp);
            match self
                .vfs
                .mkdir_with_cred(thread, fs_ctx, cur.as_bytes(), mode, cred)
            {
                Ok(()) => {}
                Err(Errno::EEXIST) => {
                    let st = self
                        .vfs
                        .stat_with_cred(thread, fs_ctx, cur.as_bytes(), cred)?;
                    if !is_dir(st.mode) {
                        return Err(Errno::ENOTDIR);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Remove a file, symlink, or directory (`opts.recursive` removes non-empty
    /// directories without following symlinks; `opts.force` ignores `ENOENT`).
    pub fn rm(&self, path: &str, opts: DirectRmOptions) -> Result<(), Errno> {
        let path_bytes = validate_direct_path(path)?;
        let cred = self.cred(opts.as_root);
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(Errno::EBUSY);
        }
        let final_component = trimmed.rsplit('/').next().unwrap_or("");
        if final_component == "." || final_component == ".." {
            return Err(Errno::EINVAL);
        }
        self.with_root_ctx(|thread, fs_ctx| {
            let st = match self.vfs.lstat_with_cred(thread, fs_ctx, path_bytes, cred) {
                Ok(st) => st,
                Err(Errno::ENOENT) if opts.force => return Ok(()),
                Err(e) => return Err(e),
            };
            if !is_dir(st.mode) {
                return match self.vfs.unlink_with_cred(thread, fs_ctx, path_bytes, cred) {
                    Ok(()) => Ok(()),
                    Err(Errno::ENOENT) if opts.force => Ok(()),
                    Err(e) => Err(e),
                };
            }
            if !opts.recursive {
                return match self.vfs.rmdir_with_cred(thread, fs_ctx, path_bytes, cred) {
                    Ok(()) => Ok(()),
                    Err(Errno::ENOENT) if opts.force => Ok(()),
                    Err(e) => Err(e),
                };
            }
            self.rm_dir_recursive(thread, fs_ctx, trimmed, cred, opts.force, 0)
        })
    }

    fn rm_dir_recursive(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        dir_path: &str,
        cred: DacCred,
        force: bool,
        depth: usize,
    ) -> Result<(), Errno> {
        if depth > MAX_RM_DEPTH {
            return Err(Errno::ELOOP);
        }
        let pinned = match self.vfs.open_file_description_with_cred(
            thread,
            fs_ctx,
            dir_path.as_bytes(),
            OpenFlags::RDONLY | OpenFlags::DIRECTORY | OpenFlags::NOFOLLOW,
            0,
            cred,
        ) {
            Ok(p) => p,
            Err(Errno::ENOENT) if force => return Ok(()),
            Err(e) => return Err(e),
        };
        let fd_table = FdTable::new(4);
        let fd = match fd_table.alloc_fd(pinned.handle(), false) {
            Ok(fd) => fd,
            Err(e) => {
                self.vfs.unpin_file(thread, pinned);
                return Err(e);
            }
        };
        let mut child_names: Vec<String> = Vec::new();
        let read_res = (|| {
            loop {
                let batch = self.vfs.readdir(thread, &fd_table, fd, 128)?;
                if batch.is_empty() {
                    break;
                }
                for dent in batch {
                    if dent.name == b"." || dent.name == b".." {
                        continue;
                    }
                    child_names.push(String::from_utf8_lossy(&dent.name).into_owned());
                }
            }
            Ok(())
        })();
        self.vfs.close_all_fds(thread, &fd_table);
        read_res?;

        for name in child_names {
            let child_path = format!("{dir_path}/{name}");
            let st = match self
                .vfs
                .lstat_with_cred(thread, fs_ctx, child_path.as_bytes(), cred)
            {
                Ok(st) => st,
                Err(Errno::ENOENT) if force => continue,
                Err(e) => return Err(e),
            };
            if is_dir(st.mode) {
                self.rm_dir_recursive(thread, fs_ctx, &child_path, cred, force, depth + 1)?;
            } else {
                match self
                    .vfs
                    .unlink_with_cred(thread, fs_ctx, child_path.as_bytes(), cred)
                {
                    Ok(()) => {}
                    Err(Errno::ENOENT) if force => {}
                    Err(e) => return Err(e),
                }
            }
        }
        match self
            .vfs
            .rmdir_with_cred(thread, fs_ctx, dir_path.as_bytes(), cred)
        {
            Ok(()) => Ok(()),
            Err(Errno::ENOENT) if force => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Rename or move `src` to `dst` (`opts.replace == false` uses `RENAME_NOREPLACE`).
    pub fn mv(&self, src: &str, dst: &str, opts: DirectMvOptions) -> Result<(), Errno> {
        let src_bytes = validate_direct_path(src)?;
        let dst_bytes = validate_direct_path(dst)?;
        let cred = self.cred(opts.as_root);
        let flags = if opts.replace { 0 } else { RENAME_NOREPLACE };
        self.with_root_ctx(|thread, fs_ctx| {
            self.vfs.rename_at_with_cred(
                thread, fs_ctx, None, src_bytes, None, dst_bytes, flags, cred,
            )
        })
    }

    /// Subscribe to live VFS mutation events on `path`.
    ///
    /// Validates that `path` exists and that the selected credentials have
    /// `MAY_READ | MAY_EXEC` (for directories) or `MAY_READ` (for non-directories).
    pub fn watch(
        &self,
        path: &str,
        opts: DirectWatchOptions,
    ) -> Result<FsWatchSubscription, Errno> {
        let path_bytes = validate_direct_path(path)?;
        let cred = self.cred(opts.as_root);
        let canonical = self.with_root_ctx(|thread, fs_ctx| {
            let pinned = self.vfs.lookup_path_with_cred(
                thread,
                fs_ctx,
                path_bytes,
                LookupFlags::FOLLOW_LAST_SYMLINK | cred.lookup_flags(),
                cred,
            )?;
            let check = (|| {
                let fs = self
                    .vfs
                    .mounts()
                    .get_fs_for_thread(thread, pinned.mount)
                    .ok_or(Errno::ENOENT)?;
                let meta = fs.read_inode_meta(pinned.inode)?;
                let mask = if is_dir(meta.mode) {
                    MAY_READ | MAY_EXEC
                } else {
                    MAY_READ
                };
                cred.check_inode(meta.mode, meta.uid, meta.gid, mask)?;
                let resolved = self
                    .vfs
                    .mounts()
                    .resolve_dentry_path(thread, pinned.mount, pinned.dentry)
                    .unwrap_or_else(|| normalize_watch_path(path));
                Ok(resolved)
            })();
            self.vfs.unpin_path(thread, pinned);
            check
        })?;
        Ok(self
            .vfs
            .watches()
            .subscribe(&canonical, opts.recursive, opts.capacity))
    }
}

fn parent_dir_for_create(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    let pos = trimmed.rfind('/')?;
    if pos == 0 {
        None
    } else {
        Some(trimmed[..pos].to_owned())
    }
}

fn split_parent_and_name(path: &str) -> Result<(String, String), Errno> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(Errno::EISDIR);
    }
    match trimmed.rfind('/') {
        Some(0) => {
            let name = &trimmed[1..];
            if name.is_empty() || name == "." || name == ".." {
                return Err(Errno::EINVAL);
            }
            Ok(("/".to_owned(), name.to_owned()))
        }
        Some(pos) => {
            let parent = &trimmed[..pos];
            let name = &trimmed[pos + 1..];
            if name.is_empty() || name == "." || name == ".." {
                return Err(Errno::EINVAL);
            }
            Ok((parent.to_owned(), name.to_owned()))
        }
        None => {
            if trimmed == "." || trimmed == ".." {
                return Err(Errno::EINVAL);
            }
            Ok(("/".to_owned(), trimmed.to_owned()))
        }
    }
}
