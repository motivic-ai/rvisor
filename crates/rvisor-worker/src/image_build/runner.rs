use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::Instant;

use rvisor_blob::{BlobClass, BlobError, BlobId, BlobStore, LocalDirStore};
use rvisor_image::{
    BaseImageResolver, BuildCacheStore, ImageBuildExecutor, ImageBuildReceipt, ImageBuildSpec,
    ImageError, ResolvedBaseImage, StepRunner, TargetPlatform,
};
use rvisor_protocol::{JobId, TenantId};

use super::sandbox::{CancellableStepRunner, SandboxStepRunner, StepSandbox};
use super::{
    ABORT_CANCELLED, ABORT_NONE, ABORT_TIMED_OUT, AtomicImageBuildStats, ImageBuildConfig,
    ImageBuildError, ImageBuildOutcome, ImageBuildStats, MAX_IMAGE_BUILD_SPEC_BYTES,
};

static STEP_STORE_SEQ: AtomicU64 = AtomicU64::new(0);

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
    cache_store: Option<Arc<BuildCacheStore>>,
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
            cache_store: None,
            stats: AtomicImageBuildStats::default(),
        }
    }

    /// Attach a [`StepRunner`] for executing uncached Dockerfile `RUN` steps.
    ///
    /// Takes precedence over [`Self::with_step_sandbox`] when both are set.
    /// When neither is set, [`rvisor_image::RejectRunStepRunner`] is used
    /// (metadata/`COPY`-only builds still succeed, and uncached `RUN` steps
    /// fail cleanly).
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

    /// Attach a [`BuildCacheStore`] for provisioning and persisting
    /// `RUN --mount=type=cache,...` build caches.
    pub fn with_cache_store(mut self, cache_store: Arc<BuildCacheStore>) -> Self {
        self.cache_store = Some(cache_store);
        self
    }

    pub(super) fn shared_store(&self) -> &Arc<dyn BlobStore> {
        &self.shared_store
    }

    pub(super) fn base_resolver(&self) -> Option<&Arc<dyn BaseImageResolver + Send + Sync>> {
        self.base_resolver.as_ref()
    }

    pub(super) fn record_failed(&self) {
        self.stats.failed.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn record_cancelled(&self) {
        self.stats.cancelled.fetch_add(1, Ordering::Relaxed);
    }

    /// Return the active [`ImageBuildConfig`].
    pub fn config(&self) -> &ImageBuildConfig {
        &self.config
    }

    /// Return a point-in-time snapshot of execution counters.
    pub fn stats(&self) -> ImageBuildStats {
        self.stats.snapshot()
    }

    /// Execute one `JobKind::ImageBuild` job identified by `(job_id, spec_blob_id)`
    /// under the default tenant (`TenantId = 0`).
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
        self.execute_job_for_tenant(job_id, 0, spec_blob_id, cancel)
    }

    /// Execute one `JobKind::ImageBuild` job identified by `(job_id, tenant_id, spec_blob_id)`.
    ///
    /// `tenant_id` namespaces all `RUN --mount=type=cache` leases acquired from the
    /// configured [`BuildCacheStore`].
    pub fn execute_job_for_tenant(
        &self,
        job_id: JobId,
        tenant_id: TenantId,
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
                    shared_store: Arc::clone(&self.shared_store),
                    cache_store: self.cache_store.clone(),
                    tenant_id,
                    target_platform: spec.target_platform.to_string(),
                    context_blob: spec.context_blob,
                    stage_base_blobs: spec.stage_base_blobs.clone(),
                    ingest_options: self.config.ingest_options.clone(),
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

        let spec_fallback_resolver =
            self.base_resolver
                .as_ref()
                .map(|resolver| SpecFallbackBaseResolver {
                    primary: resolver.as_ref(),
                    spec: &spec,
                });
        let mut executor = ImageBuildExecutor::new(self.shared_store.as_ref())
            .with_step_runner(&cancellable_runner)
            .with_ingest_options(self.config.ingest_options.clone());
        if let Some(ref isolated) = isolated_step_store {
            executor = executor.with_step_store(isolated.store());
        }
        if let Some(ref resolver) = spec_fallback_resolver {
            executor = executor.with_base_resolver(resolver);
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

/// Composite [`BaseImageResolver`] that delegates to a custom primary resolver first and
/// falls back to pre-pinned `spec.stage_base_blobs` (for example `ImageBase::Blob` entries
/// emitted by [`rvisor_image::ImageRecipe::to_build_spec`]) when the primary resolver does
/// not match the reference.
struct SpecFallbackBaseResolver<'a> {
    primary: &'a dyn BaseImageResolver,
    spec: &'a ImageBuildSpec,
}

impl BaseImageResolver for SpecFallbackBaseResolver<'_> {
    fn resolve_base_image(
        &self,
        image_ref: &str,
        platform: &TargetPlatform,
        store: &dyn BlobStore,
    ) -> Result<ResolvedBaseImage, ImageError> {
        match self.primary.resolve_base_image(image_ref, platform, store) {
            Ok(resolved) => Ok(resolved),
            Err(primary_err) => {
                if let Some(&blob_id) = self.spec.stage_base_blobs.get(image_ref) {
                    if store.head(&blob_id)?.is_none() {
                        return Err(ImageError::Blob(BlobError::NotFound(blob_id)));
                    }
                    return Ok(ResolvedBaseImage {
                        image_id: blob_id,
                        manifest_digest: None,
                    });
                }
                Err(primary_err)
            }
        }
    }
}
