//! Streaming O(1)-memory read and write handles over sandbox VFS files.

use crate::abi::SeekFrom;
use crate::fd_table::FdTable;
use crate::perm::DacCred;
use crate::vfs::Vfs;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_table::QuiescenceDomain;
use std::io;
use std::sync::Arc;

/// Streaming chunk-by-chunk reader for a sandbox VFS file.
///
/// Owns a private single-slot [`FdTable`] rather than holding a `RegisteredThread`
/// across calls, so it is `Send` and never blocks quiescent-state reclamation.
pub struct DirectReadStream {
    vfs: Arc<Vfs>,
    domain: Arc<QuiescenceDomain>,
    fd_table: Arc<FdTable>,
    fd: u32,
    closed: bool,
}

impl DirectReadStream {
    pub(super) fn new(
        vfs: Arc<Vfs>,
        domain: Arc<QuiescenceDomain>,
        fd_table: Arc<FdTable>,
        fd: u32,
    ) -> Self {
        Self {
            vfs,
            domain,
            fd_table,
            fd,
            closed: false,
        }
    }

    /// Read the next chunk of bytes from the current stream offset.
    ///
    /// Returns `Ok(0)` at EOF.
    pub fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, Errno> {
        if self.closed {
            return Err(Errno::EBADF);
        }
        let thread = self.domain.register();
        self.vfs.read(&thread, &self.fd_table, self.fd, buf)
    }

    /// Positional read at `offset` without changing the stream offset.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, Errno> {
        if self.closed {
            return Err(Errno::EBADF);
        }
        let thread = self.domain.register();
        self.vfs
            .pread(&thread, &self.fd_table, self.fd, offset, buf)
    }

    /// Reposition the stream offset.
    pub fn seek(&mut self, from: SeekFrom) -> Result<u64, Errno> {
        if self.closed {
            return Err(Errno::EBADF);
        }
        let thread = self.domain.register();
        self.vfs.lseek(&thread, &self.fd_table, self.fd, from)
    }

    /// Close the underlying VFS file description explicitly.
    pub fn close(mut self) {
        self.close_inner();
    }

    fn close_inner(&mut self) {
        if !self.closed {
            self.closed = true;
            let thread = self.domain.register();
            self.vfs.close_all_fds(&thread, &self.fd_table);
        }
    }
}

impl io::Read for DirectReadStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_chunk(buf)
            .map_err(|e| io::Error::from_raw_os_error(e.raw()))
    }
}

impl Drop for DirectReadStream {
    fn drop(&mut self) {
        self.close_inner();
    }
}

pub(super) struct AtomicCommit {
    pub temp_path: String,
    pub target_path: String,
    pub cred: DacCred,
}

/// Streaming writer for a sandbox VFS file, supporting both direct and atomic
/// (`temp + rename`) writes.
///
/// If dropped without calling [`Self::finish`], an atomic write stream closes its
/// descriptor and best-effort unlinks the temporary sibling file so aborted writes
/// leave zero debris.
pub struct DirectWriteStream {
    vfs: Arc<Vfs>,
    domain: Arc<QuiescenceDomain>,
    fd_table: Arc<FdTable>,
    fd: u32,
    atomic_commit: Option<AtomicCommit>,
    finished: bool,
}

impl DirectWriteStream {
    pub(super) fn new(
        vfs: Arc<Vfs>,
        domain: Arc<QuiescenceDomain>,
        fd_table: Arc<FdTable>,
        fd: u32,
        atomic_commit: Option<AtomicCommit>,
    ) -> Self {
        Self {
            vfs,
            domain,
            fd_table,
            fd,
            atomic_commit,
            finished: false,
        }
    }

    /// Write a chunk of bytes to the stream, returning the number of bytes written.
    pub fn write_chunk(&mut self, data: &[u8]) -> Result<usize, Errno> {
        if self.finished {
            return Err(Errno::EBADF);
        }
        let thread = self.domain.register();
        self.vfs.write(&thread, &self.fd_table, self.fd, data)
    }

    /// Write the entire `data` slice to the stream.
    pub fn write_all_bytes(&mut self, mut data: &[u8]) -> Result<(), Errno> {
        while !data.is_empty() {
            let n = self.write_chunk(data)?;
            if n == 0 {
                return Err(Errno::EIO);
            }
            data = &data[n..];
        }
        Ok(())
    }

    /// Close the descriptor and, for atomic writes, rename the sibling temporary
    /// file over the target path.
    pub fn finish(mut self) -> Result<(), Errno> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        let thread = self.domain.register();
        let close_res = self.vfs.close(&thread, &self.fd_table, self.fd);
        self.vfs.close_all_fds(&thread, &self.fd_table);
        let Some(commit) = self.atomic_commit.take() else {
            return close_res;
        };
        if let Err(e) = close_res {
            self.cleanup_temp(&thread, &commit);
            return Err(e);
        }
        let fs_ctx = self.vfs.create_root_fs_context(&thread, 0)?;
        let rename_res = self.vfs.rename_at_with_cred(
            &thread,
            fs_ctx,
            None,
            commit.temp_path.as_bytes(),
            None,
            commit.target_path.as_bytes(),
            0,
            commit.cred,
        );
        if rename_res.is_err() {
            let _ = self.vfs.unlink_with_cred(
                &thread,
                fs_ctx,
                commit.temp_path.as_bytes(),
                commit.cred,
            );
        }
        self.vfs.unpin_fs_context(&thread, fs_ctx);
        rename_res
    }

    fn cleanup_temp(&self, thread: &rvisor_kernel_table::RegisteredThread, commit: &AtomicCommit) {
        if let Ok(fs_ctx) = self.vfs.create_root_fs_context(thread, 0) {
            let _ =
                self.vfs
                    .unlink_with_cred(thread, fs_ctx, commit.temp_path.as_bytes(), commit.cred);
            self.vfs.unpin_fs_context(thread, fs_ctx);
        }
    }
}

impl io::Write for DirectWriteStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_chunk(buf)
            .map_err(|e| io::Error::from_raw_os_error(e.raw()))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for DirectWriteStream {
    fn drop(&mut self) {
        if !self.finished {
            self.finished = true;
            let thread = self.domain.register();
            self.vfs.close_all_fds(&thread, &self.fd_table);
            if let Some(commit) = self.atomic_commit.take() {
                self.cleanup_temp(&thread, &commit);
            }
        }
    }
}
