//! Built-in in-memory filesystem (`MemFs`) and regular-file/directory [`FileOps`]
//! implementations layered directly on [`Filesystem`].
//!
//! Multiple independent [`MemFs`] instances can be mounted simultaneously inside one
//! [`crate::Vfs`]: each owns its own isolated [`Filesystem`] `TableSet` (Hazard A:F7.1),
//! while regular-file byte buffers live in [`MemFileStore`] keyed by globally unique
//! `backend_id`s and are automatically reclaimed when an unlinked inode drops to 0 pins.

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::host;
use rvisor_kernel_core::kind::{Dentry, Inode};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};

use crate::abi::{Dirent, OpenFlags, PollEvents, SeekFrom, Stat};
use crate::fs::{CreateInodeSpec, Filesystem, FilesystemConfig, FsBacking};
use crate::name::host_to_errno;
use crate::ops::{FileKind, FileOpContext, FileOps};

/// Shared in-memory regular-file data store backing [`MemFs`] regular files across all
/// mounted [`MemFs`] instances in a [`crate::Vfs`].
pub struct MemFileStore {
    next_id: AtomicU64,
    buffers: RwLock<HashMap<u64, Arc<RwLock<Vec<u8>>>>>,
}

impl MemFileStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            next_id: AtomicU64::new(1),
            buffers: RwLock::new(HashMap::new()),
        })
    }

    /// Allocate a fresh empty regular-file byte buffer and return its `backend_id`.
    pub fn alloc_buffer(&self) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.buffers
            .write()
            .unwrap()
            .insert(id, Arc::new(RwLock::new(Vec::new())));
        id
    }

    /// Free the byte buffer for `backend_id` (invoked on final inode reclamation).
    pub fn remove_buffer(&self, backend_id: u64) {
        let _ = self.remove_buffer_len(backend_id);
    }

    /// Free the byte buffer for `backend_id` and return how many content bytes were freed.
    pub fn remove_buffer_len(&self, backend_id: u64) -> usize {
        if backend_id == 0 {
            return 0;
        }
        self.buffers
            .write()
            .unwrap()
            .remove(&backend_id)
            .map_or(0, |b| b.read().unwrap().len())
    }

    /// Look up the byte buffer for `backend_id`.
    pub fn get_buffer(&self, backend_id: u64) -> Option<Arc<RwLock<Vec<u8>>>> {
        self.buffers.read().unwrap().get(&backend_id).cloned()
    }

    /// Truncate or extend `backend_id` to `new_len` bytes (zero-filling on growth).
    pub fn truncate(&self, backend_id: u64, new_len: u64) -> Result<(), Errno> {
        self.truncate_with_fs(backend_id, new_len, None)
    }

    /// Truncate or extend `backend_id` to `new_len` bytes, enforcing optional filesystem
    /// byte quotas via [`Filesystem::adjust_bytes`].
    pub fn truncate_with_fs(
        &self,
        backend_id: u64,
        new_len: u64,
        fs: Option<&Filesystem>,
    ) -> Result<(), Errno> {
        let buf = self.get_buffer(backend_id).ok_or(Errno::ENOENT)?;
        let len = usize::try_from(new_len).map_err(|_| Errno::EFBIG)?;
        let mut data = buf.write().unwrap();
        let old_len = data.len();
        if let Some(fs) = fs {
            if len > old_len {
                let delta = i64::try_from(len - old_len).map_err(|_| Errno::EFBIG)?;
                fs.adjust_bytes(delta)?;
            } else if old_len > len {
                let delta = i64::try_from(old_len - len).unwrap_or(i64::MAX);
                let _ = fs.adjust_bytes(-delta);
            }
        }
        data.resize(len, 0);
        Ok(())
    }
}

impl Default for MemFileStore {
    fn default() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            buffers: RwLock::new(HashMap::new()),
        }
    }
}

impl FileOps for MemFileStore {
    fn read(&self, ctx: &FileOpContext<'_>, dst: &mut [u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let offset = ctx.offset.load(Ordering::Acquire);
        let n = self.pread(ctx, offset, dst)?;
        ctx.offset
            .store(offset.saturating_add(n as u64), Ordering::Release);
        Ok(n)
    }

    fn pread(&self, ctx: &FileOpContext<'_>, offset: u64, dst: &mut [u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let buf_arc = self.get_buffer(ctx.backend_id).ok_or(Errno::EIO)?;
        let data = buf_arc.read().unwrap();
        let off = offset as usize;
        if off >= data.len() || dst.is_empty() {
            return Ok(0);
        }
        let n = (data.len() - off).min(dst.len());
        dst[..n].copy_from_slice(&data[off..off + n]);
        Ok(n)
    }

    fn write(&self, ctx: &FileOpContext<'_>, src: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        let buf_arc = self.get_buffer(ctx.backend_id).ok_or(Errno::EIO)?;
        let mut data = buf_arc.write().unwrap();
        let write_off = if ctx.flags.contains(OpenFlags::APPEND) {
            data.len() as u64
        } else {
            ctx.offset.load(Ordering::Acquire)
        };
        let off = usize::try_from(write_off).map_err(|_| Errno::EFBIG)?;
        let end = off.checked_add(src.len()).ok_or(Errno::EFBIG)?;
        if end > data.len() {
            if let Some(fs) = ctx.fs {
                let growth = i64::try_from(end - data.len()).map_err(|_| Errno::EFBIG)?;
                fs.adjust_bytes(growth)?;
            }
            data.resize(end, 0);
        }
        data[off..end].copy_from_slice(src);
        let new_size = data.len() as u64;
        drop(data);

        ctx.offset.store(end as u64, Ordering::Release);
        if let Some(fs) = ctx.fs {
            let now = host().realtime_nanos();
            let _ = fs.update_inode_meta(ctx.inode, |m| {
                m.size = new_size;
                m.mtime_ns = now;
                m.ctime_ns = now;
            });
        }
        Ok(src.len())
    }

    fn pwrite(&self, ctx: &FileOpContext<'_>, offset: u64, src: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        let buf_arc = self.get_buffer(ctx.backend_id).ok_or(Errno::EIO)?;
        let mut data = buf_arc.write().unwrap();
        // Linux appends on `O_APPEND` regardless of the `pwrite` offset.
        let offset = if ctx.flags.contains(OpenFlags::APPEND) {
            data.len() as u64
        } else {
            offset
        };
        let off = usize::try_from(offset).map_err(|_| Errno::EFBIG)?;
        let end = off.checked_add(src.len()).ok_or(Errno::EFBIG)?;
        if end > data.len() {
            if let Some(fs) = ctx.fs {
                let growth = i64::try_from(end - data.len()).map_err(|_| Errno::EFBIG)?;
                fs.adjust_bytes(growth)?;
            }
            data.resize(end, 0);
        }
        data[off..end].copy_from_slice(src);
        let new_size = data.len() as u64;
        drop(data);

        if let Some(fs) = ctx.fs {
            let now = host().realtime_nanos();
            let _ = fs.update_inode_meta(ctx.inode, |m| {
                m.size = new_size;
                m.mtime_ns = now;
                m.ctime_ns = now;
            });
        }
        Ok(src.len())
    }

    fn lseek(&self, ctx: &FileOpContext<'_>, whence: SeekFrom) -> Result<u64, Errno> {
        if ctx.flags.contains(OpenFlags::PATH) {
            return Err(Errno::EBADF);
        }
        let cur = ctx.offset.load(Ordering::Acquire);
        let next = match whence {
            SeekFrom::Start(pos) => pos,
            SeekFrom::Current(delta) => cur.checked_add_signed(delta).ok_or(Errno::EINVAL)?,
            SeekFrom::End(delta) => {
                let len = self
                    .get_buffer(ctx.backend_id)
                    .map_or(0, |b| b.read().unwrap().len() as u64);
                len.checked_add_signed(delta).ok_or(Errno::EINVAL)?
            }
        };
        ctx.offset.store(next, Ordering::Release);
        Ok(next)
    }

    fn readdir(&self, ctx: &FileOpContext<'_>, _max_entries: usize) -> Result<Vec<Dirent>, Errno> {
        if ctx.flags.contains(OpenFlags::PATH) {
            return Err(Errno::EBADF);
        }
        Err(Errno::ENOTDIR)
    }

    fn poll_readiness(&self, _ctx: &FileOpContext<'_>) -> PollEvents {
        PollEvents::IN | PollEvents::OUT
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        let fs = ctx.fs.ok_or(Errno::EBADF)?;
        fs.stat_inode(ctx.inode)
    }
}

/// Built-in [`FileOps`] handler for [`crate::ops::FileKind::DIRECTORY`].
pub struct DirectoryFileOps;

impl FileOps for DirectoryFileOps {
    fn read(&self, ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
        if ctx.flags.contains(OpenFlags::PATH) {
            return Err(Errno::EBADF);
        }
        Err(Errno::EISDIR)
    }

    fn write(&self, _ctx: &FileOpContext<'_>, _data: &[u8]) -> Result<usize, Errno> {
        Err(Errno::EBADF)
    }

    fn lseek(&self, ctx: &FileOpContext<'_>, whence: SeekFrom) -> Result<u64, Errno> {
        if ctx.flags.contains(OpenFlags::PATH) {
            return Err(Errno::EBADF);
        }
        let cur = ctx.offset.load(Ordering::Acquire);
        let next = match whence {
            SeekFrom::Start(pos) => pos,
            SeekFrom::Current(delta) => cur.checked_add_signed(delta).ok_or(Errno::EINVAL)?,
            SeekFrom::End(_) => return Err(Errno::EINVAL),
        };
        ctx.offset.store(next, Ordering::Release);
        Ok(next)
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        let fs = ctx.fs.ok_or(Errno::EBADF)?;
        fs.stat_inode(ctx.inode)
    }

    fn readdir(&self, ctx: &FileOpContext<'_>, max_entries: usize) -> Result<Vec<Dirent>, Errno> {
        if ctx.flags.contains(OpenFlags::PATH) {
            return Err(Errno::EBADF);
        }
        let fs = ctx.fs.ok_or(Errno::EBADF)?;
        if max_entries == 0 {
            return Ok(Vec::new());
        }
        let cur = ctx.offset.load(Ordering::Acquire);
        let mut rest: Vec<(u64, Dirent)> = fs
            .readdir(ctx.thread, ctx.dentry)?
            .into_iter()
            .map(|e| (dir_cookie(&e.name), e))
            .filter(|(c, _)| *c > cur)
            .collect();
        if rest.len() > max_entries {
            rest.select_nth_unstable_by_key(max_entries - 1, |e| e.0);
            rest.truncate(max_entries);
        }
        rest.sort_unstable_by_key(|e| e.0);
        if let Some(&(last, _)) = rest.last() {
            ctx.offset.store(last, Ordering::Release);
        }
        Ok(rest.into_iter().map(|(_, e)| e).collect())
    }
}

/// Stable directory-offset cookie for an entry: `.` is 1, `..` is 2, other names hash into
/// `[3, 2^62 + 2]`. Entries are returned in cookie order and a cursor resumes after its
/// cookie, so unlinking during iteration never skips a surviving entry.
pub fn dir_cookie(name: &[u8]) -> u64 {
    match name {
        b"." => 1,
        b".." => 2,
        _ => {
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for &b in name {
                h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
            }
            3 + (h >> 2)
        }
    }
}

/// Built-in [`FileOps`] handler for [`crate::ops::FileKind::SYMLINK`] (e.g. symlinks
/// opened with `O_PATH | O_NOFOLLOW`). Supports `fstat`, rejecting I/O ops with `EBADF`.
pub struct SymlinkFileOps;

impl FileOps for SymlinkFileOps {
    fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
        Err(Errno::EBADF)
    }

    fn pread(
        &self,
        _ctx: &FileOpContext<'_>,
        _offset: u64,
        _buf: &mut [u8],
    ) -> Result<usize, Errno> {
        Err(Errno::EBADF)
    }

    fn write(&self, _ctx: &FileOpContext<'_>, _data: &[u8]) -> Result<usize, Errno> {
        Err(Errno::EBADF)
    }

    fn pwrite(&self, _ctx: &FileOpContext<'_>, _offset: u64, _data: &[u8]) -> Result<usize, Errno> {
        Err(Errno::EBADF)
    }

    fn lseek(&self, _ctx: &FileOpContext<'_>, _whence: SeekFrom) -> Result<u64, Errno> {
        Err(Errno::EBADF)
    }

    fn readdir(&self, _ctx: &FileOpContext<'_>, _max_entries: usize) -> Result<Vec<Dirent>, Errno> {
        Err(Errno::EBADF)
    }

    fn ioctl(&self, _ctx: &FileOpContext<'_>, _cmd: u64, _arg: u64) -> Result<u64, Errno> {
        Err(Errno::EBADF)
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        let fs = ctx.fs.ok_or(Errno::EBADF)?;
        fs.stat_inode(ctx.inode)
    }
}

struct MemFsBacking {
    store: Arc<MemFileStore>,
}

impl FsBacking for MemFsBacking {
    fn supports_lookup_miss(&self) -> bool {
        false
    }

    fn on_inode_free_with_thread(
        &self,
        _thread: &RegisteredThread,
        _ino: u64,
        _inode: Handle<Inode>,
        file_kind: FileKind,
        backend_id: u64,
        _nlink: u32,
    ) {
        if file_kind == FileKind::REGULAR && backend_id != 0 {
            self.store.remove_buffer(backend_id);
        }
    }
}

/// Built-in mountable in-memory filesystem backed by a dedicated [`Filesystem`] `TableSet`.
pub struct MemFs {
    fs: Arc<Filesystem>,
    store: Arc<MemFileStore>,
}

impl MemFs {
    /// Create a new [`MemFs`] with custom [`FilesystemConfig`].
    pub fn with_config(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        config: FilesystemConfig,
        store: Arc<MemFileStore>,
    ) -> Result<Self, Errno> {
        let backing = Arc::new(MemFsBacking {
            store: Arc::clone(&store),
        });
        let fs =
            Filesystem::new(quiescence, thread, config, Some(backing)).map_err(host_to_errno)?;
        Ok(Self { fs, store })
    }

    /// Create a new [`MemFs`] with default configuration.
    pub fn new(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        store: Arc<MemFileStore>,
    ) -> Result<Self, Errno> {
        Self::with_config(quiescence, thread, FilesystemConfig::default(), store)
    }

    #[inline]
    pub fn filesystem(&self) -> Arc<Filesystem> {
        Arc::clone(&self.fs)
    }

    /// Convenience helper to create a regular file with initial byte contents directly
    /// under `parent`.
    pub fn create_file_with_bytes(
        &self,
        thread: &RegisteredThread,
        parent: Handle<Dentry>,
        name: &[u8],
        mode_perms: u32,
        contents: &[u8],
    ) -> Result<(Handle<Dentry>, Handle<Inode>), Errno> {
        let backend_id = self.store.alloc_buffer();
        if let Some(buf) = self.store.get_buffer(backend_id) {
            buf.write().unwrap().extend_from_slice(contents);
        }
        let mut spec = CreateInodeSpec::regular(mode_perms, backend_id);
        spec.size = contents.len() as u64;
        match self.fs.create_entry(thread, parent, name, &spec, false) {
            Ok(pair) => Ok(pair),
            Err(e) => {
                self.store.remove_buffer(backend_id);
                Err(e)
            }
        }
    }

    /// Convenience helper to create a subdirectory under `parent`.
    pub fn create_dir(
        &self,
        thread: &RegisteredThread,
        parent: Handle<Dentry>,
        name: &[u8],
        mode_perms: u32,
    ) -> Result<(Handle<Dentry>, Handle<Inode>), Errno> {
        let spec = CreateInodeSpec::directory(mode_perms);
        self.fs.create_entry(thread, parent, name, &spec, false)
    }
}
