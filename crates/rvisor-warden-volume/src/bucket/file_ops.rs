//! Multi-mount [`FileOps`] dispatcher ([`BucketFsRegistry`]) for [`super::BucketFs`].

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::{
    Dirent, FileOpContext, FileOps, OpenFlags as FsOpenFlags, PollEvents, SeekFrom, Stat, Vfs,
};
use rvisor_kernel_table::RegisteredThread;

use super::backend::{BucketError, BucketPin, read_file_at};
use super::backing::BucketFsState;
use super::staging::StagedWriteHandle;
use super::{BUCKET_FILE_KIND, ms_to_ns, now_unix_ms, unpack_mount_id};

enum OpenBucketMode {
    /// Read-only open pinned to a single object generation (`None` only for an
    /// unflushed newly created 0-byte file).
    ReadOnly { pin: Option<BucketPin>, size: u64 },
    /// Writable open backed by a local sequential/append staging file flushed on
    /// `fsync` / `fdatasync` / `close`.
    Staged(Arc<Mutex<StagedWriteHandle>>),
    /// Existing non-empty object opened `O_WRONLY` / `O_RDWR` without `O_TRUNC` or
    /// `O_APPEND`: reads use the pinned remote object; writes without truncation
    /// return `Errno::EOPNOTSUPP`.
    ExistingUnstaged { pin: BucketPin, size: u64 },
}

struct OpenBucketFile {
    state: Arc<BucketFsState>,
    ino: u64,
    key: String,
    mode: OpenBucketMode,
}

/// Shared [`FileOps`] dispatcher supporting multiple mounted [`super::BucketFs`] instances
/// inside a single [`Vfs`] (or across multiple [`Vfs`] instances).
///
/// Registered under [`BUCKET_FILE_KIND`]. Callers may use [`BucketFsRegistry::global`]
/// or construct an isolated registry with [`BucketFsRegistry::new`].
pub struct BucketFsRegistry {
    mounts: RwLock<HashMap<u32, Arc<BucketFsState>>>,
    opens: RwLock<HashMap<u64, Arc<OpenBucketFile>>>,
    registered_vfs: Mutex<Vec<Weak<Vfs>>>,
    next_open_token: AtomicU64,
}

impl BucketFsRegistry {
    /// Create a new isolated [`BucketFsRegistry`].
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            mounts: RwLock::new(HashMap::new()),
            opens: RwLock::new(HashMap::new()),
            registered_vfs: Mutex::new(Vec::new()),
            next_open_token: AtomicU64::new(1),
        })
    }

    /// Return the process-wide default [`BucketFsRegistry`].
    pub fn global() -> Arc<Self> {
        static GLOBAL: OnceLock<Arc<BucketFsRegistry>> = OnceLock::new();
        Arc::clone(GLOBAL.get_or_init(Self::new))
    }

    /// Register this dispatcher on `vfs` under [`BUCKET_FILE_KIND`].
    ///
    /// Returns `Ok(())` if `self` is already registered on `vfs`, or `Err(Errno::EEXIST)`
    /// if a different [`FileOps`] handler already occupies [`BUCKET_FILE_KIND`].
    pub fn try_register_with_vfs(self: &Arc<Self>, vfs: &Arc<Vfs>) -> Result<(), Errno> {
        let mut reg = self
            .registered_vfs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reg.retain(|w| w.strong_count() > 0);
        let target = Arc::as_ptr(vfs);
        if reg.iter().any(|w| std::ptr::eq(w.as_ptr(), target)) {
            return Ok(());
        }
        vfs.try_register_file_ops(BUCKET_FILE_KIND, Arc::clone(self) as Arc<dyn FileOps>)?;
        reg.push(Arc::downgrade(vfs));
        Ok(())
    }

    /// Register this dispatcher on `vfs` under [`BUCKET_FILE_KIND`].
    pub fn register_with_vfs(self: &Arc<Self>, vfs: &Vfs) {
        vfs.register_file_ops(BUCKET_FILE_KIND, Arc::clone(self) as Arc<dyn FileOps>);
    }

    pub(super) fn register_mount(&self, state: Arc<BucketFsState>) {
        self.mounts
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(state.mount_id, state);
    }

    pub(super) fn unregister_mount(&self, mount_id: u32) {
        self.mounts
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&mount_id);
    }

    pub(super) fn has_existing_unstaged_open(&self, mount_id: u32, ino: u64) -> bool {
        self.opens
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|open| {
                open.state.mount_id == mount_id
                    && open.ino == ino
                    && matches!(open.mode, OpenBucketMode::ExistingUnstaged { .. })
            })
    }

    fn get_mount(&self, mount_id: u32) -> Result<Arc<BucketFsState>, Errno> {
        self.mounts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&mount_id)
            .cloned()
            .ok_or(Errno::ENOENT)
    }

    fn get_open(&self, open_token: u64) -> Result<Arc<OpenBucketFile>, Errno> {
        self.opens
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&open_token)
            .cloned()
            .ok_or(Errno::EBADF)
    }
}

fn read_pinned_range(
    state: &BucketFsState,
    key: &str,
    pin: &BucketPin,
    total_size: u64,
    offset: u64,
    buf: &mut [u8],
) -> Result<usize, Errno> {
    if buf.is_empty() || offset >= total_size {
        return Ok(0);
    }
    let mut filled = 0usize;
    let mut cur_off = offset;
    while filled < buf.len() && cur_off < total_size {
        let want = ((buf.len() - filled) as u64).min(total_size - cur_off);
        state.counters.range_reads.fetch_add(1, Ordering::AcqRel);
        let resolved = state
            .backend
            .resolve_range(state.config.grant_id, key, pin, cur_off, want)
            .map_err(|e| e.to_errno())?;
        if resolved.present_len == 0 {
            break;
        }
        let delta = cur_off
            .checked_sub(resolved.present_offset)
            .ok_or(Errno::EIO)?;
        if delta >= resolved.present_len {
            break;
        }
        let avail = (resolved.present_len - delta).min((buf.len() - filled) as u64) as usize;
        let n = read_file_at(&resolved.file, cur_off, &mut buf[filled..filled + avail])
            .map_err(|_| Errno::EIO)?;
        if n == 0 {
            break;
        }
        filled += n;
        cur_off = cur_off.saturating_add(n as u64);
        if cur_off >= resolved.total_len {
            break;
        }
    }
    Ok(filled)
}

fn read_entire_pinned(
    state: &BucketFsState,
    key: &str,
    pin: &BucketPin,
    total_size: u64,
) -> Result<Vec<u8>, Errno> {
    if let Some(limit) = state.config.max_staging_bytes
        && total_size > limit
    {
        return Err(Errno::ENOSPC);
    }
    let total_usize = usize::try_from(total_size).map_err(|_| Errno::EFBIG)?;
    let mut out = vec![0u8; total_usize];
    if total_usize > 0 {
        let n = read_pinned_range(state, key, pin, total_size, 0, &mut out)?;
        if n != total_usize {
            return Err(Errno::EIO);
        }
    }
    Ok(out)
}

fn sync_vfs_inode_size(ctx: &FileOpContext<'_>, size: u64) {
    if let Some(fs) = ctx.fs {
        let now_ns = ms_to_ns(now_unix_ms());
        let _ = fs.update_inode_meta(ctx.inode, |m| {
            m.size = size;
            m.mtime_ns = now_ns;
            m.ctime_ns = now_ns;
        });
    }
}

fn flush_open_staged(open: &OpenBucketFile, ctx: Option<&FileOpContext<'_>>) -> Result<(), Errno> {
    let OpenBucketMode::Staged(staged) = &open.mode else {
        return Ok(());
    };
    let (flushed_pin, written_len) = {
        let mut guard = staged.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.is_dirty() {
            return Ok(());
        }
        let pin = guard.flush(open.state.backend.as_ref(), open.state.config.grant_id)?;
        (pin, guard.written_len())
    };
    if let Some(pin) = flushed_pin {
        open.state.on_object_committed(&open.key, written_len, pin);
        if let Some(c) = ctx {
            sync_vfs_inode_size(c, written_len);
        }
    }
    Ok(())
}

impl FileOps for BucketFsRegistry {
    fn on_open(
        &self,
        _thread: &RegisteredThread,
        inode_backend_id: u64,
        flags: FsOpenFlags,
    ) -> Result<(u64, u64), Errno> {
        let mount_id = unpack_mount_id(inode_backend_id);
        let state = self.get_mount(mount_id)?;
        let (ino, node) = state
            .resolve_backend_id(inode_backend_id)
            .ok_or(Errno::ENOENT)?;

        let wants_write = flags.is_writable()
            || flags.contains(FsOpenFlags::CREAT)
            || flags.contains(FsOpenFlags::TRUNC)
            || flags.contains(FsOpenFlags::APPEND);

        if state.config.read_only && wants_write {
            return Err(Errno::EROFS);
        }

        let staged_meta = {
            let guard = state.table.read().unwrap_or_else(|e| e.into_inner());
            guard.staged_files.get(&node.key).cloned()
        };

        let mode = if !flags.is_writable() && !flags.contains(FsOpenFlags::TRUNC) {
            // Read-only open: pin the current object generation.
            if let Some(staged) = staged_meta
                && staged.unflushed_new
            {
                OpenBucketMode::ReadOnly {
                    pin: staged.pin,
                    size: staged.size,
                }
            } else {
                let meta = state
                    .head_object_cached(&node.key)
                    .map_err(|e| e.to_errno())?;
                OpenBucketMode::ReadOnly {
                    pin: Some(meta.pin),
                    size: meta.size,
                }
            }
        } else {
            // Writable open on RW mount.
            let is_new = staged_meta.as_ref().is_some_and(|s| s.unflushed_new);
            let trunc = flags.contains(FsOpenFlags::TRUNC);
            let append = flags.contains(FsOpenFlags::APPEND);

            if is_new || trunc {
                let mut handle = StagedWriteHandle::new(
                    node.key.clone(),
                    state.config.staging_dir.as_deref(),
                    state.config.max_staging_bytes,
                )?;
                handle.mark_dirty();
                let arc = Arc::new(Mutex::new(handle));
                state.register_active_staged(ino, &arc);
                state.update_staged_size(&node.key, 0);
                OpenBucketMode::Staged(arc)
            } else if append {
                match state.head_object_cached(&node.key) {
                    Ok(meta) => {
                        let existing = read_entire_pinned(&state, &node.key, &meta.pin, meta.size)?;
                        let handle = StagedWriteHandle::new_with_initial_bytes(
                            node.key.clone(),
                            &existing,
                            state.config.staging_dir.as_deref(),
                            state.config.max_staging_bytes,
                        )?;
                        let arc = Arc::new(Mutex::new(handle));
                        state.register_active_staged(ino, &arc);
                        OpenBucketMode::Staged(arc)
                    }
                    Err(BucketError::NotFound(_)) => {
                        let handle = StagedWriteHandle::new(
                            node.key.clone(),
                            state.config.staging_dir.as_deref(),
                            state.config.max_staging_bytes,
                        )?;
                        let arc = Arc::new(Mutex::new(handle));
                        state.register_active_staged(ino, &arc);
                        OpenBucketMode::Staged(arc)
                    }
                    Err(e) => return Err(e.to_errno()),
                }
            } else {
                // Existing file opened O_WRONLY/O_RDWR without O_TRUNC or O_APPEND.
                let meta = state
                    .head_object_cached(&node.key)
                    .map_err(|e| e.to_errno())?;
                if meta.size == 0 {
                    let handle = StagedWriteHandle::new(
                        node.key.clone(),
                        state.config.staging_dir.as_deref(),
                        state.config.max_staging_bytes,
                    )?;
                    let arc = Arc::new(Mutex::new(handle));
                    state.register_active_staged(ino, &arc);
                    OpenBucketMode::Staged(arc)
                } else {
                    OpenBucketMode::ExistingUnstaged {
                        pin: meta.pin,
                        size: meta.size,
                    }
                }
            }
        };

        let open_token = self.next_open_token.fetch_add(1, Ordering::Relaxed);
        let open_file = Arc::new(OpenBucketFile {
            state,
            ino,
            key: node.key,
            mode,
        });
        self.opens
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(open_token, open_file);

        Ok((open_token, inode_backend_id))
    }

    fn abort_open(&self, _thread: &RegisteredThread, backend_id: u64, _backend_aux: u64) {
        if let Some(open) = self
            .opens
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&backend_id)
        {
            open.state.prune_active_staged(open.ino);
        }
    }

    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let open = self.get_open(ctx.backend_id)?;
        let off = ctx.offset.load(Ordering::Acquire);
        let n = match &open.mode {
            OpenBucketMode::ReadOnly { pin: None, .. } => 0,
            OpenBucketMode::ReadOnly {
                pin: Some(pin),
                size,
            }
            | OpenBucketMode::ExistingUnstaged { pin, size } => {
                read_pinned_range(&open.state, &open.key, pin, *size, off, buf)?
            }
            OpenBucketMode::Staged(staged) => {
                let guard = staged.lock().unwrap_or_else(|e| e.into_inner());
                guard.read_at(off, buf)?
            }
        };
        ctx.offset
            .store(off.saturating_add(n as u64), Ordering::Release);
        Ok(n)
    }

    fn pread(&self, ctx: &FileOpContext<'_>, offset: u64, buf: &mut [u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let open = self.get_open(ctx.backend_id)?;
        match &open.mode {
            OpenBucketMode::ReadOnly { pin: None, .. } => Ok(0),
            OpenBucketMode::ReadOnly {
                pin: Some(pin),
                size,
            }
            | OpenBucketMode::ExistingUnstaged { pin, size } => {
                read_pinned_range(&open.state, &open.key, pin, *size, offset, buf)
            }
            OpenBucketMode::Staged(staged) => {
                let guard = staged.lock().unwrap_or_else(|e| e.into_inner());
                guard.read_at(offset, buf)
            }
        }
    }

    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        let open = self.get_open(ctx.backend_id)?;
        if open.state.config.read_only {
            return Err(Errno::EROFS);
        }
        let OpenBucketMode::Staged(staged) = &open.mode else {
            return Err(Errno::EOPNOTSUPP);
        };
        let (written, new_end) = {
            let mut guard = staged.lock().unwrap_or_else(|e| e.into_inner());
            if ctx.flags.contains(FsOpenFlags::APPEND) {
                let n = guard.append(data)?;
                let end = guard.written_len();
                (n, end)
            } else {
                let off = ctx.offset.load(Ordering::Acquire);
                let n = guard.write_at(off, data)?;
                let end = off.saturating_add(n as u64);
                (n, end)
            }
        };
        ctx.offset.store(new_end, Ordering::Release);
        open.state.update_staged_size(&open.key, new_end);
        sync_vfs_inode_size(ctx, new_end);
        Ok(written)
    }

    fn pwrite(&self, ctx: &FileOpContext<'_>, offset: u64, data: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        let open = self.get_open(ctx.backend_id)?;
        if open.state.config.read_only {
            return Err(Errno::EROFS);
        }
        let OpenBucketMode::Staged(staged) = &open.mode else {
            return Err(Errno::EOPNOTSUPP);
        };
        let (written, new_end) = {
            let mut guard = staged.lock().unwrap_or_else(|e| e.into_inner());
            let n = guard.write_at(offset, data)?;
            (n, guard.written_len())
        };
        open.state.update_staged_size(&open.key, new_end);
        sync_vfs_inode_size(ctx, new_end);
        Ok(written)
    }

    fn lseek(&self, ctx: &FileOpContext<'_>, whence: SeekFrom) -> Result<u64, Errno> {
        if ctx.flags.contains(FsOpenFlags::PATH) {
            return Err(Errno::EBADF);
        }
        let cur = ctx.offset.load(Ordering::Acquire);
        let next = match whence {
            SeekFrom::Start(pos) => pos,
            SeekFrom::Current(delta) => cur.checked_add_signed(delta).ok_or(Errno::EINVAL)?,
            SeekFrom::End(delta) => {
                let open = self.get_open(ctx.backend_id)?;
                let len = match &open.mode {
                    OpenBucketMode::ReadOnly { size, .. }
                    | OpenBucketMode::ExistingUnstaged { size, .. } => *size,
                    OpenBucketMode::Staged(staged) => staged
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .written_len(),
                };
                len.checked_add_signed(delta).ok_or(Errno::EINVAL)?
            }
        };
        ctx.offset.store(next, Ordering::Release);
        Ok(next)
    }

    fn poll_readiness(&self, _ctx: &FileOpContext<'_>) -> PollEvents {
        PollEvents::IN | PollEvents::OUT
    }

    fn flush(&self, ctx: &FileOpContext<'_>) -> Result<(), Errno> {
        if ctx.flags.contains(FsOpenFlags::PATH) || !ctx.flags.is_writable() {
            return Ok(());
        }
        let Ok(open) = self.get_open(ctx.backend_id) else {
            return Ok(());
        };
        if let Err(err) = flush_open_staged(&open, Some(ctx)) {
            open.state.record_error(err);
            return Err(err);
        }
        Ok(())
    }

    fn fsync(&self, ctx: &FileOpContext<'_>, _datasync: bool) -> Result<(), Errno> {
        if ctx.flags.contains(FsOpenFlags::PATH) {
            return Err(Errno::EBADF);
        }
        let open = self.get_open(ctx.backend_id)?;
        if open.state.config.read_only {
            return Ok(());
        }
        flush_open_staged(&open, Some(ctx))
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        if ctx.flags.contains(FsOpenFlags::PATH) {
            return;
        }
        let open = self
            .opens
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&ctx.backend_id);
        if let Some(open) = open {
            if let Err(err) = flush_open_staged(&open, None) {
                open.state.record_error(err);
            }
            let ino = open.ino;
            let key = open.key.clone();
            let state = Arc::clone(&open.state);
            drop(open);
            state.prune_active_staged(ino);
            state.clear_staged_if_last_writer(ino, &key);
        }
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        let dev = ctx.fs.map_or(0, |f| f.id().raw());
        let (state, ino, size, mtime_ns) = if ctx.flags.contains(FsOpenFlags::PATH) {
            let mount_id = unpack_mount_id(ctx.backend_id);
            let state = self.get_mount(mount_id)?;
            let (ino, node) = state
                .resolve_backend_id(ctx.backend_id)
                .ok_or(Errno::ENOENT)?;
            let meta = state
                .head_object_cached(&node.key)
                .map_err(|e| e.to_errno())?;
            (
                state,
                ino,
                meta.size,
                meta.last_modified_unix_ms.map_or(0, ms_to_ns),
            )
        } else {
            let open = self.get_open(ctx.backend_id)?;
            let (size, mtime_ns) = match &open.mode {
                OpenBucketMode::ReadOnly { size, .. }
                | OpenBucketMode::ExistingUnstaged { size, .. } => (*size, 0),
                OpenBucketMode::Staged(staged) => {
                    let len = staged
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .written_len();
                    (len, ms_to_ns(now_unix_ms()))
                }
            };
            (Arc::clone(&open.state), open.ino, size, mtime_ns)
        };

        let mut st = Stat {
            dev,
            ino,
            mode: state.file_mode_full(),
            nlink: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
            size,
            blksize: 4096,
            blocks: size.div_ceil(512),
            atime_ns: mtime_ns,
            mtime_ns,
            ctime_ns: mtime_ns,
        };
        if let Some(fs) = ctx.fs
            && let Ok(vfs_st) = fs.stat_inode(ctx.inode)
        {
            st.ino = vfs_st.ino;
            if st.mtime_ns == 0 {
                st.atime_ns = vfs_st.atime_ns;
                st.mtime_ns = vfs_st.mtime_ns;
                st.ctime_ns = vfs_st.ctime_ns;
            }
        }
        Ok(st)
    }

    fn readdir(&self, ctx: &FileOpContext<'_>, _max_entries: usize) -> Result<Vec<Dirent>, Errno> {
        if ctx.flags.contains(FsOpenFlags::PATH) {
            return Err(Errno::EBADF);
        }
        Err(Errno::ENOTDIR)
    }
}
