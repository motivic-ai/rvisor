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
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobClass, BlobError, BlobId, BlobStore, LocalDirStore};
use rvisor_image::{
    BaseImageResolver, ImageBuildExecutor, ImageBuildSpec, ImageError, IngestOptions,
    RejectRunStepRunner, RunStepContext, RunStepOutput, StepRunner,
};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, JobId, PlacementEpoch, RECORD_VERSION, WorkerId,
};

/// Maximum allowed byte size of an `ImageBuildSpec` (`RVBS`) blob loaded from
/// the shared [`BlobStore`] (4 MiB). Enforced via [`BlobStore::head`] before
/// reading the blob body so oversized blobs fail closed without unbounded memory
/// allocation.
pub const MAX_IMAGE_BUILD_SPEC_BYTES: u64 = 4 * 1024 * 1024;

const ABORT_NONE: u8 = 0;
const ABORT_CANCELLED: u8 = 1;
const ABORT_TIMED_OUT: u8 = 2;

static STEP_STORE_SEQ: AtomicU64 = AtomicU64::new(0);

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
    /// Optional per-build monotonic timeout checked before starting the build
    /// and before each uncached `RUN` step.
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
            base_resolver: None,
            stats: AtomicImageBuildStats::default(),
        }
    }

    /// Attach a [`StepRunner`] for executing uncached Dockerfile `RUN` steps.
    ///
    /// When omitted, [`RejectRunStepRunner`] is used (metadata/`COPY`-only
    /// builds still succeed, and uncached `RUN` steps fail cleanly).
    pub fn with_step_runner(mut self, step_runner: Arc<dyn StepRunner + Send + Sync>) -> Self {
        self.step_runner = Some(step_runner);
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

        let mut cancellable_runner = match &self.step_runner {
            Some(inner) => CancellableStepRunner::new(Arc::clone(inner), Arc::clone(&cancel)),
            None => CancellableStepRunner::reject_run(Arc::clone(&cancel)),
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
                    cache_hits: build_res.cache_hits,
                    cache_misses: build_res.cache_misses,
                    step_snapshots_written: build_res.step_snapshots_written,
                    copied_out_blobs: build_res.copied_out_blobs,
                    copied_out_bytes: build_res.copied_out_bytes,
                    elapsed: started.elapsed(),
                })
            }
            Err(err) => {
                if cancellable_runner.was_aborted_by_cancel() || cancel.load(Ordering::Acquire) {
                    self.stats.cancelled.fetch_add(1, Ordering::Relaxed);
                    Err(ImageBuildError::Cancelled)
                } else if cancellable_runner.was_aborted_by_timeout() {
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
