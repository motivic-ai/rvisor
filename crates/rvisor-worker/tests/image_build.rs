#![forbid(unsafe_code)]

//! End-to-end integration tests for `rvisor_worker::image_build` (`JobKind::ImageBuild`
//! execution bridge over `rvisor_image::ImageBuildExecutor`).

use std::collections::HashSet;
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, ColdBootSpec, IndexEnvelope, IndexKind,
    LocalDirStore, hash_index, hex_encode,
};
use rvisor_image::{
    BuildIndex, IMAGE_BUILD_SPEC_MAGIC, ImageBuildExecutor, ImageBuildReceipt, ImageBuildSpec,
    ImageConfig, ImageError, ImageOverlay, ImageReader, IngestOptions, RunStepContext,
    RunStepOutput, StepRunner, apply_overlay_to_image, ingest_build_context, ingest_dir,
};
use rvisor_protocol::{Attempt, ExitReason, JobId, PlacementEpoch, RECORD_VERSION};
use rvisor_worker::{
    CancellableStepRunner, ImageBuildConfig, ImageBuildError, ImageBuildJobRunner, ImageBuildStats,
    MAX_IMAGE_BUILD_SPEC_BYTES, StepNetwork, StepSandbox, StepSandboxError, StepSandboxExit,
    StepSandboxRequest, WardenStepSandbox, exit_record_for_build,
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

    // Shared store gained only: final data blob + final ImageIndex + BuildIndex + ImageBuildReceipt = 4 blobs.
    let blobs_after: HashSet<BlobId> = shared
        .list(None)
        .expect("list after")
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let added: Vec<BlobId> = blobs_after.difference(&blobs_before).copied().collect();
    assert_eq!(
        added.len(),
        4,
        "expected only final data + final RVIM + BuildIndex + ImageBuildReceipt in shared store, got {}",
        added.len()
    );
    assert!(added.contains(&outcome.receipt_id));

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

#[derive(Clone, Debug, Eq, PartialEq)]
struct RecordedSandboxRequest {
    image: BlobId,
    export_blob_dir: Option<PathBuf>,
    argv: Vec<String>,
    env: Vec<String>,
    cwd: String,
    network: StepNetwork,
}

type SandboxHandler = Box<
    dyn Fn(&StepSandboxRequest<'_>, &dyn BlobStore) -> Result<StepSandboxExit, StepSandboxError>
        + Send
        + Sync,
>;

struct FakeStepSandbox {
    store: Arc<dyn BlobStore>,
    requests: Mutex<Vec<RecordedSandboxRequest>>,
    handler: SandboxHandler,
}

impl FakeStepSandbox {
    fn new(store: Arc<dyn BlobStore>, handler: SandboxHandler) -> Self {
        Self {
            store,
            requests: Mutex::new(Vec::new()),
            handler,
        }
    }

    fn requests(&self) -> Vec<RecordedSandboxRequest> {
        self.requests.lock().expect("lock requests").clone()
    }

    fn clear_requests(&self) {
        self.requests.lock().expect("lock requests").clear();
    }
}

impl StepSandbox for FakeStepSandbox {
    fn run(&self, request: &StepSandboxRequest<'_>) -> Result<StepSandboxExit, StepSandboxError> {
        self.requests
            .lock()
            .expect("lock requests")
            .push(RecordedSandboxRequest {
                image: request.image,
                export_blob_dir: request.export_blob_dir.map(Path::to_path_buf),
                argv: request.argv.clone(),
                env: request.env.clone(),
                cwd: request.cwd.to_owned(),
                network: request.network,
            });
        (self.handler)(request, self.store.as_ref())
    }
}

struct LayeredBlobStore<'a> {
    upper: LocalDirStore,
    lower: &'a dyn BlobStore,
}

impl BlobStore for LayeredBlobStore<'_> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.upper.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        match self.upper.get(id) {
            Ok(bytes) => Ok(bytes),
            Err(BlobError::NotFound(_)) => self.lower.get(id),
            Err(err) => Err(err),
        }
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        match self.upper.get_range(id, offset, len) {
            Ok(bytes) => Ok(bytes),
            Err(BlobError::NotFound(_)) => self.lower.get_range(id, offset, len),
            Err(err) => Err(err),
        }
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        match self.upper.head(id)? {
            Some(meta) => Ok(Some(meta)),
            None => self.lower.head(id),
        }
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.upper.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        let mut out = self.upper.list(class)?;
        let seen: HashSet<BlobId> = out.iter().map(|(id, _)| *id).collect();
        for (id, meta) in self.lower.list(class)? {
            if !seen.contains(&id) {
                out.push((id, meta));
            }
        }
        Ok(out)
    }
}

fn commit_sandbox_overlay(
    store: &dyn BlobStore,
    base_image: BlobId,
    overlay: &ImageOverlay,
) -> Result<BlobId, StepSandboxError> {
    let base_reader = ImageReader::load(store, &base_image)
        .map_err(|e| StepSandboxError::Failed(e.to_string()))?;
    let committed = apply_overlay_to_image(
        store,
        Some(&base_reader),
        overlay,
        &IngestOptions::default(),
    )
    .map_err(|e| StepSandboxError::Failed(e.to_string()))?;
    Ok(committed.image_id)
}

fn wait_until_deadline(deadline: Instant, max_wait: Duration) {
    let target = deadline.min(Instant::now() + max_wait);
    while let Some(rem) = target.checked_duration_since(Instant::now()) {
        std::thread::sleep(rem);
    }
    assert!(
        Instant::now() >= deadline,
        "bounded wait did not reach deadline"
    );
}

fn build_index_ids_in_store(store: &LocalDirStore) -> HashSet<BlobId> {
    store
        .list(Some(BlobClass::Index))
        .expect("list index blobs")
        .into_iter()
        .filter_map(|(id, _)| {
            let env = store.get_index(&id).ok()?;
            (env.kind == IndexKind::BuildIndex).then_some(id)
        })
        .collect()
}

fn make_spec_for_dockerfile(
    store: &LocalDirStore,
    ctx_dir: &Path,
    dockerfile: &str,
    base_id: BlobId,
) -> BlobId {
    fs::create_dir_all(ctx_dir).expect("mkdir context");
    fs::write(ctx_dir.join("Dockerfile"), dockerfile).expect("write Dockerfile");
    let ctx =
        ingest_build_context(store, ctx_dir, &IngestOptions::default()).expect("ingest context");
    let spec = ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:test", base_id);
    let (spec_id, _) = spec.store(store).expect("store spec");
    spec_id
}

#[test]
fn step_sandbox_request_mapping_shell_exec_workdir_env_and_root_users() {
    let tmp = TempDir::new("sandbox-req-map");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());

    let ctx_dir = tmp.path().join("context");
    fs::create_dir_all(&ctx_dir).expect("mkdir context");
    let dockerfile = r#"
FROM base:test
ARG BUILD_VER=default
ARG ONLY_ARG=from-arg
ENV APP=1
ENV APP0=2
ENV APP_ENV=prod
WORKDIR /work/sub
USER root:0
RUN echo shell-default
SHELL ["/bin/bash", "-euo", "pipefail", "-c"]
USER 0:root
RUN echo custom-shell
USER 0
RUN ["/usr/bin/env", "--flag", "arg1"]
"#;
    fs::write(ctx_dir.join("Dockerfile"), dockerfile).expect("write Dockerfile");
    let ctx = ingest_build_context(shared.as_ref(), &ctx_dir, &IngestOptions::default())
        .expect("ingest context");
    let spec = ImageBuildSpec::new(ctx.image_id)
        .with_stage_base_blob("base:test", base_id)
        .with_build_arg("BUILD_VER", "42");
    let (spec_id, _) = spec.store(shared.as_ref()).expect("store spec");

    let step_count = Arc::new(AtomicUsize::new(0));
    let step_count_cb = Arc::clone(&step_count);
    let sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(move |req, store| {
            let mut ov = ImageOverlay::new();
            let idx = step_count_cb.fetch_add(1, Ordering::SeqCst);
            ov.write_file(format!("/work/sub/step-{idx}.txt"), req.argv.join(" "))
                .map_err(|e| StepSandboxError::Failed(e.to_string()))?;
            let img = commit_sandbox_overlay(store, req.image, &ov)?;
            Ok(StepSandboxExit {
                status: 0,
                image: Some(img),
                output_tail: String::new(),
            })
        }),
    ));

    let runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(sandbox.clone());
    let outcome = runner
        .execute_job(test_job_id(100), spec_id, Arc::new(AtomicBool::new(false)))
        .expect("build with StepSandbox should succeed");

    let reqs = sandbox.requests();
    assert_eq!(reqs.len(), 3);

    assert!(reqs[0].export_blob_dir.is_none());
    assert!(ImageReader::load(shared.as_ref(), &reqs[0].image).is_ok());
    assert_eq!(reqs[0].network, StepNetwork::Default);
    assert_eq!(reqs[0].argv, vec!["/bin/sh", "-c", "echo shell-default"]);
    assert_eq!(reqs[0].cwd, "/work/sub");
    let env_keys: Vec<&str> = reqs[0]
        .env
        .iter()
        .map(|entry| entry.split_once('=').expect("KEY=VALUE").0)
        .collect();
    let mut sorted_keys = env_keys.clone();
    sorted_keys.sort();
    assert_eq!(env_keys, sorted_keys, "env must be sorted by key");
    assert!(reqs[0].env.contains(&"APP=1".to_owned()));
    assert!(reqs[0].env.contains(&"APP0=2".to_owned()));
    assert!(reqs[0].env.contains(&"APP_ENV=prod".to_owned()));
    assert!(reqs[0].env.contains(&"BASE_ENV=from-base".to_owned()));
    assert!(reqs[0].env.contains(&"BUILD_VER=42".to_owned()));
    assert!(reqs[0].env.contains(&"ONLY_ARG=from-arg".to_owned()));

    assert_eq!(
        reqs[1].argv,
        vec!["/bin/bash", "-euo", "pipefail", "-c", "echo custom-shell"]
    );
    assert_eq!(reqs[1].cwd, "/work/sub");

    assert_eq!(reqs[2].argv, vec!["/usr/bin/env", "--flag", "arg1"]);
    assert_eq!(reqs[2].cwd, "/work/sub");

    let final_reader =
        ImageReader::load(shared.as_ref(), &outcome.final_image_id).expect("load final");
    for idx in 0..3 {
        assert!(
            final_reader
                .resolve_path(&format!("/work/sub/step-{idx}.txt"))
                .unwrap()
                .is_some(),
            "step {idx} artifact missing from final image"
        );
    }
}

#[test]
fn step_sandbox_isolated_step_store_export_blob_dir() {
    let tmp = TempDir::new("sandbox-export-dir");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let step_root = tmp.path().join("step-stores");
    fs::create_dir_all(&step_root).expect("mkdir step_root");
    let base_id = build_base_image(&shared, tmp.path());

    let ctx_dir = tmp.path().join("context");
    fs::create_dir_all(ctx_dir.join("src")).expect("mkdir context");
    fs::write(
        ctx_dir.join("Dockerfile"),
        "FROM base:test\nCOPY src/input.txt /app/input.txt\nRUN use-copied-file\n",
    )
    .expect("write Dockerfile");
    fs::write(ctx_dir.join("src/input.txt"), b"from-copy-step").expect("write input.txt");

    let ctx = ingest_build_context(shared.as_ref(), &ctx_dir, &IngestOptions::default())
        .expect("ingest context");
    let spec = ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:test", base_id);
    let (spec_id, _) = spec.store(shared.as_ref()).expect("store spec");

    let step_root_cb = step_root.clone();
    let sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(move |req, shared_store| {
            let export_dir = req
                .export_blob_dir
                .expect("export_blob_dir must be Some when step_store_root is set");
            assert!(
                export_dir.is_dir(),
                "export_blob_dir must exist during sandbox call: {}",
                export_dir.display()
            );
            assert!(
                export_dir.starts_with(&step_root_cb),
                "export_blob_dir {} must live under step_store_root {}",
                export_dir.display(),
                step_root_cb.display()
            );
            assert!(
                shared_store
                    .head(&req.image)
                    .expect("head shared store")
                    .is_none(),
                "COPY step image must exist only in isolated step store"
            );

            let step_store = LocalDirStore::open(export_dir)
                .map_err(|e| StepSandboxError::Failed(e.to_string()))?;
            assert!(
                step_store
                    .head(&req.image)
                    .expect("head step store")
                    .is_some(),
                "COPY step image must be readable from export_blob_dir"
            );

            let layered = LayeredBlobStore {
                upper: step_store,
                lower: shared_store,
            };
            let reader = ImageReader::load(&layered, &req.image)
                .map_err(|e| StepSandboxError::Failed(e.to_string()))?;
            let os_ino = reader
                .resolve_path("/etc/os-release")
                .map_err(|e| StepSandboxError::Failed(e.to_string()))?
                .expect("/etc/os-release present in base image");
            let os_bytes = reader
                .read_file(&layered, os_ino)
                .map_err(|e| StepSandboxError::Failed(e.to_string()))?;
            assert_eq!(os_bytes, b"NAME=rvisor-test-base\n");

            let copy_ino = reader
                .resolve_path("/app/input.txt")
                .map_err(|e| StepSandboxError::Failed(e.to_string()))?
                .expect("/app/input.txt present from COPY step");
            let copy_bytes = reader
                .read_file(&layered, copy_ino)
                .map_err(|e| StepSandboxError::Failed(e.to_string()))?;
            assert_eq!(copy_bytes, b"from-copy-step");

            let mut ov = ImageOverlay::new();
            ov.write_file("/app/output.txt", b"processed:from-copy-step")
                .map_err(|e| StepSandboxError::Failed(e.to_string()))?;
            let img = commit_sandbox_overlay(&layered, req.image, &ov)?;
            Ok(StepSandboxExit {
                status: 0,
                image: Some(img),
                output_tail: String::new(),
            })
        }),
    ));

    let runner = ImageBuildJobRunner::new(
        shared.clone(),
        ImageBuildConfig::default().with_step_store_root(&step_root),
    )
    .with_step_sandbox(sandbox.clone());

    let outcome = runner
        .execute_job(test_job_id(105), spec_id, Arc::new(AtomicBool::new(false)))
        .expect("isolated build with StepSandbox should succeed");

    let reqs = sandbox.requests();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].export_blob_dir.is_some());
    assert!(
        dir_entries(&step_root).is_empty(),
        "per-build step store directory must be cleaned up after build"
    );

    let final_reader =
        ImageReader::load(shared.as_ref(), &outcome.final_image_id).expect("load final image");
    let out_ino = final_reader
        .resolve_path("/app/output.txt")
        .unwrap()
        .expect("/app/output.txt present");
    assert_eq!(
        final_reader.read_file(shared.as_ref(), out_ino).unwrap(),
        b"processed:from-copy-step"
    );
}

#[test]
fn step_sandbox_refuses_unsupported_run_features_without_calling_sandbox() {
    let tmp = TempDir::new("sandbox-refusals");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());

    let sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|req, store| {
            let img = commit_sandbox_overlay(store, req.image, &ImageOverlay::new())?;
            Ok(StepSandboxExit {
                status: 0,
                image: Some(img),
                output_tail: String::new(),
            })
        }),
    ));
    let runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(sandbox.clone());

    let cases: &[(&str, &str, &str)] = &[
        (
            "mount",
            "FROM base:test\nRUN --mount=type=cache,target=/var/cache echo hi\n",
            "--mount",
        ),
        (
            "network-host",
            "FROM base:test\nRUN --network=host echo hi\n",
            "--network=host",
        ),
        (
            "network-HOST",
            "FROM base:test\nRUN --network=HOST echo hi\n",
            "--network=HOST",
        ),
        (
            "network-bridge",
            "FROM base:test\nRUN --network=bridge echo hi\n",
            "--network=bridge",
        ),
        (
            "security-insecure",
            "FROM base:test\nRUN --security=insecure echo hi\n",
            "--security=insecure",
        ),
        (
            "security-INSECURE",
            "FROM base:test\nRUN --security=INSECURE echo hi\n",
            "--security=INSECURE",
        ),
        (
            "security-privileged",
            "FROM base:test\nRUN --security=privileged echo hi\n",
            "--security=privileged",
        ),
        (
            "heredoc",
            "FROM base:test\nRUN <<EOF\necho hi\nEOF\n",
            "heredoc",
        ),
        (
            "user-uid",
            "FROM base:test\nUSER 1000\nRUN echo hi\n",
            "1000",
        ),
        (
            "user-name",
            "FROM base:test\nUSER nobody\nRUN echo hi\n",
            "nobody",
        ),
        (
            "user-root-nonroot-group",
            "FROM base:test\nUSER root:1000\nRUN echo hi\n",
            "root:1000",
        ),
        (
            "user-nonroot-root-group",
            "FROM base:test\nUSER 1000:0\nRUN echo hi\n",
            "1000:0",
        ),
        (
            "user-trailing-colon",
            "FROM base:test\nUSER root:\nRUN echo hi\n",
            "root:",
        ),
        ("empty-exec", "FROM base:test\nRUN []\n", "empty exec-form"),
    ];

    for (i, (label, df, expected_substr)) in cases.iter().enumerate() {
        let spec_id = make_spec_for_dockerfile(&shared, &tmp.path().join(label), df, base_id);
        let err = runner
            .execute_job(
                test_job_id(110 + i as u64),
                spec_id,
                Arc::new(AtomicBool::new(false)),
            )
            .expect_err(&format!("case {label} must be refused"));
        let msg = match err {
            ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
            other => panic!("case {label}: expected Execution(BuildPlan), got {other:?}"),
        };
        assert!(
            msg.contains("stage 0") && msg.contains("step "),
            "case {label}: error must name stage and step: {msg}"
        );
        assert!(
            msg.contains(expected_substr),
            "case {label}: expected {expected_substr:?} in {msg:?}"
        );
    }

    assert!(
        sandbox.requests().is_empty(),
        "sandbox must never be invoked for refused RUN steps"
    );
    assert_eq!(runner.stats().failed, cases.len() as u64);
    assert_eq!(runner.stats().succeeded, 0);

    // Allowed flags: absent, `--network=default`, `--network=none`, `--security=sandbox`.
    let ok_spec = make_spec_for_dockerfile(
        &shared,
        &tmp.path().join("allowed"),
        concat!(
            "FROM base:test\n",
            "USER root:root\n",
            "RUN echo absent-net\n",
            "RUN --network=default echo default-net\n",
            "RUN --network=none --security=sandbox echo none-net\n",
        ),
        base_id,
    );
    runner
        .execute_job(test_job_id(150), ok_spec, Arc::new(AtomicBool::new(false)))
        .expect("allowed flags and root user must succeed");
    let reqs = sandbox.requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[0].network, StepNetwork::Default);
    assert_eq!(reqs[1].network, StepNetwork::Default);
    assert_eq!(reqs[2].network, StepNetwork::None);
}

#[test]
fn step_sandbox_refuses_invalid_env_entries_without_calling_sandbox() {
    let tmp = TempDir::new("sandbox-invalid-env");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());

    let empty_key_base_dir = tmp.path().join("empty-key-base");
    fs::create_dir_all(&empty_key_base_dir).expect("mkdir empty-key-base");
    let empty_key_base_id = ingest_dir(
        shared.as_ref(),
        &empty_key_base_dir,
        ImageConfig {
            env: vec!["=from-base".into()],
            ..ImageConfig::default()
        },
        &IngestOptions::default(),
    )
    .expect("ingest empty-key base")
    .image_id;

    let sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|_, _| panic!("sandbox must not be called for invalid env")),
    ));
    let runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(sandbox.clone());

    let cases: &[(&str, BlobId, &str, &str)] = &[
        (
            "eq-in-key",
            base_id,
            "FROM base:test\nENV A=real\nENV \"A=B\"=evil\nRUN echo hi\n",
            "\"A=B\"",
        ),
        (
            "nul-in-key",
            base_id,
            "FROM base:test\nENV \"BAD\0KEY\"=val\nRUN echo hi\n",
            "\"BAD\\0KEY\"",
        ),
        (
            "nul-in-val",
            base_id,
            "FROM base:test\nENV BAD_VAL=\"foo\0bar\"\nRUN echo hi\n",
            "\"BAD_VAL\"",
        ),
        (
            "empty-key",
            empty_key_base_id,
            "FROM base:test\nRUN echo hi\n",
            "\"\"",
        ),
    ];

    for (i, (label, stage_base, df, expected_key)) in cases.iter().enumerate() {
        let spec_id = make_spec_for_dockerfile(&shared, &tmp.path().join(label), df, *stage_base);
        let err = runner
            .execute_job(
                test_job_id(160 + i as u64),
                spec_id,
                Arc::new(AtomicBool::new(false)),
            )
            .expect_err(&format!("case {label} must be refused"));
        let msg = match err {
            ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
            other => panic!("case {label}: expected Execution(BuildPlan), got {other:?}"),
        };
        assert!(
            msg.contains("stage 0") && msg.contains("step "),
            "case {label}: error must name stage and step: {msg}"
        );
        assert!(
            msg.contains(expected_key),
            "case {label}: error must name offending key {expected_key}: {msg}"
        );
    }

    assert!(sandbox.requests().is_empty());
    assert_eq!(runner.stats().failed, cases.len() as u64);
    assert_eq!(runner.stats().succeeded, 0);
}

#[test]
fn step_sandbox_refuses_unlaunchable_arguments_without_calling_sandbox() {
    let tmp = TempDir::new("sandbox-bad-args");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());
    let base_with_workdir = |label: &str, working_dir: String| {
        let dir = tmp.path().join(label);
        fs::create_dir_all(&dir).expect("mkdir base");
        ingest_dir(
            shared.as_ref(),
            &dir,
            ImageConfig {
                working_dir,
                ..ImageConfig::default()
            },
            &IngestOptions::default(),
        )
        .expect("ingest base with workdir")
        .image_id
    };
    let nul_cwd_base = base_with_workdir("nul-cwd-base", "/work\0dir".into());
    let long_cwd_base = base_with_workdir("long-cwd-base", format!("/{}", "w".repeat(4095)));

    let sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|_, _| panic!("sandbox must not be called for unlaunchable arguments")),
    ));
    let runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(sandbox.clone());

    let big = "x".repeat(128 * 1024);
    let many_env: String = (0..1025).map(|i| format!("ENV V{i}=1\n")).collect();
    let many_args: String = (0..1025)
        .map(|i| format!("\"a{i}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let near_limit = "y".repeat(120 * 1024);
    let total_env: String = (0..8).map(|i| format!("ENV T{i}={near_limit}\n")).collect();
    let cases: Vec<(&str, BlobId, String, &str)> = vec![
        (
            "exec-nul",
            base_id,
            "FROM base:test\nRUN [\"/bin/echo\", \"a\\u0000b\"]\n".into(),
            "argument 1 contains NUL",
        ),
        (
            "shell-nul",
            base_id,
            "FROM base:test\nSHELL [\"/bin/sh\\u0000\", \"-c\"]\nRUN echo hi\n".into(),
            "argument 0 contains NUL",
        ),
        (
            "exec-empty-program",
            base_id,
            "FROM base:test\nRUN [\"\"]\n".into(),
            "empty program name",
        ),
        (
            "shell-empty-program",
            base_id,
            "FROM base:test\nSHELL [\"\", \"-c\"]\nRUN echo hi\n".into(),
            "empty program name",
        ),
        (
            "cwd-nul",
            nul_cwd_base,
            "FROM base:test\nRUN echo hi\n".into(),
            "invalid working directory",
        ),
        (
            "cwd-long",
            long_cwd_base,
            "FROM base:test\nRUN echo hi\n".into(),
            "path length 4096 bytes exceeds MAX_STAGE_WORKDIR_BYTES",
        ),
        (
            "env-entry-long",
            base_id,
            format!("FROM base:test\nENV BIG={big}\nRUN echo hi\n"),
            "environment variable \"BIG\" is 131076 bytes",
        ),
        (
            "script-long",
            base_id,
            format!("FROM base:test\nRUN : {big}\n"),
            "argument 2 is 131074 bytes",
        ),
        (
            "env-count",
            base_id,
            format!("FROM base:test\n{many_env}RUN echo hi\n"),
            "MAX_STAGE_ENV_VARS",
        ),
        (
            "argv-count",
            base_id,
            format!("FROM base:test\nRUN [{many_args}]\n"),
            "has 1025 arguments, more than 1024",
        ),
        (
            "total-bytes",
            base_id,
            format!("FROM base:test\n{total_env}RUN : {near_limit}\n"),
            "bytes together, more than 1048576",
        ),
    ];

    for (i, (label, stage_base, df, expected)) in cases.iter().enumerate() {
        let spec_id = make_spec_for_dockerfile(&shared, &tmp.path().join(label), df, *stage_base);
        let err = runner
            .execute_job(
                test_job_id(180 + i as u64),
                spec_id,
                Arc::new(AtomicBool::new(false)),
            )
            .expect_err(&format!("case {label} must be refused"));
        let msg = match err {
            ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
            other => panic!("case {label}: expected Execution(BuildPlan), got {other:?}"),
        };
        assert!(
            msg.contains("stage 0") && msg.contains(expected),
            "case {label}: expected {expected:?} in {:?}",
            &msg[..msg.len().min(300)]
        );
    }

    assert!(sandbox.requests().is_empty());
    assert_eq!(runner.stats().failed, cases.len() as u64);
    assert_eq!(runner.stats().succeeded, 0);
}

#[test]
fn step_sandbox_error_mapping_nonzero_missing_image_and_err() {
    let tmp = TempDir::new("sandbox-errors");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());
    let spec_id = make_spec_for_dockerfile(
        &shared,
        &tmp.path().join("ctx"),
        "FROM base:test\nRUN fail-me\n",
        base_id,
    );

    // 1. Non-zero exit status carries stage, step, status, and output_tail.
    let nonzero_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|_, _| {
            Ok(StepSandboxExit {
                status: 42,
                image: None,
                output_tail: "fatal: missing header.h".into(),
            })
        }),
    ));
    let runner_nonzero = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(nonzero_sandbox);
    let err = runner_nonzero
        .execute_job(test_job_id(200), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("non-zero status must fail");
    let msg = match err {
        ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
        other => panic!("expected Execution(BuildPlan), got {other:?}"),
    };
    assert!(msg.contains("stage 0"), "missing stage in {msg:?}");
    assert!(msg.contains("step 0"), "missing step in {msg:?}");
    assert!(msg.contains("42"), "missing status in {msg:?}");
    assert!(
        msg.contains("fatal: missing header.h"),
        "missing output tail in {msg:?}"
    );
    assert_eq!(runner_nonzero.stats().failed, 1);
    assert_eq!(runner_nonzero.stats().succeeded, 0);

    // 1b. Empty output_tail on non-zero status must not leave a trailing ": ".
    let nonzero_empty_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|_, _| {
            Ok(StepSandboxExit {
                status: 7,
                image: None,
                output_tail: String::new(),
            })
        }),
    ));
    let runner_nonzero_empty =
        ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
            .with_step_sandbox(nonzero_empty_sandbox);
    let err = runner_nonzero_empty
        .execute_job(test_job_id(203), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("non-zero status with empty tail must fail");
    let msg = match err {
        ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
        other => panic!("expected Execution(BuildPlan), got {other:?}"),
    };
    assert!(!msg.ends_with(": "), "trailing colon in {msg:?}");
    assert!(msg.contains("status 7"), "missing status in {msg:?}");

    // 2. Status 0 without an exported image fails with stage, step, and detail (and no trailing ": " when empty).
    let no_image_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|_, _| {
            Ok(StepSandboxExit {
                status: 0,
                image: None,
                output_tail: "export skipped".into(),
            })
        }),
    ));
    let runner_no_img = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(no_image_sandbox);
    let err = runner_no_img
        .execute_job(test_job_id(201), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("status 0 without image must fail");
    let msg = match err {
        ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
        other => panic!("expected Execution(BuildPlan), got {other:?}"),
    };
    assert!(msg.contains("stage 0") && msg.contains("step 0"));
    assert!(msg.contains("export skipped"), "missing tail in {msg:?}");
    assert_eq!(runner_no_img.stats().failed, 1);

    let no_image_empty_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|_, _| {
            Ok(StepSandboxExit {
                status: 0,
                image: None,
                output_tail: String::new(),
            })
        }),
    ));
    let runner_no_img_empty = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(no_image_empty_sandbox);
    let err = runner_no_img_empty
        .execute_job(test_job_id(204), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("status 0 without image and empty tail must fail");
    let msg = match err {
        ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
        other => panic!("expected Execution(BuildPlan), got {other:?}"),
    };
    assert!(!msg.ends_with(": "), "trailing colon in {msg:?}");

    // 3. Sandbox Err(Failed(message)) fails with stage, step, and message (and no trailing ": " when empty).
    let err_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|_, _| {
            Err(StepSandboxError::Failed(
                "warden launch failed: ENOMEM".into(),
            ))
        }),
    ));
    let runner_err = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(err_sandbox);
    let err = runner_err
        .execute_job(test_job_id(202), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("sandbox Err must fail");
    let msg = match err {
        ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
        other => panic!("expected Execution(BuildPlan), got {other:?}"),
    };
    assert!(msg.contains("stage 0") && msg.contains("step 0"));
    assert!(
        msg.contains("warden launch failed: ENOMEM"),
        "missing error message in {msg:?}"
    );
    assert_eq!(runner_err.stats().failed, 1);

    let err_empty_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|_, _| Err(StepSandboxError::Failed(String::new()))),
    ));
    let runner_err_empty = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(err_empty_sandbox);
    let err = runner_err_empty
        .execute_job(test_job_id(205), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("sandbox Failed with empty message must fail");
    let msg = match err {
        ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
        other => panic!("expected Execution(BuildPlan), got {other:?}"),
    };
    assert!(!msg.ends_with(": "), "trailing colon in {msg:?}");

    // 4. Status 0 with absent image id, non-RVIM ids (data blob, BuildIndex), and non-zero status
    //    with Some(valid_image) must all fail without caching anything for the step.
    let (data_blob_id, _) = shared
        .put_data(b"not-an-rvim-image")
        .expect("put data blob");
    let mut bi = BuildIndex::new();
    bi.add_base_image(base_id);
    let build_index_id = bi.store(shared.as_ref()).expect("store BuildIndex");
    let missing_id = hash_index(b"absent-exported-rvim");
    let valid_image = commit_sandbox_overlay(shared.as_ref(), base_id, &ImageOverlay::new())
        .expect("commit valid image");

    let invalid_exit_cases: &[(&str, StepSandboxExit)] = &[
        (
            "absent-image",
            StepSandboxExit {
                status: 0,
                image: Some(missing_id),
                output_tail: String::new(),
            },
        ),
        (
            "data-blob-id",
            StepSandboxExit {
                status: 0,
                image: Some(data_blob_id),
                output_tail: String::new(),
            },
        ),
        (
            "build-index-id",
            StepSandboxExit {
                status: 0,
                image: Some(build_index_id),
                output_tail: String::new(),
            },
        ),
        (
            "nonzero-with-valid-image",
            StepSandboxExit {
                status: 9,
                image: Some(valid_image),
                output_tail: "ignored image".into(),
            },
        ),
    ];

    let build_indices_before = build_index_ids_in_store(&shared);
    for (i, (label, exit)) in invalid_exit_cases.iter().enumerate() {
        let exit_clone = exit.clone();
        let bad_sandbox = Arc::new(FakeStepSandbox::new(
            shared.clone(),
            Box::new(move |_, _| Ok(exit_clone.clone())),
        ));
        let bad_runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
            .with_step_sandbox(bad_sandbox);
        let err = bad_runner
            .execute_job(
                test_job_id(210 + i as u64),
                spec_id,
                Arc::new(AtomicBool::new(false)),
            )
            .expect_err(&format!("case {label} must fail"));
        assert!(
            matches!(err, ImageBuildError::Execution(_)),
            "case {label}: expected Execution error, got {err:?}"
        );
        if *label == "nonzero-with-valid-image" {
            let msg = match err {
                ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
                other => panic!("case {label}: expected BuildPlan error, got {other:?}"),
            };
            assert!(msg.contains("status 9") && msg.contains("ignored image"));
        }
        assert_eq!(bad_runner.stats().failed, 1);
        assert_eq!(bad_runner.stats().succeeded, 0);
        assert_eq!(
            build_index_ids_in_store(&shared),
            build_indices_before,
            "case {label}: failing step must not persist any BuildIndex or receipt"
        );
    }
}

#[test]
fn step_sandbox_two_stage_build_cache_reuse_and_receipt() {
    let tmp = TempDir::new("sandbox-two-stage");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());

    let sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|req, store| {
            let cmd = req.argv.last().map(String::as_str).unwrap_or("");
            let mut ov = ImageOverlay::new();
            if cmd == "build-artifact" {
                ov.write_file("/out/artifact.txt", b"compiled-by-stage-0")
                    .map_err(|e| StepSandboxError::Failed(e.to_string()))?;
            } else if let Some(ver) = cmd.strip_prefix("finalize ") {
                ov.write_file("/app/version.txt", ver.as_bytes())
                    .map_err(|e| StepSandboxError::Failed(e.to_string()))?;
            } else {
                return Err(StepSandboxError::Failed(format!(
                    "unexpected command: {cmd:?}"
                )));
            }
            let img = commit_sandbox_overlay(store, req.image, &ov)?;
            Ok(StepSandboxExit {
                status: 0,
                image: Some(img),
                output_tail: String::new(),
            })
        }),
    ));
    let runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(sandbox.clone());

    let df_v1 = r#"
FROM base:test AS builder
RUN build-artifact

FROM base:test
COPY --from=builder /out/artifact.txt /app/artifact.txt
RUN finalize v1
"#;
    let ctx1_dir = tmp.path().join("ctx-v1");
    fs::create_dir_all(&ctx1_dir).expect("mkdir ctx1");
    fs::write(ctx1_dir.join("Dockerfile"), df_v1).expect("write df_v1");
    let ctx1 = ingest_build_context(shared.as_ref(), &ctx1_dir, &IngestOptions::default())
        .expect("ingest ctx1");

    // 1. Cold two-stage build: 3 misses (stage 0 RUN, stage 1 COPY --from, stage 1 RUN).
    let spec1 = ImageBuildSpec::new(ctx1.image_id).with_stage_base_blob("base:test", base_id);
    let (spec1_id, _) = spec1.store(shared.as_ref()).expect("store spec1");
    let out1 = runner
        .execute_job(test_job_id(300), spec1_id, Arc::new(AtomicBool::new(false)))
        .expect("cold two-stage build should succeed");

    assert_eq!(sandbox.requests().len(), 2);
    assert_eq!(out1.cache_hits, 0);
    assert_eq!(out1.cache_misses, 3);
    assert_eq!(out1.step_snapshots_written, 3);

    let reader1 = ImageReader::load(shared.as_ref(), &out1.final_image_id).expect("load final1");
    let art_ino = reader1
        .resolve_path("/app/artifact.txt")
        .unwrap()
        .expect("copied artifact present");
    assert_eq!(
        reader1.read_file(shared.as_ref(), art_ino).unwrap(),
        b"compiled-by-stage-0"
    );
    let ver_ino = reader1
        .resolve_path("/app/version.txt")
        .unwrap()
        .expect("version.txt present");
    assert_eq!(reader1.read_file(shared.as_ref(), ver_ino).unwrap(), b"v1");

    // Verify receipt from shared store.
    let env1 = shared
        .get_index(&out1.receipt_id)
        .expect("get receipt1 env");
    assert_eq!(
        env1.refs,
        vec![out1.final_image_id, out1.updated_cache_index]
    );
    let receipt1 =
        ImageBuildReceipt::load(shared.as_ref(), &out1.receipt_id).expect("load receipt1");
    assert_eq!(
        receipt1,
        ImageBuildReceipt {
            image: out1.final_image_id,
            build_index: out1.updated_cache_index,
            cache_hits: 0,
            cache_misses: 3,
            step_snapshots_written: 3,
        }
    );

    // 2. Unchanged rebuild chained through receipt1.build_index: 0 sandbox calls, 3 hits.
    sandbox.clear_requests();
    let spec2 = ImageBuildSpec::new(ctx1.image_id)
        .with_stage_base_blob("base:test", base_id)
        .with_cache_index(receipt1.build_index);
    let (spec2_id, _) = spec2.store(shared.as_ref()).expect("store spec2");
    let out2 = runner
        .execute_job(test_job_id(301), spec2_id, Arc::new(AtomicBool::new(false)))
        .expect("unchanged warm rebuild should succeed");

    assert!(sandbox.requests().is_empty());
    assert_eq!(out2.final_image_id, out1.final_image_id);
    assert_eq!(out2.cache_hits, 3);
    assert_eq!(out2.cache_misses, 0);
    assert_eq!(out2.step_snapshots_written, 0);

    let receipt2 =
        ImageBuildReceipt::load(shared.as_ref(), &out2.receipt_id).expect("load receipt2");
    assert_eq!(
        receipt2,
        ImageBuildReceipt {
            image: out2.final_image_id,
            build_index: out2.updated_cache_index,
            cache_hits: 3,
            cache_misses: 0,
            step_snapshots_written: 0,
        }
    );

    // 3. Edit only the last step's command, chained through receipt2.build_index:
    //    2 hits, 1 miss, sandbox called once.
    sandbox.clear_requests();
    let df_v2 = df_v1.replace("RUN finalize v1", "RUN finalize v2");
    let ctx2_dir = tmp.path().join("ctx-v2");
    fs::create_dir_all(&ctx2_dir).expect("mkdir ctx2");
    fs::write(ctx2_dir.join("Dockerfile"), df_v2).expect("write df_v2");
    let ctx2 = ingest_build_context(shared.as_ref(), &ctx2_dir, &IngestOptions::default())
        .expect("ingest ctx2");
    let spec3 = ImageBuildSpec::new(ctx2.image_id)
        .with_stage_base_blob("base:test", base_id)
        .with_cache_index(receipt2.build_index);
    let (spec3_id, _) = spec3.store(shared.as_ref()).expect("store spec3");
    let out3 = runner
        .execute_job(test_job_id(302), spec3_id, Arc::new(AtomicBool::new(false)))
        .expect("edited last step rebuild should succeed");

    let reqs3 = sandbox.requests();
    assert_eq!(reqs3.len(), 1);
    assert_eq!(reqs3[0].argv, vec!["/bin/sh", "-c", "finalize v2"]);
    assert_eq!(out3.cache_hits, 2);
    assert_eq!(out3.cache_misses, 1);
    assert_eq!(out3.step_snapshots_written, 1);

    let reader3 = ImageReader::load(shared.as_ref(), &out3.final_image_id).expect("load final3");
    let art3_ino = reader3.resolve_path("/app/artifact.txt").unwrap().unwrap();
    assert_eq!(
        reader3.read_file(shared.as_ref(), art3_ino).unwrap(),
        b"compiled-by-stage-0"
    );
    let ver3_ino = reader3.resolve_path("/app/version.txt").unwrap().unwrap();
    assert_eq!(reader3.read_file(shared.as_ref(), ver3_ino).unwrap(), b"v2");

    let env3 = shared
        .get_index(&out3.receipt_id)
        .expect("get receipt3 env");
    assert_eq!(
        env3.refs,
        vec![out3.final_image_id, out3.updated_cache_index]
    );
    let receipt3 =
        ImageBuildReceipt::load(shared.as_ref(), &out3.receipt_id).expect("load receipt3");
    assert_eq!(
        receipt3,
        ImageBuildReceipt {
            image: out3.final_image_id,
            build_index: out3.updated_cache_index,
            cache_hits: 2,
            cache_misses: 1,
            step_snapshots_written: 1,
        }
    );
}

#[test]
fn step_sandbox_cancel_during_step_and_precedence() {
    let tmp = TempDir::new("sandbox-cancel");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());
    let spec_id = make_spec_for_dockerfile(
        &shared,
        &tmp.path().join("ctx"),
        "FROM base:test\nRUN long-task\n",
        base_id,
    );

    // 1. Sandbox returning StepSandboxError::Cancelled yields ImageBuildError::Cancelled even
    //    without the external flag being flipped by the fake.
    let cancel_err_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|_, _| Err(StepSandboxError::Cancelled)),
    ));
    let cancel_err_runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(cancel_err_sandbox.clone());
    let err = cancel_err_runner
        .execute_job(test_job_id(400), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("Cancelled sandbox error must return Cancelled");
    assert!(matches!(err, ImageBuildError::Cancelled));
    assert_eq!(err.exit_reason(), ExitReason::Killed);
    assert_eq!(cancel_err_sandbox.requests().len(), 1);
    assert_eq!(
        cancel_err_runner.stats(),
        ImageBuildStats {
            succeeded: 0,
            failed: 0,
            cancelled: 1,
            total_cache_hits: 0,
            total_cache_misses: 0,
        }
    );

    // 2. Cancel flag set during a step while sandbox returns Failed also maps to Cancelled.
    let cancel_flag_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|req, _| {
            req.cancel.store(true, Ordering::Release);
            Err(StepSandboxError::Failed(
                "stopped because cancel was set".into(),
            ))
        }),
    ));
    let cancel_flag_runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(cancel_flag_sandbox.clone());
    let err = cancel_flag_runner
        .execute_job(test_job_id(401), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("cancelled step must return Cancelled");
    assert!(matches!(err, ImageBuildError::Cancelled));
    assert_eq!(cancel_flag_sandbox.requests().len(), 1);
    assert_eq!(
        cancel_flag_runner.stats(),
        ImageBuildStats {
            succeeded: 0,
            failed: 0,
            cancelled: 1,
            total_cache_hits: 0,
            total_cache_misses: 0,
        }
    );

    // 3. Explicit `with_step_runner` keeps precedence over `with_step_sandbox`.
    let unused_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|_, _| panic!("sandbox must not be called when with_step_runner is set")),
    ));
    let explicit_runner = Arc::new(MultiStageDeadArtifactRunner { fail_on_run: false });
    let both_runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(unused_sandbox.clone())
        .with_step_runner(explicit_runner);
    both_runner
        .execute_job(test_job_id(402), spec_id, Arc::new(AtomicBool::new(false)))
        .expect("explicit StepRunner should take precedence");
    assert!(unused_sandbox.requests().is_empty());
}

#[test]
fn step_sandbox_timeout_during_step() {
    let tmp = TempDir::new("sandbox-timeout");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());
    let spec_id = make_spec_for_dockerfile(
        &shared,
        &tmp.path().join("ctx"),
        "FROM base:test\nRUN long-task\n",
        base_id,
    );

    let timeout_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|req, _| {
            let deadline = req.deadline.expect("deadline must be passed to sandbox");
            wait_until_deadline(deadline, Duration::from_secs(5));
            Err(StepSandboxError::TimedOut)
        }),
    ));
    let timeout_runner = ImageBuildJobRunner::new(
        shared.clone(),
        ImageBuildConfig::default().with_timeout(Duration::from_secs(2)),
    )
    .with_step_sandbox(timeout_sandbox.clone());

    let err = timeout_runner
        .execute_job(test_job_id(403), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("timeout during step must return TimedOut");
    assert_eq!(
        timeout_sandbox.requests().len(),
        1,
        "sandbox must have been invoked once"
    );
    assert!(matches!(err, ImageBuildError::TimedOut { .. }));
    assert_eq!(err.exit_reason(), ExitReason::Killed);
    assert_eq!(
        timeout_runner.stats(),
        ImageBuildStats {
            succeeded: 0,
            failed: 1,
            cancelled: 0,
            total_cache_hits: 0,
            total_cache_misses: 0,
        }
    );
}

#[test]
fn step_sandbox_nonzero_exit_after_deadline_returns_execution() {
    let tmp = TempDir::new("sandbox-nonzero-after-deadline");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());
    let spec_id = make_spec_for_dockerfile(
        &shared,
        &tmp.path().join("ctx"),
        "FROM base:test\nRUN fail-after-deadline\n",
        base_id,
    );

    let late_fail_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|req, _| {
            let deadline = req.deadline.expect("deadline must be passed to sandbox");
            wait_until_deadline(deadline, Duration::from_secs(5));
            Ok(StepSandboxExit {
                status: 42,
                image: None,
                output_tail: "failed after deadline".into(),
            })
        }),
    ));
    let runner = ImageBuildJobRunner::new(
        shared.clone(),
        ImageBuildConfig::default().with_timeout(Duration::from_secs(2)),
    )
    .with_step_sandbox(late_fail_sandbox.clone());

    let err = runner
        .execute_job(test_job_id(404), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("non-zero exit after deadline must fail with Execution");
    assert_eq!(
        late_fail_sandbox.requests().len(),
        1,
        "sandbox must have been invoked once"
    );
    assert_eq!(err.exit_reason(), ExitReason::Failed);
    let msg = match err {
        ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
        other => panic!("expected Execution(BuildPlan), got {other:?}"),
    };
    assert!(msg.contains("42"), "missing exit status in {msg:?}");
    assert!(
        msg.contains("failed after deadline"),
        "missing output tail in {msg:?}"
    );
    assert_eq!(
        runner.stats(),
        ImageBuildStats {
            succeeded: 0,
            failed: 1,
            cancelled: 0,
            total_cache_hits: 0,
            total_cache_misses: 0,
        }
    );
}

struct FailReceiptPutStore<S> {
    inner: S,
}

impl<S: BlobStore> BlobStore for FailReceiptPutStore<S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        if id.tag.class() == BlobClass::Index
            && let Ok(env) = IndexEnvelope::decode(data)
            && ImageBuildReceipt::is_image_build_receipt(&env)
        {
            return Err(BlobError::Io(std::io::Error::other(
                "simulated receipt store failure",
            )));
        }
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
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
fn receipt_write_failure_fails_build_and_counts_failed() {
    let tmp = TempDir::new("receipt-write-fail");
    let raw = LocalDirStore::open(tmp.path().join("shared")).expect("open shared");
    let base_id = build_base_image(&raw, tmp.path());
    let spec_id = make_spec_for_dockerfile(
        &raw,
        &tmp.path().join("ctx"),
        "FROM base:test\nENV OK=1\n",
        base_id,
    );

    let failing_store = Arc::new(FailReceiptPutStore { inner: raw });
    let runner = ImageBuildJobRunner::new(failing_store, ImageBuildConfig::default());
    let err = runner
        .execute_job(test_job_id(410), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("receipt write failure must fail the build");
    assert!(matches!(
        err,
        ImageBuildError::Execution(ImageError::Blob(_))
    ));
    assert_eq!(runner.stats().failed, 1);
    assert_eq!(runner.stats().succeeded, 0);
}

#[cfg(unix)]
mod warden_step_sandbox_script_tests {
    use super::*;

    /// Write an executable script via a short-lived `/bin/sh` child so the
    /// multi-threaded test process never holds a writable fd to the script
    /// (avoiding the Linux `fork`+`exec` `ETXTBSY` race across parallel tests).
    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let path = dir.join(name);
        let mut child = Command::new("/bin/sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "write-script"])
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn /bin/sh to write script");
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(body.as_bytes())
            .expect("write script body");
        let out = child.wait_with_output().expect("wait write-script");
        assert!(
            out.status.success(),
            "write_script {} failed: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        path
    }

    fn wait_for_file(path: &Path, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(text) = fs::read_to_string(path) {
                return text;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn pid_exists(pid: u32) -> bool {
        #[cfg(target_os = "linux")]
        {
            Path::new(&format!("/proc/{pid}")).exists()
        }
        #[cfg(not(target_os = "linux"))]
        {
            std::process::Command::new("/bin/kill")
                .args(["-0", &pid.to_string()])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        }
    }

    struct CancelJoinGuard<T> {
        cancel: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<T>>,
    }

    impl<T> CancelJoinGuard<T> {
        fn new(cancel: Arc<AtomicBool>, handle: std::thread::JoinHandle<T>) -> Self {
            Self {
                cancel,
                handle: Some(handle),
            }
        }

        fn join(mut self) -> T {
            self.handle
                .take()
                .expect("join handle present")
                .join()
                .expect("join sandbox thread")
        }
    }

    impl<T> Drop for CancelJoinGuard<T> {
        fn drop(&mut self) {
            if let Some(handle) = self.handle.take() {
                self.cancel.store(true, Ordering::Release);
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn warden_step_sandbox_argv_with_and_without_export_blob_dir_and_export_ok() {
        let tmp = TempDir::new("wsb-argv");
        let blob_dir = tmp.path().join("shared-blobs");
        let step_dir = tmp.path().join("step-blobs");
        let scratch_dir = tmp.path().join("scratch");
        fs::create_dir_all(&blob_dir).expect("mkdir blob_dir");
        fs::create_dir_all(&step_dir).expect("mkdir step_dir");
        fs::create_dir_all(&scratch_dir).expect("mkdir scratch_dir");

        let base_id = hash_index(b"base-image-for-argv-test");
        let exported_id = hash_index(b"exported-image-for-argv-test");
        let base_hex = hex_encode(&base_id.to_bytes());
        let exported_hex = hex_encode(&exported_id.to_bytes());

        let args_file = tmp.path().join("recorded-args.txt");
        let script = write_script(
            tmp.path(),
            "fake-warden.sh",
            &format!(
                r#"#!/bin/sh
PATH=/usr/bin:/bin
set -eu
: > "{args}"
export_file=""
prev=""
for a in "$@"; do
    printf '%s\n' "$a" >> "{args}"
    if [ "$prev" = "--export-root" ]; then
        export_file="$a"
    fi
    prev="$a"
done
printf '%s\n' "{exported_hex}" > "$export_file"
"#,
                args = args_file.display(),
            ),
        );

        let sandbox = WardenStepSandbox::new(&script, &blob_dir, &scratch_dir);
        let cancel = AtomicBool::new(false);

        // 1. Without export_blob_dir.
        let req_no_step = StepSandboxRequest {
            image: base_id,
            export_blob_dir: None,
            argv: vec!["/bin/prog".into(), "--flag".into(), "arg1".into()],
            env: vec!["A=1".into(), "B=two=three".into()],
            cwd: "/work/sub",
            network: StepNetwork::Default,
            cancel: &cancel,
            deadline: None,
        };
        let exit1 = sandbox
            .run(&req_no_step)
            .expect("run without export_blob_dir");
        assert_eq!(exit1.status, 0);
        assert_eq!(exit1.image, Some(exported_id));
        assert!(exit1.output_tail.is_empty());
        assert!(
            dir_entries(&scratch_dir).is_empty(),
            "per-call scratch dir must be removed after success"
        );

        let recorded1: Vec<String> = fs::read_to_string(&args_file)
            .expect("read args1")
            .lines()
            .map(ToOwned::to_owned)
            .collect();
        assert_eq!(recorded1.len(), 16, "recorded1={recorded1:?}");
        let export_path_1 = PathBuf::from(&recorded1[5]);
        assert!(
            export_path_1.starts_with(&scratch_dir),
            "export file {} must live under scratch dir {}",
            export_path_1.display(),
            scratch_dir.display()
        );
        assert_eq!(
            recorded1,
            vec![
                "--image",
                &base_hex,
                "--blob-dir",
                blob_dir.to_str().unwrap(),
                "--export-root",
                export_path_1.to_str().unwrap(),
                "--cwd",
                "/work/sub",
                "--env",
                "A=1",
                "--env",
                "B=two=three",
                "--",
                "/bin/prog",
                "--flag",
                "arg1",
            ]
        );

        // 2. With export_blob_dir.
        let req_with_step = StepSandboxRequest {
            image: base_id,
            export_blob_dir: Some(&step_dir),
            argv: vec!["/bin/prog".into()],
            env: vec!["K=V".into()],
            cwd: "/app",
            network: StepNetwork::None,
            cancel: &cancel,
            deadline: None,
        };
        let exit2 = sandbox
            .run(&req_with_step)
            .expect("run with export_blob_dir");
        assert_eq!(exit2.status, 0);
        assert_eq!(exit2.image, Some(exported_id));
        assert!(dir_entries(&scratch_dir).is_empty());

        let recorded2: Vec<String> = fs::read_to_string(&args_file)
            .expect("read args2")
            .lines()
            .map(ToOwned::to_owned)
            .collect();
        assert_eq!(recorded2.len(), 14, "recorded2={recorded2:?}");
        let export_path_2 = PathBuf::from(&recorded2[7]);
        assert!(export_path_2.starts_with(&scratch_dir));
        assert_eq!(
            recorded2,
            vec![
                "--image",
                &base_hex,
                "--blob-dir",
                blob_dir.to_str().unwrap(),
                "--export-blob-dir",
                step_dir.to_str().unwrap(),
                "--export-root",
                export_path_2.to_str().unwrap(),
                "--cwd",
                "/app",
                "--env",
                "K=V",
                "--",
                "/bin/prog",
            ]
        );

        // 3. Empty `cwd` normalizes to `--cwd /`, and an env entry starting with `-` is forwarded verbatim.
        let req_edge = StepSandboxRequest {
            image: base_id,
            export_blob_dir: None,
            argv: vec!["/bin/prog".into()],
            env: vec!["-FLAG=1".into(), "NORMAL=ok".into()],
            cwd: "",
            network: StepNetwork::None,
            cancel: &cancel,
            deadline: None,
        };
        let exit3 = sandbox
            .run(&req_edge)
            .expect("run with empty cwd and -FLAG env");
        assert_eq!(exit3.status, 0);
        assert_eq!(exit3.image, Some(exported_id));
        assert!(dir_entries(&scratch_dir).is_empty());

        let recorded3: Vec<String> = fs::read_to_string(&args_file)
            .expect("read args3")
            .lines()
            .map(ToOwned::to_owned)
            .collect();
        assert_eq!(recorded3.len(), 14, "recorded3={recorded3:?}");
        let export_path_3 = PathBuf::from(&recorded3[5]);
        assert!(export_path_3.starts_with(&scratch_dir));
        assert_eq!(
            recorded3,
            vec![
                "--image",
                &base_hex,
                "--blob-dir",
                blob_dir.to_str().unwrap(),
                "--export-root",
                export_path_3.to_str().unwrap(),
                "--cwd",
                "/",
                "--env",
                "-FLAG=1",
                "--env",
                "NORMAL=ok",
                "--",
                "/bin/prog",
            ]
        );
    }

    #[test]
    fn warden_step_sandbox_clears_environment_except_allowlist() {
        const ALLOWLIST: &[&str] = &["RVISOR_PLATFORM", "RVISOR_SYSTRAP_PATCH"];
        const SHELL_ADDED: &[&str] = &["PWD", "SHLVL", "_", "OLDPWD"];

        let tmp = TempDir::new("wsb-env-clear");
        let blob_dir = tmp.path().join("blobs");
        let scratch_dir = tmp.path().join("scratch");
        fs::create_dir_all(&blob_dir).expect("mkdir blob_dir");
        fs::create_dir_all(&scratch_dir).expect("mkdir scratch_dir");

        // Find a non-allowlisted variable known to be set in the test process.
        let inherited_var = ["PATH", "HOME"]
            .into_iter()
            .find(|k| std::env::var_os(k).is_some())
            .map(str::to_owned)
            .or_else(|| {
                std::env::vars().map(|(k, _)| k).find(|k| {
                    !ALLOWLIST.contains(&k.as_str()) && !SHELL_ADDED.contains(&k.as_str())
                })
            })
            .expect("test process must have at least one non-allowlisted environment variable");

        let base_id = hash_index(b"base-image-env-clear");
        let exported_id = hash_index(b"exported-image-env-clear");
        let exported_hex = hex_encode(&exported_id.to_bytes());
        let env_dump = tmp.path().join("child-env.txt");

        // Do not set PATH in this script; invoke /usr/bin/env directly so the dump
        // reflects the exact environment passed to the child.
        let script = write_script(
            tmp.path(),
            "dump-env.sh",
            &format!(
                r#"#!/bin/sh
/usr/bin/env > "{env_dump}"
prev=""
for a in "$@"; do
    if [ "$prev" = "--export-root" ]; then
        printf '%s\n' "{exported_hex}" > "$a"
    fi
    prev="$a"
done
"#,
                env_dump = env_dump.display(),
            ),
        );

        let sandbox = WardenStepSandbox::new(&script, &blob_dir, &scratch_dir);
        let cancel = AtomicBool::new(false);
        let req = StepSandboxRequest {
            image: base_id,
            export_blob_dir: None,
            argv: vec!["/bin/true".into()],
            env: vec![],
            cwd: "/",
            network: StepNetwork::None,
            cancel: &cancel,
            deadline: None,
        };
        let exit = sandbox.run(&req).expect("env-dump run must succeed");
        assert_eq!(exit.status, 0);
        assert_eq!(exit.image, Some(exported_id));
        assert!(dir_entries(&scratch_dir).is_empty());

        let dump = fs::read_to_string(&env_dump).expect("read child env dump");
        let mut child_env = std::collections::BTreeMap::new();
        for line in dump.lines() {
            if let Some((k, v)) = line.split_once('=') {
                child_env.insert(k.to_owned(), v.to_owned());
            }
        }

        assert!(
            !child_env.contains_key(&inherited_var),
            "non-allowlisted parent env var {inherited_var:?} leaked into child: {child_env:?}"
        );
        for key in child_env.keys() {
            assert!(
                ALLOWLIST.contains(&key.as_str()) || SHELL_ADDED.contains(&key.as_str()),
                "unexpected env var {key:?} in child environment: {child_env:?}"
            );
        }
        for &var in ALLOWLIST {
            match std::env::var(var) {
                Ok(expected) => assert_eq!(
                    child_env.get(var).map(String::as_str),
                    Some(expected.as_str()),
                    "allowlisted env var {var} was not forwarded with matching value"
                ),
                Err(_) => assert!(
                    !child_env.contains_key(var),
                    "unset allowlisted env var {var} appeared in child: {child_env:?}"
                ),
            }
        }
    }

    #[test]
    fn warden_step_sandbox_rejects_empty_argv_and_relative_cwd() {
        let tmp = TempDir::new("wsb-validate");
        let blob_dir = tmp.path().join("blobs");
        let scratch_dir = tmp.path().join("scratch");
        fs::create_dir_all(&blob_dir).expect("mkdir blob_dir");
        fs::create_dir_all(&scratch_dir).expect("mkdir scratch_dir");

        let started_marker = tmp.path().join("started.marker");
        let script = write_script(
            tmp.path(),
            "should-not-run.sh",
            &format!(
                "#!/bin/sh\nPATH=/usr/bin:/bin\nprintf 'started\\n' > \"{}\"\nexit 0\n",
                started_marker.display()
            ),
        );

        let sandbox = WardenStepSandbox::new(&script, &blob_dir, &scratch_dir);
        let base_id = hash_index(b"base-image-validate");
        let cancel = AtomicBool::new(false);

        // 1. Empty argv must fail before creating scratch dir or spawning.
        let req_empty_argv = StepSandboxRequest {
            image: base_id,
            export_blob_dir: None,
            argv: vec![],
            env: vec![],
            cwd: "/",
            network: StepNetwork::Default,
            cancel: &cancel,
            deadline: None,
        };
        match sandbox
            .run(&req_empty_argv)
            .expect_err("empty argv must be rejected")
        {
            StepSandboxError::Failed(msg) => {
                assert!(
                    msg.contains("argv") && msg.contains("empty"),
                    "expected error naming empty argv, got {msg:?}"
                );
            }
            other => panic!("expected Failed for empty argv, got {other:?}"),
        }
        assert!(
            !started_marker.exists(),
            "stand-in must not be started for empty argv"
        );
        assert!(dir_entries(&scratch_dir).is_empty());

        // 2. Relative cwd must fail before creating scratch dir or spawning.
        for bad_cwd in ["work/sub", "./rel", "app"] {
            let req_rel_cwd = StepSandboxRequest {
                image: base_id,
                export_blob_dir: None,
                argv: vec!["/bin/true".into()],
                env: vec![],
                cwd: bad_cwd,
                network: StepNetwork::Default,
                cancel: &cancel,
                deadline: None,
            };
            match sandbox
                .run(&req_rel_cwd)
                .expect_err("relative cwd must be rejected")
            {
                StepSandboxError::Failed(msg) => {
                    assert!(
                        msg.contains("cwd") && msg.contains("absolute"),
                        "expected error naming non-absolute cwd for {bad_cwd:?}, got {msg:?}"
                    );
                }
                other => panic!("expected Failed for cwd {bad_cwd:?}, got {other:?}"),
            }
            assert!(
                !started_marker.exists(),
                "stand-in must not be started for relative cwd {bad_cwd:?}"
            );
            assert!(dir_entries(&scratch_dir).is_empty());
        }
    }

    #[test]
    fn warden_step_sandbox_skips_preexisting_scratch_dir_and_leaves_it_untouched() {
        let tmp = TempDir::new("wsb-stale-scratch");
        let blob_dir = tmp.path().join("blobs");
        let scratch_dir = tmp.path().join("scratch");
        fs::create_dir_all(&blob_dir).expect("mkdir blob_dir");
        fs::create_dir_all(&scratch_dir).expect("mkdir scratch_dir");

        let base_id = hash_index(b"base-image-stale-scratch");
        let probe_id = hash_index(b"probe-export-id");
        let probe_hex = hex_encode(&probe_id.to_bytes());
        let stale_id = hash_index(b"stale-exported-root-id");
        let stale_contents = format!("{}\n", hex_encode(&stale_id.to_bytes()));
        let cancel = AtomicBool::new(false);

        // Probe the current sequence number used by `ScratchCallDir`.
        let probe_export_path_file = tmp.path().join("probe-export-path.txt");
        let probe_script = write_script(
            tmp.path(),
            "probe.sh",
            &format!(
                r#"#!/bin/sh
PATH=/usr/bin:/bin
prev=""
for a in "$@"; do
    if [ "$prev" = "--export-root" ]; then
        printf '%s\n' "$a" > "{out}"
        printf '%s\n' "{probe_hex}" > "$a"
    fi
    prev="$a"
done
"#,
                out = probe_export_path_file.display(),
            ),
        );
        let probe_sb = WardenStepSandbox::new(&probe_script, &blob_dir, &scratch_dir);
        let req = StepSandboxRequest {
            image: base_id,
            export_blob_dir: None,
            argv: vec!["/bin/true".into()],
            env: vec![],
            cwd: "/",
            network: StepNetwork::None,
            cancel: &cancel,
            deadline: None,
        };
        probe_sb.run(&req).expect("probe call must succeed");

        let pid = std::process::id();
        let prefix = format!("step-p{pid}-");
        let parse_seq = |export_root_path: &str| -> u64 {
            let parent_name = Path::new(export_root_path.trim())
                .parent()
                .expect("export-root parent")
                .file_name()
                .expect("call dir name")
                .to_str()
                .expect("utf8 call dir name");
            parent_name
                .strip_prefix(&prefix)
                .unwrap_or_else(|| panic!("unexpected call dir name {parent_name:?}"))
                .parse()
                .expect("parse seq")
        };
        let probe_seq =
            parse_seq(&fs::read_to_string(&probe_export_path_file).expect("read probe"));

        // Pre-create a contiguous range of scratch directories starting at `probe_seq + 1`
        // (wide enough to cover any parallel tests advancing the process-wide sequence counter)
        // with a valid-looking stale `exported-root.id` inside each.
        const STALE_COUNT: u64 = 64;
        let stale_range = (probe_seq + 1)..=(probe_seq + STALE_COUNT);
        for seq in stale_range.clone() {
            let stale_dir = scratch_dir.join(format!("{prefix}{seq}"));
            fs::create_dir(&stale_dir).expect("pre-create stale dir");
            fs::write(stale_dir.join("exported-root.id"), &stale_contents)
                .expect("write stale exported-root.id");
        }

        // Run a stand-in that exits 0 without writing its export file.
        let actual_export_path_file = tmp.path().join("actual-export-path.txt");
        let no_write_script = write_script(
            tmp.path(),
            "exit0-no-export.sh",
            &format!(
                r#"#!/bin/sh
PATH=/usr/bin:/bin
prev=""
for a in "$@"; do
    if [ "$prev" = "--export-root" ]; then
        printf '%s\n' "$a" > "{out}"
    fi
    prev="$a"
done
exit 0
"#,
                out = actual_export_path_file.display(),
            ),
        );
        let sb = WardenStepSandbox::new(&no_write_script, &blob_dir, &scratch_dir);
        match sb
            .run(&req)
            .expect_err("exit 0 without writing export file must fail despite stale dirs")
        {
            StepSandboxError::Failed(msg) => {
                assert!(
                    msg.contains("without writing export file"),
                    "expected missing export file error, got {msg:?}"
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }

        let actual_seq =
            parse_seq(&fs::read_to_string(&actual_export_path_file).expect("read actual"));
        assert!(
            actual_seq > probe_seq + STALE_COUNT,
            "expected call to skip past stale range ..={}, used seq={actual_seq}",
            probe_seq + STALE_COUNT
        );

        // Every pre-created stale directory and its `exported-root.id` must remain untouched,
        // and the new call's own directory must have been cleaned up.
        for seq in stale_range {
            let stale_dir = scratch_dir.join(format!("{prefix}{seq}"));
            assert!(
                stale_dir.is_dir(),
                "stale dir {} was removed",
                stale_dir.display()
            );
            assert_eq!(
                fs::read_to_string(stale_dir.join("exported-root.id"))
                    .expect("stale exported-root.id intact"),
                stale_contents
            );
        }
        assert_eq!(
            dir_entries(&scratch_dir).len(),
            STALE_COUNT as usize,
            "only the untouched pre-created stale directories should remain"
        );
    }

    #[test]
    fn warden_step_sandbox_exit_0_missing_or_garbage_export_file_fails() {
        let tmp = TempDir::new("wsb-bad-export");
        let blob_dir = tmp.path().join("blobs");
        let scratch_dir = tmp.path().join("scratch");
        fs::create_dir_all(&blob_dir).expect("mkdir blob_dir");
        fs::create_dir_all(&scratch_dir).expect("mkdir scratch_dir");

        let base_id = hash_index(b"base-image-bad-export");
        let cancel = AtomicBool::new(false);
        let req = StepSandboxRequest {
            image: base_id,
            export_blob_dir: None,
            argv: vec!["/bin/true".into()],
            env: vec![],
            cwd: "/",
            network: StepNetwork::None,
            cancel: &cancel,
            deadline: None,
        };

        // 1. Exits 0 without writing the export file.
        let no_file_script = write_script(
            tmp.path(),
            "no-export.sh",
            "#!/bin/sh\nPATH=/usr/bin:/bin\necho 'missing-export-diag' >&2\nexit 0\n",
        );
        let sb_no_file = WardenStepSandbox::new(&no_file_script, &blob_dir, &scratch_dir);
        let err = sb_no_file
            .run(&req)
            .expect_err("exit 0 without export file must fail");
        match err {
            StepSandboxError::Failed(msg) => {
                assert!(
                    msg.contains("without writing export file"),
                    "expected missing export file error, got {msg:?}"
                );
                assert!(
                    msg.contains("missing-export-diag"),
                    "expected output tail in error, got {msg:?}"
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(dir_entries(&scratch_dir).is_empty());

        // 2. Exits 0 after writing garbage to the export file.
        let garbage_script = write_script(
            tmp.path(),
            "garbage-export.sh",
            r#"#!/bin/sh
PATH=/usr/bin:/bin
prev=""
for a in "$@"; do
    if [ "$prev" = "--export-root" ]; then
        printf 'not-a-valid-blob-id\n' > "$a"
    fi
    prev="$a"
done
echo 'garbage-export-diag'
exit 0
"#,
        );
        let sb_garbage = WardenStepSandbox::new(&garbage_script, &blob_dir, &scratch_dir);
        let err = sb_garbage
            .run(&req)
            .expect_err("exit 0 with garbage export file must fail");
        match err {
            StepSandboxError::Failed(msg) => {
                assert!(
                    msg.contains("unparsable export file"),
                    "expected unparsable export file error, got {msg:?}"
                );
                assert!(
                    msg.contains("garbage-export-diag"),
                    "expected output tail in error, got {msg:?}"
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(dir_entries(&scratch_dir).is_empty());
    }

    #[test]
    fn warden_step_sandbox_nonzero_exit_captures_both_streams_and_bounds_tail() {
        let tmp = TempDir::new("wsb-exit3");
        let blob_dir = tmp.path().join("blobs");
        let scratch_dir = tmp.path().join("scratch");
        fs::create_dir_all(&blob_dir).expect("mkdir blob_dir");
        fs::create_dir_all(&scratch_dir).expect("mkdir scratch_dir");

        let base_id = hash_index(b"base-image-exit3");
        let cancel = AtomicBool::new(false);
        let req = StepSandboxRequest {
            image: base_id,
            export_blob_dir: None,
            argv: vec!["/bin/false".into()],
            env: vec![],
            cwd: "/",
            network: StepNetwork::Default,
            cancel: &cancel,
            deadline: None,
        };

        // 1. Short output on both stdout and stderr, exit 3.
        let short_script = write_script(
            tmp.path(),
            "exit3-short.sh",
            "#!/bin/sh\nPATH=/usr/bin:/bin\necho 'from-stdout'\necho 'from-stderr' >&2\nexit 3\n",
        );
        let sb_short = WardenStepSandbox::new(&short_script, &blob_dir, &scratch_dir);
        let exit_short = sb_short.run(&req).expect("non-zero exit returns Ok");
        assert_eq!(exit_short.status, 3);
        assert_eq!(exit_short.image, None);
        assert!(
            exit_short.output_tail.contains("from-stdout"),
            "missing stdout: {:?}",
            exit_short.output_tail
        );
        assert!(
            exit_short.output_tail.contains("from-stderr"),
            "missing stderr: {:?}",
            exit_short.output_tail
        );
        assert!(dir_entries(&scratch_dir).is_empty());

        // 2. Output exceeding 8 KiB across both streams with multi-byte UTF-8: tail bounded <= 8 KiB.
        let big_script = write_script(
            tmp.path(),
            "exit3-big.sh",
            r#"#!/bin/sh
PATH=/usr/bin:/bin
chunk="€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€"
i=0
while [ "$i" -lt 200 ]; do
    printf '%s\n' "$chunk"
    printf 'err-%03d\n' "$i" >&2
    i=$((i + 1))
done
printf 'TAIL_END_MARKER\n'
exit 3
"#,
        );
        let sb_big = WardenStepSandbox::new(&big_script, &blob_dir, &scratch_dir);
        let exit_big = sb_big.run(&req).expect("large non-zero exit returns Ok");
        assert_eq!(exit_big.status, 3);
        assert_eq!(exit_big.image, None);
        assert!(
            exit_big.output_tail.len() <= 8 * 1024,
            "tail exceeded 8 KiB: {} bytes",
            exit_big.output_tail.len()
        );
        assert!(
            exit_big.output_tail.len() > 4 * 1024,
            "tail unexpectedly small: {} bytes",
            exit_big.output_tail.len()
        );
        assert!(
            exit_big.output_tail.ends_with("TAIL_END_MARKER\n"),
            "tail did not keep end of output"
        );
        assert!(
            !exit_big.output_tail.contains('\u{FFFD}'),
            "tail must cut cleanly at a UTF-8 char boundary"
        );
        assert!(dir_entries(&scratch_dir).is_empty());
    }

    #[test]
    fn warden_step_sandbox_signal_and_spawn_failure() {
        let tmp = TempDir::new("wsb-signal");
        let blob_dir = tmp.path().join("blobs");
        let scratch_dir = tmp.path().join("scratch");
        fs::create_dir_all(&blob_dir).expect("mkdir blob_dir");
        fs::create_dir_all(&scratch_dir).expect("mkdir scratch_dir");

        let base_id = hash_index(b"base-image-signal");
        let cancel = AtomicBool::new(false);
        let req = StepSandboxRequest {
            image: base_id,
            export_blob_dir: None,
            argv: vec!["/bin/true".into()],
            env: vec![],
            cwd: "/",
            network: StepNetwork::Default,
            cancel: &cancel,
            deadline: None,
        };

        // 1. Script kills itself with SIGKILL (9).
        let sig_script = write_script(
            tmp.path(),
            "kill-self.sh",
            "#!/bin/sh\nPATH=/usr/bin:/bin\necho 'before-sigkill' >&2\n/bin/kill -9 $$\n",
        );
        let sb_sig = WardenStepSandbox::new(&sig_script, &blob_dir, &scratch_dir);
        let err = sb_sig.run(&req).expect_err("signal termination must fail");
        match err {
            StepSandboxError::Failed(msg) => {
                assert!(
                    msg.contains("signal 9"),
                    "expected signal 9 in error, got {msg:?}"
                );
                assert!(
                    msg.contains("before-sigkill"),
                    "expected output tail in error, got {msg:?}"
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(dir_entries(&scratch_dir).is_empty());

        // 2. Spawn failure when warden binary does not exist.
        let missing_bin = tmp.path().join("no-such-warden");
        let sb_missing = WardenStepSandbox::new(&missing_bin, &blob_dir, &scratch_dir);
        let err = sb_missing.run(&req).expect_err("missing binary must fail");
        assert!(matches!(err, StepSandboxError::Failed(_)), "got {err:?}");
        assert!(dir_entries(&scratch_dir).is_empty());
    }

    #[test]
    fn warden_step_sandbox_cancel_and_deadline_kill_sleeping_process() {
        let tmp = TempDir::new("wsb-cancel-deadline");
        let blob_dir = tmp.path().join("blobs");
        let scratch_dir = tmp.path().join("scratch");
        fs::create_dir_all(&blob_dir).expect("mkdir blob_dir");
        fs::create_dir_all(&scratch_dir).expect("mkdir scratch_dir");

        let base_id = hash_index(b"base-image-sleep");

        // 1. Cancel during sleep: wait on PID file, cancel, verify prompt Cancelled + process gone.
        let cancel_pid_file = tmp.path().join("cancel.pid");
        let cancel_script = write_script(
            tmp.path(),
            "sleep-cancel.sh",
            &format!(
                "#!/bin/sh\nPATH=/usr/bin:/bin\nprintf '%s\\n' \"$$\" > \"{p}.tmp\"\n/bin/mv \"{p}.tmp\" \"{p}\"\nexec /bin/sleep 60\n",
                p = cancel_pid_file.display()
            ),
        );
        let sb_cancel = Arc::new(WardenStepSandbox::new(
            &cancel_script,
            &blob_dir,
            &scratch_dir,
        ));
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let sb_bg = Arc::clone(&sb_cancel);
        let cancel_bg = Arc::clone(&cancel_flag);
        let cancel_guard = CancelJoinGuard::new(
            Arc::clone(&cancel_flag),
            std::thread::spawn(move || {
                let req = StepSandboxRequest {
                    image: base_id,
                    export_blob_dir: None,
                    argv: vec!["/bin/sleep".into(), "60".into()],
                    env: vec![],
                    cwd: "/",
                    network: StepNetwork::None,
                    cancel: cancel_bg.as_ref(),
                    deadline: None,
                };
                sb_bg.run(&req)
            }),
        );

        let pid: u32 = wait_for_file(&cancel_pid_file, Duration::from_secs(5))
            .trim()
            .parse()
            .expect("parse script pid");
        assert!(
            pid_exists(pid),
            "script process {pid} must be alive before cancel"
        );

        let cancel_started = Instant::now();
        cancel_flag.store(true, Ordering::Release);
        let res = cancel_guard.join();
        assert_eq!(res, Err(StepSandboxError::Cancelled));
        assert!(
            cancel_started.elapsed() < Duration::from_secs(2),
            "cancel took too long: {:?}",
            cancel_started.elapsed()
        );
        assert!(
            !pid_exists(pid),
            "cancelled script process {pid} must be killed and reaped"
        );
        assert!(dir_entries(&scratch_dir).is_empty());

        // 2. Deadline during sleep: observe live PID before deadline fires, then verify TimedOut + reaped.
        let deadline_pid_file = tmp.path().join("deadline.pid");
        let deadline_script = write_script(
            tmp.path(),
            "sleep-deadline.sh",
            &format!(
                "#!/bin/sh\nPATH=/usr/bin:/bin\nprintf '%s\\n' \"$$\" > \"{p}.tmp\"\n/bin/mv \"{p}.tmp\" \"{p}\"\nexec /bin/sleep 60\n",
                p = deadline_pid_file.display()
            ),
        );
        let sb_deadline = Arc::new(WardenStepSandbox::new(
            &deadline_script,
            &blob_dir,
            &scratch_dir,
        ));
        let deadline_cancel = Arc::new(AtomicBool::new(false));
        let sb_dl_bg = Arc::clone(&sb_deadline);
        let dl_cancel_bg = Arc::clone(&deadline_cancel);
        let deadline_at = Instant::now() + Duration::from_secs(2);
        let deadline_guard = CancelJoinGuard::new(
            Arc::clone(&deadline_cancel),
            std::thread::spawn(move || {
                let req_deadline = StepSandboxRequest {
                    image: base_id,
                    export_blob_dir: None,
                    argv: vec!["/bin/sleep".into(), "60".into()],
                    env: vec![],
                    cwd: "/",
                    network: StepNetwork::None,
                    cancel: dl_cancel_bg.as_ref(),
                    deadline: Some(deadline_at),
                };
                sb_dl_bg.run(&req_deadline)
            }),
        );

        let dl_pid: u32 = wait_for_file(&deadline_pid_file, Duration::from_secs(5))
            .trim()
            .parse()
            .expect("parse deadline script pid");
        assert!(
            pid_exists(dl_pid),
            "deadline script process {dl_pid} must be alive before deadline fires"
        );

        let res_deadline = deadline_guard.join();
        assert_eq!(res_deadline, Err(StepSandboxError::TimedOut));
        assert!(
            !pid_exists(dl_pid),
            "timed-out script process {dl_pid} must be killed and reaped"
        );
        assert!(dir_entries(&scratch_dir).is_empty());
    }
}
