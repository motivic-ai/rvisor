//! Deterministic per-job host run directory layout for `rvisor-warden`.
//!
//! Matches `rvisor-worker`'s `JobRunLayout` (`<run_root>/jobs/<shard:04x>-<sequence:016x>/`)
//! so a restarted or live-upgraded worker can deterministically rediscover every running
//! warden's control socket and exit journal.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rvisor_protocol::JobId;

/// Canonical filename for the warden control Unix domain socket inside a job directory.
pub const WARDEN_CONTROL_SOCKET_NAME: &str = "warden.sock";

/// Canonical filename for the atomic exit journal inside a job directory.
pub const WARDEN_EXIT_JOURNAL_NAME: &str = "exit.journal";

/// Canonical filename for the exported root image id inside a job directory.
pub const WARDEN_ROOT_EXPORT_NAME: &str = "root-export.id";

/// Canonical subdirectory name for job staging files inside a job directory.
pub const WARDEN_STAGING_DIR_NAME: &str = "staging";

/// Canonical subdirectory name for job NIC runtime files inside a job directory.
pub const WARDEN_NIC_DIR_NAME: &str = "nic";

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
pub struct WardenJobDir {
    job_dir: PathBuf,
}

impl WardenJobDir {
    /// Wrap an explicit job directory path (`--job-dir <path>`).
    pub fn new(job_dir: impl Into<PathBuf>) -> Self {
        Self {
            job_dir: job_dir.into(),
        }
    }

    /// Construct the deterministic layout for `job_id` under `run_root`:
    /// `<run_root>/jobs/<shard:04x>-<sequence:016x>`.
    pub fn for_job(run_root: &Path, job_id: JobId) -> Self {
        let job_dir = run_root.join("jobs").join(format_job_dir_name(job_id));
        Self { job_dir }
    }

    /// Root directory for this job (`<run_root>/jobs/<shard>-<seq>`).
    pub fn job_dir(&self) -> &Path {
        &self.job_dir
    }

    /// Path to the warden control Unix socket (`<job_dir>/warden.sock`).
    pub fn control_socket_path(&self) -> PathBuf {
        self.job_dir.join(WARDEN_CONTROL_SOCKET_NAME)
    }

    /// Path to the per-job atomic exit journal (`<job_dir>/exit.journal`).
    pub fn exit_journal_path(&self) -> PathBuf {
        self.job_dir.join(WARDEN_EXIT_JOURNAL_NAME)
    }

    /// Path to the exported root image id (`<job_dir>/root-export.id`), present only when a
    /// spec with `export_root` ran to exit status 0.
    pub fn root_export_path(&self) -> PathBuf {
        self.job_dir.join(WARDEN_ROOT_EXPORT_NAME)
    }

    /// Path to the per-job staging directory (`<job_dir>/staging`).
    pub fn staging_dir(&self) -> PathBuf {
        self.job_dir.join(WARDEN_STAGING_DIR_NAME)
    }

    /// Path to the per-job NIC runtime directory (`<job_dir>/nic`).
    pub fn nic_dir(&self) -> PathBuf {
        self.job_dir.join(WARDEN_NIC_DIR_NAME)
    }

    /// Create the job directory and its `staging` and `nic` subdirectories.
    pub fn ensure_dirs(&self) -> io::Result<()> {
        fs::create_dir_all(&self.job_dir)?;
        fs::create_dir_all(self.staging_dir())?;
        fs::create_dir_all(self.nic_dir())?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "layout_tests.rs"]
mod tests;
