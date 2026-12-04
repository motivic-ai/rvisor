//! V2 Read/Write local staging handle with sequential/append write enforcement
//! and whole-object `fsync` / `close` flush semantics.

use std::fs::File;
use std::io;
use std::path::Path;

use rvisor_kernel_abi::errno::Errno;

use super::backend::{BucketBackend, BucketPin, read_file_at};

/// Local anonymous staging file backing an open writable cloud-bucket file.
///
/// Enforces sequential whole-object / append write semantics:
/// - Writes at `offset == written_len` append to the staging file and mark it dirty.
/// - Writes at `offset != written_len` (mid-file random overwrite or sparse gap)
///   fail immediately with `Errno::EOPNOTSUPP`.
/// - `truncate(0)` resets the staging file to empty (`dirty = true`, `truncated = true`).
/// - Non-zero `truncate(new_len)` fails with `Errno::EOPNOTSUPP` unless `new_len == written_len`.
/// - [`Self::flush`] publishes the entire staged object via [`BucketBackend::put_object_fd`].
#[derive(Debug)]
pub struct StagedWriteHandle {
    key: String,
    file: File,
    written_len: u64,
    dirty: bool,
    truncated: bool,
    committed_pin: Option<BucketPin>,
    max_staging_bytes: Option<u64>,
}

impl StagedWriteHandle {
    /// Allocate a fresh empty staging handle for `key`.
    pub fn new(
        key: String,
        staging_dir: Option<&Path>,
        max_staging_bytes: Option<u64>,
    ) -> Result<Self, Errno> {
        let file = create_staging_file(staging_dir)?;
        Ok(Self {
            key,
            file,
            written_len: 0,
            dirty: false,
            truncated: false,
            committed_pin: None,
            max_staging_bytes,
        })
    }

    /// Allocate a staging handle pre-populated with `initial` bytes (used for `O_APPEND`
    /// on an existing object).
    pub fn new_with_initial_bytes(
        key: String,
        initial: &[u8],
        staging_dir: Option<&Path>,
        max_staging_bytes: Option<u64>,
    ) -> Result<Self, Errno> {
        let initial_len = initial.len() as u64;
        if let Some(limit) = max_staging_bytes
            && initial_len > limit
        {
            return Err(Errno::ENOSPC);
        }
        let file = create_staging_file(staging_dir)?;
        if !initial.is_empty() {
            write_all_file_at(&file, 0, initial).map_err(|_| Errno::EIO)?;
        }
        Ok(Self {
            key,
            file,
            written_len: initial_len,
            dirty: false,
            truncated: false,
            committed_pin: None,
            max_staging_bytes,
        })
    }

    /// Object key in the backing bucket.
    #[inline]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Current staged length in bytes.
    #[inline]
    pub const fn written_len(&self) -> u64 {
        self.written_len
    }

    /// Whether uncommitted staged modifications are pending flush.
    #[inline]
    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Whether this handle was explicitly truncated to zero.
    #[inline]
    pub const fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// Most recent pin returned by a successful [`Self::flush`], if any.
    #[inline]
    pub fn committed_pin(&self) -> Option<&BucketPin> {
        self.committed_pin.as_ref()
    }

    /// Mark this handle dirty (e.g., for a newly created 0-byte file that should be
    /// published on `close` / `fsync` even if zero bytes are written).
    #[inline]
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Write `data` at `offset`, requiring `offset == self.written_len`.
    pub fn write_at(&mut self, offset: u64, data: &[u8]) -> Result<usize, Errno> {
        if offset != self.written_len {
            return Err(Errno::EOPNOTSUPP);
        }
        let add = data.len() as u64;
        let new_len = self.written_len.checked_add(add).ok_or(Errno::EFBIG)?;
        if let Some(limit) = self.max_staging_bytes
            && new_len > limit
        {
            return Err(Errno::ENOSPC);
        }
        if !data.is_empty() {
            write_all_file_at(&self.file, offset, data).map_err(|_| Errno::EIO)?;
        }
        self.written_len = new_len;
        self.dirty = true;
        Ok(data.len())
    }

    /// Append `data` at the current staged end of file.
    pub fn append(&mut self, data: &[u8]) -> Result<usize, Errno> {
        self.write_at(self.written_len, data)
    }

    /// Truncate the staged file.
    ///
    /// Truncating to `0` resets the staging file and marks it dirty/truncated.
    /// Truncating to `self.written_len` is a no-op. Any other length returns
    /// `Errno::EOPNOTSUPP`.
    pub fn truncate(&mut self, new_len: u64) -> Result<(), Errno> {
        if new_len == 0 {
            self.file.set_len(0).map_err(|_| Errno::EIO)?;
            self.written_len = 0;
            self.dirty = true;
            self.truncated = true;
            Ok(())
        } else if new_len == self.written_len {
            Ok(())
        } else {
            Err(Errno::EOPNOTSUPP)
        }
    }

    /// Read staged bytes at `offset` into `buf` without mutating file position.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, Errno> {
        if offset >= self.written_len || buf.is_empty() {
            return Ok(0);
        }
        let avail = (self.written_len - offset).min(buf.len() as u64) as usize;
        read_file_at(&self.file, offset, &mut buf[..avail]).map_err(|_| Errno::EIO)
    }

    /// Publish staged contents to `backend` if dirty.
    ///
    /// On error, leaves `dirty = true` so a subsequent `fsync` or `close` can retry.
    pub fn flush(
        &mut self,
        backend: &dyn BucketBackend,
        grant_id: u32,
    ) -> Result<Option<BucketPin>, Errno> {
        if !self.dirty {
            return Ok(self.committed_pin.clone());
        }
        self.file.sync_data().map_err(|_| Errno::EIO)?;
        let pin = backend
            .put_object_fd(grant_id, &self.key, &self.file, 0, self.written_len)
            .map_err(|e| e.to_errno())?;
        self.dirty = false;
        self.committed_pin = Some(pin.clone());
        Ok(Some(pin))
    }
}

fn create_staging_file(staging_dir: Option<&Path>) -> Result<File, Errno> {
    match staging_dir {
        Some(dir) => tempfile::tempfile_in(dir),
        None => tempfile::tempfile(),
    }
    .map_err(|_| Errno::EIO)
}

#[cfg(unix)]
fn write_all_file_at(file: &File, offset: u64, mut data: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let mut pos = offset;
    while !data.is_empty() {
        let n = file.write_at(data, pos)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "zero-byte write to staging file",
            ));
        }
        pos = pos.saturating_add(n as u64);
        data = &data[n..];
    }
    Ok(())
}

#[cfg(not(unix))]
fn write_all_file_at(file: &File, offset: u64, data: &[u8]) -> io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    let mut cloned = file.try_clone()?;
    cloned.seek(SeekFrom::Start(offset))?;
    cloned.write_all(data)
}
