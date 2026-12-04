use std::fs::{self, File};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use super::proc_tree::ChildGuard;
use super::{ExecOutcome, exit_status_to_outcome};

#[allow(clippy::too_many_arguments)]
pub(super) fn run_runsc(
    runsc_bin: &Path,
    platform: Option<&str>,
    binary: &Path,
    args: &[String],
    test_tmpdir: &Path,
    bins_dir: &Path,
    work_dir: &Path,
    stdout_path: &Path,
    stderr_path: &Path,
    timeout: Duration,
) -> Result<ExecOutcome, String> {
    let stdout_file = File::create(stdout_path).map_err(|e| format!("create stdout log: {e}"))?;
    let stderr_file = File::create(stderr_path).map_err(|e| format!("create stderr log: {e}"))?;
    let runsc_root = work_dir.join("runsc-root");
    fs::create_dir_all(&runsc_root).map_err(|e| format!("create runsc root: {e}"))?;

    let effective_platform = platform.unwrap_or("systrap");
    let mut cmd = Command::new(runsc_bin);
    cmd.arg("--root")
        .arg(&runsc_root)
        .arg("--rootless")
        .arg("--ignore-cgroups")
        .arg("--network=none")
        .arg(format!("--platform={effective_platform}"))
        .arg("do")
        .arg("-quiet")
        .arg("-cwd")
        .arg(test_tmpdir)
        .arg("--")
        .arg(binary)
        .args(args)
        .current_dir(test_tmpdir)
        .env("TEST_TMPDIR", test_tmpdir)
        .env("TMPDIR", test_tmpdir)
        .env("RVISOR_RUNFILES_DIR", bins_dir)
        .env("TEST_SRCDIR", bins_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {}: {e}", runsc_bin.display()))?;
    let mut guard = ChildGuard::new(child);
    match guard.wait_with_timeout(timeout)? {
        Some(status) => Ok(exit_status_to_outcome(status)),
        None => Ok(ExecOutcome {
            exit_code: None,
            signal: Some(9),
            timed_out: true,
            extra_diag: Some(format!(
                "runsc killed after timeout of {}s",
                timeout.as_secs()
            )),
        }),
    }
}
