//! Zero-fork, in-process direct filesystem handle for a live [`crate::runtime::RunningSandbox`].
//!
//! Guards every VFS access with the sandbox's `teardown` `RwLock` (acquiring
//! `try_read` *before* registering on [`QuiescenceDomain`], matching
//! [`crate::exec::GuestExecutor`]) so teardown quiescent barriers never deadlock
//! and exited sandboxes cleanly return `Errno::ESRCH`.

use std::io;
use std::sync::{Arc, RwLock, TryLockError, Weak};

use rvisor_kernel_abi::errno::Errno;
pub use rvisor_kernel_fs::{
    DacCred, DirectDirEntry, DirectFileKind, DirectFsHandle, DirectFsOptions, DirectMkdirOptions,
    DirectMvOptions, DirectReadStream, DirectRmOptions, DirectStat, DirectWatchOptions,
    DirectWriteOptions, DirectWriteStream, FsWatchEvent, FsWatchEventKind, FsWatchSubscription,
    SeekFrom, WatchRecvError,
};
use rvisor_kernel_sys::Kernel;
use rvisor_kernel_table::QuiescenceDomain;

fn acquire_teardown_read(
    teardown: &RwLock<bool>,
) -> Result<std::sync::RwLockReadGuard<'_, bool>, Errno> {
    let active = match teardown.try_read() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => return Err(Errno::EBUSY),
    };
    if !*active {
        return Err(Errno::ESRCH);
    }
    Ok(active)
}

/// Cloneable, zero-fork handle to a running sandbox's live VFS.
#[derive(Clone)]
pub struct SandboxDirectFs {
    kernel: Weak<Kernel>,
    domain: Arc<QuiescenceDomain>,
    teardown: Arc<RwLock<bool>>,
    default_cred: DacCred,
}

impl SandboxDirectFs {
    pub(crate) fn new(
        kernel: Weak<Kernel>,
        domain: Arc<QuiescenceDomain>,
        teardown: Arc<RwLock<bool>>,
        default_cred: DacCred,
    ) -> Self {
        Self {
            kernel,
            domain,
            teardown,
            default_cred,
        }
    }

    /// Default [`DacCred`] derived from the sandbox's init task credentials.
    #[inline]
    pub fn default_cred(&self) -> DacCred {
        self.default_cred
    }

    fn with_handle<R>(
        &self,
        f: impl FnOnce(DirectFsHandle) -> Result<R, Errno>,
    ) -> Result<R, Errno> {
        // Acquire teardown gate BEFORE touching the kernel or registering on QuiescenceDomain.
        let _active = acquire_teardown_read(&self.teardown)?;
        let kernel = self.kernel.upgrade().ok_or(Errno::ESRCH)?;
        let vfs = Arc::clone(kernel.vfs().ok_or(Errno::ENOSYS)?);
        let handle = DirectFsHandle::new(vfs, Arc::clone(&self.domain), self.default_cred);
        f(handle)
    }

    /// Open a sandbox file for O(1)-memory streaming reads.
    pub fn open_read(&self, path: &str, opts: DirectFsOptions) -> Result<SandboxReadStream, Errno> {
        let inner = self.with_handle(|h| h.open_read(path, opts))?;
        Ok(SandboxReadStream {
            inner: Some(inner),
            teardown: Arc::clone(&self.teardown),
        })
    }

    /// Read up to `max_bytes` from `path` into memory (`Err(Errno::EFBIG)` if larger).
    pub fn read_all(
        &self,
        path: &str,
        max_bytes: usize,
        opts: DirectFsOptions,
    ) -> Result<Vec<u8>, Errno> {
        self.with_handle(|h| h.read_all(path, max_bytes, opts))
    }

    /// Open a sandbox file for O(1)-memory streaming writes (direct or atomic temp+rename).
    pub fn open_write(
        &self,
        path: &str,
        opts: DirectWriteOptions,
    ) -> Result<SandboxWriteStream, Errno> {
        let inner = self.with_handle(|h| h.open_write(path, opts))?;
        Ok(SandboxWriteStream {
            inner: Some(inner),
            teardown: Arc::clone(&self.teardown),
        })
    }

    /// Write `data` to `path` and commit/close cleanly.
    pub fn write_all(
        &self,
        path: &str,
        data: &[u8],
        opts: DirectWriteOptions,
    ) -> Result<(), Errno> {
        self.with_handle(|h| h.write_all(path, data, opts))
    }

    /// Return metadata for `path` (following a trailing symlink).
    pub fn stat(&self, path: &str, opts: DirectFsOptions) -> Result<DirectStat, Errno> {
        self.with_handle(|h| h.stat(path, opts))
    }

    /// Return metadata for `path` (not following a trailing symlink).
    pub fn lstat(&self, path: &str, opts: DirectFsOptions) -> Result<DirectStat, Errno> {
        self.with_handle(|h| h.lstat(path, opts))
    }

    /// List entries of directory `path` (excluding `.` and `..`).
    pub fn ls(&self, path: &str, opts: DirectFsOptions) -> Result<Vec<DirectDirEntry>, Errno> {
        self.with_handle(|h| h.ls(path, opts))
    }

    /// Create directory `path` (and missing parents when `opts.parents == true`).
    pub fn mkdir(&self, path: &str, opts: DirectMkdirOptions) -> Result<(), Errno> {
        self.with_handle(|h| h.mkdir(path, opts))
    }

    /// Remove a file, symlink, or directory.
    pub fn rm(&self, path: &str, opts: DirectRmOptions) -> Result<(), Errno> {
        self.with_handle(|h| h.rm(path, opts))
    }

    /// Rename or move `src` to `dst`.
    pub fn mv(&self, src: &str, dst: &str, opts: DirectMvOptions) -> Result<(), Errno> {
        self.with_handle(|h| h.mv(src, dst, opts))
    }

    /// Subscribe to live VFS mutation events on `path`.
    pub fn watch(
        &self,
        path: &str,
        opts: DirectWatchOptions,
    ) -> Result<FsWatchSubscription, Errno> {
        self.with_handle(|h| h.watch(path, opts))
    }
}

/// Teardown-guarded streaming reader over a live sandbox file.
pub struct SandboxReadStream {
    inner: Option<DirectReadStream>,
    teardown: Arc<RwLock<bool>>,
}

impl SandboxReadStream {
    /// Read the next chunk of bytes from the current stream offset.
    pub fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, Errno> {
        let _active = acquire_teardown_read(&self.teardown)?;
        self.inner.as_mut().ok_or(Errno::EBADF)?.read_chunk(buf)
    }

    /// Positional read at `offset` without changing the stream offset.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, Errno> {
        let _active = acquire_teardown_read(&self.teardown)?;
        self.inner
            .as_ref()
            .ok_or(Errno::EBADF)?
            .read_at(offset, buf)
    }

    /// Reposition the stream offset.
    pub fn seek(&mut self, from: SeekFrom) -> Result<u64, Errno> {
        let _active = acquire_teardown_read(&self.teardown)?;
        self.inner.as_mut().ok_or(Errno::EBADF)?.seek(from)
    }

    /// Explicitly close the stream.
    pub fn close(mut self) {
        if let Some(stream) = self.inner.take() {
            stream.close();
        }
    }
}

impl io::Read for SandboxReadStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_chunk(buf)
            .map_err(|e| io::Error::from_raw_os_error(e.raw()))
    }
}

/// Teardown-guarded streaming writer over a live sandbox file.
pub struct SandboxWriteStream {
    inner: Option<DirectWriteStream>,
    teardown: Arc<RwLock<bool>>,
}

impl SandboxWriteStream {
    /// Write a chunk of bytes to the stream.
    pub fn write_chunk(&mut self, data: &[u8]) -> Result<usize, Errno> {
        let _active = acquire_teardown_read(&self.teardown)?;
        self.inner.as_mut().ok_or(Errno::EBADF)?.write_chunk(data)
    }

    /// Write all bytes of `data` to the stream.
    pub fn write_all_bytes(&mut self, data: &[u8]) -> Result<(), Errno> {
        let _active = acquire_teardown_read(&self.teardown)?;
        self.inner
            .as_mut()
            .ok_or(Errno::EBADF)?
            .write_all_bytes(data)
    }

    /// Close and (for atomic writes) rename the temporary sibling file into place.
    pub fn finish(mut self) -> Result<(), Errno> {
        let _active = acquire_teardown_read(&self.teardown)?;
        self.inner.take().ok_or(Errno::EBADF)?.finish()
    }
}

impl io::Write for SandboxWriteStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_chunk(buf)
            .map_err(|e| io::Error::from_raw_os_error(e.raw()))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
#[path = "direct_fs_test.rs"]
mod tests;
