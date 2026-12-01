#![forbid(unsafe_code)]

//! End-to-end integration tests for `rvisor_worker::image_build` (`JobKind::ImageBuild`
//! execution bridge over `rvisor_image::ImageBuildExecutor`).

use std::collections::HashSet;
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, ColdBootSpec, IndexEnvelope, IndexKind,
    LocalDirStore, hash_index,
};
use rvisor_image::{
    BuildIndex, IMAGE_BUILD_SPEC_MAGIC, ImageBuildExecutor, ImageBuildSpec, ImageConfig,
    ImageError, ImageOverlay, ImageReader, IngestOptions, RunStepContext, RunStepOutput,
    StepRunner, ingest_build_context, ingest_dir,
};
use rvisor_protocol::{Attempt, ExitReason, JobId, PlacementEpoch, RECORD_VERSION};
use rvisor_worker::{
    CancellableStepRunner, ImageBuildConfig, ImageBuildError, ImageBuildJobRunner, ImageBuildStats,
    MAX_IMAGE_BUILD_SPEC_BYTES, exit_record_for_build,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-worker-imgbuild-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn dir_entries(dir: &Path) -> Vec<PathBuf> {
    if !dir.exists() {
        return Vec::new();
    }
    fs::read_dir(dir)
        .expect("read_dir")
        .map(|entry| entry.expect("dir entry").path())
        .collect()
}

fn build_base_image(store: &LocalDirStore, root: &Path) -> BlobId {
    let base_dir = root.join("base-rootfs");
    fs::create_dir_all(base_dir.join("etc")).expect("mkdir base etc");
    fs::write(base_dir.join("etc/os-release"), b"NAME=rvisor-test-base\n")
        .expect("write os-release");
    let res = ingest_dir(
        store,
        &base_dir,
        ImageConfig {
            env: vec!["BASE_ENV=from-base".into()],
            ..ImageConfig::default()
        },
        &IngestOptions::default(),
    )
    .expect("ingest base image");
    res.image_id
}

fn test_job_id(seq: u64) -> JobId {
    JobId {
        shard: 1,
        sequence: seq,
    }
}

/// Custom `StepRunner` that reads a copied input file from `base_reader`,
/// checks `workdir` / `env`, and emits a deterministic `ImageOverlay`.
struct RecordingStepRunner {
    invocations: AtomicUsize,
}

impl RecordingStepRunner {
    fn new() -> Self {
        Self {
            invocations: AtomicUsize::new(0),
        }
    }

    fn count(&self) -> usize {
        self.invocations.load(Ordering::SeqCst)
    }
}

impl StepRunner for RecordingStepRunner {
    fn run_step(&self, ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError> {
        self.invocations.fetch_add(1, Ordering::SeqCst);

        let src_ino = ctx
            .base_reader
            .resolve_path("/workspace/input.txt")?
            .ok_or_else(|| ImageError::BuildPlan("missing /workspace/input.txt".into()))?;
        let input_bytes = ctx.base_reader.read_file(ctx.store, src_ino)?;
        let input_str = String::from_utf8_lossy(&input_bytes);
        let mode = ctx.env.get("APP_MODE").map(String::as_str).unwrap_or("");

        let mut overlay = ImageOverlay::new();
        overlay.write_file(
            "/workspace/output.txt",
            format!(
                "built:{input_str}:mode={mode}:workdir={}:cmd={:?}",
                ctx.workdir, ctx.command
            ),
        )?;
        Ok(RunStepOutput::Overlay(overlay))
    }
}

#[test]
fn multistep_build_and_warm_cache_reuse() {
    let tmp = TempDir::new("multistep-cache");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());

    let ctx_dir = tmp.path().join("context");
    fs::create_dir_all(ctx_dir.join("src")).expect("mkdir context");
    let dockerfile = r#"
FROM base:test
WORKDIR /workspace
ENV APP_MODE=release
COPY src/input.txt /workspace/input.txt
RUN generate-output
"#;
    fs::write(ctx_dir.join("Dockerfile"), dockerfile).expect("write Dockerfile");
    fs::write(ctx_dir.join("src/input.txt"), b"hello-rvisor").expect("write input.txt");

    let ctx = ingest_build_context(shared.as_ref(), &ctx_dir, &IngestOptions::default())
        .expect("ingest context");

    let spec1 = ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:test", base_id);
    let (spec1_id, _) = spec1.store(shared.as_ref()).expect("store spec1");

    let step_runner = Arc::new(RecordingStepRunner::new());
    let runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_runner(step_runner.clone());

    let job1 = test_job_id(10);
    let outcome1 = runner
        .execute_job(job1, spec1_id, Arc::new(AtomicBool::new(false)))
        .expect("first build should succeed");

    assert_eq!(outcome1.job_id, job1);
    assert_eq!(
        step_runner.count(),
        1,
        "RUN step must execute on cold build"
    );
    assert_eq!(outcome1.cache_hits, 0);
    assert_eq!(outcome1.cache_misses, 4);
    assert_eq!(outcome1.copied_out_blobs, 0);

    // Verify final RVIM image contains base, copied, and RUN-generated files + ENV/WORKDIR.
    let final_reader =
        ImageReader::load(shared.as_ref(), &outcome1.final_image_id).expect("load final image");
    assert_eq!(final_reader.config().working_dir, "/workspace");
    assert!(
        final_reader
            .config()
            .env
            .iter()
            .any(|e| e == "APP_MODE=release"),
        "expected APP_MODE=release in config env: {:?}",
        final_reader.config().env
    );

    let os_ino = final_reader
        .resolve_path("/etc/os-release")
        .unwrap()
        .expect("base file present");
    assert_eq!(
        final_reader.read_file(shared.as_ref(), os_ino).unwrap(),
        b"NAME=rvisor-test-base\n"
    );

    let copied_ino = final_reader
        .resolve_path("/workspace/input.txt")
        .unwrap()
        .expect("copied file present");
    assert_eq!(
        final_reader.read_file(shared.as_ref(), copied_ino).unwrap(),
        b"hello-rvisor"
    );

    let generated_ino = final_reader
        .resolve_path("/workspace/output.txt")
        .unwrap()
        .expect("RUN-created file present");
    let generated = String::from_utf8(
        final_reader
            .read_file(shared.as_ref(), generated_ino)
            .unwrap(),
    )
    .expect("utf8");
    assert!(
        generated.starts_with("built:hello-rvisor:mode=release:workdir=/workspace:"),
        "unexpected generated content: {generated}"
    );

    // Verify updated BuildIndex is persisted and readable from shared store.
    let build_index = BuildIndex::load(shared.as_ref(), &outcome1.updated_cache_index)
        .expect("load updated BuildIndex");
    assert!(build_index.len() >= 4);

    // Verify ExitRecord helper on success.
    let exit_rec = outcome1.to_exit_record(7, PlacementEpoch(3), Attempt(1), 1_700_000_000_000);
    assert_eq!(exit_rec.record_version, RECORD_VERSION);
    assert_eq!(exit_rec.job_id, job1);
    assert_eq!(exit_rec.reason, ExitReason::Exited);
    assert_eq!(exit_rec.exit_code, 0);

    // Second build reusing `updated_cache_index`: every step hits cache, StepRunner NOT invoked!
    let spec2 = ImageBuildSpec::new(ctx.image_id)
        .with_stage_base_blob("base:test", base_id)
        .with_cache_index(outcome1.updated_cache_index);
    let (spec2_id, _) = spec2.store(shared.as_ref()).expect("store spec2");

    let job2 = test_job_id(11);
    let outcome2 = runner
        .execute_job(job2, spec2_id, Arc::new(AtomicBool::new(false)))
        .expect("second cached build should succeed");

    assert_eq!(outcome2.final_image_id, outcome1.final_image_id);
    assert_eq!(
        step_runner.count(),
        1,
        "StepRunner must NOT be invoked on warm cache hit"
    );
    assert_eq!(outcome2.cache_hits, 4);
    assert_eq!(outcome2.cache_misses, 0);

    assert_eq!(
        runner.stats(),
        ImageBuildStats {
            succeeded: 2,
            failed: 0,
            cancelled: 0,
            total_cache_hits: 4,
            total_cache_misses: 4,
        }
    );
}

/// Multi-stage runner that writes a large dead intermediate artifact in stage 0
/// alongside a small final binary copied into stage 1.
struct MultiStageDeadArtifactRunner {
    fail_on_run: bool,
}

impl StepRunner for MultiStageDeadArtifactRunner {
    fn run_step(&self, _ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError> {
        if self.fail_on_run {
            return Err(ImageError::BuildPlan("simulated RUN failure".into()));
        }
        let mut overlay = ImageOverlay::new();
        // 512 KiB dead intermediate artifact that is NOT copied into the final stage.
        overlay.write_file("/tmp/dead-intermediate.bin", vec![0xABu8; 512 * 1024])?;
        // Small 128-byte final binary copied into the final stage.
        overlay.write_file("/out/app", vec![0x42u8; 128])?;
        Ok(RunStepOutput::Overlay(overlay))
    }
}

#[test]
fn isolated_step_store_copies_only_final_closure_and_cleans_up_on_success_and_failure() {
    let tmp = TempDir::new("isolated-step-store");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let step_root = tmp.path().join("step-stores");
    fs::create_dir_all(&step_root).expect("mkdir step_root");

    let base_id = build_base_image(&shared, tmp.path());

    let ctx_dir = tmp.path().join("context");
    fs::create_dir_all(&ctx_dir).expect("mkdir context");
    let dockerfile = r#"
FROM base:test AS builder
RUN compile-app

FROM scratch
COPY --from=builder /out/app /bin/app
ENTRYPOINT ["/bin/app"]
"#;
    fs::write(ctx_dir.join("Dockerfile"), dockerfile).expect("write Dockerfile");
    let ctx = ingest_build_context(shared.as_ref(), &ctx_dir, &IngestOptions::default())
        .expect("ingest context");

    let spec = ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:test", base_id);
    let (spec_id, _) = spec.store(shared.as_ref()).expect("store spec");

    let blobs_before: HashSet<BlobId> = shared
        .list(None)
        .expect("list before")
        .into_iter()
        .map(|(id, _)| id)
        .collect();

    // 1. Success path: only final image closure copied out, per-build dir deleted on drop.
    let runner_ok = ImageBuildJobRunner::new(
        shared.clone(),
        ImageBuildConfig::default().with_step_store_root(&step_root),
    )
    .with_step_runner(Arc::new(MultiStageDeadArtifactRunner {
        fail_on_run: false,
    }));

    let outcome = runner_ok
        .execute_job(test_job_id(20), spec_id, Arc::new(AtomicBool::new(false)))
        .expect("isolated build should succeed");

    // Only final /bin/app data blob + final ImageIndex copied out (NOT the 512 KiB dead blob).
    assert_eq!(outcome.copied_out_blobs, 2);
    assert!(
        outcome.copied_out_bytes < 64 * 1024,
        "copied_out_bytes ({}) must exclude 512 KiB dead intermediate artifact",
        outcome.copied_out_bytes
    );

    // Shared store gained only: final data blob + final ImageIndex + BuildIndex = 3 blobs.
    let blobs_after: HashSet<BlobId> = shared
        .list(None)
        .expect("list after")
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let added: Vec<BlobId> = blobs_after.difference(&blobs_before).copied().collect();
    assert_eq!(
        added.len(),
        3,
        "expected only final data + final RVIM + BuildIndex in shared store, got {}",
        added.len()
    );

    // Final image is self-contained and readable from shared store.
    let reader =
        ImageReader::load(shared.as_ref(), &outcome.final_image_id).expect("load final image");
    let app_ino = reader
        .resolve_path("/bin/app")
        .unwrap()
        .expect("/bin/app present");
    assert_eq!(
        reader.read_file(shared.as_ref(), app_ino).unwrap(),
        vec![0x42u8; 128]
    );
    assert!(
        dir_entries(&step_root).is_empty(),
        "per-build step store dir must be deleted on success"
    );

    // 2. Failure path: RUN fails, per-build dir is STILL deleted on drop!
    let runner_fail = ImageBuildJobRunner::new(
        shared.clone(),
        ImageBuildConfig::default().with_step_store_root(&step_root),
    )
    .with_step_runner(Arc::new(MultiStageDeadArtifactRunner { fail_on_run: true }));

    let err = runner_fail
        .execute_job(test_job_id(21), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("failing RUN must return error");
    assert!(matches!(err, ImageBuildError::Execution(_)));
    assert_eq!(err.exit_reason(), ExitReason::Failed);
    assert_eq!(runner_fail.stats().failed, 1);
    assert!(
        dir_entries(&step_root).is_empty(),
        "per-build step store dir must be deleted on failure"
    );
}

/// StepRunner that cancels the shared flag during step 1 so step 2 is never executed.
struct CancelAfterFirstRun {
    cancel: Arc<AtomicBool>,
    calls: AtomicUsize,
}

impl StepRunner for CancelAfterFirstRun {
    fn run_step(&self, ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            self.cancel.store(true, Ordering::Release);
            let mut overlay = ImageOverlay::new();
            overlay.write_file("/step1.txt", format!("{:?}", ctx.command))?;
            Ok(RunStepOutput::Overlay(overlay))
        } else {
            panic!("second RUN step must not execute after cancellation");
        }
    }
}

#[test]
fn cancellation_aborts_before_run_step_cleans_step_dir_and_tracks_stats() {
    let tmp = TempDir::new("cancel");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let step_root = tmp.path().join("step-stores");
    fs::create_dir_all(&step_root).expect("mkdir step_root");

    let base_id = build_base_image(&shared, tmp.path());

    let ctx_dir = tmp.path().join("context");
    fs::create_dir_all(&ctx_dir).expect("mkdir context");
    let dockerfile = r#"
FROM base:test
RUN step-one
RUN step-two
"#;
    fs::write(ctx_dir.join("Dockerfile"), dockerfile).expect("write Dockerfile");
    let ctx = ingest_build_context(shared.as_ref(), &ctx_dir, &IngestOptions::default())
        .expect("ingest context");

    let spec = ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:test", base_id);
    let (spec_id, _) = spec.store(shared.as_ref()).expect("store spec");

    // Case A: Mid-build cancellation triggered between RUN step 1 and RUN step 2.
    let cancel_mid = Arc::new(AtomicBool::new(false));
    let step_runner = Arc::new(CancelAfterFirstRun {
        cancel: Arc::clone(&cancel_mid),
        calls: AtomicUsize::new(0),
    });
    let runner = ImageBuildJobRunner::new(
        shared.clone(),
        ImageBuildConfig::default().with_step_store_root(&step_root),
    )
    .with_step_runner(step_runner.clone());

    let job_mid = test_job_id(30);
    let res_mid = runner.execute_job(job_mid, spec_id, Arc::clone(&cancel_mid));
    assert!(matches!(res_mid, Err(ImageBuildError::Cancelled)));
    assert_eq!(
        step_runner.calls.load(Ordering::SeqCst),
        1,
        "only first RUN should have executed before cancellation took effect"
    );
    assert!(
        dir_entries(&step_root).is_empty(),
        "step dir must be cleaned up on cancellation"
    );

    let exit_mid = exit_record_for_build(
        job_mid,
        &res_mid,
        2,
        PlacementEpoch(5),
        Attempt(1),
        1_700_000_000_123,
    );
    assert_eq!(exit_mid.reason, ExitReason::Killed);
    assert_eq!(exit_mid.exit_code, -1);

    // Case B: Pre-set cancellation flag aborts immediately before any step runs.
    let cancel_pre = Arc::new(AtomicBool::new(true));
    let res_pre = runner.execute_job(test_job_id(31), spec_id, cancel_pre);
    assert!(matches!(res_pre, Err(ImageBuildError::Cancelled)));
    assert_eq!(
        step_runner.calls.load(Ordering::SeqCst),
        1,
        "pre-cancelled build must not invoke StepRunner"
    );
    assert!(dir_entries(&step_root).is_empty());

    assert_eq!(
        runner.stats(),
        ImageBuildStats {
            succeeded: 0,
            failed: 0,
            cancelled: 2,
            total_cache_hits: 0,
            total_cache_misses: 0,
        }
    );

    // Case C: Zero timeout aborts with TimedOut -> ExitReason::Killed.
    let timed_runner = ImageBuildJobRunner::new(
        shared.clone(),
        ImageBuildConfig::default()
            .with_step_store_root(&step_root)
            .with_timeout(Duration::ZERO),
    );
    let res_timeout =
        timed_runner.execute_job(test_job_id(32), spec_id, Arc::new(AtomicBool::new(false)));
    assert!(matches!(res_timeout, Err(ImageBuildError::TimedOut { .. })));
    let exit_timeout = exit_record_for_build(
        test_job_id(32),
        &res_timeout,
        2,
        PlacementEpoch(5),
        Attempt(1),
        1_700_000_000_456,
    );
    assert_eq!(exit_timeout.reason, ExitReason::Killed);
    assert_eq!(timed_runner.stats().failed, 1);
    assert!(dir_entries(&step_root).is_empty());
}

#[test]
fn non_rvbs_and_invalid_spec_blobs_fail_closed() {
    let tmp = TempDir::new("invalid-specs");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let step_root = tmp.path().join("step-stores");
    fs::create_dir_all(&step_root).expect("mkdir step_root");

    let runner = ImageBuildJobRunner::new(
        shared.clone(),
        ImageBuildConfig::default().with_step_store_root(&step_root),
    );

    // 1. Data blob (not an IndexEnvelope at all).
    let (data_blob_id, _) = shared.put_data(b"plain-data-blob").expect("put data");
    let err_data = runner
        .execute_job(
            test_job_id(40),
            data_blob_id,
            Arc::new(AtomicBool::new(false)),
        )
        .expect_err("data blob must be rejected");
    assert!(matches!(err_data, ImageBuildError::InvalidSpec(_)));
    assert_eq!(err_data.exit_reason(), ExitReason::Failed);

    // 2. ColdBootSpec (IndexKind::Spec, but NOT RVBS magic).
    let base_id = build_base_image(&shared, tmp.path());
    let cold_boot = ColdBootSpec {
        image: base_id,
        argv: vec!["/bin/true".into()],
        env: Vec::new(),
        tty: false,
        options: Default::default(),
    };
    let (cold_boot_id, _) = shared
        .put_index(&cold_boot.to_envelope().expect("encode cold boot spec"))
        .expect("put cold boot spec");
    let err_cold = runner
        .execute_job(
            test_job_id(41),
            cold_boot_id,
            Arc::new(AtomicBool::new(false)),
        )
        .expect_err("ColdBootSpec must be rejected");
    assert!(matches!(err_cold, ImageBuildError::InvalidSpec(_)));

    // 3. ImageIndex blob (IndexKind::ImageIndex, not IndexKind::Spec).
    let err_img = runner
        .execute_job(test_job_id(42), base_id, Arc::new(AtomicBool::new(false)))
        .expect_err("ImageIndex must be rejected");
    assert!(matches!(err_img, ImageBuildError::InvalidSpec(_)));

    // 4. Missing/nonexistent BlobId.
    let missing_id = hash_index(b"nonexistent-spec-blob");
    let err_missing = runner
        .execute_job(
            test_job_id(43),
            missing_id,
            Arc::new(AtomicBool::new(false)),
        )
        .expect_err("missing blob must be rejected");
    assert!(matches!(err_missing, ImageBuildError::InvalidSpec(_)));

    // 5. Truncated RVBS payload inside IndexKind::Spec.
    let truncated_env =
        IndexEnvelope::new(IndexKind::Spec, Vec::new(), IMAGE_BUILD_SPEC_MAGIC.to_vec());
    let (truncated_id, _) = shared.put_index(&truncated_env).expect("put truncated");
    let err_trunc = runner
        .execute_job(
            test_job_id(44),
            truncated_id,
            Arc::new(AtomicBool::new(false)),
        )
        .expect_err("truncated RVBS must be rejected");
    assert!(matches!(err_trunc, ImageBuildError::InvalidSpec(_)));

    assert!(
        dir_entries(&step_root).is_empty(),
        "invalid specs must never leave behind step store directories"
    );
    assert_eq!(
        runner.stats(),
        ImageBuildStats {
            succeeded: 0,
            failed: 5,
            cancelled: 0,
            total_cache_hits: 0,
            total_cache_misses: 0,
        }
    );
}

#[test]
fn default_runner_allows_metadata_and_copy_only_builds_and_rejects_run() {
    let tmp = TempDir::new("default-reject-run");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());

    // Build 1: metadata + COPY only (no RUN) succeeds with default RejectRunStepRunner.
    let ctx_dir = tmp.path().join("ctx-copy");
    fs::create_dir_all(&ctx_dir).expect("mkdir");
    fs::write(
        ctx_dir.join("Dockerfile"),
        "FROM base:test\nWORKDIR /app\nCOPY hello.txt /app/hello.txt\nENV GREETING=hi\n",
    )
    .expect("write Dockerfile");
    fs::write(ctx_dir.join("hello.txt"), b"copy-only").expect("write hello.txt");

    let ctx =
        ingest_build_context(shared.as_ref(), &ctx_dir, &IngestOptions::default()).expect("ingest");
    let spec = ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:test", base_id);
    let (spec_id, _) = spec.store(shared.as_ref()).expect("store");

    let runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default());
    let outcome = runner
        .execute_job(test_job_id(50), spec_id, Arc::new(AtomicBool::new(false)))
        .expect("COPY/metadata-only build should succeed without StepRunner");
    let reader = ImageReader::load(shared.as_ref(), &outcome.final_image_id).expect("load");
    let ino = reader
        .resolve_path("/app/hello.txt")
        .unwrap()
        .expect("file");
    assert_eq!(
        reader.read_file(shared.as_ref(), ino).unwrap(),
        b"copy-only"
    );

    // Build 2: uncached RUN step fails cleanly when no StepRunner is attached.
    let ctx_run = tmp.path().join("ctx-run");
    fs::create_dir_all(&ctx_run).expect("mkdir");
    fs::write(
        ctx_run.join("Dockerfile"),
        "FROM base:test\nRUN [\"/bin/echo\", \"hi\"]\n",
    )
    .expect("write Dockerfile");
    let ctx2 =
        ingest_build_context(shared.as_ref(), &ctx_run, &IngestOptions::default()).expect("ingest");
    let spec2 = ImageBuildSpec::new(ctx2.image_id).with_stage_base_blob("base:test", base_id);
    let (spec2_id, _) = spec2.store(shared.as_ref()).expect("store");

    let err = runner
        .execute_job(test_job_id(51), spec2_id, Arc::new(AtomicBool::new(false)))
        .expect_err("RUN without StepRunner must fail");
    assert!(matches!(
        err,
        ImageBuildError::Execution(ImageError::BuildPlan(_))
    ));
    assert_eq!(runner.stats().succeeded, 1);
    assert_eq!(runner.stats().failed, 1);
}

/// Wrapper around a [`BlobStore`] that counts `get` / `get_range` calls so tests
/// can prove oversized specs are rejected from `head` before any body read.
struct CountingGetStore<S> {
    inner: S,
    get_calls: AtomicUsize,
}

impl<S> CountingGetStore<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            get_calls: AtomicUsize::new(0),
        }
    }

    fn get_calls(&self) -> usize {
        self.get_calls.load(Ordering::SeqCst)
    }
}

impl<S: BlobStore> BlobStore for CountingGetStore<S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.get_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.get_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

#[test]
fn oversized_spec_blob_rejected_before_read() {
    let tmp = TempDir::new("oversized-spec");
    let raw_store = LocalDirStore::open(tmp.path().join("shared")).expect("open shared");
    let shared = Arc::new(CountingGetStore::new(raw_store));
    let step_root = tmp.path().join("step-stores");
    fs::create_dir_all(&step_root).expect("mkdir step_root");

    // Store an index blob strictly larger than MAX_IMAGE_BUILD_SPEC_BYTES.
    let mut payload = Vec::with_capacity(MAX_IMAGE_BUILD_SPEC_BYTES as usize + 64);
    payload.extend_from_slice(&IMAGE_BUILD_SPEC_MAGIC);
    payload.resize(MAX_IMAGE_BUILD_SPEC_BYTES as usize + 1, b'A');
    let oversized_env = IndexEnvelope::new(IndexKind::Spec, Vec::new(), payload);
    let (oversized_id, meta) = shared
        .put_index(&oversized_env)
        .expect("put oversized spec blob");
    assert!(
        meta.size > MAX_IMAGE_BUILD_SPEC_BYTES,
        "encoded envelope size {} must exceed cap {}",
        meta.size,
        MAX_IMAGE_BUILD_SPEC_BYTES
    );

    let runner = ImageBuildJobRunner::new(
        shared.clone(),
        ImageBuildConfig::default().with_step_store_root(&step_root),
    );
    let err = runner
        .execute_job(
            test_job_id(60),
            oversized_id,
            Arc::new(AtomicBool::new(false)),
        )
        .expect_err("oversized spec blob must be rejected");

    assert!(matches!(err, ImageBuildError::InvalidSpec(_)));
    assert_eq!(err.exit_reason(), ExitReason::Failed);
    assert_eq!(
        shared.get_calls(),
        0,
        "oversized spec blob must be rejected via head() before reading body"
    );
    assert_eq!(runner.stats().failed, 1);
    assert!(dir_entries(&step_root).is_empty());
}

/// StepRunner that returns an error whose message mimics cancellation without
/// the external cancel flag being set.
struct SpoofedCancelErrorRunner;

impl StepRunner for SpoofedCancelErrorRunner {
    fn run_step(&self, _ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError> {
        Err(ImageError::BuildPlan("image build cancelled".into()))
    }
}

#[test]
fn spoofed_cancellation_error_maps_to_execution_not_cancelled() {
    let tmp = TempDir::new("spoofed-cancel");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());

    let ctx_dir = tmp.path().join("context");
    fs::create_dir_all(&ctx_dir).expect("mkdir context");
    fs::write(ctx_dir.join("Dockerfile"), "FROM base:test\nRUN spoof\n").expect("write Dockerfile");
    let ctx = ingest_build_context(shared.as_ref(), &ctx_dir, &IngestOptions::default())
        .expect("ingest context");
    let spec = ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:test", base_id);
    let (spec_id, _) = spec.store(shared.as_ref()).expect("store spec");

    let runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_runner(Arc::new(SpoofedCancelErrorRunner));

    let err = runner
        .execute_job(test_job_id(61), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("spoofed cancellation error must fail");

    assert!(
        matches!(err, ImageBuildError::Execution(ImageError::BuildPlan(_))),
        "expected ImageBuildError::Execution, got {err:?}"
    );
    assert_eq!(err.exit_reason(), ExitReason::Failed);
    assert_eq!(runner.stats().failed, 1);
    assert_eq!(runner.stats().cancelled, 0);
}

/// StepRunner that panics unconditionally to verify RAII cleanup on unwind.
struct PanickingStepRunner;

impl StepRunner for PanickingStepRunner {
    fn run_step(&self, _ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError> {
        panic!("simulated step runner panic");
    }
}

#[test]
fn panic_inside_step_runner_cleans_up_isolated_step_store() {
    let tmp = TempDir::new("panic-cleanup");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let step_root = tmp.path().join("step-stores");
    fs::create_dir_all(&step_root).expect("mkdir step_root");
    let base_id = build_base_image(&shared, tmp.path());

    let ctx_dir = tmp.path().join("context");
    fs::create_dir_all(&ctx_dir).expect("mkdir context");
    fs::write(ctx_dir.join("Dockerfile"), "FROM base:test\nRUN boom\n").expect("write Dockerfile");
    let ctx = ingest_build_context(shared.as_ref(), &ctx_dir, &IngestOptions::default())
        .expect("ingest context");
    let spec = ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:test", base_id);
    let (spec_id, _) = spec.store(shared.as_ref()).expect("store spec");

    let runner = ImageBuildJobRunner::new(
        shared.clone(),
        ImageBuildConfig::default().with_step_store_root(&step_root),
    )
    .with_step_runner(Arc::new(PanickingStepRunner));

    let unwind = catch_unwind(AssertUnwindSafe(|| {
        let _ = runner.execute_job(test_job_id(62), spec_id, Arc::new(AtomicBool::new(false)));
    }));
    assert!(unwind.is_err(), "panic must propagate out of execute_job");
    assert!(
        dir_entries(&step_root).is_empty(),
        "isolated step store directory must be removed during panic unwind"
    );
}

/// StepRunner that sleeps on the first RUN step so a mid-build deadline expires
/// before the second RUN step executes.
struct SlowFirstStepRunner {
    sleep_duration: Duration,
    calls: AtomicUsize,
}

impl StepRunner for SlowFirstStepRunner {
    fn run_step(&self, _ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            std::thread::sleep(self.sleep_duration);
            let mut overlay = ImageOverlay::new();
            overlay.write_file("/slow-step1.txt", b"done")?;
            Ok(RunStepOutput::Overlay(overlay))
        } else {
            panic!("second RUN step must not execute after deadline expiry");
        }
    }
}

#[test]
fn mid_build_deadline_expiry_sets_aborted_by_timeout() {
    let tmp = TempDir::new("mid-build-timeout");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let step_root = tmp.path().join("step-stores");
    fs::create_dir_all(&step_root).expect("mkdir step_root");
    let base_id = build_base_image(&shared, tmp.path());

    let ctx_dir = tmp.path().join("context");
    fs::create_dir_all(&ctx_dir).expect("mkdir context");
    let dockerfile = "FROM base:test\nRUN slow-step-one\nRUN step-two\n";
    fs::write(ctx_dir.join("Dockerfile"), dockerfile).expect("write Dockerfile");
    let ctx = ingest_build_context(shared.as_ref(), &ctx_dir, &IngestOptions::default())
        .expect("ingest context");
    let spec = ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:test", base_id);
    let (spec_id, _) = spec.store(shared.as_ref()).expect("store spec");

    // 1. Direct CancellableStepRunner test: step 1 sleeps past the deadline,
    //    step 2 aborts and sets `was_aborted_by_timeout() == true`.
    let inner = Arc::new(SlowFirstStepRunner {
        sleep_duration: Duration::from_millis(60),
        calls: AtomicUsize::new(0),
    });
    let cancellable = CancellableStepRunner::new(inner.clone(), Arc::new(AtomicBool::new(false)))
        .with_deadline(Instant::now() + Duration::from_millis(20));

    let exec_err = ImageBuildExecutor::new(shared.as_ref())
        .with_step_runner(&cancellable)
        .execute_spec(&spec)
        .expect_err("mid-build deadline expiry must fail executor");
    assert!(matches!(exec_err, ImageError::BuildPlan(_)));
    assert!(
        cancellable.was_aborted_by_timeout(),
        "CancellableStepRunner must record timeout abort reason"
    );
    assert!(!cancellable.was_aborted_by_cancel());
    assert_eq!(inner.calls.load(Ordering::SeqCst), 1);

    // 2. End-to-end through ImageBuildJobRunner with mid-build timeout.
    let inner_e2e = Arc::new(SlowFirstStepRunner {
        sleep_duration: Duration::from_millis(60),
        calls: AtomicUsize::new(0),
    });
    let runner = ImageBuildJobRunner::new(
        shared.clone(),
        ImageBuildConfig::default()
            .with_step_store_root(&step_root)
            .with_timeout(Duration::from_millis(20)),
    )
    .with_step_runner(inner_e2e.clone());

    let err = runner
        .execute_job(test_job_id(63), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("mid-build timeout must return TimedOut");
    assert!(matches!(err, ImageBuildError::TimedOut { .. }));
    assert_eq!(err.exit_reason(), ExitReason::Killed);
    assert_eq!(inner_e2e.calls.load(Ordering::SeqCst), 1);
    assert_eq!(runner.stats().failed, 1);
    assert_eq!(runner.stats().cancelled, 0);
    assert!(dir_entries(&step_root).is_empty());

    // 3. Duration::MAX timeout must not panic on Instant addition.
    let max_timeout_runner = ImageBuildJobRunner::new(
        shared.clone(),
        ImageBuildConfig::default().with_timeout(Duration::MAX),
    );
    let _ =
        max_timeout_runner.execute_job(test_job_id(64), spec_id, Arc::new(AtomicBool::new(false)));
}
