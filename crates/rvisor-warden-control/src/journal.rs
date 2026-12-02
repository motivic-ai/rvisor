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
mod tests {
    use rvisor_protocol::{Attempt, ExitReason, JobId, PlacementEpoch, RECORD_VERSION};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_record(code: i32) -> ExitRecord {
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id: JobId::new(2, 42),
            reason: ExitReason::Exited,
            worker_id: 9,
            epoch: PlacementEpoch(3),
            attempt: Attempt(1),
            exit_code: code,
            exited_at_unix_ms: 1_800_000_000_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        }
    }

    #[test]
    fn atomic_write_read_roundtrip_leaves_no_temp_files() {
        let tmp = TempDir::new("rvisor-ctrl-journal-unit");
        let path = tmp.0.join("exit.journal");
        let journal = ExitJournal::new(&path);

        assert_eq!(journal.try_read().unwrap(), None);

        let rec = sample_record(0);
        journal.write(&rec).unwrap();

        let entries: Vec<_> = fs::read_dir(&tmp.0)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![OsString::from("exit.journal")]);

        assert_eq!(journal.read().unwrap(), rec);
        assert_eq!(journal.try_read().unwrap(), Some(rec));

        // Overwriting atomically replaces the file and still leaves no temp files.
        let rec2 = sample_record(137);
        journal.write(&rec2).unwrap();
        let entries2: Vec<_> = fs::read_dir(&tmp.0)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries2, vec![OsString::from("exit.journal")]);
        assert_eq!(journal.read().unwrap(), rec2);
    }

    #[test]
    fn rejects_invalid_record_without_creating_files() {
        let tmp = TempDir::new("rvisor-ctrl-journal-badrec");
        let path = tmp.0.join("exit.journal");
        let mut bad = sample_record(0);
        bad.record_version = 999;

        let err = ExitJournal::write_atomic(&path, &bad).unwrap_err();
        assert!(matches!(
            err,
            ControlError::Wire(WireError::UnsupportedVersion(999))
        ));
        assert_eq!(fs::read_dir(&tmp.0).unwrap().count(), 0);
    }

    #[test]
    fn rejects_truncated_and_trailing_bytes() {
        let tmp = TempDir::new("rvisor-ctrl-journal-corrupt");
        let short_path = tmp.0.join("short.journal");
        fs::write(&short_path, [0u8; 10]).unwrap();
        assert!(matches!(
            ExitJournal::read_file(&short_path),
            Err(ControlError::Wire(WireError::BufferTooShort { .. }))
        ));

        let long_path = tmp.0.join("long.journal");
        let mut bytes = sample_record(0).encode().unwrap().to_vec();
        bytes.push(0);
        fs::write(&long_path, bytes).unwrap();
        assert!(matches!(
            ExitJournal::read_file(&long_path),
            Err(ControlError::Wire(WireError::TrailingBytes(1)))
        ));

        let v1_path = tmp.0.join("v1.journal");
        let mut v1_bytes = sample_record(0).encode().unwrap();
        v1_bytes[0..2].copy_from_slice(&1u16.to_le_bytes());
        fs::write(&v1_path, v1_bytes).unwrap();
        assert!(matches!(
            ExitJournal::read_file(&v1_path),
            Err(ControlError::Wire(WireError::UnsupportedVersion(1)))
        ));
    }

    #[test]
    fn failed_rename_cleans_up_temp_file() {
        let tmp = TempDir::new("rvisor-ctrl-journal-rename-fail");
        let dir_target = tmp.0.join("existing-dir");
        fs::create_dir(&dir_target).unwrap();

        let err = ExitJournal::write_atomic(&dir_target, &sample_record(0)).unwrap_err();
        assert!(matches!(err, ControlError::Io(_)));

        let entries: Vec<_> = fs::read_dir(&tmp.0)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![OsString::from("existing-dir")]);
    }
}
