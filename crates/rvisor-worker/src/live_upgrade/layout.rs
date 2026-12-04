//! Deterministic per-job host run directory layout and instant CD pickup of versioned
//! `rvisor-warden` binaries (`U6`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rvisor_protocol::JobId;

use super::UpgradeError;

// ===========================================================================
// Deterministic Per-Job Run Directory Layout
// ===========================================================================

/// Format a [`JobId`] into its deterministic directory name (`<shard:04x>-<sequence:016x>`).
pub fn format_job_dir_name(job_id: JobId) -> String {
    format!("{:04x}-{:016x}", job_id.shard, job_id.sequence)
}

/// Parse a deterministic job directory name back into a [`JobId`].
///
/// Requires exact fixed-width lowercase hexadecimal `<shard:4>-<sequence:16>` formatting.
pub fn parse_job_dir_name(name: &str) -> Option<JobId> {
    let (shard_hex, seq_hex) = name.split_once('-')?;
    if shard_hex.len() != 4 || seq_hex.len() != 16 {
        return None;
    }
    if !shard_hex
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || !seq_hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let shard = u16::from_str_radix(shard_hex, 16).ok()?;
    let sequence = u64::from_str_radix(seq_hex, 16).ok()?;
    Some(JobId::new(shard, sequence))
}

/// Deterministic per-job host run directory layout:
/// `<run_root>/jobs/<shard:04x>-<sequence:016x>/{warden.sock,staging,nic,exit.journal}`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobRunLayout {
    job_dir: PathBuf,
}

impl JobRunLayout {
    /// Construct the deterministic layout for `job_id` under `run_root`.
    pub fn for_job(run_root: &Path, job_id: JobId) -> Self {
        let job_dir = run_root.join("jobs").join(format_job_dir_name(job_id));
        Self { job_dir }
    }

    /// Root directory for this job (`<run_root>/jobs/<shard>-<seq>`).
    pub fn job_dir(&self) -> &Path {
        &self.job_dir
    }

    /// Path to the warden control Unix socket (`<job_dir>/warden.sock`).
    pub fn warden_sock(&self) -> PathBuf {
        self.job_dir.join("warden.sock")
    }

    /// Path to the job staging directory (`<job_dir>/staging`).
    pub fn staging_dir(&self) -> PathBuf {
        self.job_dir.join("staging")
    }

    /// Path to the job NIC runtime directory (`<job_dir>/nic`).
    pub fn nic_dir(&self) -> PathBuf {
        self.job_dir.join("nic")
    }

    /// Path to the per-job exit journal file (`<job_dir>/exit.journal`).
    pub fn exit_journal_path(&self) -> PathBuf {
        self.job_dir.join("exit.journal")
    }

    /// Create the job directory and its `staging` and `nic` subdirectories.
    pub fn ensure_dirs(&self) -> io::Result<()> {
        fs::create_dir_all(&self.job_dir)?;
        fs::create_dir_all(self.staging_dir())?;
        fs::create_dir_all(self.nic_dir())?;
        Ok(())
    }

    /// Remove the entire job directory tree (succeeds if already absent).
    pub fn remove_all(&self) -> io::Result<()> {
        match fs::remove_dir_all(&self.job_dir) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }
}

/// Scan `<run_root>/jobs/` deterministically for valid per-job run directories.
///
/// Entries that are not directories or do not match the canonical `<shard:04x>-<seq:016x>`
/// naming convention are ignored. Returned entries are sorted by [`JobId`].
pub fn scan_job_run_dirs(run_root: &Path) -> io::Result<Vec<(JobId, JobRunLayout)>> {
    let jobs_root = run_root.join("jobs");
    let read_dir = match fs::read_dir(&jobs_root) {
        Ok(rd) => rd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };

    let mut found = Vec::new();
    for entry in read_dir {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if !file_type.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(job_id) = parse_job_dir_name(&name) else {
            continue;
        };
        found.push((
            job_id,
            JobRunLayout {
                job_dir: entry.path(),
            },
        ));
    }

    found.sort_by_key(|(job_id, _)| *job_id);
    Ok(found)
}

// ===========================================================================
// U6: Instant CD Pickup of Versioned Warden Binaries
// ===========================================================================

const WARDEN_CURRENT_NAME: &str = "rvisor-warden";
const WARDEN_VERSION_PREFIX: &str = "rvisor-warden-v";

/// Parse a versioned warden binary filename (`rvisor-warden-v<N>`) into `N`.
fn parse_warden_binary_version(file_name: &str) -> Option<u64> {
    let suffix = file_name.strip_prefix(WARDEN_VERSION_PREFIX)?;
    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    suffix.parse::<u64>().ok()
}

/// Resolves the active `rvisor-warden` binary on every new sandbox spawn (`U6`).
///
/// Supports two atomic CD staging patterns inside `bin_dir`:
/// 1. An atomic `rvisor-warden` symlink pointing to a versioned binary (`rvisor-warden-v<N>`)
///    or regular file. If present, the symlink is authoritative (including rollbacks) and
///    fails closed if dangling or pointing to a non-file target.
/// 2. Direct versioned binaries (`rvisor-warden-v<N>`) when no `rvisor-warden` entry exists,
///    selecting the highest valid `N` that resolves to a regular file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WardenBinaryResolver {
    bin_dir: PathBuf,
}

impl WardenBinaryResolver {
    /// Create a resolver backed by `bin_dir`.
    pub fn new(bin_dir: impl Into<PathBuf>) -> Self {
        Self {
            bin_dir: bin_dir.into(),
        }
    }

    /// Return the configured binary directory.
    pub fn bin_dir(&self) -> &Path {
        &self.bin_dir
    }

    /// Resolve the current `(binary_version, path)` for a new warden spawn.
    ///
    /// Fails closed if the directory is missing, the `rvisor-warden` symlink is dangling or
    /// points to a non-file target, or no valid `rvisor-warden-v<N>` binary exists.
    pub fn resolve_current(&self) -> Result<(u64, PathBuf), UpgradeError> {
        let current_link = self.bin_dir.join(WARDEN_CURRENT_NAME);
        match fs::symlink_metadata(&current_link) {
            Ok(_) => {
                let resolved = fs::canonicalize(&current_link).map_err(|err| {
                    UpgradeError::WardenBinaryNotFound(format!(
                        "failed to resolve `{}`: {err}",
                        current_link.display()
                    ))
                })?;
                let meta = fs::metadata(&resolved).map_err(|err| {
                    UpgradeError::WardenBinaryNotFound(format!(
                        "failed to stat resolved warden binary `{}`: {err}",
                        resolved.display()
                    ))
                })?;
                if !meta.is_file() {
                    return Err(UpgradeError::WardenBinaryNotFound(format!(
                        "resolved warden target `{}` is not a regular file",
                        resolved.display()
                    )));
                }
                let version = resolved
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(parse_warden_binary_version)
                    .unwrap_or(0);
                return Ok((version, resolved));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(UpgradeError::WardenBinaryNotFound(format!(
                    "cannot inspect `{}`: {err}",
                    current_link.display()
                )));
            }
        }

        let entries = fs::read_dir(&self.bin_dir).map_err(|err| {
            UpgradeError::WardenBinaryNotFound(format!(
                "cannot read warden binary directory `{}`: {err}",
                self.bin_dir.display()
            ))
        })?;

        let mut best: Option<(u64, PathBuf)> = None;
        for entry in entries {
            let entry = entry.map_err(|err| {
                UpgradeError::WardenBinaryNotFound(format!(
                    "error reading warden binary directory `{}`: {err}",
                    self.bin_dir.display()
                ))
            })?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Some(version) = parse_warden_binary_version(&name) else {
                continue;
            };
            let path = entry.path();
            let meta = match fs::metadata(&path) {
                Ok(meta) => meta,
                Err(_) => continue,
            };
            if !meta.is_file() {
                continue;
            }
            if best.as_ref().is_none_or(|(best_v, _)| version > *best_v) {
                best = Some((version, path));
            }
        }

        best.ok_or_else(|| {
            UpgradeError::WardenBinaryNotFound(format!(
                "no valid `rvisor-warden` or `rvisor-warden-v<N>` binary found in `{}`",
                self.bin_dir.display()
            ))
        })
    }
}
