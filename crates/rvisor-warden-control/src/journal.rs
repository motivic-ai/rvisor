//! Atomic durable exit journal for [`ExitRecord`].
//!
//! Writes a temporary file in the same directory as the target journal path,
//! calls `sync_all()`, atomically renames it into place, and performs a
//! best-effort parent directory sync so a restarting worker never observes a
//! truncated or half-written file.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_protocol::{ExitRecord, WireError};

use crate::error::ControlError;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomic reader/writer for a warden's `--exit-journal <path>` file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExitJournal {
    path: PathBuf,
}

impl ExitJournal {
    /// Create a journal handle targeting `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Return the target exit journal path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Atomically encode and persist `record` to this journal's path.
    pub fn write(&self, record: &ExitRecord) -> Result<(), ControlError> {
        Self::write_atomic(&self.path, record)
    }

    /// Read and decode the [`ExitRecord`] stored at this journal's path.
    pub fn read(&self) -> Result<ExitRecord, ControlError> {
        Self::read_file(&self.path)
    }

    /// Read and decode the [`ExitRecord`] if the journal file exists, returning
    /// `Ok(None)` when the file does not exist (`ErrorKind::NotFound`).
    pub fn try_read(&self) -> Result<Option<ExitRecord>, ControlError> {
        Self::try_read_file(&self.path)
    }

    /// Atomically persist `record` to `path` via a unique same-directory temp
    /// file, `sync_all()`, `rename()`, and best-effort parent directory sync.
    pub fn write_atomic(path: impl AsRef<Path>, record: &ExitRecord) -> Result<(), ControlError> {
        let path = path.as_ref();
        let file_name = path.file_name().ok_or(ControlError::InvalidArgument(
            "exit journal path has no file name",
        ))?;

        // Validate and encode before touching the filesystem.
        let encoded = record.encode()?;

        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };

        let (mut tmp_file, tmp_path) = create_unique_temp_file(parent, file_name)?;
        let mut guard = TempFileGuard::new(tmp_path);

        tmp_file.write_all(&encoded)?;
        tmp_file.sync_all()?;
        drop(tmp_file);

        fs::rename(guard.path(), path)?;
        guard.disarm();

        // Best-effort parent directory sync (may be unsupported on some virtual filesystems).
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }

        Ok(())
    }

    /// Read and decode an [`ExitRecord`] from `path`.
    pub fn read_file(path: impl AsRef<Path>) -> Result<ExitRecord, ControlError> {
        let bytes = fs::read(path.as_ref())?;
        decode_exact_exit_record(&bytes)
    }

    /// Read and decode an [`ExitRecord`] from `path`, returning `Ok(None)` if
    /// the file does not exist.
    pub fn try_read_file(path: impl AsRef<Path>) -> Result<Option<ExitRecord>, ControlError> {
        match fs::read(path.as_ref()) {
            Ok(bytes) => Ok(Some(decode_exact_exit_record(&bytes)?)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(ControlError::Io(err)),
        }
    }
}

fn decode_exact_exit_record(bytes: &[u8]) -> Result<ExitRecord, ControlError> {
    if bytes.len() > ExitRecord::WIRE_LEN {
        return Err(ControlError::Wire(WireError::TrailingBytes(
            bytes.len() - ExitRecord::WIRE_LEN,
        )));
    }
    Ok(ExitRecord::decode(bytes)?)
}

fn create_unique_temp_file(
    parent: &Path,
    target_name: &std::ffi::OsStr,
) -> io::Result<(File, PathBuf)> {
    const MAX_ATTEMPTS: usize = 32;
    let pid = std::process::id();

    for _ in 0..MAX_ATTEMPTS {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut name = OsString::from(".");
        name.push(target_name);
        name.push(format!(".tmp.{pid}.{seq}"));
        let candidate = parent.join(name);

        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((file, candidate)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to create unique exit journal temporary file",
    ))
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
#[path = "journal_tests.rs"]
mod tests;
