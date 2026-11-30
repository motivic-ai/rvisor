//! Built-in in-memory filesystem (`MemFs`) and regular-file/directory [`FileOps`]
//! implementations layered directly on [`Filesystem`].
//!
//! Multiple independent [`MemFs`] instances can be mounted simultaneously inside one
//! [`crate::Vfs`]: each owns its own isolated [`Filesystem`] `TableSet` (Hazard A:F7.1),
//! while regular-file bytes live in [`MemFileStore`] keyed by globally unique
//! `backend_id`s and are automatically reclaimed when an unlinked inode drops to 0 pins.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::host;
use rvisor_kernel_core::kind::{Dentry, FileContent, Inode};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};

use crate::abi::{Dirent, OpenFlags, PollEvents, SeekFrom, Stat};
use crate::extentfs::FileContentHost;
use crate::fs::{CreateInodeSpec, Filesystem, FilesystemConfig, FsBacking};
use crate::name::host_to_errno;
use crate::ops::{FileKind, FileOpContext, FileOps};

/// Bytes of one regular file: inline until first `mmap`, then an F3 `FileContent`
/// (page cache shared with every mapping) for the rest of its life.
enum MemFile {
    Inline(Vec<u8>),
    Paged(Handle<FileContent>),
}

type FileCell = Arc<RwLock<MemFile>>;

/// Shared regular-file data store backing [`MemFs`] / [`crate::TmpFs`] regular files across
/// all mounted instances in a [`crate::Vfs`].
///
/// Files start as inline byte vectors (cheapest create, read and append). With a content
/// host ([`Self::with_content_host`], the sandbox's `MmManager`) [`Self::file_content`]
/// moves a file into a `FileContent` on its first `mmap`, so `MAP_SHARED` / `MAP_PRIVATE`
/// map the page cache that `read` / `write` / `truncate` then use.
pub struct MemFileStore {
    next_id: AtomicU64,
    buffers: RwLock<HashMap<u64, FileCell>>,
    content: Option<Arc<dyn FileContentHost>>,
    ever_paged: AtomicBool,
}

fn io_err(e: Errno) -> Errno {
    if e == Errno::ENOENT { Errno::EIO } else { e }
}

impl MemFileStore {
    /// Store whose files are never `mmap`able (`mmap` sees no `FileContent`).
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Store whose files move into `content` (the sandbox's `MmManager`) on first `mmap`.
    pub fn with_content_host(content: Arc<dyn FileContentHost>) -> Arc<Self> {
        Arc::new(Self {
            content: Some(content),
            ..Self::default()
        })
    }

    /// Allocate a fresh empty regular file and return its `backend_id`.
    pub fn alloc_buffer(&self) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.buffers
            .write()
            .unwrap()
            .insert(id, Arc::new(RwLock::new(MemFile::Inline(Vec::new()))));
        id
    }

    /// Free `backend_id` (final inode reclamation) and return how many content bytes it
    /// held. A file still mapped lives on until its last mapping goes away.
    pub fn remove_buffer(&self, thread: &RegisteredThread, backend_id: u64) -> u64 {
        let Some(cell) = self.buffers.write().unwrap().remove(&backend_id) else {
            return 0;
        };
        self.release(thread, &cell)
    }

    fn release(&self, thread: &RegisteredThread, cell: &FileCell) -> u64 {
        match &*cell.read().unwrap() {
            MemFile::Inline(data) => data.len() as u64,
            MemFile::Paged(fc) => {
                let content = self.content.as_ref().expect("paged files have a host");
                let size = content.file_size(*fc).unwrap_or(0);
                content.release_file_content(thread, *fc);
                size
            }
        }
    }

    /// Release every file now (sandbox teardown, after the address spaces are destroyed
    /// and before the content host is dropped); later inode frees are no-ops.
    pub fn release_all(&self, thread: &RegisteredThread) {
        let cells: Vec<FileCell> = self.buffers.write().unwrap().drain().map(|e| e.1).collect();
        for cell in &cells {
            self.release(thread, cell);
        }
    }

    fn cell(&self, backend_id: u64) -> Result<FileCell, Errno> {
        self.buffers
            .read()
            .unwrap()
            .get(&backend_id)
            .cloned()
            .ok_or(Errno::EIO)
    }

    /// The `FileContent` of `backend_id` for `mmap`, moving an inline file into the content
    /// host (and publishing it as `inode`'s `InodeMeta::content`) on first use. `None` without
    /// a content host.
    pub fn file_content(
        &self,
        thread: &RegisteredThread,
        backend_id: u64,
        fs: &Filesystem,
        inode: Handle<Inode>,
    ) -> Result<Option<Handle<FileContent>>, Errno> {
        let Some(content) = &self.content else {
            return Ok(None);
        };
        let cell = self.cell(backend_id)?;
        let mut file = cell.write().unwrap();
        let data = match &*file {
            MemFile::Paged(fc) => return Ok(Some(*fc)),
            MemFile::Inline(data) => data,
        };
        let fc = content.create_file_content(thread, 0, None)?;
        if let Err(e) = content.write_file(fc, 0, data) {
            content.release_file_content(thread, fc);
            return Err(e);
        }
        *file = MemFile::Paged(fc);
        self.ever_paged.store(true, Ordering::Release);
        drop(file);
        fs.attach_file_content(inode, fc)?;
        Ok(Some(fc))
    }

    /// Whether any file has moved into a `FileContent` since the store was made. Snapshots
    /// do not capture those pages, and a mapping can outlive the file.
    pub fn ever_paged(&self) -> bool {
        self.ever_paged.load(Ordering::Acquire)
    }

    /// Current byte length of `backend_id`.
    pub fn file_size(&self, backend_id: u64) -> Result<u64, Errno> {
        match &*self.cell(backend_id)?.read().unwrap() {
            MemFile::Inline(data) => Ok(data.len() as u64),
            MemFile::Paged(fc) => self.paged_size(*fc),
        }
    }

    fn host(&self) -> &Arc<dyn FileContentHost> {
        self.content.as_ref().expect("paged files have a host")
    }

    fn paged_size(&self, fc: Handle<FileContent>) -> Result<u64, Errno> {
        self.host().file_size(fc).map_err(io_err)
    }

    /// Truncate or extend `backend_id` to `new_len` bytes (zero-filling on growth).
    pub fn truncate(&self, backend_id: u64, new_len: u64) -> Result<(), Errno> {
        self.truncate_with_fs(backend_id, new_len, None)
    }

    /// Truncate or extend `backend_id` to `new_len` bytes, enforcing optional filesystem
    /// byte quotas via [`Filesystem::adjust_bytes`]. Shrinking a mapped file unmaps the
    /// dropped pages from every address space before returning.
    pub fn truncate_with_fs(
        &self,
        backend_id: u64,
        new_len: u64,
        fs: Option<&Filesystem>,
    ) -> Result<(), Errno> {
        let len = usize::try_from(new_len).map_err(|_| Errno::EFBIG)?;
        i64::try_from(new_len).map_err(|_| Errno::EFBIG)?;
        let cell = self.cell(backend_id).map_err(|_| Errno::ENOENT)?;
        let mut file = cell.write().unwrap();
        let old_len = match &*file {
            MemFile::Inline(data) => data.len() as u64,
            MemFile::Paged(fc) => self.paged_size(*fc)?,
        };
        let delta = new_len as i64 - old_len as i64;
        if let Some(fs) = fs {
            if delta > 0 {
                fs.adjust_bytes(delta)?;
            } else {
                let _ = fs.adjust_bytes(delta);
            }
        }
        match &mut *file {
            MemFile::Inline(data) => data.resize(len, 0),
            MemFile::Paged(fc) => {
                if let Err(e) = self.host().truncate_file(*fc, new_len) {
                    if let Some(fs) = fs {
                        let _ = fs.adjust_bytes(-delta);
                    }
                    return Err(io_err(e));
                }
            }
        }
        Ok(())
    }

    /// Write `src` at `offset` (at EOF for `O_APPEND`), reserving quota for growth.
    /// Returns the end offset of the write.
    fn write_file(&self, ctx: &FileOpContext<'_>, offset: u64, src: &[u8]) -> Result<u64, Errno> {
        if src.is_empty() {
            return Ok(offset);
        }
        let cell = self.cell(ctx.backend_id)?;
        let mut file = cell.write().unwrap();
        let size = match &*file {
            MemFile::Inline(data) => data.len() as u64,
            MemFile::Paged(fc) => self.paged_size(*fc)?,
        };
        let off = if ctx.flags.contains(OpenFlags::APPEND) {
            size
        } else {
            offset
        };
        let end = off.checked_add(src.len() as u64).ok_or(Errno::EFBIG)?;
        let end_usize = usize::try_from(end).map_err(|_| Errno::EFBIG)?;
        let growth = i64::try_from(end.saturating_sub(size)).map_err(|_| Errno::EFBIG)?;
        if let Some(fs) = ctx.fs {
            fs.adjust_bytes(growth)?;
        }
        let new_size = match &mut *file {
            MemFile::Inline(data) => {
                if end_usize > data.len() {
                    data.resize(end_usize, 0);
                }
                data[off as usize..end_usize].copy_from_slice(src);
                data.len() as u64
            }
            MemFile::Paged(fc) => {
                if let Err(e) = self.host().write_file(*fc, off, src) {
                    if let Some(fs) = ctx.fs {
                        let _ = fs.adjust_bytes(-growth);
                    }
                    return Err(io_err(e));
                }
                size.max(end)
            }
        };
        drop(file);
        if let Some(fs) = ctx.fs {
            let now = host().realtime_nanos();
            let _ = fs.update_inode_meta(ctx.inode, |m| {
                m.size = self.file_size(ctx.backend_id).unwrap_or(new_size);
                m.mtime_ns = now;
                m.ctime_ns = now;
            });
        }
        Ok(end)
    }

    /// Positional write without quota accounting (initial contents of a new file).
    pub(crate) fn write_initial(&self, backend_id: u64, src: &[u8]) -> Result<(), Errno> {
        match &mut *self.cell(backend_id)?.write().unwrap() {
            MemFile::Inline(data) => data.extend_from_slice(src),
            MemFile::Paged(_) => return Err(Errno::EIO),
        }
        Ok(())
    }

    /// Whether this store is wired to an F3 [`FileContentHost`].
    pub(crate) fn has_content_host(&self) -> bool {
        self.content.is_some()
    }

    /// Snapshot the full logical byte contents of `backend_id` along with whether it is
    /// currently backed by an F3 `FileContent` (paged). Must be called with zero VFS locks held.
    pub(crate) fn snapshot_file_bytes(&self, backend_id: u64) -> Result<(Vec<u8>, bool), Errno> {
        let cell = self.cell(backend_id)?;
        let paged_fc = {
            let file = cell.read().unwrap();
            match &*file {
                MemFile::Inline(data) => return Ok((data.clone(), false)),
                MemFile::Paged(fc) => *fc,
            }
        };
        let host = self.host();
        let size = host.file_size(paged_fc).map_err(io_err)?;
        let len = usize::try_from(size).map_err(|_| Errno::EFBIG)?;
        let mut out = vec![0u8; len];
        let mut off = 0usize;
        while off < len {
            let n = host
                .read_file(paged_fc, off as u64, &mut out[off..])
                .map_err(io_err)?;
            if n == 0 {
                break;
            }
            off += n;
        }
        Ok((out, true))
    }
}

impl Default for MemFileStore {
    fn default() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            buffers: RwLock::new(HashMap::new()),
            content: None,
            ever_paged: AtomicBool::new(false),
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
        let cell = self.cell(ctx.backend_id)?;
        let file = cell.read().unwrap();
        match &*file {
            MemFile::Inline(data) => {
                let off = offset as usize;
                if offset >= data.len() as u64 || dst.is_empty() {
                    return Ok(0);
                }
                let n = (data.len() - off).min(dst.len());
                dst[..n].copy_from_slice(&data[off..off + n]);
                Ok(n)
            }
            MemFile::Paged(fc) => self.host().read_file(*fc, offset, dst).map_err(io_err),
        }
    }

    fn write(&self, ctx: &FileOpContext<'_>, src: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        let end = self.write_file(ctx, ctx.offset.load(Ordering::Acquire), src)?;
        ctx.offset.store(end, Ordering::Release);
        Ok(src.len())
    }

    fn pwrite(&self, ctx: &FileOpContext<'_>, offset: u64, src: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        self.write_file(ctx, offset, src)?;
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
                let len = self.file_size(ctx.backend_id).unwrap_or(0);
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
        PollEvents::IN | PollEvents::RDNORM | PollEvents::OUT | PollEvents::WRNORM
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
        thread: &RegisteredThread,
        _ino: u64,
        _inode: Handle<Inode>,
        file_kind: FileKind,
        backend_id: u64,
        _nlink: u32,
    ) {
        if file_kind == FileKind::REGULAR {
            self.store.remove_buffer(thread, backend_id);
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
        let mut spec = CreateInodeSpec::regular(mode_perms, backend_id);
        spec.size = contents.len() as u64;
        let res = self
            .store
            .write_initial(backend_id, contents)
            .and_then(|()| self.fs.create_entry(thread, parent, name, &spec, false));
        if res.is_err() {
            self.store.remove_buffer(thread, backend_id);
        }
        res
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
