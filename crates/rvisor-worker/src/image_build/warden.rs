use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobId, hex_encode};

use super::sandbox::{
    StepSandbox, StepSandboxError, StepSandboxExit, StepSandboxRequest, format_detail,
};

/// Maximum number of bytes retained from the end of a step sandbox's combined
/// stdout and stderr output for error diagnostics (8 KiB).
const STEP_OUTPUT_TAIL_MAX_BYTES: usize = 8 * 1024;

const STEP_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Environment variables forwarded from the worker process into the step
/// `rvisor-warden` child after clearing its environment.
const WARDEN_FORWARDED_ENV: &[&str] = &["RVISOR_PLATFORM", "RVISOR_SYSTRAP_PATCH"];

const SCRATCH_DIR_MAX_ATTEMPTS: usize = 1000;

pub(super) static STEP_SANDBOX_SEQ: AtomicU64 = AtomicU64::new(0);

/// [`StepSandbox`] that runs each uncached `RUN` step in a fresh `rvisor-warden`
/// process in direct `--image` mode with `--export-root`.
///
/// Both [`super::StepNetwork::Default`] and [`super::StepNetwork::None`]
/// currently run without a network attachment (no `--nic-socket`), because
/// direct-mode step sandboxes are not yet attached through the worker's network
/// path.
///
/// The child warden starts with a cleared environment carrying only
/// `RVISOR_PLATFORM` and `RVISOR_SYSTRAP_PATCH` when set in the worker.
///
/// Non-zero direct-mode exit statuses are returned in [`StepSandboxExit::status`]
/// unchanged: guest exit `n & 0xFF`, guest fatal signal `128 + signo`, CLI usage
/// error `2`, and `125` for the warden's own failure (including a failed export
/// after a guest exit 0), with the reason on stderr as `rvisor-warden: ...`.
#[derive(Clone, Debug)]
pub struct WardenStepSandbox {
    warden_bin: PathBuf,
    blob_dir: PathBuf,
    scratch_dir: PathBuf,
}

impl WardenStepSandbox {
    /// Construct a [`WardenStepSandbox`] using `warden_bin` as the `rvisor-warden`
    /// executable, `blob_dir` as the shared `--blob-dir`, and `scratch_dir` as the
    /// parent directory under which each call creates a unique RAII-cleaned
    /// subdirectory for its `--export-root` file and output capture.
    pub fn new(
        warden_bin: impl Into<PathBuf>,
        blob_dir: impl Into<PathBuf>,
        scratch_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            warden_bin: warden_bin.into(),
            blob_dir: blob_dir.into(),
            scratch_dir: scratch_dir.into(),
        }
    }
}

struct ScratchCallDir(PathBuf);

impl ScratchCallDir {
    fn create(scratch_root: &Path) -> Result<Self, StepSandboxError> {
        std::fs::create_dir_all(scratch_root).map_err(|err| {
            StepSandboxError::Failed(format!(
                "failed to create step scratch root {}: {err}",
                scratch_root.display()
            ))
        })?;
        let pid = std::process::id();
        for _ in 0..SCRATCH_DIR_MAX_ATTEMPTS {
            let seq = STEP_SANDBOX_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = scratch_root.join(format!("step-p{pid}-{seq}"));
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(StepSandboxError::Failed(format!(
                        "failed to create step scratch directory {}: {err}",
                        dir.display()
                    )));
                }
            }
        }
        Err(StepSandboxError::Failed(format!(
            "failed to create unique step scratch directory under {} after {SCRATCH_DIR_MAX_ATTEMPTS} attempts",
            scratch_root.display()
        )))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchCallDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct StepChildGuard(Option<Child>);

impl StepChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        match self.0.as_mut() {
            Some(child) => match child.try_wait()? {
                Some(status) => {
                    self.0 = None;
                    Ok(Some(status))
                }
                None => Ok(None),
            },
            None => Ok(None),
        }
    }

    fn kill_and_reap(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for StepChildGuard {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

pub(super) fn format_blob_id_hex(id: &BlobId) -> String {
    hex_encode(&id.to_bytes())
}

pub(super) fn parse_blob_id_hex(s: &str) -> Option<BlobId> {
    if s.len() != BlobId::WIRE_LEN * 2 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; BlobId::WIRE_LEN];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(BlobId::from_bytes(out))
}

pub(super) fn read_output_tail(path: &Path, max_bytes: usize) -> String {
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return String::new();
    };
    let truncated = len > max_bytes as u64;
    if truncated && file.seek(SeekFrom::Start(len - max_bytes as u64)).is_err() {
        return String::new();
    }
    let mut buf = Vec::with_capacity((len as usize).min(max_bytes));
    if file.take(max_bytes as u64).read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let mut start = 0;
    if truncated {
        while start < buf.len() && start < 3 && (buf[start] & 0xC0) == 0x80 {
            start += 1;
        }
    }
    let decoded = String::from_utf8_lossy(&buf[start..]);
    if decoded.len() <= max_bytes {
        decoded.into_owned()
    } else {
        let cut = decoded.ceil_char_boundary(decoded.len() - max_bytes);
        decoded[cut..].to_owned()
    }
}

fn format_signal_termination(status: ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return format!("signal {sig}");
        }
    }
    format!("unknown termination status ({status})")
}

impl StepSandbox for WardenStepSandbox {
    fn run(&self, request: &StepSandboxRequest<'_>) -> Result<StepSandboxExit, StepSandboxError> {
        if request.cancel.load(Ordering::Acquire) {
            return Err(StepSandboxError::Cancelled);
        }
        if let Some(deadline) = request.deadline
            && Instant::now() >= deadline
        {
            return Err(StepSandboxError::TimedOut);
        }
        if request.argv.is_empty() {
            return Err(StepSandboxError::Failed(
                "step sandbox request argv must not be empty".into(),
            ));
        }
        let cwd = if request.cwd.is_empty() {
            "/"
        } else {
            request.cwd
        };
        if !cwd.starts_with('/') {
            return Err(StepSandboxError::Failed(format!(
                "step sandbox request cwd {:?} must be an absolute path",
                request.cwd
            )));
        }
        if !request.mounts.is_empty() {
            return Err(StepSandboxError::Failed(format!(
                "WardenStepSandbox does not support {} RUN --mount entries yet",
                request.mounts.len()
            )));
        }

        let call_dir = ScratchCallDir::create(&self.scratch_dir)?;
        let export_file = call_dir.path().join("exported-root.id");
        let output_file = call_dir.path().join("output.log");

        let stdout_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&output_file)
            .map_err(|err| {
                StepSandboxError::Failed(format!(
                    "failed to create step output capture file {}: {err}",
                    output_file.display()
                ))
            })?;
        let stderr_file = stdout_file.try_clone().map_err(|err| {
            StepSandboxError::Failed(format!(
                "failed to duplicate step output capture handle {}: {err}",
                output_file.display()
            ))
        })?;

        let mut cmd = Command::new(&self.warden_bin);
        cmd.env_clear();
        for var in WARDEN_FORWARDED_ENV {
            if let Some(val) = std::env::var_os(var) {
                cmd.env(var, val);
            }
        }
        cmd.arg("--image")
            .arg(format_blob_id_hex(&request.image))
            .arg("--blob-dir")
            .arg(&self.blob_dir);
        if let Some(export_blob_dir) = request.export_blob_dir {
            cmd.arg("--export-blob-dir").arg(export_blob_dir);
        }
        cmd.arg("--export-root")
            .arg(&export_file)
            .arg("--cwd")
            .arg(cwd);
        for entry in &request.env {
            cmd.arg("--env").arg(entry);
        }
        cmd.arg("--").args(&request.argv);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file));

        let mut child = StepChildGuard::new(cmd.spawn().map_err(|err| {
            StepSandboxError::Failed(format!(
                "failed to spawn step warden {}: {err}",
                self.warden_bin.display()
            ))
        })?);
        drop(cmd);

        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(err) => {
                    child.kill_and_reap();
                    return Err(StepSandboxError::Failed(format!(
                        "failed while waiting on step warden: {err}"
                    )));
                }
            }
            if request.cancel.load(Ordering::Acquire) {
                child.kill_and_reap();
                return Err(StepSandboxError::Cancelled);
            }
            if let Some(deadline) = request.deadline {
                let now = Instant::now();
                if now >= deadline {
                    child.kill_and_reap();
                    return Err(StepSandboxError::TimedOut);
                }
                std::thread::sleep(STEP_POLL_INTERVAL.min(deadline - now));
            } else {
                std::thread::sleep(STEP_POLL_INTERVAL);
            }
        };

        let output_tail = read_output_tail(&output_file, STEP_OUTPUT_TAIL_MAX_BYTES);

        match status.code() {
            Some(0) => match std::fs::read(&export_file) {
                Ok(bytes) => {
                    let parsed = std::str::from_utf8(&bytes)
                        .ok()
                        .and_then(|s| parse_blob_id_hex(s.trim()));
                    match parsed {
                        Some(image) => Ok(StepSandboxExit {
                            status: 0,
                            image: Some(image),
                            output_tail,
                        }),
                        None => {
                            let detail = format_detail(&output_tail);
                            Err(StepSandboxError::Failed(format!(
                                "step warden exited 0 with unparsable export file{detail}"
                            )))
                        }
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    let detail = format_detail(&output_tail);
                    Err(StepSandboxError::Failed(format!(
                        "step warden exited 0 without writing export file{detail}"
                    )))
                }
                Err(err) => {
                    let detail = format_detail(&output_tail);
                    Err(StepSandboxError::Failed(format!(
                        "step warden exited 0 but reading export file failed: {err}{detail}"
                    )))
                }
            },
            Some(code) => Ok(StepSandboxExit {
                status: code,
                image: None,
                output_tail,
            }),
            None => {
                let signal_desc = format_signal_termination(status);
                let detail = format_detail(&output_tail);
                Err(StepSandboxError::Failed(format!(
                    "step warden terminated by {signal_desc}{detail}"
                )))
            }
        }
    }
}
