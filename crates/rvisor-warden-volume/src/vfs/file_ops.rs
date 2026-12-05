use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::{
    Dirent, FileOpContext, FileOps, OpenFlags as FsOpenFlags, PollEvents, SeekFrom, Stat, Vfs,
};
use rvisor_kernel_table::RegisteredThread;

use crate::error::VolumeClientError;
use crate::proto::{InodeId, OpenFlags as VolOpenFlags, OpenHandle};

use super::state::VolumeFsState;
use super::{VOLUME_FILE_KIND, attr_to_stat, ms_to_ns, unpack_mount_id, volume_err_to_errno};

struct OpenVolumeFile {
    state: Arc<VolumeFsState>,
    vol_ino: InodeId,
    handle: OpenHandle,
    closed: AtomicBool,
}

impl OpenVolumeFile {
    fn close_once(&self) -> Result<(), VolumeClientError> {
        if self
            .closed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.state.mount.close(self.handle)
        } else {
            Ok(())
        }
    }
}

/// Shared [`FileOps`] dispatcher supporting multiple mounted [`VolumeFs`] instances
/// inside a single [`Vfs`] (or across multiple [`Vfs`] instances).
///
/// Registered under [`VOLUME_FILE_KIND`]. Callers may use [`VolumeFsRegistry::global`]
/// (the default used by [`VolumeFs::mount_at`]) or create an isolated registry with
/// [`VolumeFsRegistry::new`].
pub struct VolumeFsRegistry {
    mounts: RwLock<HashMap<u32, Arc<VolumeFsState>>>,
    opens: RwLock<HashMap<u64, Arc<OpenVolumeFile>>>,
    registered_vfs: Mutex<Vec<Weak<Vfs>>>,
    next_open_token: AtomicU64,
}

impl VolumeFsRegistry {
    /// Create a new isolated [`VolumeFsRegistry`].
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            mounts: RwLock::new(HashMap::new()),
            opens: RwLock::new(HashMap::new()),
            registered_vfs: Mutex::new(Vec::new()),
            next_open_token: AtomicU64::new(1),
        })
    }

    /// Return the process-wide default [`VolumeFsRegistry`].
    ///
    /// Sharing this registry across [`VolumeFs::mount_at`] calls allows mounting multiple
    /// shared volumes into the same [`Vfs`] without colliding on [`VOLUME_FILE_KIND`].
    pub fn global() -> Arc<Self> {
        static GLOBAL: OnceLock<Arc<VolumeFsRegistry>> = OnceLock::new();
        Arc::clone(GLOBAL.get_or_init(Self::new))
    }

    /// Register this dispatcher on `vfs` under [`VOLUME_FILE_KIND`].
    ///
    /// Returns `Ok(())` if `self` is already registered on `vfs`, or `Err(Errno::EEXIST)`
    /// if a different [`FileOps`] handler already occupies [`VOLUME_FILE_KIND`] on `vfs`.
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
        vfs.try_register_file_ops(VOLUME_FILE_KIND, Arc::clone(self) as Arc<dyn FileOps>)?;
        reg.push(Arc::downgrade(vfs));
        Ok(())
    }

    /// Register this dispatcher on `vfs` under [`VOLUME_FILE_KIND`].
    ///
    /// Prefer [`Self::try_register_with_vfs`] when mounting multiple volumes onto the same
    /// [`Vfs`] (so re-registration with the same registry is idempotent and collisions with a
    /// distinct dispatcher fail cleanly with `Errno::EEXIST`).
    pub fn register_with_vfs(self: &Arc<Self>, vfs: &Vfs) {
        vfs.register_file_ops(VOLUME_FILE_KIND, Arc::clone(self) as Arc<dyn FileOps>);
    }

    pub(super) fn register_mount(&self, state: Arc<VolumeFsState>) {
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

    fn get_mount(&self, mount_id: u32) -> Result<Arc<VolumeFsState>, Errno> {
        self.mounts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&mount_id)
            .cloned()
            .ok_or(Errno::ENOENT)
    }

    fn get_open(&self, open_token: u64) -> Result<Arc<OpenVolumeFile>, Errno> {
        self.opens
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&open_token)
            .cloned()
            .ok_or(Errno::EBADF)
    }

    fn sync_vfs_inode_after_write(&self, ctx: &FileOpContext<'_>, open: &OpenVolumeFile) {
        if let Ok(attr) = open
            .state
            .retry_on_pending_recall(|| open.state.mount.getattr(open.vol_ino))
        {
            open.state
                .update_cached_attr_for_vol_ino(open.vol_ino, &attr);
            if let Some(fs) = ctx.fs {
                let mtime_ns = ms_to_ns(attr.mtime_unix_ms);
                let _ = fs.update_inode_meta(ctx.inode, |m| {
                    m.size = attr.size;
                    m.mtime_ns = mtime_ns;
                    m.ctime_ns = mtime_ns;
                });
            }
        }
    }
}

impl FileOps for VolumeFsRegistry {
    fn on_open(
        &self,
        _thread: &RegisteredThread,
        inode_backend_id: u64,
        flags: FsOpenFlags,
    ) -> Result<(u64, u64), Errno> {
        let mount_id = unpack_mount_id(inode_backend_id);
        let state = self.get_mount(mount_id)?;
        let vol_ino = state
            .resolve_backend_id(inode_backend_id)
            .ok_or(Errno::ENOENT)?;

        if state.is_read_only()
            && (flags.is_writable()
                || flags.contains(FsOpenFlags::TRUNC)
                || flags.contains(FsOpenFlags::APPEND))
        {
            return Err(Errno::EROFS);
        }

        // Note: `Vfs::open_target_pinned` already invokes `setattr_in_backing(..., size: Some(0))`
        // followed by `FsBacking::truncate_inode(..., 0)` for `O_TRUNC` on regular files before
        // calling `on_open`, so we pass `truncate: false` here to avoid issuing a redundant
        // `Truncate` RPC.
        let vol_flags = VolOpenFlags {
            read: flags.is_readable(),
            write: flags.is_writable(),
            truncate: false,
            append: flags.contains(FsOpenFlags::APPEND),
            requested_lease: None,
        };
        let io_lock = state.inode_io_lock(vol_ino);
        let handle = state
            .retry_on_pending_recall(|| {
                let _io_guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
                state.mount.open(vol_ino, vol_flags)
            })
            .map_err(|e| state.map_err(e))?;

        let open_token = self.next_open_token.fetch_add(1, Ordering::Relaxed);
        let open_file = Arc::new(OpenVolumeFile {
            state,
            vol_ino,
            handle,
            closed: AtomicBool::new(false),
        });
        self.opens
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(open_token, open_file);

        Ok((open_token, inode_backend_id))
    }

    fn abort_open(&self, _thread: &RegisteredThread, backend_id: u64, _backend_aux: u64) {
        let open = self
            .opens
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&backend_id);
        if let Some(open) = open {
            let _ = open.close_once();
        }
    }

    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let open = self.get_open(ctx.backend_id)?;
        let off = ctx.offset.load(Ordering::Acquire);
        let bytes = open
            .state
            .retry_on_pending_recall(|| open.state.mount.read(open.handle, off, buf.len()))
            .map_err(volume_err_to_errno)?;
        let n = bytes.len().min(buf.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        ctx.offset
            .store(off.saturating_add(n as u64), Ordering::Release);
        Ok(n)
    }

    fn pread(&self, ctx: &FileOpContext<'_>, offset: u64, buf: &mut [u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let open = self.get_open(ctx.backend_id)?;
        let bytes = open
            .state
            .retry_on_pending_recall(|| open.state.mount.read(open.handle, offset, buf.len()))
            .map_err(volume_err_to_errno)?;
        let n = bytes.len().min(buf.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }

    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        let open = self.get_open(ctx.backend_id)?;
        if open.state.is_read_only() {
            return Err(Errno::EROFS);
        }
        let (written, new_end) = if ctx.flags.contains(FsOpenFlags::APPEND) {
            let io_lock = open.state.inode_io_lock(open.vol_ino);
            let (written, new_end) = open
                .state
                .retry_on_pending_recall(|| {
                    let _io_guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
                    open.state
                        .mount
                        .write_append(open.handle, open.vol_ino, data)
                })
                .map_err(volume_err_to_errno)?;
            ctx.offset.store(new_end, Ordering::Release);
            (written, new_end)
        } else {
            let off = ctx.offset.load(Ordering::Acquire);
            let written = open
                .state
                .retry_on_pending_recall(|| open.state.mount.write(open.handle, off, data))
                .map_err(volume_err_to_errno)?;
            let new_end = off.saturating_add(written as u64);
            ctx.offset.store(new_end, Ordering::Release);
            (written, new_end)
        };
        let _ = new_end;
        self.sync_vfs_inode_after_write(ctx, &open);
        Ok(written)
    }

    fn pwrite(&self, ctx: &FileOpContext<'_>, offset: u64, data: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        let open = self.get_open(ctx.backend_id)?;
        if open.state.is_read_only() {
            return Err(Errno::EROFS);
        }
        let written = open
            .state
            .retry_on_pending_recall(|| open.state.mount.write(open.handle, offset, data))
            .map_err(volume_err_to_errno)?;
        self.sync_vfs_inode_after_write(ctx, &open);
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
                let len = open
                    .state
                    .retry_on_pending_recall(|| open.state.mount.getattr(open.vol_ino))
                    .map_err(volume_err_to_errno)?
                    .size;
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
        // Match `SharedVolumeMount::close` close-to-open semantics on plain `close(2)`:
        // - Unpublished files created under an active directory lease stay batched inside
        //   the directory lease (zero per-file RPCs) until batch cap/age, explicit
        //   `sync_file`/`sync_dir`/`sync_mount`, or dir-lease recall.
        // - Published files publish any dirty extents for close-to-open visibility across
        //   sandboxes and dup'd FDs WITHOUT forcing `uploader.sync_durable()` (which
        //   belongs to explicit `fsync`/`sync_file`, not plain `close(2)`).
        // Serialized per `vol_ino` outside `table` and `SharedVolumeMount::cache` locks so
        // concurrent `close(2)` / `O_APPEND` on the same file cannot race two `Publish` RPCs
        // with stale extent base versions, and publish errors propagate to `close(2)`.
        {
            let io_lock = open.state.inode_io_lock(open.vol_ino);
            open.state
                .retry_on_pending_recall(|| {
                    let _io_guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
                    if !open.state.mount.is_unpublished_dir_file(open.vol_ino)
                        && open.state.mount.needs_publish(open.vol_ino)
                    {
                        open.state.mount.publish_dirty(open.vol_ino)?;
                    }
                    Ok(())
                })
                .map_err(volume_err_to_errno)?;
        }
        self.sync_vfs_inode_after_write(ctx, &open);
        Ok(())
    }

    fn fsync(&self, ctx: &FileOpContext<'_>, _datasync: bool) -> Result<(), Errno> {
        if ctx.flags.contains(FsOpenFlags::PATH) {
            return Err(Errno::EBADF);
        }
        let open = self.get_open(ctx.backend_id)?;
        {
            let io_lock = open.state.inode_io_lock(open.vol_ino);
            open.state
                .retry_on_pending_recall(|| {
                    let _io_guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
                    open.state.mount.fsync_file(open.vol_ino)
                })
                .map_err(volume_err_to_errno)?;
        }
        if let Some(attr) = open.state.mount.cached_attr(open.vol_ino) {
            open.state
                .update_cached_attr_for_vol_ino(open.vol_ino, &attr);
            if let Some(fs) = ctx.fs {
                let mtime_ns = ms_to_ns(attr.mtime_unix_ms);
                let _ = fs.update_inode_meta(ctx.inode, |m| {
                    m.size = attr.size;
                    m.mtime_ns = mtime_ns;
                    m.ctime_ns = mtime_ns;
                });
            }
        }
        Ok(())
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
            let io_lock = open.state.inode_io_lock(open.vol_ino);
            let _io_guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
            // A failed close keeps its dirty pages; `sync_mount` reports what is left at exit.
            let _ = open.close_once();
        }
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        let dev = ctx.fs.map_or(0, |f| f.id().raw());
        let attr = if ctx.flags.contains(FsOpenFlags::PATH) {
            let mount_id = unpack_mount_id(ctx.backend_id);
            let state = self.get_mount(mount_id)?;
            let vol_ino = state
                .resolve_backend_id(ctx.backend_id)
                .ok_or(Errno::ENOENT)?;
            state
                .retry_on_pending_recall(|| state.mount.getattr(vol_ino))
                .map_err(volume_err_to_errno)?
        } else {
            let open = self.get_open(ctx.backend_id)?;
            open.state
                .retry_on_pending_recall(|| open.state.mount.getattr(open.vol_ino))
                .map_err(volume_err_to_errno)?
        };
        let mut st = attr_to_stat(dev, &attr);
        // Match the VFS `InodeMeta::ino` so `stat(path).ino == fstat(fd).ino` agrees with
        // the VFS inode metadata (volume regular files carry their volume-assigned `InodeId`).
        if let Some(fs) = ctx.fs
            && let Ok(vfs_st) = fs.stat_inode(ctx.inode)
        {
            st.ino = vfs_st.ino;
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

// ---------------------------------------------------------------------------
