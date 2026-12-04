//! Worker-side execution bridge for `JobKind::ImageBuild` jobs over
//! [`rvisor_image::ImageBuildExecutor`].
//!
//! This module is intentionally decoupled from the sandbox spawn loop: it loads
//! and validates an `ImageBuildSpec` (`RVBS`) blob from the shared [`BlobStore`],
//! optionally provisions an RAII-cleaned per-build isolated step store so
//! intermediate step snapshots never pollute the shared store, wraps any
//! [`StepRunner`] with cooperative cancellation and monotonic deadline checks
//! ([`CancellableStepRunner`]), tracks observability counters
//! ([`ImageBuildStats`]), and translates build outcomes into protocol
//! [`ExitRecord`]s.

use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobClass, BlobError, BlobId, BlobStore, LocalDirStore, hex_encode};
use rvisor_image::{
    BaseImageResolver, CommandForm, ImageBuildExecutor, ImageBuildReceipt, ImageBuildSpec,
    ImageError, IngestOptions, RejectRunStepRunner, RunStepContext, RunStepOutput, StepRunner,
};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, JobId, PlacementEpoch, RECORD_VERSION, WorkerId,
};

/// Maximum allowed byte size of an `ImageBuildSpec` (`RVBS`) blob loaded from
/// the shared [`BlobStore`] (4 MiB). Enforced via [`BlobStore::head`] before
/// reading the blob body so oversized blobs fail closed without unbounded memory
/// allocation.
pub const MAX_IMAGE_BUILD_SPEC_BYTES: u64 = 4 * 1024 * 1024;

/// Most entries in a step's `argv`, and most in its environment.
const MAX_STEP_ARG_ENTRIES: usize = 1024;
/// Longest single `argv` entry or `KEY=VALUE` (Linux `MAX_ARG_STRLEN` less the terminator).
const MAX_STEP_ARG_BYTES: usize = 128 * 1024 - 1;
/// Most bytes over a step's `argv`, environment and working directory together.
const MAX_STEP_ARGS_TOTAL_BYTES: usize = 1024 * 1024;
/// Longest step working directory (Linux `PATH_MAX` less the terminator).
const MAX_STEP_CWD_BYTES: usize = 4095;

/// Maximum number of bytes retained from the end of a step sandbox's combined
/// stdout and stderr output for error diagnostics (8 KiB).
const STEP_OUTPUT_TAIL_MAX_BYTES: usize = 8 * 1024;

const STEP_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Environment variables forwarded from the worker process into the step
/// `rvisor-warden` child after clearing its environment.
const WARDEN_FORWARDED_ENV: &[&str] = &["RVISOR_PLATFORM", "RVISOR_SYSTRAP_PATCH"];

const SCRATCH_DIR_MAX_ATTEMPTS: usize = 1000;

const ABORT_NONE: u8 = 0;
const ABORT_CANCELLED: u8 = 1;
const ABORT_TIMED_OUT: u8 = 2;

static STEP_STORE_SEQ: AtomicU64 = AtomicU64::new(0);
static STEP_SANDBOX_SEQ: AtomicU64 = AtomicU64::new(0);

/// Configuration for [`ImageBuildJobRunner`].
#[derive(Clone, Debug, Default)]
pub struct ImageBuildConfig {
    /// Optional root directory under which each build creates a fresh,
    /// per-build [`LocalDirStore`] for intermediate step snapshots.
    ///
    /// When set, only the final image's closure (and updated `BuildIndex`) is
    /// copied out to the shared [`BlobStore`], and the per-build directory is
    /// deleted automatically via RAII on drop (including on error, cancellation,
    /// or panic).
    pub step_store_root: Option<PathBuf>,
    /// Optional per-build monotonic timeout checked before starting the build,
    /// before each uncached `RUN` step, and forwarded as the deadline in
    /// [`StepSandboxRequest::deadline`].
    pub timeout: Option<Duration>,
    /// Ingestion options passed through to [`ImageBuildExecutor::with_ingest_options`].
    pub ingest_options: IngestOptions,
}

impl ImageBuildConfig {
    /// Create a default [`ImageBuildConfig`] executing directly against the
    /// shared store with no timeout.
    pub fn new() -> Self {
        Self::default()
    }

    /// Enable per-build isolated step stores under `root`.
    pub fn with_step_store_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.step_store_root = Some(root.into());
        self
    }

    /// Set a per-build monotonic wall-clock timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Override [`IngestOptions`] used when committing new overlay data blobs.
    pub fn with_ingest_options(mut self, ingest_options: IngestOptions) -> Self {
        self.ingest_options = ingest_options;
        self
    }
}

/// Errors produced by [`ImageBuildJobRunner::execute_job`].
#[derive(Debug)]
pub enum ImageBuildError {
    /// The `spec_blob_id` could not be loaded, was not an `IndexKind::Spec`
    /// envelope carrying `"RVBS"` magic, or failed strict `ImageBuildSpec`
    /// validation.
    InvalidSpec(String),
    /// The build was aborted because its cancellation handle was triggered.
    Cancelled,
    /// The build exceeded [`ImageBuildConfig::timeout`].
    TimedOut { elapsed: Duration, limit: Duration },
    /// Creating or opening the per-build isolated step store failed.
    StepStoreInit(String),
    /// Underlying [`ImageBuildExecutor`] failure.
    Execution(ImageError),
}

impl ImageBuildError {
    /// Map this error to the corresponding protocol [`ExitReason`].
    pub fn exit_reason(&self) -> ExitReason {
        match self {
            Self::Cancelled | Self::TimedOut { .. } => ExitReason::Killed,
            Self::InvalidSpec(_) | Self::StepStoreInit(_) | Self::Execution(_) => {
                ExitReason::Failed
            }
        }
    }

    /// Map this error to a non-zero exit code for [`ExitRecord`].
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Cancelled | Self::TimedOut { .. } => -1,
            Self::InvalidSpec(_) | Self::StepStoreInit(_) | Self::Execution(_) => 1,
        }
    }

    /// Construct a protocol [`ExitRecord`] representing this failed or
    /// cancelled image build.
    pub fn to_exit_record(
        &self,
        job_id: JobId,
        worker_id: WorkerId,
        epoch: PlacementEpoch,
        attempt: Attempt,
        exited_at_unix_ms: u64,
    ) -> ExitRecord {
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            reason: self.exit_reason(),
            worker_id,
            epoch,
            attempt,
            exit_code: self.exit_code(),
            exited_at_unix_ms,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        }
    }
}

impl fmt::Display for ImageBuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSpec(msg) => write!(f, "invalid image build spec: {msg}"),
            Self::Cancelled => write!(f, "image build cancelled"),
            Self::TimedOut { elapsed, limit } => write!(
                f,
                "image build timed out after {:?} (limit {:?})",
                elapsed, limit
            ),
            Self::StepStoreInit(msg) => write!(f, "isolated step store init failed: {msg}"),
            Self::Execution(err) => write!(f, "image build execution failed: {err}"),
        }
    }
}

impl std::error::Error for ImageBuildError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Execution(err) => Some(err),
            _ => None,
        }
    }
}

/// Successful execution summary returned by [`ImageBuildJobRunner::execute_job`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageBuildOutcome {
    /// Protocol [`JobId`] of the completed build job.
    pub job_id: JobId,
    /// `RVIM` [`BlobId`] of the final target-stage image in the shared store.
    pub final_image_id: BlobId,
    /// Content-addressed `RVBI` [`BuildIndex`](rvisor_image::BuildIndex)
    /// [`BlobId`] persisted in the shared store.
    pub updated_cache_index: BlobId,
    /// Content-addressed `RVBR` [`ImageBuildReceipt`] [`BlobId`] persisted in
    /// the shared store, pinning `final_image_id` and `updated_cache_index`.
    pub receipt_id: BlobId,
    /// Total number of Dockerfile steps served from cache.
    pub cache_hits: usize,
    /// Total number of Dockerfile steps executed (cache misses).
    pub cache_misses: usize,
    /// Total number of step snapshots written during this build.
    pub step_snapshots_written: usize,
    /// Number of blobs copied out from the isolated per-build step store into
    /// the shared store (`0` when no isolated step store was configured).
    pub copied_out_blobs: usize,
    /// Total raw bytes copied out from the isolated per-build step store into
    /// the shared store.
    pub copied_out_bytes: u64,
    /// End-to-end wall-clock duration of the build job.
    pub elapsed: Duration,
}

impl ImageBuildOutcome {
    /// Construct a protocol [`ExitRecord`] (`ExitReason::Exited`, `exit_code: 0`)
    /// for this completed image build.
    pub fn to_exit_record(
        &self,
        worker_id: WorkerId,
        epoch: PlacementEpoch,
        attempt: Attempt,
        exited_at_unix_ms: u64,
    ) -> ExitRecord {
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id: self.job_id,
            reason: ExitReason::Exited,
            worker_id,
            epoch,
            attempt,
            exit_code: 0,
            exited_at_unix_ms,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        }
    }
}

/// Translate a build execution result directly into a protocol [`ExitRecord`]:
///
/// - `Ok(outcome)` -> `ExitReason::Exited`, `exit_code: 0`
/// - `Err(ImageBuildError::Cancelled | ImageBuildError::TimedOut { .. })` -> `ExitReason::Killed`
/// - any other `Err(_)` -> `ExitReason::Failed`
pub fn exit_record_for_build(
    job_id: JobId,
    result: &Result<ImageBuildOutcome, ImageBuildError>,
    worker_id: WorkerId,
    epoch: PlacementEpoch,
    attempt: Attempt,
    exited_at_unix_ms: u64,
) -> ExitRecord {
    match result {
        Ok(outcome) => outcome.to_exit_record(worker_id, epoch, attempt, exited_at_unix_ms),
        Err(err) => err.to_exit_record(job_id, worker_id, epoch, attempt, exited_at_unix_ms),
    }
}

/// Point-in-time snapshot of [`ImageBuildJobRunner`] observability counters.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ImageBuildStats {
    /// Number of image build jobs that completed successfully.
    pub succeeded: u64,
    /// Number of image build jobs that failed (invalid spec, timeout, or execution error).
    pub failed: u64,
    /// Number of image build jobs aborted due to cancellation.
    pub cancelled: u64,
    /// Cumulative step-cache hits across all successful builds.
    pub total_cache_hits: u64,
    /// Cumulative step-cache misses across all successful builds.
    pub total_cache_misses: u64,
}

#[derive(Default)]
struct AtomicImageBuildStats {
    succeeded: AtomicU64,
    failed: AtomicU64,
    cancelled: AtomicU64,
    total_cache_hits: AtomicU64,
    total_cache_misses: AtomicU64,
}

impl AtomicImageBuildStats {
    fn snapshot(&self) -> ImageBuildStats {
        ImageBuildStats {
            succeeded: self.succeeded.load(Ordering::Relaxed),
            failed: self.failed.load(Ordering::Relaxed),
            cancelled: self.cancelled.load(Ordering::Relaxed),
            total_cache_hits: self.total_cache_hits.load(Ordering::Relaxed),
            total_cache_misses: self.total_cache_misses.load(Ordering::Relaxed),
        }
    }
}

/// Cancellation- and deadline-aware [`StepRunner`] wrapper.
///
/// Checks the shared `cancelled` flag (and optional monotonic `deadline`) before
/// delegating each uncached `RUN` step to the inner [`StepRunner`]. When
/// triggered, the inner runner is not invoked and a structured error is
/// returned so [`ImageBuildJobRunner`] can map it to [`ImageBuildError::Cancelled`]
/// or [`ImageBuildError::TimedOut`].
pub struct CancellableStepRunner {
    inner: Arc<dyn StepRunner + Send + Sync>,
    cancelled: Arc<AtomicBool>,
    deadline: Option<Instant>,
    abort_reason: AtomicU8,
}

impl CancellableStepRunner {
    /// Wrap `inner` with the shared `cancelled` flag.
    pub fn new(inner: Arc<dyn StepRunner + Send + Sync>, cancelled: Arc<AtomicBool>) -> Self {
        Self {
            inner,
            cancelled,
            deadline: None,
            abort_reason: AtomicU8::new(ABORT_NONE),
        }
    }

    /// Create a cancellation-aware runner backed by [`RejectRunStepRunner`] for
    /// metadata- and `COPY`-only builds.
    pub fn reject_run(cancelled: Arc<AtomicBool>) -> Self {
        Self::new(Arc::new(RejectRunStepRunner), cancelled)
    }

    /// Attach a monotonic deadline checked before each `RUN` step.
    pub fn with_deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    /// Return `true` if the external cancellation flag is currently set.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Return `true` if this runner aborted a `RUN` step due to cancellation.
    pub fn was_aborted_by_cancel(&self) -> bool {
        self.abort_reason.load(Ordering::Acquire) == ABORT_CANCELLED
    }

    /// Return `true` if this runner aborted a `RUN` step due to deadline expiry.
    pub fn was_aborted_by_timeout(&self) -> bool {
        self.abort_reason.load(Ordering::Acquire) == ABORT_TIMED_OUT
    }
}

impl StepRunner for CancellableStepRunner {
    fn run_step(&self, ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError> {
        if self.cancelled.load(Ordering::Acquire) {
            self.abort_reason.store(ABORT_CANCELLED, Ordering::Release);
            return Err(ImageError::BuildPlan(format!(
                "stage {} step {} aborted: image build cancelled",
                ctx.stage_index, ctx.step_index
            )));
        }
        if let Some(deadline) = self.deadline
            && Instant::now() >= deadline
        {
            self.abort_reason.store(ABORT_TIMED_OUT, Ordering::Release);
            return Err(ImageError::BuildPlan(format!(
                "stage {} step {} aborted: image build deadline exceeded",
                ctx.stage_index, ctx.step_index
            )));
        }
        self.inner.run_step(ctx)
    }
}

/// Network mode requested for one uncached `RUN` step.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum StepNetwork {
    /// Default build step networking (`RUN` without `--network` or with
    /// `--network=default`).
    ///
    /// A sandbox with no network attachment runs the step offline; this is the
    /// case for every sandbox until step sandboxes attach through the worker's
    /// network path.
    Default,
    /// Explicitly disconnected (`RUN --network=none`).
    None,
}

/// One guest run for an uncached `RUN` step.
#[derive(Debug)]
pub struct StepSandboxRequest<'a> {
    /// Image mounted as the guest's `/`.
    pub image: BlobId,
    /// Per-build isolated step-store directory when
    /// [`ImageBuildConfig::step_store_root`] is set, else `None`.
    ///
    /// The sandbox must write the exported image there and read from it before
    /// the shared store; `None` means the shared store takes the export.
    pub export_blob_dir: Option<&'a Path>,
    pub argv: Vec<String>,
    /// `KEY=VALUE`, sorted by key.
    pub env: Vec<String>,
    pub cwd: &'a str,
    /// Network mode for the step.
    pub network: StepNetwork,
    /// The run must stop soon after this is set.
    pub cancel: &'a AtomicBool,
    pub deadline: Option<Instant>,
}

/// Outcome of one guest run for an uncached `RUN` step.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StepSandboxExit {
    /// The guest init's exit status.
    pub status: i32,
    /// The guest's root filesystem exported as an `RVIM` image readable from the build's store;
    /// `None` when the guest did not exit 0.
    pub image: Option<BlobId>,
    /// The end of the guest's combined output, for error messages.
    pub output_tail: String,
}

/// Failure reported by [`StepSandbox::run`] when a step did not run to completion.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StepSandboxError {
    /// The sandbox stopped the step because [`StepSandboxRequest::cancel`] was set.
    Cancelled,
    /// The sandbox stopped the step because [`StepSandboxRequest::deadline`] elapsed.
    TimedOut,
    /// Any other sandbox setup, execution, or export failure.
    Failed(String),
}

impl fmt::Display for StepSandboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("step sandbox cancelled"),
            Self::TimedOut => f.write_str("step sandbox timed out"),
            Self::Failed(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for StepSandboxError {}

/// Sandbox runner backend for uncached Dockerfile `RUN` steps.
pub trait StepSandbox: Send + Sync {
    fn run(&self, request: &StepSandboxRequest<'_>) -> Result<StepSandboxExit, StepSandboxError>;
}

struct SandboxStepRunner {
    sandbox: Arc<dyn StepSandbox>,
    export_blob_dir: Option<PathBuf>,
    cancel: Arc<AtomicBool>,
    deadline: Option<Instant>,
    abort_reason: Arc<AtomicU8>,
}

fn is_root_user(user: &str) -> bool {
    if user.is_empty() {
        return true;
    }
    match user.split_once(':') {
        None => matches!(user, "root" | "0"),
        Some((u, g)) => matches!(u, "root" | "0") && matches!(g, "root" | "0"),
    }
}

fn format_detail(detail: &str) -> String {
    if detail.is_empty() {
        String::new()
    } else {
        format!(": {detail}")
    }
}

impl StepRunner for SandboxStepRunner {
    fn run_step(&self, ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError> {
        if !ctx.mounts.is_empty() {
            return Err(ImageError::BuildPlan(format!(
                "stage {} step {} `RUN --mount` is not supported yet",
                ctx.stage_index, ctx.step_index
            )));
        }
        let network = match ctx.network {
            None | Some("default") => StepNetwork::Default,
            Some("none") => StepNetwork::None,
            Some(other) => {
                return Err(ImageError::BuildPlan(format!(
                    "stage {} step {} `RUN --network={other}` is not supported",
                    ctx.stage_index, ctx.step_index
                )));
            }
        };
        match ctx.security {
            None | Some("sandbox") => {}
            Some(other) => {
                return Err(ImageError::BuildPlan(format!(
                    "stage {} step {} `RUN --security={other}` is not supported",
                    ctx.stage_index, ctx.step_index
                )));
            }
        }
        if !ctx.heredocs.is_empty() {
            return Err(ImageError::BuildPlan(format!(
                "stage {} step {} `RUN` heredocs are not supported yet",
                ctx.stage_index, ctx.step_index
            )));
        }
        if !is_root_user(ctx.user) {
            return Err(ImageError::BuildPlan(format!(
                "stage {} step {} `RUN` with non-root USER {:?} is not supported",
                ctx.stage_index, ctx.step_index, ctx.user
            )));
        }
        if matches!(ctx.command, CommandForm::Exec(args) if args.is_empty()) {
            return Err(ImageError::BuildPlan(format!(
                "stage {} step {} `RUN` has an empty exec-form command",
                ctx.stage_index, ctx.step_index
            )));
        }

        let refuse = |what: String| {
            ImageError::BuildPlan(format!(
                "stage {} step {} `RUN` {what}",
                ctx.stage_index, ctx.step_index
            ))
        };
        if ctx.workdir.len() > MAX_STEP_CWD_BYTES || ctx.workdir.contains('\0') {
            return Err(refuse(format!(
                "has an invalid working directory ({} bytes, at most {MAX_STEP_CWD_BYTES}, no NUL)",
                ctx.workdir.len()
            )));
        }
        if ctx.env.len() > MAX_STEP_ARG_ENTRIES {
            return Err(refuse(format!(
                "has {} environment variables, more than {MAX_STEP_ARG_ENTRIES}",
                ctx.env.len()
            )));
        }
        let mut total_bytes = ctx.workdir.len();
        let mut env = Vec::with_capacity(ctx.env.len());
        for (k, v) in ctx.env {
            if k.is_empty() || k.contains('=') || k.contains('\0') || v.contains('\0') {
                return Err(refuse(format!(
                    "has invalid environment variable key {k:?}"
                )));
            }
            let len = k.len() + 1 + v.len();
            if len > MAX_STEP_ARG_BYTES {
                return Err(refuse(format!(
                    "environment variable {k:?} is {len} bytes, more than {MAX_STEP_ARG_BYTES}"
                )));
            }
            total_bytes += len;
            env.push(format!("{k}={v}"));
        }

        let default_shell = ["/bin/sh".to_owned(), "-c".to_owned()];
        let (head, script): (&[String], Option<&String>) = match ctx.command {
            CommandForm::Exec(args) => (args, None),
            CommandForm::Shell(script) if ctx.shell.is_empty() => (&default_shell, Some(script)),
            CommandForm::Shell(script) => (ctx.shell, Some(script)),
        };
        let entries = head.len() + usize::from(script.is_some());
        if entries > MAX_STEP_ARG_ENTRIES {
            return Err(refuse(format!(
                "has {entries} arguments, more than {MAX_STEP_ARG_ENTRIES}"
            )));
        }
        if head.first().is_none_or(String::is_empty) {
            return Err(refuse("has an empty program name".into()));
        }
        for (i, arg) in head.iter().chain(script).enumerate() {
            if arg.contains('\0') {
                return Err(refuse(format!("argument {i} contains NUL")));
            }
            if arg.len() > MAX_STEP_ARG_BYTES {
                return Err(refuse(format!(
                    "argument {i} is {} bytes, more than {MAX_STEP_ARG_BYTES}",
                    arg.len()
                )));
            }
            total_bytes += arg.len();
        }
        if total_bytes > MAX_STEP_ARGS_TOTAL_BYTES {
            return Err(refuse(format!(
                "arguments, environment and working directory are {total_bytes} bytes together, more than {MAX_STEP_ARGS_TOTAL_BYTES}"
            )));
        }
        let argv: Vec<String> = head.iter().chain(script).cloned().collect();
        let request = StepSandboxRequest {
            image: ctx.base_image_id,
            export_blob_dir: self.export_blob_dir.as_deref(),
            argv,
            env,
            cwd: ctx.workdir,
            network,
            cancel: self.cancel.as_ref(),
            deadline: self.deadline,
        };

        match self.sandbox.run(&request) {
            Ok(StepSandboxExit {
                status: 0,
                image: Some(image_id),
                ..
            }) => Ok(RunStepOutput::CommittedImage {
                image_id,
                snapshot_manifest: None,
            }),
            Ok(StepSandboxExit {
                status: 0,
                image: None,
                output_tail,
            }) => {
                let detail = format_detail(&output_tail);
                Err(ImageError::BuildPlan(format!(
                    "stage {} step {} `RUN` exited 0 without exporting an image{detail}",
                    ctx.stage_index, ctx.step_index
                )))
            }
            Ok(StepSandboxExit {
                status,
                output_tail,
                ..
            }) => {
                let detail = format_detail(&output_tail);
                Err(ImageError::BuildPlan(format!(
                    "stage {} step {} `RUN` exited with status {status}{detail}",
                    ctx.stage_index, ctx.step_index
                )))
            }
            Err(StepSandboxError::Cancelled) => {
                self.abort_reason.store(ABORT_CANCELLED, Ordering::Release);
                Err(ImageError::BuildPlan(format!(
                    "stage {} step {} `RUN` aborted: image build cancelled",
                    ctx.stage_index, ctx.step_index
                )))
            }
            Err(StepSandboxError::TimedOut) => {
                self.abort_reason.store(ABORT_TIMED_OUT, Ordering::Release);
                Err(ImageError::BuildPlan(format!(
                    "stage {} step {} `RUN` aborted: image build timed out",
                    ctx.stage_index, ctx.step_index
                )))
            }
            Err(StepSandboxError::Failed(message)) => {
                let detail = format_detail(&message);
                Err(ImageError::BuildPlan(format!(
                    "stage {} step {} `RUN` sandbox failed{detail}",
                    ctx.stage_index, ctx.step_index
                )))
            }
        }
    }
}

/// [`StepSandbox`] that runs each uncached `RUN` step in a fresh `rvisor-warden`
/// process in direct `--image` mode with `--export-root`.
///
/// Both [`StepNetwork::Default`] and [`StepNetwork::None`] currently run without
/// a network attachment (no `--nic-socket`), because direct-mode step sandboxes
/// are not yet attached through the worker's network path.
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

fn format_blob_id_hex(id: &BlobId) -> String {
    hex_encode(&id.to_bytes())
}

fn parse_blob_id_hex(s: &str) -> Option<BlobId> {
    if s.len() != BlobId::WIRE_LEN * 2 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; BlobId::WIRE_LEN];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(BlobId::from_bytes(out))
}

fn read_output_tail(path: &Path, max_bytes: usize) -> String {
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

/// RAII-managed per-build isolated [`LocalDirStore`] directory.
struct IsolatedStepStore {
    store: LocalDirStore,
    dir: PathBuf,
}

impl IsolatedStepStore {
    fn create(root: &Path, job_id: JobId) -> Result<Self, ImageBuildError> {
        let seq = STEP_STORE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = root.join(format!(
            "image-build-s{}-j{}-p{}-{seq}",
            job_id.shard,
            job_id.sequence,
            std::process::id(),
        ));
        std::fs::create_dir_all(&dir).map_err(|err| {
            ImageBuildError::StepStoreInit(format!(
                "failed to create isolated step store directory {}: {err}",
                dir.display()
            ))
        })?;
        match LocalDirStore::open(&dir) {
            Ok(store) => Ok(Self { store, dir }),
            Err(err) => {
                let _ = std::fs::remove_dir_all(&dir);
                Err(ImageBuildError::StepStoreInit(format!(
                    "failed to open isolated step store at {}: {err}",
                    dir.display()
                )))
            }
        }
    }

    fn store(&self) -> &LocalDirStore {
        &self.store
    }

    fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for IsolatedStepStore {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Worker-side runner that executes `JobKind::ImageBuild` specs through
/// [`ImageBuildExecutor`].
pub struct ImageBuildJobRunner {
    shared_store: Arc<dyn BlobStore>,
    config: ImageBuildConfig,
    step_runner: Option<Arc<dyn StepRunner + Send + Sync>>,
    step_sandbox: Option<Arc<dyn StepSandbox>>,
    base_resolver: Option<Arc<dyn BaseImageResolver + Send + Sync>>,
    stats: AtomicImageBuildStats,
}

impl ImageBuildJobRunner {
    /// Construct a new runner targeting `shared_store` with `config`.
    pub fn new(shared_store: Arc<dyn BlobStore>, config: ImageBuildConfig) -> Self {
        Self {
            shared_store,
            config,
            step_runner: None,
            step_sandbox: None,
            base_resolver: None,
            stats: AtomicImageBuildStats::default(),
        }
    }

    /// Attach a [`StepRunner`] for executing uncached Dockerfile `RUN` steps.
    ///
    /// Takes precedence over [`Self::with_step_sandbox`] when both are set.
    /// When neither is set, [`RejectRunStepRunner`] is used (metadata/`COPY`-only
    /// builds still succeed, and uncached `RUN` steps fail cleanly).
    pub fn with_step_runner(mut self, step_runner: Arc<dyn StepRunner + Send + Sync>) -> Self {
        self.step_runner = Some(step_runner);
        self
    }

    /// Attach a [`StepSandbox`] for executing uncached Dockerfile `RUN` steps.
    ///
    /// If [`Self::with_step_runner`] is also set, the explicit [`StepRunner`]
    /// takes precedence.
    pub fn with_step_sandbox(mut self, step_sandbox: Arc<dyn StepSandbox>) -> Self {
        self.step_sandbox = Some(step_sandbox);
        self
    }

    /// Attach a custom [`BaseImageResolver`] for `FROM` and
    /// `COPY --from=<external>` references.
    pub fn with_base_resolver(
        mut self,
        base_resolver: Arc<dyn BaseImageResolver + Send + Sync>,
    ) -> Self {
        self.base_resolver = Some(base_resolver);
        self
    }

    /// Return the active [`ImageBuildConfig`].
    pub fn config(&self) -> &ImageBuildConfig {
        &self.config
    }

    /// Return a point-in-time snapshot of execution counters.
    pub fn stats(&self) -> ImageBuildStats {
        self.stats.snapshot()
    }

    /// Execute one `JobKind::ImageBuild` job identified by `(job_id, spec_blob_id)`.
    ///
    /// Loads and strictly validates the `RVBS` [`ImageBuildSpec`] from the
    /// shared store, optionally provisions an RAII-cleaned per-build isolated
    /// step store, runs [`ImageBuildExecutor::execute_spec`] with a
    /// [`CancellableStepRunner`], and updates [`ImageBuildStats`].
    pub fn execute_job(
        &self,
        job_id: JobId,
        spec_blob_id: BlobId,
        cancel: Arc<AtomicBool>,
    ) -> Result<ImageBuildOutcome, ImageBuildError> {
        let started = Instant::now();
        let deadline = self
            .config
            .timeout
            .and_then(|limit| started.checked_add(limit));

        if cancel.load(Ordering::Acquire) {
            self.stats.cancelled.fetch_add(1, Ordering::Relaxed);
            return Err(ImageBuildError::Cancelled);
        }
        if let Some(limit) = self.config.timeout
            && (limit.is_zero() || deadline.is_some_and(|d| Instant::now() >= d))
        {
            self.stats.failed.fetch_add(1, Ordering::Relaxed);
            return Err(ImageBuildError::TimedOut {
                elapsed: started.elapsed(),
                limit,
            });
        }

        // Load and strictly validate the `RVBS` ImageBuildSpec before creating
        // any per-build step store directory. Check class and size via `head`
        // first so missing, non-index, or oversized blobs fail closed without
        // reading the full body into memory.
        if spec_blob_id.tag.class() != BlobClass::Index {
            self.stats.failed.fetch_add(1, Ordering::Relaxed);
            return Err(ImageBuildError::InvalidSpec(format!(
                "spec blob {spec_blob_id:?} has class {:?}, expected {:?}",
                spec_blob_id.tag.class(),
                BlobClass::Index
            )));
        }
        let meta = match self.shared_store.head(&spec_blob_id) {
            Ok(Some(meta)) => meta,
            Ok(None) | Err(BlobError::NotFound(_)) => {
                self.stats.failed.fetch_add(1, Ordering::Relaxed);
                return Err(ImageBuildError::InvalidSpec(format!(
                    "spec blob {spec_blob_id:?} not found"
                )));
            }
            Err(err) => {
                self.stats.failed.fetch_add(1, Ordering::Relaxed);
                return Err(ImageBuildError::InvalidSpec(format!(
                    "failed to stat spec blob {spec_blob_id:?}: {err}"
                )));
            }
        };
        if meta.size > MAX_IMAGE_BUILD_SPEC_BYTES {
            self.stats.failed.fetch_add(1, Ordering::Relaxed);
            return Err(ImageBuildError::InvalidSpec(format!(
                "spec blob {spec_blob_id:?} size {} exceeds maximum {} bytes",
                meta.size, MAX_IMAGE_BUILD_SPEC_BYTES
            )));
        }

        let env = self.shared_store.get_index(&spec_blob_id).map_err(|err| {
            self.stats.failed.fetch_add(1, Ordering::Relaxed);
            ImageBuildError::InvalidSpec(format!(
                "failed to load spec blob {spec_blob_id:?}: {err}"
            ))
        })?;
        if !ImageBuildSpec::is_image_build_spec(&env) {
            self.stats.failed.fetch_add(1, Ordering::Relaxed);
            return Err(ImageBuildError::InvalidSpec(format!(
                "blob {spec_blob_id:?} is not an ImageBuildSpec (RVBS) envelope (kind={:?})",
                env.kind
            )));
        }
        let spec = ImageBuildSpec::from_envelope(&env).map_err(|err| {
            self.stats.failed.fetch_add(1, Ordering::Relaxed);
            ImageBuildError::InvalidSpec(format!(
                "invalid ImageBuildSpec payload in {spec_blob_id:?}: {err}"
            ))
        })?;

        let isolated_step_store = match &self.config.step_store_root {
            Some(root) => Some(IsolatedStepStore::create(root, job_id).inspect_err(|_| {
                self.stats.failed.fetch_add(1, Ordering::Relaxed);
            })?),
            None => None,
        };

        let sandbox_abort_reason = Arc::new(AtomicU8::new(ABORT_NONE));
        let mut cancellable_runner = match (&self.step_runner, &self.step_sandbox) {
            (Some(inner), _) => CancellableStepRunner::new(Arc::clone(inner), Arc::clone(&cancel)),
            (None, Some(sandbox)) => CancellableStepRunner::new(
                Arc::new(SandboxStepRunner {
                    sandbox: Arc::clone(sandbox),
                    export_blob_dir: isolated_step_store
                        .as_ref()
                        .map(|isolated| isolated.dir().to_path_buf()),
                    cancel: Arc::clone(&cancel),
                    deadline,
                    abort_reason: Arc::clone(&sandbox_abort_reason),
                }),
                Arc::clone(&cancel),
            ),
            (None, None) => CancellableStepRunner::reject_run(Arc::clone(&cancel)),
        };
        if let Some(d) = deadline {
            cancellable_runner = cancellable_runner.with_deadline(d);
        }

        let mut executor = ImageBuildExecutor::new(self.shared_store.as_ref())
            .with_step_runner(&cancellable_runner)
            .with_ingest_options(self.config.ingest_options.clone());
        if let Some(ref isolated) = isolated_step_store {
            executor = executor.with_step_store(isolated.store());
        }
        if let Some(ref resolver) = self.base_resolver {
            executor = executor.with_base_resolver(resolver.as_ref());
        }

        let result = executor.execute_spec(&spec);
        // Explicitly drop the isolated step store before returning so any
        // caller inspecting `step_store_root` immediately after `execute_job`
        // observes the directory already removed.
        drop(isolated_step_store);

        match result {
            Ok(build_res) => {
                let receipt = ImageBuildReceipt {
                    image: build_res.final_image_id,
                    build_index: build_res.build_index_id,
                    cache_hits: u32::try_from(build_res.cache_hits).unwrap_or(u32::MAX),
                    cache_misses: u32::try_from(build_res.cache_misses).unwrap_or(u32::MAX),
                    step_snapshots_written: u32::try_from(build_res.step_snapshots_written)
                        .unwrap_or(u32::MAX),
                };
                let receipt_id = match receipt.store(self.shared_store.as_ref()) {
                    Ok(id) => id,
                    Err(err) => {
                        self.stats.failed.fetch_add(1, Ordering::Relaxed);
                        return Err(ImageBuildError::Execution(err));
                    }
                };
                self.stats.succeeded.fetch_add(1, Ordering::Relaxed);
                self.stats
                    .total_cache_hits
                    .fetch_add(build_res.cache_hits as u64, Ordering::Relaxed);
                self.stats
                    .total_cache_misses
                    .fetch_add(build_res.cache_misses as u64, Ordering::Relaxed);
                Ok(ImageBuildOutcome {
                    job_id,
                    final_image_id: build_res.final_image_id,
                    updated_cache_index: build_res.build_index_id,
                    receipt_id,
                    cache_hits: build_res.cache_hits,
                    cache_misses: build_res.cache_misses,
                    step_snapshots_written: build_res.step_snapshots_written,
                    copied_out_blobs: build_res.copied_out_blobs,
                    copied_out_bytes: build_res.copied_out_bytes,
                    elapsed: started.elapsed(),
                })
            }
            Err(err) => {
                let sandbox_abort = sandbox_abort_reason.load(Ordering::Acquire);
                if cancellable_runner.was_aborted_by_cancel()
                    || sandbox_abort == ABORT_CANCELLED
                    || cancel.load(Ordering::Acquire)
                {
                    self.stats.cancelled.fetch_add(1, Ordering::Relaxed);
                    Err(ImageBuildError::Cancelled)
                } else if cancellable_runner.was_aborted_by_timeout()
                    || sandbox_abort == ABORT_TIMED_OUT
                {
                    self.stats.failed.fetch_add(1, Ordering::Relaxed);
                    Err(ImageBuildError::TimedOut {
                        elapsed: started.elapsed(),
                        limit: self.config.timeout.unwrap_or_default(),
                    })
                } else {
                    self.stats.failed.fetch_add(1, Ordering::Relaxed);
                    Err(ImageBuildError::Execution(err))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_root_user_spellings() {
        for accepted in ["", "root", "0", "root:root", "root:0", "0:root", "0:0"] {
            assert!(is_root_user(accepted), "{accepted:?}");
        }
        for rejected in [
            " root ",
            "root ",
            " root",
            ":0",
            "0:",
            "root:",
            ":root",
            ":",
            "0:0:0",
            "ROOT",
            "00",
            "1000",
            "nobody",
            "root:1000",
            "1000:0",
        ] {
            assert!(!is_root_user(rejected), "{rejected:?}");
        }
    }

    #[test]
    fn blob_id_hex_roundtrip_and_rejection() {
        let mut raw = [0xabu8; BlobId::WIRE_LEN];
        raw[0] = 1;
        let id = BlobId::from_bytes(raw);
        let hex = format_blob_id_hex(&id);
        assert_eq!(hex.len(), 66);
        assert_eq!(parse_blob_id_hex(&hex), Some(id));
        assert_eq!(parse_blob_id_hex(&hex.to_uppercase()), Some(id));
        assert_eq!(parse_blob_id_hex(""), None);
        assert_eq!(parse_blob_id_hex(&hex[..64]), None);
        assert_eq!(parse_blob_id_hex(&format!("+{}", &hex[1..])), None);
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "rvisor-worker-{label}-{}-{}",
                std::process::id(),
                STEP_SANDBOX_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).expect("mkdir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn output_tail_respects_limit_and_utf8_boundaries() {
        let dir = TestDir::new("tail-unit");
        let path = dir.path().join("out.log");

        // Multi-byte UTF-8 ('€' is 3 bytes) cut mid-character.
        let repeated = "€".repeat(100);
        std::fs::write(&path, repeated.as_bytes()).expect("write utf8");
        let tail = read_output_tail(&path, 10);
        assert!(tail.len() <= 10);
        assert!(!tail.contains('\u{FFFD}'), "clean char boundary: {tail:?}");
        assert_eq!(tail, "€€€");

        // Invalid UTF-8 bytes expand under lossy decoding and must still stay <= max_bytes.
        std::fs::write(&path, vec![0xFFu8; 64]).expect("write invalid");
        let bad_tail = read_output_tail(&path, 10);
        assert!(bad_tail.len() <= 10, "len={}", bad_tail.len());
        assert_eq!(bad_tail, "\u{FFFD}\u{FFFD}\u{FFFD}");
    }
}
