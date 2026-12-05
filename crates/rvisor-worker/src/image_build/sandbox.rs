use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Instant;

use rvisor_blob::{BlobId, BlobStore};
use rvisor_image::{
    BuildCacheStore, CommandForm, ImageError, IngestOptions, RejectRunStepRunner, RunStepContext,
    RunStepOutput, StepRunner,
};
use rvisor_protocol::ProjectId;

use super::mounts::{StepMount, StepMountSession};
use super::{ABORT_CANCELLED, ABORT_NONE, ABORT_TIMED_OUT};

/// Most entries in a step's `argv`, and most in its environment.
const MAX_STEP_ARG_ENTRIES: usize = 1024;
/// Longest single `argv` entry or `KEY=VALUE` (Linux `MAX_ARG_STRLEN` less the terminator).
const MAX_STEP_ARG_BYTES: usize = 128 * 1024 - 1;
/// Most bytes over a step's `argv`, environment and working directory together.
const MAX_STEP_ARGS_TOTAL_BYTES: usize = 1024 * 1024;
/// Longest step working directory (Linux `PATH_MAX` less the terminator).
const MAX_STEP_CWD_BYTES: usize = 4095;

/// Cancellation- and deadline-aware [`StepRunner`] wrapper.
///
/// Checks the shared `cancelled` flag (and optional monotonic `deadline`) before
/// delegating each uncached `RUN` step to the inner [`StepRunner`]. When
/// triggered, the inner runner is not invoked and a structured error is
/// returned so [`super::ImageBuildJobRunner`] can map it to
/// [`super::ImageBuildError::Cancelled`] or [`super::ImageBuildError::TimedOut`].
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
    /// [`super::ImageBuildConfig::step_store_root`] is set, else `None`.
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
    /// Resolved `RUN --mount=...` descriptors provisioned for this step.
    pub mounts: Vec<StepMount>,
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

pub(super) struct SandboxStepRunner {
    pub(super) sandbox: Arc<dyn StepSandbox>,
    pub(super) shared_store: Arc<dyn BlobStore>,
    pub(super) cache_store: Option<Arc<BuildCacheStore>>,
    pub(super) tenant_id: ProjectId,
    pub(super) target_platform: String,
    pub(super) context_blob: BlobId,
    pub(super) stage_base_blobs: BTreeMap<String, BlobId>,
    pub(super) ingest_options: IngestOptions,
    pub(super) export_blob_dir: Option<PathBuf>,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) deadline: Option<Instant>,
    pub(super) abort_reason: Arc<AtomicU8>,
}

pub(super) fn is_root_user(user: &str) -> bool {
    if user.is_empty() {
        return true;
    }
    match user.split_once(':') {
        None => matches!(user, "root" | "0"),
        Some((u, g)) => matches!(u, "root" | "0") && matches!(g, "root" | "0"),
    }
}

pub(super) fn format_detail(detail: &str) -> String {
    if detail.is_empty() {
        String::new()
    } else {
        format!(": {detail}")
    }
}

impl StepRunner for SandboxStepRunner {
    fn run_step(&self, ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError> {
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
        let mount_session = StepMountSession::prepare_with_context(
            ctx,
            self.cache_store.as_deref(),
            self.shared_store.as_ref(),
            self.tenant_id,
            &self.target_platform,
            Some(self.context_blob),
            Some(&self.stage_base_blobs),
        )?;
        let request = StepSandboxRequest {
            image: ctx.base_image_id,
            export_blob_dir: self.export_blob_dir.as_deref(),
            argv,
            env,
            cwd: ctx.workdir,
            network,
            mounts: mount_session.mounts().to_vec(),
            cancel: self.cancel.as_ref(),
            deadline: self.deadline,
        };

        match self.sandbox.run(&request) {
            Ok(StepSandboxExit {
                status: 0,
                image: Some(image_id),
                ..
            }) => {
                mount_session.commit(self.shared_store.as_ref(), &self.ingest_options)?;
                Ok(RunStepOutput::CommittedImage {
                    image_id,
                    snapshot_manifest: None,
                })
            }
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
