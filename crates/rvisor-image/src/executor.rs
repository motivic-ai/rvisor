//! Step-cached `JobKind::ImageBuild` executor ([`ImageBuildExecutor`]).
//!
//! Runs the stages of a [`BuildPlan`](crate::BuildPlan) compiled from an [`ImageBuildSpec`]:
//! cache hits come from a warm [`BuildIndex`]; metadata instructions only change the image
//! config; `COPY` / local `ADD` reuse source extents; `RUN` goes to a [`StepRunner`].
//! Intermediate snapshots can live in a per-build step store, from which only the final image's
//! closure is copied into the shared [`BlobStore`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use flate2::read::GzDecoder;
use rvisor_blob::{BlobClass, BlobError, BlobId, BlobMeta, BlobStore, ExtentPacker};
use tar::{Archive, EntryType};

use crate::build::{
    BuildIndex, BuildPlan, BuildStep, BuildStepKind, CopyFrom, CopySourceFs, ResolvedCopyEntry,
    StepCacheKey, StepParent, check_stage_config_env, check_workdir_len,
    compute_step_cache_key_with_bind_sources, dest_names_dir, resolve_copy_from,
    resolve_copy_or_add_plan, resolve_workdir,
};
use crate::dockerfile::{CommandForm, CopySource, Dockerfile, Heredoc, StageBase};
use crate::error::ImageError;
use crate::format::{ImageConfig, ImageInodeId, InodeKind, MODE_PERM_MASK};
use crate::ingest::{IngestOptions, sniff_archive};
use crate::mounts::{CacheMountSpec, RunMount, parse_run_mounts};
use crate::overlay::{
    ImageOverlay, OverlayNodeMeta, apply_overlay_to_image, note_extent_end, verify_extent_bounds,
};
use crate::reader::{ImageReader, ResolvedExtent};
use crate::registry::{ImageRef, OciRegistryClient, PullOptions, TargetPlatform};
use crate::spec::{ImageBuildBase, ImageBuildSpec};

// ---------------------------------------------------------------------------
// Pluggable Execution Traits (`StepRunner`, `BaseImageResolver`)
// ---------------------------------------------------------------------------

/// Execution context passed to [`StepRunner::run_step`] for one Dockerfile `RUN` instruction.
pub struct RunStepContext<'a> {
    /// 0-based Dockerfile stage index.
    pub stage_index: usize,
    /// 0-based step index within its stage.
    pub step_index: usize,
    /// Current stage rootfs `RVIM` [`BlobId`] before this `RUN` step executes.
    pub base_image_id: BlobId,
    /// Verified [`ImageReader`] over `base_image_id`.
    pub base_reader: &'a ImageReader,
    /// Active [`BlobStore`] for this build (reads from step store + shared store; writes to step
    /// store when configured, else shared store).
    pub store: &'a dyn BlobStore,
    /// `RUN` command (shell form or JSON exec form).
    pub command: &'a CommandForm,
    /// Active normalized `WORKDIR` for this `RUN` step.
    pub workdir: &'a str,
    /// Active `USER` for this `RUN` step.
    pub user: &'a str,
    /// Active `SHELL` prefix for shell-form commands (default `["/bin/sh", "-c"]`).
    pub shell: &'a [String],
    /// Effective environment bindings: in-scope `ARG`s, shadowed by the image `ENV`, shadowed
    /// by the stage's `ENV` (Docker precedence).
    pub env: &'a BTreeMap<String, String>,
    /// BuildKit heredocs attached to this `RUN` step.
    pub heredocs: &'a [Heredoc],
    /// Raw `--mount=...` specs declared on this `RUN` step.
    pub mounts: &'a [String],
    /// Optional `--network=...` flag (`default`, `none`, `host`).
    pub network: Option<&'a str>,
    /// Optional `--security=...` flag (`sandbox`, `insecure`).
    pub security: Option<&'a str>,
}

impl RunStepContext<'_> {
    /// Parse all raw `--mount=...` specs declared on this `RUN` step into typed [`RunMount`]s.
    pub fn parsed_mounts(&self) -> Result<Vec<RunMount>, ImageError> {
        parse_run_mounts(self.mounts)
    }

    /// Return all typed `type=cache` mount specifications declared on this `RUN` step.
    pub fn cache_mounts(&self) -> Result<Vec<CacheMountSpec>, ImageError> {
        let mut out = Vec::new();
        for mount in self.parsed_mounts()? {
            if let RunMount::Cache(spec) = mount {
                out.push(spec);
            }
        }
        Ok(out)
    }
}

impl std::fmt::Debug for RunStepContext<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunStepContext")
            .field("stage_index", &self.stage_index)
            .field("step_index", &self.step_index)
            .field("base_image_id", &self.base_image_id)
            .field("command", &self.command)
            .field("workdir", &self.workdir)
            .field("user", &self.user)
            .field("shell", &self.shell)
            .field("env", &self.env)
            .field("heredocs", &self.heredocs)
            .field("mounts", &self.mounts)
            .field("network", &self.network)
            .field("security", &self.security)
            .finish()
    }
}

/// Output produced by [`StepRunner::run_step`].
#[derive(Clone, Debug)]
pub enum RunStepOutput {
    /// Dirty rootfs overlay to be committed automatically via [`apply_overlay_to_image`].
    Overlay(ImageOverlay),
    /// Pre-committed `RVIM` [`ImageIndex`](crate::ImageIndex) already written to `ctx.store`,
    /// with an optional accompanying `SnapshotManifest` [`BlobId`].
    CommittedImage {
        image_id: BlobId,
        snapshot_manifest: Option<BlobId>,
    },
}

/// Pluggable executor for Dockerfile `RUN` steps (decouples `rvisor-image` from `rvisor-warden`
/// and `rvisor-worker` while remaining directly usable by both).
pub trait StepRunner {
    fn run_step(&self, ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError>;
}

/// Fallback [`StepRunner`] that rejects any uncached `RUN` step with [`ImageError::BuildPlan`].
#[derive(Copy, Clone, Debug, Default)]
pub struct RejectRunStepRunner;

impl StepRunner for RejectRunStepRunner {
    fn run_step(&self, ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError> {
        Err(ImageError::BuildPlan(format!(
            "stage {} step {} `RUN` requires a StepRunner (command: {:?})",
            ctx.stage_index, ctx.step_index, ctx.command
        )))
    }
}

/// Resolved base image (`FROM <image>` or `COPY --from=<external>`) stored in the build's store.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedBaseImage {
    /// Content-addressed `RVIM` [`ImageIndex`](crate::ImageIndex) [`BlobId`].
    pub image_id: BlobId,
    /// Optional OCI manifest digest (`sha256:...`), bound into [`StepParent::BaseImage`].
    pub manifest_digest: Option<String>,
}

/// Pluggable resolver mapping a Dockerfile `FROM` reference (or `COPY --from=<external>`) to a
/// content-addressed `RVIM` image [`BlobId`] in `store`.
pub trait BaseImageResolver {
    fn resolve_base_image(
        &self,
        image_ref: &str,
        platform: &TargetPlatform,
        store: &dyn BlobStore,
    ) -> Result<ResolvedBaseImage, ImageError>;
}

/// Default [`BaseImageResolver`] resolving references from [`ImageBuildSpec::stage_base_blobs`],
/// [`ImageBuildSpec::base_image`], and (when enabled) pulling via [`OciRegistryClient`].
pub struct DefaultBaseImageResolver<'a> {
    spec: &'a ImageBuildSpec,
    base_override: Option<&'a ImageBuildBase>,
    oci_client: Option<&'a OciRegistryClient>,
    pull_options: PullOptions,
    ingest_options: IngestOptions,
}

impl<'a> DefaultBaseImageResolver<'a> {
    /// Create a resolver backed by `spec` (hermetic/offline unless an [`OciRegistryClient`] is
    /// attached via [`Self::with_oci_client`]).
    pub fn new(spec: &'a ImageBuildSpec) -> Self {
        Self {
            spec,
            base_override: spec.base_image.as_ref(),
            oci_client: None,
            pull_options: PullOptions::default(),
            ingest_options: IngestOptions::default(),
        }
    }

    /// Ignore [`ImageBuildSpec::base_image`]. [`ImageBuildExecutor`] resolves every `FROM` other
    /// than the one at the root of the target stage's `FROM` chain (and every
    /// `COPY --from=<image>`) this way.
    pub fn without_base_override(mut self) -> Self {
        self.base_override = None;
        self
    }

    /// Enable OCI registry pulls for references not pre-pinned in `spec`.
    pub fn with_oci_client(
        mut self,
        client: &'a OciRegistryClient,
        pull_options: PullOptions,
    ) -> Self {
        self.oci_client = Some(client);
        self.pull_options = pull_options;
        self
    }

    /// Override [`IngestOptions`] used when pulling OCI base images.
    pub fn with_ingest_options(mut self, ingest_options: IngestOptions) -> Self {
        self.ingest_options = ingest_options;
        self
    }

    fn lookup_stage_base_blob(&self, image_ref: &str) -> Option<BlobId> {
        if let Some(&id) = self.spec.stage_base_blobs.get(image_ref) {
            return Some(id);
        }
        let Ok(wanted) = ImageRef::parse(image_ref) else {
            return None;
        };
        for (k, &v) in &self.spec.stage_base_blobs {
            if let Ok(parsed) = ImageRef::parse(k)
                && parsed == wanted
            {
                return Some(v);
            }
        }
        None
    }
}

impl BaseImageResolver for DefaultBaseImageResolver<'_> {
    fn resolve_base_image(
        &self,
        image_ref: &str,
        platform: &TargetPlatform,
        store: &dyn BlobStore,
    ) -> Result<ResolvedBaseImage, ImageError> {
        // 1. Pre-ingested per-stage base blob pinned in `ImageBuildSpec::stage_base_blobs`.
        if let Some(blob_id) = self.lookup_stage_base_blob(image_ref) {
            if store.head(&blob_id)?.is_none() {
                return Err(ImageError::Blob(BlobError::NotFound(blob_id)));
            }
            return Ok(ResolvedBaseImage {
                image_id: blob_id,
                manifest_digest: None,
            });
        }

        // 2. Primary `ImageBuildSpec::base_image` override.
        let pull_ref_str = match self.base_override {
            Some(ImageBuildBase::ImageBlob(blob_id)) => {
                if store.head(blob_id)?.is_none() {
                    return Err(ImageError::Blob(BlobError::NotFound(*blob_id)));
                }
                return Ok(ResolvedBaseImage {
                    image_id: *blob_id,
                    manifest_digest: None,
                });
            }
            Some(ImageBuildBase::OciRef(override_ref)) => override_ref.as_str(),
            None => image_ref,
        };

        // 3. Optional OCI registry pull via `OciRegistryClient`.
        let Some(client) = self.oci_client else {
            return Err(ImageError::BuildPlan(format!(
                "unresolved base image reference {pull_ref_str:?}: not found in stage_base_blobs/base_image and OCI pull is disabled"
            )));
        };

        let parsed = ImageRef::parse(pull_ref_str)?;
        let mut pull_opts = self.pull_options.clone();
        pull_opts.platform = platform.clone();
        pull_opts.ingest = self.ingest_options.clone();
        let pulled = client.pull_image(store, &parsed, &pull_opts)?;
        Ok(ResolvedBaseImage {
            image_id: pulled.image_id,
            manifest_digest: Some(pulled.manifest_digest),
        })
    }
}

// ---------------------------------------------------------------------------
// Execution Results & Records
// ---------------------------------------------------------------------------

/// Per-step execution record returned inside [`ImageBuildResult::step_records`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutedStepRecord {
    /// 0-based Dockerfile stage index.
    pub stage_index: usize,
    /// 0-based step index within its stage.
    pub step_index: usize,
    /// Deterministic SHA-256 [`StepCacheKey`] computed for this step.
    pub cache_key: StepCacheKey,
    /// Resulting `RVIM` [`ImageIndex`](crate::ImageIndex) [`BlobId`] after this step.
    pub image_id: BlobId,
    /// Optional `SnapshotManifest` [`BlobId`] returned by [`StepRunner`].
    pub snapshot_manifest: Option<BlobId>,
    /// `true` iff served from warm [`BuildIndex`] without executing the step.
    pub cache_hit: bool,
    /// Number of new data blobs written during this step (`0` on cache hits, metadata-only steps,
    /// and zero-copy `COPY` steps).
    pub data_blobs_written: usize,
    /// Number of new data bytes written during this step.
    pub data_bytes_written: u64,
}

/// Summary returned by [`ImageBuildExecutor::execute`] / [`ImageBuildExecutor::execute_spec`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageBuildResult {
    /// `RVIM` [`BlobId`] of the final target stage image, self-contained in the shared store.
    pub final_image_id: BlobId,
    /// Content-addressed `RVBI` [`BuildIndex`] [`BlobId`] stored in the global shared
    /// [`BlobStore`]. Contains only entries whose image closure is resident in `shared_store` so
    /// global registry GC never meets a purged step-store blob.
    pub build_index_id: BlobId,
    /// Content-addressed `RVBI` [`BuildIndex`] [`BlobId`] stored in the per-build `step_store`
    /// when configured, retaining every builder-stage and intermediate step snapshot resident in
    /// `step_store` for warm rebuilds within the same build family. `None` when no `step_store`
    /// is configured (in which case [`Self::build_index_id`] already holds every step).
    ///
    /// **Important:** Callers must **not** persist an [`ImageBuildSpec`] (`RVBS`) in
    /// `shared_store` with `cache_index_blob = Some(step_build_index_id)`, because
    /// [`ImageBuildSpec::to_envelope`] interns `cache_index_blob` into `IndexEnvelope::refs` and
    /// `step_build_index_id` is only resident in the ephemeral `step_store`. Pass it only to an
    /// in-memory `ImageBuildSpec` executed via [`ImageBuildExecutor::execute_spec`] (or use
    /// [`Self::build_index_id`] when persisting a spec in `shared_store`).
    pub step_build_index_id: Option<BlobId>,
    /// Ordered execution record for every step across all reachable stages.
    pub step_records: Vec<ExecutedStepRecord>,
    /// Total number of steps served from cache.
    pub cache_hits: usize,
    /// Total number of steps executed (cache misses).
    pub cache_misses: usize,
    /// Total number of step snapshots written during this build.
    pub step_snapshots_written: usize,
    /// Number of blobs copied out from the isolated per-build step store into the global shared
    /// store (`0` when running directly on the shared store).
    pub copied_out_blobs: usize,
    /// Total raw bytes copied out from the isolated per-build step store into the global shared
    /// store.
    pub copied_out_bytes: u64,
}

// ---------------------------------------------------------------------------
// Step-Cached Build Executor (`ImageBuildExecutor`)
// ---------------------------------------------------------------------------

/// Safety budgets enforced while streaming and unpacking local `ADD` archives.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct AddArchiveBudgets {
    /// Maximum number of tar entries unpacked from a single `ADD` archive.
    pub max_entries: u64,
    /// Maximum total decompressed tar stream bytes read from a single `ADD` archive.
    pub max_decompressed_bytes: u64,
    /// Maximum total extracted regular-file payload bytes across all entries of one archive.
    pub max_extracted_bytes: u64,
    /// Maximum byte length of an entry's path or link target (`PATH_MAX - 1 = 4095`).
    pub max_path_bytes: usize,
    /// Maximum byte length of a single path component (`NAME_MAX = 255`).
    pub max_name_bytes: usize,
}

impl Default for AddArchiveBudgets {
    fn default() -> Self {
        Self {
            max_entries: 100_000,
            max_decompressed_bytes: 512 * 1024 * 1024,
            max_extracted_bytes: 512 * 1024 * 1024,
            max_path_bytes: 4095,
            max_name_bytes: 255,
        }
    }
}

/// Step-cached execution driver for `JobKind::ImageBuild` ([`ImageBuildSpec`]).
pub struct ImageBuildExecutor<'a, S: BlobStore + ?Sized> {
    shared_store: &'a S,
    step_store: Option<&'a dyn BlobStore>,
    step_runner: Option<&'a dyn StepRunner>,
    base_resolver: Option<&'a dyn BaseImageResolver>,
    oci_client: Option<&'a OciRegistryClient>,
    pull_options: PullOptions,
    ingest_options: IngestOptions,
    add_archive_budgets: AddArchiveBudgets,
}

impl<'a, S: BlobStore + ?Sized> ImageBuildExecutor<'a, S> {
    /// Create a new [`ImageBuildExecutor`] targeting `shared_store` as the global shared blob
    /// store.
    pub fn new(shared_store: &'a S) -> Self {
        Self {
            shared_store,
            step_store: None,
            step_runner: None,
            base_resolver: None,
            oci_client: None,
            pull_options: PullOptions::default(),
            ingest_options: IngestOptions::default(),
            add_archive_budgets: AddArchiveBudgets::default(),
        }
    }

    /// Configure an optional per-build step store (e.g. a
    /// [`FamilyOverlayStore`](rvisor_blob::FamilyOverlayStore) backed by a
    /// [`FamilyArenaStore`](rvisor_blob::FamilyArenaStore)) where intermediate step snapshots are
    /// written; only the final image's closure is copied into `shared_store`.
    pub fn with_step_store(mut self, step_store: &'a dyn BlobStore) -> Self {
        self.step_store = Some(step_store);
        self
    }

    /// Attach a [`StepRunner`] responsible for executing Dockerfile `RUN` steps.
    pub fn with_step_runner(mut self, step_runner: &'a dyn StepRunner) -> Self {
        self.step_runner = Some(step_runner);
        self
    }

    /// Attach a custom [`BaseImageResolver`] for `FROM` and `COPY --from=<external>` references.
    pub fn with_base_resolver(mut self, base_resolver: &'a dyn BaseImageResolver) -> Self {
        self.base_resolver = Some(base_resolver);
        self
    }

    /// Enable OCI registry pulls in the default [`BaseImageResolver`] when a referenced base image
    /// is not pre-pinned in [`ImageBuildSpec`].
    pub fn with_oci_client(
        mut self,
        client: &'a OciRegistryClient,
        pull_options: PullOptions,
    ) -> Self {
        self.oci_client = Some(client);
        self.pull_options = pull_options;
        self
    }

    /// Override [`IngestOptions`] used when committing new overlay data blobs.
    pub fn with_ingest_options(mut self, ingest_options: IngestOptions) -> Self {
        self.ingest_options = ingest_options;
        self
    }

    /// Override [`AddArchiveBudgets`] enforced when unpacking local `ADD` archives.
    pub fn with_add_archive_budgets(mut self, budgets: AddArchiveBudgets) -> Self {
        self.add_archive_budgets = budgets;
        self
    }

    /// Load an [`ImageBuildSpec`] (`RVBS`) by `spec_id` from `shared_store` and execute its
    /// compiled multi-stage build plan.
    pub fn execute(&self, spec_id: &BlobId) -> Result<ImageBuildResult, ImageError> {
        let spec = ImageBuildSpec::load(self.shared_store, spec_id)?;
        self.execute_spec(&spec)
    }

    /// Execute an already-decoded [`ImageBuildSpec`].
    pub fn execute_spec(&self, spec: &ImageBuildSpec) -> Result<ImageBuildResult, ImageError> {
        self.ingest_options.validate()?;

        let active_store = ActiveBuildStore {
            step_store: self.step_store,
            shared_store: self.shared_store,
        };

        // 1. Load build context (`RVIM`) and optional warm `BuildIndex` (`RVBI`).
        //    If the cache index blob is missing (for example, an ephemeral `step_store` family
        //    prefix was purged), treat it as a cold cache miss rather than failing the build.
        let context_reader = ImageReader::load(&active_store, &spec.context_blob)?;
        let warm_index = match spec.cache_index_blob {
            Some(ref id) if !spec.no_cache => match BuildIndex::load(&active_store, id) {
                Ok(idx) => idx,
                Err(ImageError::Blob(BlobError::NotFound(_))) => BuildIndex::new(),
                Err(err) => return Err(err),
            },
            _ => BuildIndex::new(),
        };

        // 2. Read `spec.dockerfile_path` from BuildContext, parse Dockerfile, and compile BuildPlan.
        let df_lookup_path = format!("/{}", spec.dockerfile_path);
        let df_bytes =
            read_capped(&context_reader, &active_store, &df_lookup_path)?.ok_or_else(|| {
                ImageError::BuildPlan(format!(
                    "Dockerfile {:?} not found in build context {:?}",
                    spec.dockerfile_path, spec.context_blob
                ))
            })?;
        let df_text = String::from_utf8(df_bytes).map_err(|e| {
            ImageError::BuildPlan(format!(
                "Dockerfile {:?} is not valid UTF-8: {e}",
                spec.dockerfile_path
            ))
        })?;
        let dockerfile = Dockerfile::parse(&df_text)?;
        let plan = BuildPlan::compile(&dockerfile, &spec.to_build_options())?;

        // 3. Prepare base image resolvers, step runner, and output BuildIndex. The spec's
        //    `base_image` override applies only to the `FROM <image>` at the root of the target
        //    stage's `FROM` chain.
        let default_resolver = || {
            let r = DefaultBaseImageResolver::new(spec)
                .with_ingest_options(self.ingest_options.clone());
            match self.oci_client {
                Some(client) => r.with_oci_client(client, self.pull_options.clone()),
                None => r,
            }
        };
        let primary_resolver = default_resolver();
        let plain_resolver = default_resolver().without_base_override();
        let (primary_resolver, plain_resolver): (&dyn BaseImageResolver, &dyn BaseImageResolver) =
            match self.base_resolver {
                Some(r) => (r, r),
                None => (&primary_resolver, &plain_resolver),
            };
        let mut primary_stage = plan.target_stage_index;
        while let Some(StageBase::Stage(parent)) = plan.stage(primary_stage).map(|s| &s.base) {
            primary_stage = *parent;
        }
        let reject_runner = RejectRunStepRunner;
        let runner: &dyn StepRunner = self.step_runner.unwrap_or(&reject_runner);

        let mut output_build_index = BuildIndex::new().with_context(spec.context_blob);
        let mut resolved_base_cache: BaseCache = HashMap::new();
        let mut stage_outputs: HashMap<usize, (BlobId, ImageReader)> = HashMap::new();
        let mut stage_base_workdirs: HashMap<usize, String> = HashMap::new();
        let mut verified_blob_presence: HashSet<BlobId> = HashSet::new();

        let mut stage_name_map: HashMap<String, usize> = HashMap::new();
        for stage in &plan.stages {
            if let Some(ref name) = stage.name {
                stage_name_map.insert(name.to_ascii_lowercase(), stage.stage_index);
            }
        }

        let mut step_records: Vec<ExecutedStepRecord> = Vec::new();
        let mut cache_hits = 0usize;
        let mut cache_misses = 0usize;
        let mut step_snapshots_written = 0usize;

        // 4. Execute every reachable stage in topological order.
        for stage in &plan.stages {
            let (mut step_parent, mut current_image): (StepParent, Option<(BlobId, ImageReader)>) =
                match &stage.base {
                    StageBase::Scratch => (StepParent::Scratch, None),
                    StageBase::Stage(dep_idx) => {
                        let (dep_id, dep_reader) =
                            stage_outputs.get(dep_idx).cloned().ok_or_else(|| {
                                ImageError::BuildPlan(format!(
                                    "stage {} depends on unexecuted stage {dep_idx}",
                                    stage.stage_index
                                ))
                            })?;
                        (StepParent::Snapshot(dep_id), Some((dep_id, dep_reader)))
                    }
                    StageBase::Image(img_ref) => {
                        let primary = stage.stage_index == primary_stage;
                        let (resolved, reader) = self.resolve_and_load_base(
                            if primary {
                                primary_resolver
                            } else {
                                plain_resolver
                            },
                            primary,
                            img_ref,
                            &stage.platform,
                            &active_store,
                            &mut resolved_base_cache,
                            &mut verified_blob_presence,
                        )?;
                        output_build_index.add_base_image(resolved.image_id);
                        (
                            StepParent::BaseImage {
                                image_id: resolved.image_id,
                                manifest_digest: resolved.manifest_digest,
                            },
                            Some((resolved.image_id, reader)),
                        )
                    }
                };

            // Plan workdirs are relative to the WORKDIR of the image at the root of the stage's
            // `FROM` chain.
            let base_workdir = match &stage.base {
                StageBase::Stage(dep_idx) => stage_base_workdirs[dep_idx].clone(),
                _ => resolve_workdir(
                    "/",
                    current_image
                        .as_ref()
                        .map_or("", |(_, r)| r.config().working_dir.as_str()),
                ),
            };
            let cur = current_image.as_ref().map(|(_, r)| r);
            check_stage_config_env(cur, &[], stage.stage_index, 0)?;
            check_workdir_len(&base_workdir, stage.stage_index, 0)?;
            stage_base_workdirs.insert(stage.stage_index, base_workdir.clone());

            for step in &stage.steps {
                let cur = current_image.as_ref().map(|(_, r)| r);
                let step = &effective_step(step, &base_workdir, cur);
                match &step.kind {
                    BuildStepKind::Env(kvs) => {
                        check_stage_config_env(cur, kvs, stage.stage_index, step.step_index)?
                    }
                    BuildStepKind::Workdir(wd) => {
                        check_workdir_len(wd, stage.stage_index, step.step_index)?
                    }
                    _ => {}
                }
                // Resolve source ImageReader for COPY/ADD (needed both for cache key & execution).
                let copy_source_reader: Option<ImageReader> = match &step.kind {
                    BuildStepKind::Copy { from, .. } => match from {
                        CopyFrom::Context => Some(context_reader.clone()),
                        CopyFrom::Stage(dep_idx) => {
                            let (_, dep_reader) = stage_outputs.get(dep_idx).ok_or_else(|| {
                                ImageError::BuildPlan(format!(
                                    "COPY --from={dep_idx} references unexecuted stage"
                                ))
                            })?;
                            Some(dep_reader.clone())
                        }
                        CopyFrom::ExternalImage(ext_ref) => {
                            let (resolved, ext_reader) = self.resolve_and_load_base(
                                plain_resolver,
                                false,
                                ext_ref,
                                &stage.platform,
                                &active_store,
                                &mut resolved_base_cache,
                                &mut verified_blob_presence,
                            )?;
                            output_build_index.add_base_image(resolved.image_id);
                            Some(ext_reader)
                        }
                    },
                    BuildStepKind::Add { .. } => Some(context_reader.clone()),
                    _ => None,
                };

                let copy_source_fs = copy_source_reader.as_ref().map(|reader| CopySourceFs {
                    reader,
                    store: &active_store,
                });

                // Resolve bind mount source ImageReaders for `RUN --mount=type=bind,...` (#1763).
                let mut bind_source_readers: BTreeMap<Option<String>, ImageReader> =
                    BTreeMap::new();
                if let BuildStepKind::Run { mounts, .. } = &step.kind
                    && !mounts.is_empty()
                {
                    for mount in parse_run_mounts(mounts)? {
                        let RunMount::Bind(bind) = mount else {
                            continue;
                        };
                        if bind_source_readers.contains_key(&bind.from) {
                            continue;
                        }
                        let reader = match &bind.from {
                            None => context_reader.clone(),
                            Some(from_ref) => match resolve_copy_from(
                                from_ref,
                                stage.stage_index,
                                &stage_name_map,
                            )? {
                                CopyFrom::Context => context_reader.clone(),
                                CopyFrom::Stage(dep_idx) => {
                                    let (_, dep_reader) =
                                        stage_outputs.get(&dep_idx).ok_or_else(|| {
                                            ImageError::BuildPlan(format!(
                                                "RUN --mount=type=bind,from={from_ref} references unexecuted stage {dep_idx}"
                                            ))
                                        })?;
                                    dep_reader.clone()
                                }
                                CopyFrom::ExternalImage(ext_ref) => {
                                    let (resolved, ext_reader) = self.resolve_and_load_base(
                                        plain_resolver,
                                        false,
                                        &ext_ref,
                                        &stage.platform,
                                        &active_store,
                                        &mut resolved_base_cache,
                                        &mut verified_blob_presence,
                                    )?;
                                    output_build_index.add_base_image(resolved.image_id);
                                    ext_reader
                                }
                            },
                        };
                        bind_source_readers.insert(bind.from, reader);
                    }
                }
                let bind_sources: BTreeMap<Option<String>, CopySourceFs<'_, _>> =
                    bind_source_readers
                        .iter()
                        .map(|(k, reader)| {
                            (
                                k.clone(),
                                CopySourceFs {
                                    reader,
                                    store: &active_store,
                                },
                            )
                        })
                        .collect();

                // Compute deterministic StepCacheKey.
                let cache_key = compute_step_cache_key_with_bind_sources(
                    &step_parent,
                    &stage.platform,
                    step,
                    copy_source_fs,
                    &bind_sources,
                )?;

                // Probe warm BuildIndex (unless `--no-cache`).
                let cached_hit = if !spec.no_cache {
                    probe_warm_cache(
                        &warm_index,
                        &cache_key,
                        &active_store,
                        &mut verified_blob_presence,
                    )?
                } else {
                    None
                };

                if let Some((hit_id, hit_reader)) = cached_hit {
                    cache_hits += 1;
                    output_build_index.insert_step(cache_key, hit_id);
                    step_records.push(ExecutedStepRecord {
                        stage_index: stage.stage_index,
                        step_index: step.step_index,
                        cache_key,
                        image_id: hit_id,
                        snapshot_manifest: None,
                        cache_hit: true,
                        data_blobs_written: 0,
                        data_bytes_written: 0,
                    });
                    step_parent = StepParent::Snapshot(hit_id);
                    current_image = Some((hit_id, hit_reader));
                    continue;
                }

                cache_misses += 1;
                let exec_out = self.execute_step(
                    &active_store,
                    runner,
                    step,
                    current_image.as_ref(),
                    copy_source_reader.as_ref(),
                )?;
                step_snapshots_written += 1;
                output_build_index.insert_step(cache_key, exec_out.image_id);

                step_records.push(ExecutedStepRecord {
                    stage_index: stage.stage_index,
                    step_index: step.step_index,
                    cache_key,
                    image_id: exec_out.image_id,
                    snapshot_manifest: exec_out.snapshot_manifest,
                    cache_hit: false,
                    data_blobs_written: exec_out.data_blobs_written,
                    data_bytes_written: exec_out.data_bytes_written,
                });

                step_parent = StepParent::Snapshot(exec_out.image_id);
                current_image = Some((exec_out.image_id, exec_out.reader));
            }

            // Materialize an empty scratch `RVIM` image if a `FROM scratch` stage had 0 steps.
            let stage_final = match current_image {
                Some(pair) => pair,
                None => {
                    let committed = apply_overlay_to_image(
                        &active_store,
                        None,
                        &ImageOverlay::new(),
                        &self.ingest_options,
                    )?;
                    (committed.image_id, committed.reader)
                }
            };
            stage_outputs.insert(stage.stage_index, stage_final);
        }

        // 5. Copy the final image and its data blobs into `shared_store`.
        let (final_image_id, final_reader) = stage_outputs
            .get(&plan.target_stage_index)
            .cloned()
            .ok_or_else(|| {
            ImageError::BuildPlan(format!(
                "target stage {} produced no output image",
                plan.target_stage_index
            ))
        })?;

        let mut copied_out_blobs = 0usize;
        let mut copied_out_bytes = 0u64;
        if self.step_store.is_some() {
            for &ref_id in final_reader.refs() {
                if self.shared_store.head(&ref_id)?.is_none() {
                    let bytes = active_store.get_verified(&ref_id)?;
                    self.shared_store.put(&ref_id, &bytes)?;
                    copied_out_blobs += 1;
                    copied_out_bytes = copied_out_bytes.saturating_add(bytes.len() as u64);
                }
            }
            if self.shared_store.head(&final_image_id)?.is_none() {
                let bytes = active_store.get_verified(&final_image_id)?;
                self.shared_store.put(&final_image_id, &bytes)?;
                copied_out_blobs += 1;
                copied_out_bytes = copied_out_bytes.saturating_add(bytes.len() as u64);
            }
        }

        // 6. Persist updated `BuildIndex` (`RVBI`). When a per-build `step_store` is configured,
        //    save the full index (including builder-stage and intermediate step snapshots) into
        //    `step_store` for warm rebuilds within the same build family, then strip non-shared
        //    entries before storing `build_index_id` in `shared_store` so global GC marking from
        //    `shared_store` never meets a purged step-store blob.
        let step_build_index_id = if let Some(step_store) = self.step_store {
            let step_id = output_build_index.store(step_store)?;
            retain_resident(&mut output_build_index, self.shared_store)?;
            Some(step_id)
        } else {
            None
        };
        let build_index_id = output_build_index.store(self.shared_store)?;

        Ok(ImageBuildResult {
            final_image_id,
            build_index_id,
            step_build_index_id,
            step_records,
            cache_hits,
            cache_misses,
            step_snapshots_written,
            copied_out_blobs,
            copied_out_bytes,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_and_load_base(
        &self,
        resolver: &dyn BaseImageResolver,
        primary: bool,
        image_ref: &str,
        platform: &TargetPlatform,
        active_store: &ActiveBuildStore<'_, S>,
        cache: &mut BaseCache,
        verified: &mut HashSet<BlobId>,
    ) -> Result<(ResolvedBaseImage, ImageReader), ImageError> {
        let key = (image_ref.to_owned(), platform.clone(), primary);
        if let Some(hit) = cache.get(&key) {
            return Ok(hit.clone());
        }
        // Resolve/pull base images directly against `shared_store` so pulled base layers are
        // reusable globally and survive per-build family deletion.
        let shared_dyn: &dyn BlobStore = &SizedStoreAdapter(self.shared_store);
        let resolved = resolver.resolve_base_image(image_ref, platform, shared_dyn)?;
        let reader = ImageReader::load(active_store, &resolved.image_id)?;
        // Steps inherit the base's extents unchecked, so its data blobs must all be present.
        if resident_image(active_store, &resolved.image_id, verified)?.is_none() {
            return Err(ImageError::BuildPlan(format!(
                "base image {image_ref:?} ({:?}) is missing data blobs",
                resolved.image_id
            )));
        }
        cache.insert(key, (resolved.clone(), reader.clone()));
        Ok((resolved, reader))
    }

    fn execute_step(
        &self,
        active_store: &ActiveBuildStore<'_, S>,
        runner: &dyn StepRunner,
        step: &BuildStep,
        current_image: Option<&(BlobId, ImageReader)>,
        copy_source_reader: Option<&ImageReader>,
    ) -> Result<SingleStepOutput, ImageError> {
        let base_reader = current_image.map(|(_, r)| r);

        match &step.kind {
            BuildStepKind::Run {
                command,
                mounts,
                network,
                security,
                heredocs,
            } => {
                // Materialize an empty scratch image lazily if `RUN` is the first step of
                // `FROM scratch`, so `RunStepContext` always carries a valid `base_image_id` &
                // `base_reader`.
                let owned_scratch: Option<(BlobId, ImageReader)> = match current_image {
                    Some(_) => None,
                    None => {
                        let committed = apply_overlay_to_image(
                            active_store,
                            None,
                            &ImageOverlay::new(),
                            &self.ingest_options,
                        )?;
                        Some((committed.image_id, committed.reader))
                    }
                };
                let (run_base_id, run_base_reader) = match (current_image, owned_scratch.as_ref()) {
                    (Some((id, r)), _) => (*id, r),
                    (None, Some((id, r))) => (*id, r),
                    (None, None) => unreachable!(),
                };

                let effective_env = build_run_env(run_base_reader.config(), step);
                let ctx = RunStepContext {
                    stage_index: step.stage_index,
                    step_index: step.step_index,
                    base_image_id: run_base_id,
                    base_reader: run_base_reader,
                    store: active_store,
                    command,
                    workdir: &step.workdir,
                    user: &run_base_reader.config().user,
                    shell: &step.shell,
                    env: &effective_env,
                    heredocs,
                    mounts,
                    network: network.as_deref(),
                    security: security.as_deref(),
                };

                match runner.run_step(&ctx)? {
                    RunStepOutput::Overlay(overlay) => {
                        let committed = apply_overlay_to_image(
                            active_store,
                            Some(run_base_reader),
                            &overlay,
                            &self.ingest_options,
                        )?;
                        Ok(SingleStepOutput {
                            image_id: committed.image_id,
                            reader: committed.reader,
                            snapshot_manifest: None,
                            data_blobs_written: committed.data_blobs_written,
                            data_bytes_written: committed.data_bytes_written,
                        })
                    }
                    RunStepOutput::CommittedImage {
                        image_id,
                        snapshot_manifest,
                    } => {
                        let reader = ImageReader::load(active_store, &image_id)?;
                        verify_image_extents(active_store, &reader)?;
                        Ok(SingleStepOutput {
                            image_id,
                            reader,
                            snapshot_manifest,
                            data_blobs_written: 0,
                            data_bytes_written: 0,
                        })
                    }
                }
            }

            BuildStepKind::Copy {
                chown,
                chmod,
                parents,
                exclude,
                sources,
                dest,
                ..
            } => self.execute_copy_or_add(
                active_store,
                false,
                false,
                sources,
                dest,
                &step.workdir,
                *parents,
                exclude,
                chown.as_deref(),
                chmod.as_deref(),
                None,
                base_reader,
                copy_source_reader,
            ),

            BuildStepKind::Add {
                chown,
                chmod,
                checksum,
                unpack,
                exclude,
                sources,
                dest,
                ..
            } => self.execute_copy_or_add(
                active_store,
                true,
                *unpack != Some(false),
                sources,
                dest,
                &step.workdir,
                false,
                exclude,
                chown.as_deref(),
                chmod.as_deref(),
                checksum.as_deref(),
                base_reader,
                copy_source_reader,
            ),

            // Metadata-only instructions: config changes (and the `WORKDIR` directory).
            other => {
                let mut config = base_reader.map(|r| r.config().clone()).unwrap_or_default();
                let mut overlay = ImageOverlay::new();

                match other {
                    BuildStepKind::Env(kvs) => {
                        for (k, v) in kvs {
                            set_env_var(&mut config.env, k, v);
                        }
                    }
                    BuildStepKind::Workdir(wd) => {
                        config.working_dir = wd.clone();
                        let mut dir_meta: Option<OverlayNodeMeta> = None;
                        let mut prefix = String::new();
                        for comp in wd.split('/').filter(|c| !c.is_empty()) {
                            prefix.push('/');
                            prefix.push_str(comp);
                            let status = match base_reader {
                                Some(r) => workdir_prefix_status(r, &prefix)?,
                                None => WorkdirPrefixStatus::Missing,
                            };
                            match status {
                                WorkdirPrefixStatus::ExistingDir => {}
                                WorkdirPrefixStatus::NotADir => {
                                    return Err(ImageError::BuildPlan(format!(
                                        "WORKDIR {wd:?} exists and is not a directory"
                                    )));
                                }
                                WorkdirPrefixStatus::Missing => {
                                    let meta = match dir_meta {
                                        Some(m) => m,
                                        None => {
                                            let (uid, gid) = resolve_workdir_owner(
                                                &config.user,
                                                base_reader,
                                                active_store,
                                            )?;
                                            let mut m = OverlayNodeMeta::default_dir();
                                            m.uid = uid;
                                            m.gid = gid;
                                            dir_meta = Some(m);
                                            m
                                        }
                                    };
                                    overlay.mkdir(&prefix, meta)?;
                                }
                            }
                        }
                    }
                    BuildStepKind::User(u) => {
                        config.user = u.clone();
                    }
                    BuildStepKind::Entrypoint { command, keep_cmd } => {
                        config.entrypoint = command_form_to_argv(command, &step.shell);
                        if !keep_cmd {
                            config.cmd.clear();
                        }
                    }
                    BuildStepKind::Cmd(cmd) => {
                        config.cmd = command_form_to_argv(cmd, &step.shell);
                    }
                    BuildStepKind::Arg(_)
                    | BuildStepKind::Expose(_)
                    | BuildStepKind::Label(_)
                    | BuildStepKind::Volume(_)
                    | BuildStepKind::Stopsignal(_)
                    | BuildStepKind::Shell(_)
                    | BuildStepKind::Healthcheck(_)
                    | BuildStepKind::Onbuild(_)
                    | BuildStepKind::Maintainer(_) => {}
                    BuildStepKind::Run { .. }
                    | BuildStepKind::Copy { .. }
                    | BuildStepKind::Add { .. } => unreachable!(),
                }

                overlay.set_config(config);
                let committed = apply_overlay_to_image(
                    active_store,
                    base_reader,
                    &overlay,
                    &self.ingest_options,
                )?;
                Ok(SingleStepOutput {
                    image_id: committed.image_id,
                    reader: committed.reader,
                    snapshot_manifest: None,
                    data_blobs_written: committed.data_blobs_written,
                    data_bytes_written: committed.data_bytes_written,
                })
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_copy_or_add(
        &self,
        active_store: &ActiveBuildStore<'_, S>,
        is_add: bool,
        unpack: bool,
        sources: &[CopySource],
        dest: &str,
        workdir: &str,
        parents: bool,
        excludes: &[String],
        chown: Option<&str>,
        chmod: Option<&str>,
        checksum: Option<&str>,
        base_reader: Option<&ImageReader>,
        source_reader: Option<&ImageReader>,
    ) -> Result<SingleStepOutput, ImageError> {
        let copy_plan = resolve_copy_or_add_plan(
            is_add,
            unpack,
            sources,
            dest,
            workdir,
            parents,
            excludes,
            checksum,
            source_reader,
        )?;

        let chown_override = match chown {
            Some(spec) => Some(parse_chown_spec(spec, base_reader, active_store)?),
            None => None,
        };
        let chmod_override = match chmod {
            Some(spec) => Some(parse_chmod_spec(spec)?),
            None => None,
        };
        let chmod_override = chmod_override.as_ref();

        let mut overlay = ImageOverlay::new();

        // The destination exists even when an empty directory is copied.
        let dest_exists = base_reader.is_some_and(|r| is_dir_at(r, &copy_plan.abs_dest));
        let mut dest_dir_created = false;
        if copy_plan.dest_is_dir && copy_plan.abs_dest != "/" && !dest_exists {
            let mut dir_meta = OverlayNodeMeta::default_dir();
            apply_copy_overrides(&mut dir_meta, true, chown_override, None);
            overlay.mkdir(&copy_plan.abs_dest, dir_meta)?;
            dest_dir_created = true;
        }

        let mut extra_data_blobs = 0usize;
        let mut extra_data_bytes = 0u64;
        let mut staged_symlinks: HashSet<String> = HashSet::new();

        for (dest_path, entry) in &copy_plan.entries {
            let (ino, named, link_to) = match entry {
                ResolvedCopyEntry::RemoteUrl { url, .. } => {
                    return Err(ImageError::BuildPlan(format!(
                        "remote URL ADD source {url:?} is not supported by offline ImageBuildExecutor"
                    )));
                }
                ResolvedCopyEntry::Heredoc(bytes) => {
                    let mut meta = OverlayNodeMeta::default_file();
                    apply_copy_overrides(&mut meta, false, chown_override, chmod_override);
                    overlay.write_file_with_meta(dest_path, meta, bytes.clone())?;
                    continue;
                }
                ResolvedCopyEntry::Source {
                    ino,
                    named,
                    link_to,
                } => (*ino, *named, link_to),
            };
            let src_reader = source_reader.expect("source entry has a reader");
            let inode = src_reader.getattr(ino)?;
            if unpack
                && named
                && inode.kind.is_regular()
                && let Some(kind) =
                    sniff_archive(&src_reader.read_file_range(active_store, ino, 0, 64 * 1024)?)
            {
                let is_gzip = match kind {
                    "tar" => false,
                    "gzip-compressed tar" => true,
                    other => {
                        return Err(ImageError::BuildPlan(format!(
                            "ADD cannot unpack the local {other} archive for {dest_path:?}; add --unpack=false to copy it as a file"
                        )));
                    }
                };
                if copy_plan.abs_dest != "/" {
                    if let Some(existing) =
                        base_reader.and_then(|r| kind_at(r, &copy_plan.abs_dest))
                        && !existing.is_dir()
                    {
                        return Err(ImageError::BuildPlan(format!(
                            "ADD archive destination {:?} exists and is not a directory",
                            copy_plan.abs_dest
                        )));
                    }
                    if !dest_exists && !dest_dir_created {
                        let mut dir_meta = OverlayNodeMeta::default_dir();
                        apply_copy_overrides(&mut dir_meta, true, chown_override, None);
                        overlay.mkdir(&copy_plan.abs_dest, dir_meta)?;
                        dest_dir_created = true;
                    }
                }
                let (blobs, bytes) = extract_add_archive(
                    active_store,
                    src_reader,
                    base_reader,
                    ino,
                    is_gzip,
                    &copy_plan.abs_dest,
                    (chown_override, chmod_override),
                    &mut overlay,
                    &mut staged_symlinks,
                    &self.ingest_options,
                    &self.add_archive_budgets,
                )?;
                extra_data_blobs = extra_data_blobs.saturating_add(blobs);
                extra_data_bytes = extra_data_bytes.saturating_add(bytes);
                continue;
            }
            if let Some(first) = link_to {
                if staged_symlinks.contains(first) {
                    staged_symlinks.insert(dest_path.clone());
                }
                overlay.link(dest_path, first)?;
                continue;
            }
            if inode.kind.is_symlink() {
                staged_symlinks.insert(dest_path.clone());
            }
            copy_inode(
                &mut overlay,
                dest_path,
                src_reader,
                ino,
                (chown_override, chmod_override),
            )?;
        }

        let committed =
            apply_overlay_to_image(active_store, base_reader, &overlay, &self.ingest_options)?;
        Ok(SingleStepOutput {
            image_id: committed.image_id,
            reader: committed.reader,
            snapshot_manifest: None,
            data_blobs_written: committed
                .data_blobs_written
                .saturating_add(extra_data_blobs),
            data_bytes_written: committed
                .data_bytes_written
                .saturating_add(extra_data_bytes),
        })
    }
}

type CopyOverrides<'a> = (Option<(Option<u32>, Option<u32>)>, Option<&'a ChmodSpec>);

fn copy_inode(
    overlay: &mut ImageOverlay,
    dest_path: &str,
    src_reader: &ImageReader,
    ino: ImageInodeId,
    (chown, chmod): CopyOverrides<'_>,
) -> Result<(), ImageError> {
    let inode = src_reader.getattr(ino)?;
    let mut meta = OverlayNodeMeta::from_inode(inode);
    apply_copy_overrides(&mut meta, inode.kind.is_dir(), chown, chmod);
    let (major, minor) = (inode.rdev_major, inode.rdev_minor);
    match inode.kind {
        InodeKind::Directory => overlay.mkdir(dest_path, meta)?,
        InodeKind::Regular => {
            let extents = src_reader.file_extents(ino)?;
            overlay.put_file_extents(dest_path, meta, inode.size, extents)?
        }
        InodeKind::Symlink => {
            let target = src_reader.readlink(ino)?.to_vec();
            overlay.symlink_with_meta(dest_path, meta, target)?
        }
        InodeKind::CharDevice => overlay.mknod_char(dest_path, meta, major, minor)?,
        InodeKind::BlockDevice => overlay.mknod_block(dest_path, meta, major, minor)?,
        InodeKind::Fifo => overlay.mknod_fifo(dest_path, meta)?,
    };
    Ok(())
}

// ---------------------------------------------------------------------------
// Bounded Streaming Local `ADD` Archive Extraction
// ---------------------------------------------------------------------------

/// Streaming chunk size for reading archive extents from a [`BlobStore`].
const ADD_STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// Streaming [`Read`] adapter over a regular file in an [`ImageReader`], fetching at most
/// [`ADD_STREAM_CHUNK_BYTES`] per `get_range` call so archives are never buffered whole in RAM.
struct ImageFileReader<'a, S: BlobStore + ?Sized> {
    store: &'a S,
    extents: Vec<ResolvedExtent>,
    file_size: u64,
    pos: u64,
    ext_idx: usize,
    buf: Vec<u8>,
    buf_pos: usize,
}

impl<'a, S: BlobStore + ?Sized> ImageFileReader<'a, S> {
    fn new(store: &'a S, reader: &ImageReader, ino: ImageInodeId) -> Result<Self, ImageError> {
        let inode = reader.getattr(ino)?;
        let extents = reader.file_extents(ino)?;
        Ok(Self {
            store,
            extents,
            file_size: inode.size,
            pos: 0,
            ext_idx: 0,
            buf: Vec::new(),
            buf_pos: 0,
        })
    }
}

impl<S: BlobStore + ?Sized> Read for ImageFileReader<'_, S> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || self.pos >= self.file_size {
            return Ok(0);
        }
        if self.buf_pos < self.buf.len() {
            let n = out.len().min(self.buf.len() - self.buf_pos);
            out[..n].copy_from_slice(&self.buf[self.buf_pos..self.buf_pos + n]);
            self.buf_pos += n;
            self.pos += n as u64;
            return Ok(n);
        }

        while self.ext_idx < self.extents.len() {
            let ext = &self.extents[self.ext_idx];
            if ext.file_offset.saturating_add(u64::from(ext.len)) <= self.pos {
                self.ext_idx += 1;
            } else {
                break;
            }
        }

        if self.ext_idx >= self.extents.len() {
            let n = (self.file_size - self.pos).min(out.len() as u64) as usize;
            out[..n].fill(0);
            self.pos += n as u64;
            return Ok(n);
        }

        let ext = &self.extents[self.ext_idx];
        if self.pos < ext.file_offset {
            let n = (ext.file_offset - self.pos).min(out.len() as u64) as usize;
            out[..n].fill(0);
            self.pos += n as u64;
            return Ok(n);
        }

        let off_in_ext = self.pos - ext.file_offset;
        let remaining_in_ext = u64::from(ext.len) - off_in_ext;
        let fetch_len = remaining_in_ext.min(ADD_STREAM_CHUNK_BYTES as u64) as usize;
        let data = self
            .store
            .get_range(
                &ext.blob_id,
                u64::from(ext.blob_offset) + off_in_ext,
                fetch_len,
            )
            .map_err(|e| io::Error::other(e.to_string()))?;
        if data.len() != fetch_len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "short blob read for archive extent: expected {fetch_len} bytes, got {}",
                    data.len()
                ),
            ));
        }
        self.buf = data;
        self.buf_pos = 0;
        let n = out.len().min(self.buf.len());
        out[..n].copy_from_slice(&self.buf[..n]);
        self.buf_pos = n;
        self.pos += n as u64;
        Ok(n)
    }
}

enum TarStream<R: Read> {
    Raw(R),
    Gzip(Box<GzDecoder<BoundedStreamReader<R>>>),
}

impl<R: Read> Read for TarStream<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Raw(r) => r.read(buf),
            Self::Gzip(r) => r.read(buf),
        }
    }
}

struct BoundedStreamReader<R> {
    inner: R,
    max_bytes: u64,
    read_bytes: u64,
    limit_exceeded: Arc<AtomicBool>,
}

impl<R: Read> Read for BoundedStreamReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.read_bytes >= self.max_bytes {
            let mut probe = [0u8; 1];
            match self.inner.read(&mut probe)? {
                0 => return Ok(0),
                _ => {
                    self.limit_exceeded.store(true, Ordering::Relaxed);
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "ADD archive decompressed stream exceeded safety limit of {} bytes",
                            self.max_bytes
                        ),
                    ));
                }
            }
        }
        let remaining = self.max_bytes - self.read_bytes;
        let to_read = (buf.len() as u64).min(remaining) as usize;
        let n = self.inner.read(&mut buf[..to_read])?;
        self.read_bytes = self.read_bytes.saturating_add(n as u64);
        Ok(n)
    }
}

enum ExtractedOp {
    Mkdir {
        path: String,
        meta: OverlayNodeMeta,
    },
    PackedFile {
        path: String,
        meta: OverlayNodeMeta,
        size: u64,
        run_index: usize,
    },
    ExtentFile {
        path: String,
        meta: OverlayNodeMeta,
        size: u64,
        extents: Vec<ResolvedExtent>,
    },
    Symlink {
        path: String,
        meta: OverlayNodeMeta,
        target: Vec<u8>,
    },
    Hardlink {
        path: String,
        target: String,
    },
    CharDev {
        path: String,
        meta: OverlayNodeMeta,
        major: u32,
        minor: u32,
    },
    BlockDev {
        path: String,
        meta: OverlayNodeMeta,
        major: u32,
        minor: u32,
    },
    Fifo {
        path: String,
        meta: OverlayNodeMeta,
    },
}

fn normalize_tar_dest_path(
    raw: &[u8],
    dest_root: &str,
    budgets: &AddArchiveBudgets,
    label: &str,
) -> Result<Option<String>, ImageError> {
    if raw.len() > budgets.max_path_bytes {
        return Err(ImageError::InvalidArchive(format!(
            "ADD archive {label} length {} exceeds limit of {} bytes",
            raw.len(),
            budgets.max_path_bytes
        )));
    }
    if raw.contains(&0) {
        return Err(ImageError::InvalidArchive(format!(
            "ADD archive {label} contains NUL byte"
        )));
    }
    let path_str = std::str::from_utf8(raw).map_err(|_| {
        ImageError::InvalidArchive(format!("ADD archive {label} is not valid UTF-8"))
    })?;

    let mut comps: Vec<&str> = Vec::new();
    for comp in path_str.split('/') {
        match comp {
            "" | "." => continue,
            ".." => {
                return Err(ImageError::InvalidArchive(format!(
                    "ADD archive {label} {path_str:?} contains '..' path traversal"
                )));
            }
            other => {
                if other.len() > budgets.max_name_bytes {
                    return Err(ImageError::InvalidArchive(format!(
                        "ADD archive {label} component {other:?} length {} exceeds limit of {} bytes",
                        other.len(),
                        budgets.max_name_bytes
                    )));
                }
                comps.push(other);
            }
        }
    }

    if comps.is_empty() {
        return Ok(None);
    }

    let mut full = if dest_root == "/" {
        String::new()
    } else {
        dest_root.trim_end_matches('/').to_owned()
    };
    for comp in comps {
        full.push('/');
        full.push_str(comp);
    }
    if full.len() > budgets.max_path_bytes {
        return Err(ImageError::InvalidArchive(format!(
            "ADD archive destination path length {} exceeds limit of {} bytes",
            full.len(),
            budgets.max_path_bytes
        )));
    }
    Ok(Some(full))
}

fn is_symlink_in_base(base_reader: Option<&ImageReader>, path: &str) -> Result<bool, ImageError> {
    let Some(base) = base_reader else {
        return Ok(false);
    };
    match base.resolve_path_follow(path, false) {
        Ok(Some(ino)) => Ok(base.getattr(ino)?.kind.is_symlink()),
        Ok(None) | Err(ImageError::NotADirectory(_)) => Ok(false),
        Err(ImageError::SymlinkLoop) => Ok(true),
        Err(err) => Err(err),
    }
}

/// Reject any archive entry path or hardlink target whose strict parent prefix below `dest_root`
/// traverses a symlink (either staged by this `ADD` step/archive or already present in
/// `base_reader`), preventing symlink-traversal escapes outside `dest_root`.
fn check_no_symlink_parent_traversal(
    full_path: &str,
    dest_root: &str,
    staged_symlinks: &HashSet<String>,
    base_reader: Option<&ImageReader>,
    label: &str,
) -> Result<(), ImageError> {
    let dest_prefix = if dest_root == "/" {
        ""
    } else {
        dest_root.trim_end_matches('/')
    };
    let rel = full_path
        .strip_prefix(dest_prefix)
        .and_then(|s| s.strip_prefix('/'))
        .unwrap_or("");
    let mut prefix = dest_prefix.to_owned();
    let mut comps = rel.split('/').peekable();
    while let Some(comp) = comps.next() {
        if comps.peek().is_none() {
            break;
        }
        prefix.push('/');
        prefix.push_str(comp);
        if staged_symlinks.contains(&prefix) {
            return Err(ImageError::InvalidArchive(format!(
                "ADD archive {label} {full_path:?} traverses symlink {prefix:?}"
            )));
        }
        if is_symlink_in_base(base_reader, &prefix)? {
            return Err(ImageError::InvalidArchive(format!(
                "ADD archive {label} {full_path:?} traverses existing symlink {prefix:?}"
            )));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn extract_add_archive<S: BlobStore + ?Sized>(
    store: &S,
    src_reader: &ImageReader,
    base_reader: Option<&ImageReader>,
    archive_ino: ImageInodeId,
    is_gzip: bool,
    dest_root: &str,
    (chown, chmod): CopyOverrides<'_>,
    overlay: &mut ImageOverlay,
    staged_symlinks: &mut HashSet<String>,
    ingest_options: &IngestOptions,
    budgets: &AddArchiveBudgets,
) -> Result<(usize, u64), ImageError> {
    let file_reader = ImageFileReader::new(store, src_reader, archive_ino)?;
    let limit_exceeded = Arc::new(AtomicBool::new(false));
    let stream = if is_gzip {
        let bounded_compressed = BoundedStreamReader {
            inner: file_reader,
            max_bytes: budgets.max_decompressed_bytes,
            read_bytes: 0,
            limit_exceeded: Arc::clone(&limit_exceeded),
        };
        TarStream::Gzip(Box::new(GzDecoder::new(bounded_compressed)))
    } else {
        TarStream::Raw(file_reader)
    };
    let bounded = BoundedStreamReader {
        inner: stream,
        max_bytes: budgets.max_decompressed_bytes,
        read_bytes: 0,
        limit_exceeded: Arc::clone(&limit_exceeded),
    };

    let map_io = |err: io::Error| -> ImageError {
        if limit_exceeded.load(Ordering::Relaxed) {
            ImageError::InvalidArchive(format!(
                "ADD archive decompressed stream exceeded safety limit of {} bytes",
                budgets.max_decompressed_bytes
            ))
        } else {
            ImageError::InvalidArchive(format!("failed to read ADD archive: {err}"))
        }
    };

    let mut packer = ExtentPacker::new(store, ingest_options.blob_cap)?;
    let effective_pack_limit = ingest_options
        .small_file_threshold
        .min(ingest_options.blob_cap.saturating_sub(1));
    let mut ops: Vec<ExtractedOp> = Vec::new();
    let mut entry_count = 0u64;
    let mut extracted_bytes = 0u64;
    let mut direct_blobs = 0usize;
    let mut direct_bytes = 0u64;
    let mut packed_bytes = 0u64;

    let mut archive = Archive::new(bounded);
    for entry_res in archive.entries().map_err(map_io)? {
        let mut entry = entry_res.map_err(map_io)?;
        entry_count = entry_count.saturating_add(1);
        if entry_count > budgets.max_entries {
            return Err(ImageError::InvalidArchive(format!(
                "ADD archive entry count exceeded safety limit of {}",
                budgets.max_entries
            )));
        }

        let entry_type = entry.header().entry_type();
        if matches!(
            entry_type,
            EntryType::XHeader
                | EntryType::XGlobalHeader
                | EntryType::GNULongName
                | EntryType::GNULongLink
        ) {
            continue;
        }

        let raw_path = entry.path_bytes().into_owned();
        let Some(full_dest) = normalize_tar_dest_path(&raw_path, dest_root, budgets, "entry path")?
        else {
            if entry_type == EntryType::Directory {
                continue;
            }
            return Err(ImageError::InvalidArchive(
                "ADD archive contains non-directory entry at root path".into(),
            ));
        };
        check_no_symlink_parent_traversal(
            &full_dest,
            dest_root,
            staged_symlinks,
            base_reader,
            "entry path",
        )?;

        let is_dir = entry_type == EntryType::Directory;
        let header = entry.header();
        let default_mode = if is_dir { 0o755 } else { 0o644 };
        let mut meta = OverlayNodeMeta {
            mode: header.mode().unwrap_or(default_mode) & MODE_PERM_MASK,
            uid: header
                .uid()
                .ok()
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0),
            gid: header
                .gid()
                .ok()
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0),
            mtime_sec: header.mtime().unwrap_or(0).min(i64::MAX as u64) as i64,
            mtime_nsec: 0,
        };
        apply_copy_overrides(&mut meta, is_dir, chown, chmod);

        match entry_type {
            EntryType::Directory => {
                ops.push(ExtractedOp::Mkdir {
                    path: full_dest,
                    meta,
                });
            }
            EntryType::Regular | EntryType::Continuous => {
                let size = entry.size();
                if size > i64::MAX as u64 {
                    return Err(ImageError::InvalidArchive(format!(
                        "ADD archive entry {full_dest:?} size {size} exceeds i64::MAX"
                    )));
                }
                let next_total = extracted_bytes.checked_add(size).ok_or_else(|| {
                    ImageError::InvalidArchive("ADD archive extracted byte count overflow".into())
                })?;
                if next_total > budgets.max_extracted_bytes {
                    return Err(ImageError::InvalidArchive(format!(
                        "ADD archive extracted bytes exceeded safety limit of {}",
                        budgets.max_extracted_bytes
                    )));
                }

                if size == 0 {
                    ops.push(ExtractedOp::ExtentFile {
                        path: full_dest,
                        meta,
                        size: 0,
                        extents: Vec::new(),
                    });
                } else if ingest_options.pack_small_files && size <= effective_pack_limit as u64 {
                    let mut buf = vec![0u8; size as usize];
                    entry.read_exact(&mut buf).map_err(map_io)?;
                    let run_index = packer.push(&buf)?;
                    packed_bytes = packed_bytes.saturating_add(size);
                    ops.push(ExtractedOp::PackedFile {
                        path: full_dest,
                        meta,
                        size,
                        run_index,
                    });
                } else {
                    let mut extents = Vec::new();
                    let mut file_offset = 0u64;
                    let mut remaining = size;
                    let mut chunk = vec![0u8; (ingest_options.blob_cap as u64).min(size) as usize];
                    while remaining > 0 {
                        let want = remaining.min(chunk.len() as u64) as usize;
                        entry.read_exact(&mut chunk[..want]).map_err(map_io)?;
                        let (blob_id, _) = store.put_data(&chunk[..want])?;
                        direct_blobs += 1;
                        direct_bytes = direct_bytes.saturating_add(want as u64);
                        extents.push(ResolvedExtent {
                            file_offset,
                            blob_id,
                            blob_offset: 0,
                            len: want as u32,
                        });
                        file_offset += want as u64;
                        remaining -= want as u64;
                    }
                    ops.push(ExtractedOp::ExtentFile {
                        path: full_dest,
                        meta,
                        size,
                        extents,
                    });
                }
                extracted_bytes = next_total;
            }
            EntryType::Symlink => {
                let raw_link = entry
                    .link_name_bytes()
                    .ok_or_else(|| {
                        ImageError::InvalidArchive(format!(
                            "ADD archive symlink {full_dest:?} missing target"
                        ))
                    })?
                    .into_owned();
                if raw_link.is_empty() {
                    return Err(ImageError::InvalidArchive(format!(
                        "ADD archive symlink {full_dest:?} has empty target"
                    )));
                }
                if raw_link.len() > budgets.max_path_bytes {
                    return Err(ImageError::InvalidArchive(format!(
                        "ADD archive symlink target length {} exceeds limit of {} bytes",
                        raw_link.len(),
                        budgets.max_path_bytes
                    )));
                }
                if raw_link.contains(&0) {
                    return Err(ImageError::InvalidArchive(format!(
                        "ADD archive symlink {full_dest:?} target contains NUL byte"
                    )));
                }
                staged_symlinks.insert(full_dest.clone());
                ops.push(ExtractedOp::Symlink {
                    path: full_dest,
                    meta,
                    target: raw_link,
                });
            }
            EntryType::Link => {
                let raw_link = entry
                    .link_name_bytes()
                    .ok_or_else(|| {
                        ImageError::InvalidArchive(format!(
                            "ADD archive hardlink {full_dest:?} missing target"
                        ))
                    })?
                    .into_owned();
                let Some(full_target) =
                    normalize_tar_dest_path(&raw_link, dest_root, budgets, "hardlink target")?
                else {
                    return Err(ImageError::InvalidArchive(format!(
                        "ADD archive hardlink {full_dest:?} targets root"
                    )));
                };
                check_no_symlink_parent_traversal(
                    &full_target,
                    dest_root,
                    staged_symlinks,
                    base_reader,
                    "hardlink target",
                )?;
                if staged_symlinks.contains(&full_target)
                    || is_symlink_in_base(base_reader, &full_target)?
                {
                    staged_symlinks.insert(full_dest.clone());
                }
                ops.push(ExtractedOp::Hardlink {
                    path: full_dest,
                    target: full_target,
                });
            }
            EntryType::Char => {
                let major = header.device_major().map_err(map_io)?.unwrap_or(0);
                let minor = header.device_minor().map_err(map_io)?.unwrap_or(0);
                ops.push(ExtractedOp::CharDev {
                    path: full_dest,
                    meta,
                    major,
                    minor,
                });
            }
            EntryType::Block => {
                let major = header.device_major().map_err(map_io)?.unwrap_or(0);
                let minor = header.device_minor().map_err(map_io)?.unwrap_or(0);
                ops.push(ExtractedOp::BlockDev {
                    path: full_dest,
                    meta,
                    major,
                    minor,
                });
            }
            EntryType::Fifo => {
                ops.push(ExtractedOp::Fifo {
                    path: full_dest,
                    meta,
                });
            }
            other => {
                return Err(ImageError::InvalidArchive(format!(
                    "unsupported ADD archive entry type {other:?} at {full_dest:?}"
                )));
            }
        }
    }

    let packed_blobs = packer.blobs_written() + usize::from(packer.pending_len() > 0);
    let packed_runs = packer.finish()?;

    for op in ops {
        match op {
            ExtractedOp::Mkdir { path, meta } => {
                overlay.mkdir(&path, meta)?;
            }
            ExtractedOp::PackedFile {
                path,
                meta,
                size,
                run_index,
            } => {
                let mut file_offset = 0u64;
                let extents: Vec<ResolvedExtent> = packed_runs[run_index]
                    .iter()
                    .map(|slice| {
                        let ext = ResolvedExtent {
                            file_offset,
                            blob_id: slice.blob_id,
                            blob_offset: slice.offset,
                            len: slice.len,
                        };
                        file_offset += u64::from(slice.len);
                        ext
                    })
                    .collect();
                overlay.put_file_extents(&path, meta, size, extents)?;
            }
            ExtractedOp::ExtentFile {
                path,
                meta,
                size,
                extents,
            } => {
                overlay.put_file_extents(&path, meta, size, extents)?;
            }
            ExtractedOp::Symlink { path, meta, target } => {
                overlay.symlink_with_meta(&path, meta, target)?;
            }
            ExtractedOp::Hardlink { path, target } => {
                overlay.link(&path, &target)?;
            }
            ExtractedOp::CharDev {
                path,
                meta,
                major,
                minor,
            } => {
                overlay.mknod_char(&path, meta, major, minor)?;
            }
            ExtractedOp::BlockDev {
                path,
                meta,
                major,
                minor,
            } => {
                overlay.mknod_block(&path, meta, major, minor)?;
            }
            ExtractedOp::Fifo { path, meta } => {
                overlay.mknod_fifo(&path, meta)?;
            }
        }
    }

    Ok((
        direct_blobs.saturating_add(packed_blobs),
        direct_bytes.saturating_add(packed_bytes),
    ))
}

struct SingleStepOutput {
    image_id: BlobId,
    reader: ImageReader,
    snapshot_manifest: Option<BlobId>,
    data_blobs_written: usize,
    data_bytes_written: u64,
}

// ---------------------------------------------------------------------------
// Store Routing & Cache Probing Helpers
// ---------------------------------------------------------------------------

/// Internal overlay routing writes to `step_store` (when present) and reads from `step_store`
/// falling back to `shared_store`.
struct ActiveBuildStore<'a, S: BlobStore + ?Sized> {
    step_store: Option<&'a dyn BlobStore>,
    shared_store: &'a S,
}

impl<S: BlobStore + ?Sized> BlobStore for ActiveBuildStore<'_, S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        match self.step_store {
            Some(step) => step.put(id, data),
            None => self.shared_store.put(id, data),
        }
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        if let Some(step) = self.step_store {
            match step.get(id) {
                Ok(bytes) => return Ok(bytes),
                Err(BlobError::NotFound(_)) => {}
                Err(err) => return Err(err),
            }
        }
        self.shared_store.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        if let Some(step) = self.step_store {
            match step.get_range(id, offset, len) {
                Ok(bytes) => return Ok(bytes),
                Err(BlobError::NotFound(_)) => {}
                Err(err) => return Err(err),
            }
        }
        self.shared_store.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        if let Some(step) = self.step_store
            && let Some(meta) = step.head(id)?
        {
            return Ok(Some(meta));
        }
        self.shared_store.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        match self.step_store {
            Some(step) => step.delete(id, expected_version),
            None => self.shared_store.delete(id, expected_version),
        }
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        let Some(step) = self.step_store else {
            return self.shared_store.list(class);
        };
        let mut merged: BTreeMap<BlobId, BlobMeta> = BTreeMap::new();
        for (id, meta) in self.shared_store.list(class)? {
            merged.insert(id, meta);
        }
        for (id, meta) in step.list(class)? {
            merged.insert(id, meta);
        }
        Ok(merged.into_iter().collect())
    }
}

/// Sized adapter allowing any `&S` (`S: BlobStore + ?Sized`) to coerce to `&dyn BlobStore`.
struct SizedStoreAdapter<'a, S: BlobStore + ?Sized>(&'a S);

impl<S: BlobStore + ?Sized> BlobStore for SizedStoreAdapter<'_, S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.0.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.0.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.0.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.0.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.0.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.0.list(class)
    }
}

type BaseCache = HashMap<(String, TargetPlatform, bool), (ResolvedBaseImage, ImageReader)>;

fn probe_warm_cache<S: BlobStore + ?Sized>(
    warm_index: &BuildIndex,
    cache_key: &StepCacheKey,
    store: &S,
    verified_presence: &mut HashSet<BlobId>,
) -> Result<Option<(BlobId, ImageReader)>, ImageError> {
    let Some(cached_id) = warm_index.lookup(cache_key) else {
        return Ok(None);
    };
    Ok(resident_image(store, &cached_id, verified_presence)?.map(|r| (cached_id, r)))
}

/// The image at `id` if it and every data blob it references are present in `store`.
fn resident_image<S: BlobStore + ?Sized>(
    store: &S,
    id: &BlobId,
    verified_presence: &mut HashSet<BlobId>,
) -> Result<Option<ImageReader>, ImageError> {
    if store.head(id)?.is_none() {
        return Ok(None);
    }
    let Ok(reader) = ImageReader::load(store, id) else {
        return Ok(None);
    };
    for &ref_id in reader.refs() {
        if !verified_presence.contains(&ref_id) {
            if store.head(&ref_id)?.is_none() {
                return Ok(None);
            }
            verified_presence.insert(ref_id);
        }
    }
    Ok(Some(reader))
}

/// Drop every `index` entry whose image closure is not fully resident in `store`.
fn retain_resident<S: BlobStore + ?Sized>(
    index: &mut BuildIndex,
    store: &S,
) -> Result<(), ImageError> {
    let mut present = HashSet::new();
    let mut resident = |id: &BlobId| -> Result<bool, ImageError> {
        Ok(resident_image(store, id, &mut present)?.is_some())
    };
    if let Some(id) = index.context_blob_id
        && !resident(&id)?
    {
        index.context_blob_id = None;
    }
    let mut bases = Vec::new();
    for id in std::mem::take(&mut index.base_image_blob_ids) {
        if resident(&id)? {
            bases.push(id);
        }
    }
    index.base_image_blob_ids = bases;
    let mut steps = BTreeMap::new();
    for (key, id) in std::mem::take(&mut index.step_snapshots) {
        if resident(&id)? {
            steps.insert(key, id);
        }
    }
    index.step_snapshots = steps;
    Ok(())
}

/// Every extent of a runner-committed image must lie inside a blob present in `store`.
fn verify_image_extents<S: BlobStore + ?Sized>(
    store: &S,
    reader: &ImageReader,
) -> Result<(), ImageError> {
    let index = reader.index();
    let mut ends: HashMap<BlobId, u64> = index.refs.iter().map(|&id| (id, 0)).collect();
    for ext in &index.extents {
        let end = u64::from(ext.blob_offset) + u64::from(ext.len);
        note_extent_end(&mut ends, index.refs[ext.ref_index as usize], end);
    }
    verify_extent_bounds(store, &ends)
}

/// `step` with its workdir resolved against the stage's base workdir, and a COPY/ADD dest that
/// names an existing directory spelled with a trailing `/`, so the cache key and the execution
/// see the same destination.
fn effective_step(step: &BuildStep, base_workdir: &str, base: Option<&ImageReader>) -> BuildStep {
    let mut step = step.clone();
    step.workdir = resolve_workdir(base_workdir, &step.workdir);
    match &mut step.kind {
        BuildStepKind::Workdir(wd) => *wd = resolve_workdir(base_workdir, wd),
        BuildStepKind::Copy { dest, .. } | BuildStepKind::Add { dest, .. }
            if !dest_names_dir(dest)
                && base.is_some_and(|r| is_dir_at(r, &resolve_workdir(&step.workdir, dest))) =>
        {
            dest.push('/');
        }
        _ => {}
    }
    step
}

enum WorkdirPrefixStatus {
    Missing,
    ExistingDir,
    NotADir,
}

/// Inspect a `WORKDIR` prefix without clobbering existing dangling symlinks:
/// - `Missing` only when no directory entry exists at `prefix` (nofollow);
/// - `ExistingDir` when `prefix` is a directory or a symlink resolving to an existing directory;
/// - `NotADir` when `prefix` is a non-directory, a dangling symlink, a symlink to a non-directory,
///   or a symlink loop.
fn workdir_prefix_status(
    reader: &ImageReader,
    prefix: &str,
) -> Result<WorkdirPrefixStatus, ImageError> {
    let ino = match reader.resolve_path_follow(prefix, false) {
        Ok(Some(ino)) => ino,
        Ok(None) => return Ok(WorkdirPrefixStatus::Missing),
        Err(ImageError::NotADirectory(_) | ImageError::SymlinkLoop) => {
            return Ok(WorkdirPrefixStatus::NotADir);
        }
        Err(err) => return Err(err),
    };
    let kind = reader.getattr(ino)?.kind;
    if kind.is_dir() {
        return Ok(WorkdirPrefixStatus::ExistingDir);
    }
    if kind.is_symlink() {
        return match reader.resolve_path_follow(prefix, true) {
            Ok(Some(target_ino)) if reader.getattr(target_ino)?.kind.is_dir() => {
                Ok(WorkdirPrefixStatus::ExistingDir)
            }
            Ok(_) | Err(ImageError::NotADirectory(_) | ImageError::SymlinkLoop) => {
                Ok(WorkdirPrefixStatus::NotADir)
            }
            Err(err) => Err(err),
        };
    }
    Ok(WorkdirPrefixStatus::NotADir)
}

fn kind_at(reader: &ImageReader, path: &str) -> Option<InodeKind> {
    let ino = reader.resolve_path_follow(path, true).ok().flatten()?;
    reader.getattr(ino).ok().map(|inode| inode.kind)
}

fn is_dir_at(reader: &ImageReader, path: &str) -> bool {
    kind_at(reader, path).is_some_and(InodeKind::is_dir)
}

/// Cap on the Dockerfile, `/etc/passwd` and `/etc/group` reads.
const MAX_CONFIG_FILE_BYTES: u64 = 4 * 1024 * 1024;

fn read_capped<S: BlobStore + ?Sized>(
    reader: &ImageReader,
    store: &S,
    path: &str,
) -> Result<Option<Vec<u8>>, ImageError> {
    let Some(ino) = reader.resolve_path_follow(path, true)? else {
        return Ok(None);
    };
    let size = reader.getattr(ino)?.size;
    if size > MAX_CONFIG_FILE_BYTES {
        return Err(ImageError::BuildPlan(format!(
            "{path} is {size} bytes, over the {MAX_CONFIG_FILE_BYTES} byte limit"
        )));
    }
    Ok(Some(reader.read_file(store, ino)?))
}

// ---------------------------------------------------------------------------
// Config / ENV / Command / Chown / Chmod Helpers
// ---------------------------------------------------------------------------

fn set_env_var(env: &mut Vec<String>, key: &str, value: &str) {
    let prefix = format!("{key}=");
    let mut found = false;
    env.retain_mut(|e| {
        if !e.starts_with(&prefix) {
            return true;
        }
        if found {
            return false;
        }
        found = true;
        *e = format!("{key}={value}");
        true
    });
    if !found {
        env.push(format!("{key}={value}"));
    }
}

/// `ARG` < image `ENV` < stage `ENV`, as in Docker.
fn build_run_env(base_config: &ImageConfig, step: &BuildStep) -> BTreeMap<String, String> {
    let mut map = step.args.clone();
    for item in &base_config.env {
        if let Some((k, v)) = item.split_once('=') {
            map.insert(k.to_owned(), v.to_owned());
        }
    }
    for (k, v) in &step.env {
        map.insert(k.clone(), v.clone());
    }
    map
}

fn command_form_to_argv(cmd: &CommandForm, shell: &[String]) -> Vec<String> {
    match cmd {
        CommandForm::Exec(args) => args.clone(),
        CommandForm::Shell(script) => {
            let mut argv = if shell.is_empty() {
                vec!["/bin/sh".to_owned(), "-c".to_owned()]
            } else {
                shell.to_vec()
            };
            argv.push(script.clone());
            argv
        }
    }
}

/// `--chmod`: octal, or `chmod(1)` symbolic clauses (`u=rwx,g+rX,o-w`, with `s` and `t`).
#[derive(Clone, Debug)]
enum ChmodSpec {
    Octal(u32),
    Symbolic(Vec<(u32, u8, String)>),
}

impl ChmodSpec {
    fn apply(&self, mode: u32, is_dir: bool) -> u32 {
        let clauses = match self {
            Self::Octal(m) => return *m,
            Self::Symbolic(clauses) => clauses,
        };
        clauses
            .iter()
            .fold(mode & MODE_PERM_MASK, |m, (who, op, perms)| {
                let mut bits = 0;
                for p in perms.bytes() {
                    bits |= match p {
                        b'r' => 0o444,
                        b'w' => 0o222,
                        b'x' => 0o111,
                        b'X' if is_dir || m & 0o111 != 0 => 0o111,
                        b's' => 0o6000,
                        b't' => 0o1000,
                        _ => 0,
                    };
                }
                bits &= who;
                match op {
                    b'+' => m | bits,
                    b'-' => m & !bits,
                    _ => (m & !who) | bits,
                }
            })
    }
}

fn parse_chmod_spec(spec: &str) -> Result<ChmodSpec, ImageError> {
    let spec = spec.trim();
    let bad = || ImageError::BuildPlan(format!("unsupported --chmod specification {spec:?}"));
    if !spec.is_empty() && spec.bytes().all(|b| matches!(b, b'0'..=b'7')) {
        let mode = u32::from_str_radix(spec, 8).map_err(|_| bad())?;
        if mode & !MODE_PERM_MASK != 0 {
            return Err(bad());
        }
        return Ok(ChmodSpec::Octal(mode));
    }
    const OPS: [char; 3] = ['+', '-', '='];
    let mut clauses = Vec::new();
    for clause in spec.split(',') {
        let (who_str, mut rest) = clause.split_at(clause.find(OPS).ok_or_else(bad)?);
        let mut who = 0;
        for c in who_str.bytes() {
            who |= match c {
                b'u' => 0o4700,
                b'g' => 0o2070,
                b'o' => 0o1007,
                b'a' => 0o7777,
                _ => return Err(bad()),
            };
        }
        if who == 0 {
            who = 0o7777;
        }
        while let Some(op) = rest.bytes().next() {
            let end = rest[1..].find(OPS).map_or(rest.len(), |i| i + 1);
            let perms = &rest[1..end];
            if !perms.bytes().all(|b| b"rwxXst".contains(&b)) {
                return Err(bad());
            }
            clauses.push((who, op, perms.to_owned()));
            rest = &rest[end..];
        }
    }
    Ok(ChmodSpec::Symbolic(clauses))
}

/// `--chown=user[:group]`: a named user without a group takes its primary GID from
/// `/etc/passwd`; a numeric UID without a group uses the same number as GID.
fn parse_chown_spec<S: BlobStore + ?Sized>(
    spec: &str,
    base_reader: Option<&ImageReader>,
    store: &S,
) -> Result<(Option<u32>, Option<u32>), ImageError> {
    parse_user_group_spec(spec, "--chown", base_reader, store)
}

/// Resolve the active `USER` specification into `(uid, gid)` for directories created by
/// `WORKDIR`, defaulting to `(0, 0)` when no `USER` is set.
fn resolve_workdir_owner<S: BlobStore + ?Sized>(
    user_spec: &str,
    base_reader: Option<&ImageReader>,
    store: &S,
) -> Result<(u32, u32), ImageError> {
    let trimmed = user_spec.trim();
    if trimmed.is_empty() {
        return Ok((0, 0));
    }
    let (uid, gid) = parse_user_group_spec(trimmed, "USER", base_reader, store)?;
    Ok((uid.unwrap_or(0), gid.unwrap_or(0)))
}

fn parse_user_group_spec<S: BlobStore + ?Sized>(
    spec: &str,
    label: &str,
    base_reader: Option<&ImageReader>,
    store: &S,
) -> Result<(Option<u32>, Option<u32>), ImageError> {
    let trimmed = spec.trim();
    let (user_part, group_part) = match trimmed.split_once(':') {
        Some((u, g)) => (u.trim(), Some(g.trim())),
        None => (trimmed, None),
    };
    if user_part.is_empty() && group_part.is_none_or(str::is_empty) {
        return Err(ImageError::BuildPlan(format!(
            "empty {label} specification {spec:?}"
        )));
    }

    let user = if user_part.is_empty() {
        None
    } else {
        Some(resolve_user(user_part, label, base_reader, store)?)
    };
    let gid = match group_part {
        Some(g) if !g.is_empty() => Some(resolve_group(g, label, base_reader, store)?),
        Some(_) => None,
        None => user.map(|(_, gid)| gid),
    };
    Ok((user.map(|(uid, _)| uid), gid))
}

/// `name`'s fields from a colon-separated database (`/etc/passwd`, `/etc/group`) in `reader`.
fn lookup_db<S: BlobStore + ?Sized>(
    reader: Option<&ImageReader>,
    store: &S,
    path: &str,
    name: &str,
) -> Result<Option<Vec<String>>, ImageError> {
    let Some(reader) = reader else {
        return Ok(None);
    };
    let Some(bytes) = read_capped(reader, store, path)? else {
        return Ok(None);
    };
    Ok(String::from_utf8_lossy(&bytes)
        .lines()
        .map(|line| line.split(':').map(str::to_owned).collect::<Vec<_>>())
        .find(|fields| fields[0] == name))
}

fn resolve_user<S: BlobStore + ?Sized>(
    token: &str,
    label: &str,
    base_reader: Option<&ImageReader>,
    store: &S,
) -> Result<(u32, u32), ImageError> {
    if let Ok(id) = token.parse::<u32>() {
        return Ok((id, id));
    }
    if let Some([_, _, uid, gid, ..]) =
        lookup_db(base_reader, store, "/etc/passwd", token)?.as_deref()
        && let (Ok(uid), Ok(gid)) = (uid.parse(), gid.parse())
    {
        return Ok((uid, gid));
    }
    if token == "root" {
        return Ok((0, 0));
    }
    Err(ImageError::BuildPlan(format!(
        "cannot resolve {label} user {token:?}"
    )))
}

fn resolve_group<S: BlobStore + ?Sized>(
    token: &str,
    label: &str,
    base_reader: Option<&ImageReader>,
    store: &S,
) -> Result<u32, ImageError> {
    if let Ok(id) = token.parse::<u32>() {
        return Ok(id);
    }
    if let Some([_, _, gid, ..]) = lookup_db(base_reader, store, "/etc/group", token)?.as_deref()
        && let Ok(gid) = gid.parse()
    {
        return Ok(gid);
    }
    if token == "root" {
        return Ok(0);
    }
    Err(ImageError::BuildPlan(format!(
        "cannot resolve {label} group {token:?}"
    )))
}

fn apply_copy_overrides(
    meta: &mut OverlayNodeMeta,
    is_dir: bool,
    chown: Option<(Option<u32>, Option<u32>)>,
    chmod: Option<&ChmodSpec>,
) {
    if let Some((uid, gid)) = chown {
        if let Some(u) = uid {
            meta.uid = u;
        }
        if let Some(g) = gid {
            meta.gid = g;
        }
    }
    if let Some(spec) = chmod {
        meta.mode = spec.apply(meta.mode, is_dir);
    }
}
