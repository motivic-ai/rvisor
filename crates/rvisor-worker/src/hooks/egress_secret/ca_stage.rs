//! Worker-side atomic staging and idempotent cleanup of per-sandbox
//! ephemeral egress CA PEM files.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_protocol::{JobId, PlacementEpoch};

static STAGE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Manages a worker-owned root directory for per-sandbox ephemeral CA PEM files.
#[derive(Clone, Debug)]
pub struct CaStageDir {
    root: PathBuf,
}

impl CaStageDir {
    /// Construct a new [`CaStageDir`] rooted at `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Return the root directory path.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Ensure the root directory exists with restricted directory permissions (`0700` on Unix).
    pub fn ensure_dir(&self) -> io::Result<()> {
        ensure_stage_root(&self.root)
    }

    /// Atomically stage `ca_pem` for `(job_id, attempt, epoch)` inside this directory.
    pub fn stage(
        &self,
        job_id: JobId,
        attempt: u32,
        epoch: PlacementEpoch,
        ca_pem: &str,
    ) -> io::Result<PathBuf> {
        stage_sandbox_ca(&self.root, job_id, attempt, epoch, ca_pem)
    }

    /// Best-effort idempotent removal of a staged CA PEM file.
    pub fn remove(&self, path: &Path) {
        remove_sandbox_ca(path);
    }
}

/// Atomically stage a sandbox's ephemeral CA certificate PEM under `root`.
///
/// Creates `root` (mode `0700` on Unix) if absent, writes the PEM to a unique
/// sibling temporary file (`0644` on Unix so the public CA certificate is readable
/// by host/guest staging), calls `sync_all`, and renames into place. On any failure
/// the temporary file is removed best-effort.
pub fn stage_sandbox_ca(
    root: &Path,
    job_id: JobId,
    attempt: u32,
    epoch: PlacementEpoch,
    ca_pem: &str,
) -> io::Result<PathBuf> {
    ensure_stage_root(root)?;

    let file_name = format!(
        "ca-s{}-j{}-a{}-e{}.pem",
        job_id.shard, job_id.sequence, attempt, epoch.0
    );
    let target_path = root.join(&file_name);

    let pid = std::process::id();
    let seq = STAGE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = root.join(format!(".{file_name}.tmp.{pid}.{seq}"));

    let write_res = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o644);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(ca_pem.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, &target_path)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(target_path)
}

/// Best-effort idempotent cleanup of a staged CA PEM file.
pub fn remove_sandbox_ca(path: &Path) {
    let _ = fs::remove_file(path);
}

fn ensure_stage_root(root: &Path) -> io::Result<()> {
    fs::create_dir_all(root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
