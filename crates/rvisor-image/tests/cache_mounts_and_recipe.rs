#![forbid(unsafe_code)]

//! Integration tests for PR 4 (`storage/image-cache-mounts-and-recipe`):
//! - Multi-stage polyglot [`ImageRecipe`] -> `compile_plan()` -> `to_build_spec()` ->
//!   [`ImageBuildExecutor`] with typed `ctx.cache_mounts()` and warm step-cache reuse.
//! - Issue #1763 regression: `RUN --mount=type=bind,...` content digesting (context and
//!   cross-stage bind mounts), mtime invariance, unrelated-file invariance, and fail-closed
//!   rejection when bind sources are missing.
//! - [`BuildCacheStore`] persistence, `Shared`/`Locked`/`Private` sharing modes, read-only
//!   commit rejection, and GC root collection.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_blob::{BlobId, LocalDirStore};
use rvisor_image::{
    BindMountSpec, BuildCacheStore, BuildOptions, BuildPlan, CacheMountKey, CacheMountSpec,
    CacheSharing, CommandForm, Dockerfile, ImageBase, ImageBuildExecutor, ImageError, ImageOverlay,
    ImageReader, ImageRecipe, IngestOptions, OverlayNodeMeta, RunStepContext, RunStepOutput,
    StepParent, StepRunner, TargetPlatform, apply_overlay_to_image, compute_step_cache_key,
};

fn temp_dir(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-image-cache-recipe-{label}-"))
        .tempdir()
        .expect("create temp dir")
}

fn commit_overlay(store: &LocalDirStore, ov: &ImageOverlay) -> BlobId {
    apply_overlay_to_image(store, None, ov, &IngestOptions::default())
        .expect("commit overlay")
        .image_id
}

/// Mock [`StepRunner`] that inspects `ctx.cache_mounts()`, records invocations, and emits a
/// deterministic artifact under `/out/app.bin`.
struct RecordingCacheRunner {
    invocations: AtomicUsize,
    observed_cache_mounts: Mutex<Vec<Vec<CacheMountSpec>>>,
}

impl RecordingCacheRunner {
    fn new() -> Self {
        Self {
            invocations: AtomicUsize::new(0),
            observed_cache_mounts: Mutex::new(Vec::new()),
        }
    }

    fn count(&self) -> usize {
        self.invocations.load(Ordering::SeqCst)
    }

    fn observed(&self) -> Vec<Vec<CacheMountSpec>> {
        self.observed_cache_mounts.lock().unwrap().clone()
    }
}

impl StepRunner for RecordingCacheRunner {
    fn run_step(&self, ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError> {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        let caches = ctx.cache_mounts()?;
        self.observed_cache_mounts.lock().unwrap().push(caches);

        let mut ov = ImageOverlay::new();
        let payload = format!("built:{:?}", ctx.command);
        ov.write_file("/out/app.bin", payload.into_bytes())?;
        Ok(RunStepOutput::Overlay(ov))
    }
}

#[test]
fn polyglot_multistage_recipe_executes_with_cache_mounts_and_warm_step_cache() {
    let tmp = temp_dir("polyglot-recipe");
    let store = LocalDirStore::open(tmp.path().join("store")).unwrap();

    // Create a minimal base image blob for the builder stage.
    let mut base_ov = ImageOverlay::new();
    base_ov
        .write_file("/etc/os-release", b"NAME=rvisor-test\n".to_vec())
        .unwrap();
    let builder_base_blob = commit_overlay(&store, &base_ov);

    let make_recipe = |build_cmd: &str| {
        ImageRecipe::new()
            .with_platform(TargetPlatform::new("linux", "amd64", None))
            .stage("builder", ImageBase::NamedImage("polyglot-sdk".into()))
            .workdir("/work")
            .copy(["main.rs"], "/work/main.rs")
            .run_cached(
                CommandForm::Shell(build_cmd.into()),
                vec![
                    CacheMountSpec::new("cargo-registry", "/usr/local/cargo/registry")
                        .with_sharing(CacheSharing::Locked),
                    CacheMountSpec::new("uv-cache", "/root/.cache/uv")
                        .with_sharing(CacheSharing::Shared),
                ],
            )
            .stage("runtime", ImageBase::Scratch)
            .copy_from("builder", ["/out/app.bin"], "/app")
            .entrypoint(CommandForm::Exec(vec!["/app".into()]))
    };

    let recipe_v1 = make_recipe("cargo build && uv sync");
    let plan = recipe_v1.compile_plan().unwrap();
    assert_eq!(plan.stages.len(), 2);

    let mut resolved_bases = BTreeMap::new();
    resolved_bases.insert("polyglot-sdk".into(), builder_base_blob);

    // Put the rendered Dockerfile and source file into the build context.
    let df_v1 = recipe_v1.render_dockerfile().unwrap();
    let mut ctx_ov = ImageOverlay::new();
    ctx_ov
        .write_file("/Dockerfile", df_v1.into_bytes())
        .unwrap();
    ctx_ov
        .write_file("/main.rs", b"fn main() {}\n".to_vec())
        .unwrap();
    let ctx_blob = commit_overlay(&store, &ctx_ov);

    let (_df_text, spec_v1) = recipe_v1.to_build_spec(ctx_blob, &resolved_bases).unwrap();
    let (spec_v1_id, _) = spec_v1.store(&store).unwrap();

    let runner = RecordingCacheRunner::new();
    let executor = ImageBuildExecutor::new(&store).with_step_runner(&runner);

    // Cold build: RUN executes once and sees both typed cache mounts.
    let res1 = executor.execute(&spec_v1_id).unwrap();
    assert_eq!(runner.count(), 1);
    assert_eq!(res1.cache_hits, 0);
    let observed = runner.observed();
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].len(), 2);
    assert_eq!(observed[0][0].id, "cargo-registry");
    assert_eq!(observed[0][0].target, "/usr/local/cargo/registry");
    assert_eq!(observed[0][0].sharing, CacheSharing::Locked);
    assert_eq!(observed[0][1].id, "uv-cache");
    assert_eq!(observed[0][1].target, "/root/.cache/uv");
    assert_eq!(observed[0][1].sharing, CacheSharing::Shared);

    // Verify final runtime image contains `/app` copied from `builder`.
    let final_reader = ImageReader::load(&store, &res1.final_image_id).unwrap();
    let app_ino = final_reader.resolve_path("/app").unwrap().unwrap();
    let app_bytes = final_reader.read_file(&store, app_ino).unwrap();
    assert!(
        String::from_utf8(app_bytes)
            .unwrap()
            .contains("cargo build && uv sync")
    );

    // Warm rebuild with identical recipe & context: 100% cache hits, 0 RUN executions!
    let spec_warm = spec_v1.clone().with_cache_index(res1.build_index_id);
    let (spec_warm_id, _) = spec_warm.store(&store).unwrap();
    let res2 = executor.execute(&spec_warm_id).unwrap();
    assert_eq!(runner.count(), 1, "warm rebuild must not re-run RUN step");
    assert_eq!(res2.cache_misses, 0);
    assert_eq!(res2.final_image_id, res1.final_image_id);

    // Modified RUN command: builder WORKDIR + COPY hit cache, modified RUN & downstream steps miss!
    let recipe_v2 = make_recipe("cargo build --release && uv sync");
    let df_v2 = recipe_v2.render_dockerfile().unwrap();
    let mut ctx_ov_v2 = ImageOverlay::new();
    ctx_ov_v2
        .write_file("/Dockerfile", df_v2.into_bytes())
        .unwrap();
    ctx_ov_v2
        .write_file("/main.rs", b"fn main() {}\n".to_vec())
        .unwrap();
    let ctx_blob_v2 = commit_overlay(&store, &ctx_ov_v2);

    let (_df2, spec_v2) = recipe_v2
        .to_build_spec(ctx_blob_v2, &resolved_bases)
        .unwrap();
    let spec_v2 = spec_v2.with_cache_index(res1.build_index_id);
    let (spec_v2_id, _) = spec_v2.store(&store).unwrap();
    let res3 = executor.execute(&spec_v2_id).unwrap();
    assert_eq!(runner.count(), 2, "modified RUN step must re-execute");
    assert!(res3.cache_hits >= 2, "WORKDIR and COPY should hit cache");
    assert_ne!(res3.final_image_id, res1.final_image_id);
}

#[test]
fn issue_1763_context_bind_mount_content_keys_cache_and_ignores_mtime_and_unrelated_files() {
    let tmp = temp_dir("bind-ctx-1763");
    let store = LocalDirStore::open(tmp.path().join("store")).unwrap();

    let recipe = ImageRecipe::new()
        .with_platform(TargetPlatform::new("linux", "amd64", None))
        .stage("app", ImageBase::Scratch)
        .run_with_mounts(
            CommandForm::Shell("cat /mnt/app.txt > /out/app.bin".into()),
            vec![],
            vec![BindMountSpec::new("app.txt", "/mnt/app.txt")],
            vec![],
            None,
        );
    let df_text = recipe.render_dockerfile().unwrap();

    let build_with_ctx = |app_bytes: &[u8],
                          mtime_sec: i64,
                          unrelated: Option<&[u8]>,
                          warm_idx: Option<BlobId>,
                          runner: &RecordingCacheRunner| {
        let mut ctx_ov = ImageOverlay::new();
        ctx_ov
            .write_file("/Dockerfile", df_text.as_bytes().to_vec())
            .unwrap();
        let mut meta = OverlayNodeMeta::default_file();
        meta.mtime_sec = mtime_sec;
        ctx_ov
            .write_file_with_meta("/app.txt", meta, app_bytes.to_vec())
            .unwrap();
        if let Some(extra) = unrelated {
            ctx_ov.write_file("/unrelated.txt", extra.to_vec()).unwrap();
        }
        let ctx_blob = commit_overlay(&store, &ctx_ov);
        let (_, mut spec) = recipe.to_build_spec(ctx_blob, &BTreeMap::new()).unwrap();
        if let Some(idx) = warm_idx {
            spec = spec.with_cache_index(idx);
        }
        ImageBuildExecutor::new(&store)
            .with_step_runner(runner)
            .execute_spec(&spec)
            .unwrap()
    };

    let runner = RecordingCacheRunner::new();

    // 1. Cold build with app.txt = "v1".
    let r1 = build_with_ctx(b"v1", 1_700_000_000, None, None, &runner);
    assert_eq!(runner.count(), 1);
    assert_eq!(r1.cache_hits, 0);

    // 2. Different mtime AND added unrelated context file: MUST HIT CACHE!
    let r2 = build_with_ctx(
        b"v1",
        1_900_000_000,
        Some(b"ignore me"),
        Some(r1.build_index_id),
        &runner,
    );
    assert_eq!(
        runner.count(),
        1,
        "unchanged bind-mounted app.txt must hit cache despite mtime and unrelated file changes"
    );
    assert_eq!(r2.cache_hits, 1);

    // 3. Modified app.txt bytes: MUST MISS CACHE!
    let r3 = build_with_ctx(
        b"v2-modified",
        1_900_000_000,
        Some(b"ignore me"),
        Some(r2.build_index_id),
        &runner,
    );
    assert_eq!(
        runner.count(),
        2,
        "modified bind-mounted app.txt bytes must bust step cache (#1763)"
    );
    assert_eq!(r3.cache_hits, 0);
}

#[test]
fn issue_1763_stage_bind_mount_retains_dependency_stage_and_tracks_content() {
    let tmp = temp_dir("bind-stage-1763");
    let store = LocalDirStore::open(tmp.path().join("store")).unwrap();

    let recipe = ImageRecipe::new()
        .with_platform(TargetPlatform::new("linux", "amd64", None))
        .stage("builder", ImageBase::Scratch)
        .copy(["artifact.txt"], "/out/artifact.txt")
        .stage("final", ImageBase::Scratch)
        .run_with_mounts(
            CommandForm::Shell("cat /mnt/out/artifact.txt".into()),
            vec![],
            vec![BindMountSpec::new("/out", "/mnt/out").with_from("builder")],
            vec![],
            None,
        );

    // Pruning must keep `builder` alive because `final` bind-mounts `from=builder`.
    let plan = recipe.compile_plan().unwrap();
    assert_eq!(plan.stages.len(), 2);
    assert_eq!(plan.stages[0].name.as_deref(), Some("builder"));
    assert_eq!(plan.stages[1].name.as_deref(), Some("final"));

    let df_text = recipe.render_dockerfile().unwrap();
    let runner = RecordingCacheRunner::new();

    let run_build = |artifact: &[u8], warm_idx: Option<BlobId>| {
        let mut ctx_ov = ImageOverlay::new();
        ctx_ov
            .write_file("/Dockerfile", df_text.as_bytes().to_vec())
            .unwrap();
        ctx_ov
            .write_file("/artifact.txt", artifact.to_vec())
            .unwrap();
        let ctx_blob = commit_overlay(&store, &ctx_ov);
        let (_, mut spec) = recipe.to_build_spec(ctx_blob, &BTreeMap::new()).unwrap();
        if let Some(idx) = warm_idx {
            spec = spec.with_cache_index(idx);
        }
        ImageBuildExecutor::new(&store)
            .with_step_runner(&runner)
            .execute_spec(&spec)
            .unwrap()
    };

    let r1 = run_build(b"artifact-v1", None);
    assert_eq!(runner.count(), 1);

    // Same artifact -> full cache hit.
    let r2 = run_build(b"artifact-v1", Some(r1.build_index_id));
    assert_eq!(runner.count(), 1);
    assert_eq!(r2.cache_misses, 0);

    // Changed artifact in `builder` -> `final` RUN bind mount MUST miss cache!
    let r3 = run_build(b"artifact-v2", Some(r2.build_index_id));
    assert_eq!(runner.count(), 2);
    assert_eq!(r3.cache_hits, 0);
}

#[test]
fn issue_1763_missing_bind_source_fails_closed() {
    let df = Dockerfile::parse(
        "FROM scratch\nRUN --mount=type=bind,source=app.txt,target=/mnt/app.txt cat /mnt/app.txt\n",
    )
    .unwrap();
    let plan = BuildPlan::compile(&df, &BuildOptions::default()).unwrap();
    let step = &plan.stages[0].steps[0];

    let err = compute_step_cache_key::<LocalDirStore>(
        &StepParent::Scratch,
        &plan.target_platform,
        step,
        None,
    )
    .unwrap_err();
    assert!(
        matches!(err, ImageError::BuildPlan(_)),
        "expected fail-closed BuildPlan error when bind source is missing, got {err:?}"
    );
}

#[test]
fn build_cache_store_persistence_sharing_modes_and_gc_roots() {
    let tmp = temp_dir("cache-store");
    let store_dir = tmp.path().join("blobs");
    let state_dir = tmp.path().join("cache-state");
    let blob_store = LocalDirStore::open(&store_dir).unwrap();

    let mut ov1 = ImageOverlay::new();
    ov1.write_file("/wheel.whl", b"wheel-v1".to_vec()).unwrap();
    let tree_v1 = commit_overlay(&blob_store, &ov1);

    let mut ov2 = ImageOverlay::new();
    ov2.write_file("/wheel.whl", b"wheel-v2".to_vec()).unwrap();
    let tree_v2 = commit_overlay(&blob_store, &ov2);

    let plat = TargetPlatform::new("linux", "amd64", None);
    let key_uv = CacheMountKey::new(100, "uv-cache", plat.clone());
    let key_cargo = CacheMountKey::new(100, "cargo-cache", plat);

    {
        let cache = BuildCacheStore::open(&state_dir).unwrap();

        // Shared commit.
        let l1 = cache.acquire(&key_uv, CacheSharing::Shared, false).unwrap();
        assert_eq!(l1.base_blob(), None);
        cache.commit(l1, tree_v1).unwrap();

        // Read-only rejection.
        let l_ro = cache.acquire(&key_uv, CacheSharing::Shared, true).unwrap();
        assert!(matches!(
            cache.commit(l_ro, tree_v2),
            Err(ImageError::BuildPlan(_))
        ));

        // Private concurrent leases both observe tree_v1 without mutating shared state on drop.
        let p1 = cache
            .acquire(&key_uv, CacheSharing::Private, false)
            .unwrap();
        let p2 = cache
            .acquire(&key_uv, CacheSharing::Private, false)
            .unwrap();
        assert!(!p1.had_concurrent_private_holder());
        assert!(p2.had_concurrent_private_holder());
        assert_eq!(p1.base_blob(), Some(tree_v1));
        assert_eq!(p2.base_blob(), Some(tree_v1));
        drop(p2);
        cache.commit(p1, tree_v2).unwrap();
        assert_eq!(cache.get(&key_uv), Some(tree_v2));

        // Locked serialization across threads.
        let locked1 = cache
            .acquire(&key_cargo, CacheSharing::Locked, false)
            .unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let second_done = Arc::new(AtomicBool::new(false));
        let cache_bg = cache.clone();
        let key_bg = key_cargo.clone();
        let barrier_bg = Arc::clone(&barrier);
        let done_bg = Arc::clone(&second_done);

        let handle = thread::spawn(move || {
            barrier_bg.wait();
            let locked2 = cache_bg
                .acquire(&key_bg, CacheSharing::Locked, false)
                .unwrap();
            let base = locked2.base_blob();
            cache_bg.commit(locked2, tree_v2).unwrap();
            done_bg.store(true, Ordering::SeqCst);
            base
        });

        barrier.wait();
        thread::sleep(Duration::from_millis(20));
        assert!(!second_done.load(Ordering::SeqCst));
        cache.commit(locked1, tree_v1).unwrap();
        assert_eq!(handle.join().unwrap(), Some(tree_v1));
    }

    // Reopen from disk and verify persisted entries and GC roots.
    let reopened = BuildCacheStore::open(&state_dir).unwrap();
    assert_eq!(reopened.get(&key_uv), Some(tree_v2));
    assert_eq!(reopened.get(&key_cargo), Some(tree_v2));
    assert_eq!(reopened.gc_roots(), vec![tree_v2]);
    assert_eq!(reopened.list_keys(100), vec![key_cargo, key_uv]);
}
