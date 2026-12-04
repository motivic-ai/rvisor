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
    match File::open(job_dir).and_then(|dir| dir.sync_all()) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::InvalidInput => {}
        Err(err) => {
            eprintln!(
                "rvisor-worker bare: failed to fsync job dir `{}`: {err}",
                job_dir.display()
            );
        }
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
#[path = "bare_test.rs"]
mod tests;
