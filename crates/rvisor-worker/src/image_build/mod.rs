//! Worker-side execution bridge for `JobKind::ImageBuild` jobs over
//! [`rvisor_image::ImageBuildExecutor`].
//!
//! This module is intentionally decoupled from the sandbox spawn loop: it loads
//! and validates an `ImageBuildSpec` (`RVBS`) blob from the shared
//! [`rvisor_blob::BlobStore`], optionally provisions an RAII-cleaned per-build
//! isolated step store so intermediate step snapshots never pollute the shared
//! store, wraps any [`rvisor_image::StepRunner`] with cooperative cancellation
//! and monotonic deadline checks ([`CancellableStepRunner`]), tracks
//! observability counters ([`ImageBuildStats`]), and translates build outcomes
//! into protocol [`ExitRecord`]s.

mod mounts;
#[cfg(test)]
mod mounts_test;
mod recipe_exec;
#[cfg(test)]
mod recipe_exec_test;
mod registry_resolver;
#[cfg(test)]
mod registry_resolver_test;
mod runner;
mod sandbox;
#[cfg(test)]
mod tests;
mod warden;

use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rvisor_blob::BlobId;
use rvisor_image::{ImageError, IngestOptions};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, JobId, PlacementEpoch, RECORD_VERSION, WorkerId,
};

pub use mounts::{StepBindMount, StepCacheMount, StepMount, StepMountSession, StepTmpfsMount};
pub use registry_resolver::NamedRegistryBaseResolver;
pub use runner::ImageBuildJobRunner;
pub use sandbox::{
    CancellableStepRunner, StepNetwork, StepSandbox, StepSandboxError, StepSandboxExit,
    StepSandboxRequest,
};
pub use warden::WardenStepSandbox;

/// Maximum allowed byte size of an `ImageBuildSpec` (`RVBS`) blob loaded from
/// the shared [`rvisor_blob::BlobStore`] (4 MiB). Enforced via
/// [`rvisor_blob::BlobStore::head`] before reading the blob body so oversized
/// blobs fail closed without unbounded memory allocation.
pub const MAX_IMAGE_BUILD_SPEC_BYTES: u64 = 4 * 1024 * 1024;

const ABORT_NONE: u8 = 0;
const ABORT_CANCELLED: u8 = 1;
const ABORT_TIMED_OUT: u8 = 2;

/// Configuration for [`ImageBuildJobRunner`].
#[derive(Clone, Debug, Default)]
pub struct ImageBuildConfig {
    /// Optional root directory under which each build creates a fresh,
    /// per-build [`rvisor_blob::LocalDirStore`] for intermediate step
    /// snapshots.
    ///
    /// When set, only the final image's closure (and updated `BuildIndex`) is
    /// copied out to the shared [`rvisor_blob::BlobStore`], and the per-build
    /// directory is deleted automatically via RAII on drop (including on error,
    /// cancellation, or panic).
    pub step_store_root: Option<PathBuf>,
    /// Optional per-build monotonic timeout checked before starting the build,
    /// before each uncached `RUN` step, and forwarded as the deadline in
    /// [`StepSandboxRequest::deadline`].
    pub timeout: Option<Duration>,
    /// Ingestion options passed through to
    /// [`rvisor_image::ImageBuildExecutor::with_ingest_options`].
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
    /// Underlying [`rvisor_image::ImageBuildExecutor`] failure.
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
    /// Content-addressed `RVBR` [`rvisor_image::ImageBuildReceipt`] [`BlobId`]
    /// persisted in the shared store, pinning `final_image_id` and
    /// `updated_cache_index`.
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
