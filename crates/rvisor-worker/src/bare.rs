#![forbid(unsafe_code)]

//! The `bare` runtime: the per-job supervisor process the worker starts in place of a warden.
//!
//! It speaks the warden control protocol on its socket, so the worker spawns, renews, terminates,
//! re-attaches and journals a bare job exactly as it does a warden, and it fences the job itself
//! when its lease runs out. The job's executable is started through a trampoline (this binary
//! again, `--exec`) that arms `PR_SET_PDEATHSIG` before `exec`, so the job's leader dies with its
//! supervisor however the supervisor dies.
//!
//! The runtime exists on Linux only. Elsewhere the worker refuses a bare job on admission
//! (`UnsupportedBuild`) and `--personality bare` exits with an error.

use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
mod linux;

/// Whether this build can run a bare job.
pub(crate) const SUPPORTED: bool = cfg!(target_os = "linux");

/// Directory a bare job runs in, beside its exit journal. Removed once its exit is journalled.
pub(crate) fn job_dir(exit_journal_path: &Path) -> PathBuf {
    exit_journal_path.with_extension("d")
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
