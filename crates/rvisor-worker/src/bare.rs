#![forbid(unsafe_code)]

//! Per-job supervisor processes the worker starts in place of a warden:
//!
//! - `--personality bare`: runs a job's executable directly with no isolation, fencing it when
//!   its lease runs out and arming `PR_SET_PDEATHSIG` through `--exec`.
//! - `--personality image-build`: runs `ImageBuildJobRunner::execute_job` against the worker's
//!   shared blob store, persisting the receipt `BlobId` in the job directory before journalling
//!   a successful exit.
//!
//! Both speak the warden control protocol on their socket, so the worker spawns, renews,
//! terminates, re-attaches and journals them on the same path as a warden.
//!
//! Both personalities exist on Linux only. Elsewhere the worker refuses bare and image-build
//! jobs on admission (`UnsupportedBuild`) and both personalities exit with an error.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use rvisor_protocol::BlobId;

#[cfg(target_os = "linux")]
mod linux;

const RESULT_FILENAME: &str = "result";

/// Whether this build can run a self-supervised job (`bare` or `image-build`).
pub(crate) const SUPPORTED: bool = cfg!(target_os = "linux");

/// Directory a bare or image-build job runs in, beside its exit journal.
/// Removed once its exit is durably captured in the worker journal.
pub(crate) fn job_dir(exit_journal_path: &Path) -> PathBuf {
    exit_journal_path.with_extension("d")
}

/// Path to the durable build result file inside a job directory.
pub(crate) fn result_path(job_dir: &Path) -> PathBuf {
    job_dir.join(RESULT_FILENAME)
}

/// Atomically persist `result` to `<job_dir>/result` via write, `sync_all`, and rename.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn write_result_atomic(job_dir: &Path, result: BlobId) -> io::Result<()> {
    fs::create_dir_all(job_dir)?;
    let target = result_path(job_dir);
    let tmp = job_dir.join(format!(".{RESULT_FILENAME}.tmp.{}", std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(&result.to_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Ok(dir) = File::open(job_dir) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Read and validate the build result [`BlobId`] from `<job_dir>/result`, returning `None`
/// if missing, truncated, trailing-garbage, zero, or carrying an invalid or non-index blob tag.
pub(crate) fn read_result(job_dir: &Path) -> Option<BlobId> {
    let bytes = fs::read(result_path(job_dir)).ok()?;
    let arr: [u8; BlobId::WIRE_LEN] = bytes.try_into().ok()?;
    let id = BlobId::from_bytes(arr);
    if id.is_zero() || id.tag.algorithm().is_err() || !id.tag.is_index() {
        return None;
    }
    Some(id)
}

/// Entry point of `rvisor-worker --personality bare`.
pub fn run_bare_main(args: &[String]) -> i32 {
    #[cfg(target_os = "linux")]
    let result = linux::run(args);
    #[cfg(not(target_os = "linux"))]
    let result: Result<(), String> = {
        let _ = args;
        Err("the bare runtime needs Linux".into())
    };
    match result {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("rvisor-worker bare: {err}");
            1
        }
    }
}

/// Entry point of `rvisor-worker --personality image-build`.
pub fn run_image_build_main(args: &[String]) -> i32 {
    #[cfg(target_os = "linux")]
    let result = linux::run_image_build(args);
    #[cfg(not(target_os = "linux"))]
    let result: Result<(), String> = {
        let _ = args;
        Err("the image-build supervisor needs Linux".into())
    };
    match result {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("rvisor-worker image-build: {err}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    use rvisor_protocol::{BlobClass, BlobTag, HashAlgorithm};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn result_file_roundtrip_and_validation() {
        let tmp = TempDir::new("rvisor-bare-result");
        assert_eq!(read_result(&tmp.0), None);

        let id = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            [0x7Au8; 32],
        );
        write_result_atomic(&tmp.0, id).unwrap();
        assert_eq!(read_result(&tmp.0), Some(id));

        // Zero result is rejected.
        write_result_atomic(&tmp.0, BlobId::ZERO).unwrap();
        assert_eq!(read_result(&tmp.0), None);

        // Truncated and trailing-garbage files are rejected.
        let path = result_path(&tmp.0);
        fs::write(&path, &id.to_bytes()[..BlobId::WIRE_LEN - 1]).unwrap();
        assert_eq!(read_result(&tmp.0), None);

        let mut extra = id.to_bytes().to_vec();
        extra.push(0xAA);
        fs::write(&path, extra).unwrap();
        assert_eq!(read_result(&tmp.0), None);

        // Invalid blob tag algorithm byte is rejected.
        let mut bad_tag = id.to_bytes();
        bad_tag[0] = 0xFF;
        fs::write(&path, bad_tag).unwrap();
        assert_eq!(read_result(&tmp.0), None);

        // Valid algorithm with non-index (data) blob tag is rejected.
        let data_id = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
            [0x7Au8; 32],
        );
        write_result_atomic(&tmp.0, data_id).unwrap();
        assert_eq!(read_result(&tmp.0), None);
    }
}
