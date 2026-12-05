use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use rvisor_blob::{BlobId, BlobStore, LocalDirStore};
use rvisor_image::{
    ImageBuildSpec, ImageOverlay, ImageReader, IngestOptions, apply_overlay_to_image,
    ingest_build_context,
};
use rvisor_infra_registry::{ManifestRegistry, NamedImageEntry};
use rvisor_protocol::{Attempt, JobId, PlacementEpoch, RuntimeStartColdBoot};
use tempfile::TempDir;

use super::{
    SupervisorArgs, build_image_build_runner, default_build_cache_dir, default_registry_dir,
    launch_image_build, parse_supervisor_args,
};
use crate::image_build::{
    StepMount, StepSandbox, StepSandboxError, StepSandboxExit, StepSandboxRequest,
};

fn commit_base_image(store: &dyn BlobStore, marker: &str) -> BlobId {
    let mut overlay = ImageOverlay::new();
    overlay
        .write_file("/etc/base-marker", marker.as_bytes().to_vec())
        .expect("write base marker");
    apply_overlay_to_image(store, None, &overlay, &IngestOptions::default())
        .expect("commit base image")
        .image_id
}

fn make_supervisor_args(
    root: &Path,
    build_cache_dir: Option<std::path::PathBuf>,
    registry_dir: Option<std::path::PathBuf>,
    tenant_id: u64,
) -> SupervisorArgs {
    SupervisorArgs {
        control_socket: root.join("ctl.sock"),
        blob_dir: root.join("blobs"),
        exit_journal: root.join("exit.journal"),
        job_dir: root.join("job.d"),
        build_cache_dir,
        registry_dir,
        tenant_id,
    }
}

fn make_start(seq: u64, spec_blob: BlobId) -> RuntimeStartColdBoot {
    RuntimeStartColdBoot {
        job_id: JobId::new(1, seq),
        worker_id: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        spec_blob,
        lease_deadline_ms: 30_000,
    }
}

struct CacheMarkerSandbox {
    shared_store: Arc<dyn BlobStore>,
    marker: String,
}

impl StepSandbox for CacheMarkerSandbox {
    fn run(&self, request: &StepSandboxRequest<'_>) -> Result<StepSandboxExit, StepSandboxError> {
        let cache_mount = request
            .mounts
            .iter()
            .find_map(|m| match m {
                StepMount::Cache(c) if c.target == "/cache/cargo" => Some(c),
                _ => None,
            })
            .ok_or_else(|| {
                StepSandboxError::Failed("expected /cache/cargo cache mount".to_owned())
            })?;

        let cache_file = cache_mount.host_dir.join("state.txt");
        let prior = match fs::read_to_string(&cache_file) {
            Ok(contents) => contents,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => "EMPTY".to_owned(),
            Err(err) => {
                return Err(StepSandboxError::Failed(format!(
                    "read cache file failed: {err}"
                )));
            }
        };
        fs::write(&cache_file, format!("{prior}|{}", self.marker))
            .map_err(|err| StepSandboxError::Failed(format!("write cache file failed: {err}")))?;

        let base_reader = ImageReader::load(self.shared_store.as_ref(), &request.image)
            .map_err(|err| StepSandboxError::Failed(err.to_string()))?;
        let mut overlay = ImageOverlay::new();
        overlay
            .write_file(
                "/out/cache-seen.txt",
                format!("prior={prior};marker={}", self.marker).into_bytes(),
            )
            .map_err(|err| StepSandboxError::Failed(err.to_string()))?;
        let committed = apply_overlay_to_image(
            self.shared_store.as_ref(),
            Some(&base_reader),
            &overlay,
            &IngestOptions::default(),
        )
        .map_err(|err| StepSandboxError::Failed(err.to_string()))?;

        Ok(StepSandboxExit {
            status: 0,
            image: Some(committed.image_id),
            output_tail: String::new(),
        })
    }
}

#[test]
fn parse_supervisor_args_supports_image_build_flags() {
    let raw: Vec<String> = [
        "--control-socket",
        "/tmp/ctl.sock",
        "--blob-dir",
        "/tmp/blobs",
        "--exit-journal",
        "/tmp/exit.journal",
        "--job-dir",
        "/tmp/job.d",
        "--build-cache-dir",
        "/tmp/cache",
        "--registry-dir",
        "/tmp/registry",
        "--tenant-id",
        "42",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    let parsed = parse_supervisor_args(&raw).expect("parse supervisor args");
    assert_eq!(parsed.control_socket, Path::new("/tmp/ctl.sock"));
    assert_eq!(parsed.blob_dir, Path::new("/tmp/blobs"));
    assert_eq!(parsed.exit_journal, Path::new("/tmp/exit.journal"));
    assert_eq!(parsed.job_dir, Path::new("/tmp/job.d"));
    assert_eq!(
        parsed.build_cache_dir.as_deref(),
        Some(Path::new("/tmp/cache"))
    );
    assert_eq!(
        parsed.registry_dir.as_deref(),
        Some(Path::new("/tmp/registry"))
    );
    assert_eq!(parsed.tenant_id, 42);

    let bad_tenant: Vec<String> = [
        "--control-socket",
        "/tmp/ctl.sock",
        "--blob-dir",
        "/tmp/blobs",
        "--exit-journal",
        "/tmp/exit.journal",
        "--job-dir",
        "/tmp/job.d",
        "--tenant-id",
        "not-a-number",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let err = parse_supervisor_args(&bad_tenant).expect_err("invalid tenant id must fail");
    assert!(err.contains("--tenant-id"), "{err}");
}

#[test]
fn build_image_build_runner_persists_build_cache_across_builds() {
    let tmp = TempDir::new().expect("tempdir");
    let blob_dir = tmp.path().join("blobs");
    let cache_dir = tmp.path().join("custom-build-cache");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(&blob_dir).expect("open blob store"));
    let base_id = commit_base_image(store.as_ref(), "cache-base");

    let args = make_supervisor_args(tmp.path(), Some(cache_dir.clone()), None, 77);

    // Build 1: uncached RUN with cache mount writes "EMPTY|build-1".
    let ctx1_dir = tmp.path().join("ctx1");
    fs::create_dir_all(&ctx1_dir).expect("mkdir ctx1");
    fs::write(
        ctx1_dir.join("Dockerfile"),
        "FROM base:test\nRUN --mount=type=cache,target=/cache/cargo echo build-1\n",
    )
    .expect("write Dockerfile 1");
    let ctx1 =
        ingest_build_context(store.as_ref(), &ctx1_dir, &IngestOptions::default()).expect("ctx1");
    let spec1 = ImageBuildSpec::new(ctx1.image_id)
        .with_stage_base_blob("base:test", base_id)
        .store(store.as_ref())
        .expect("store spec1")
        .0;

    let runner1 = build_image_build_runner(&args, Arc::clone(&store))
        .expect("build runner 1")
        .with_step_sandbox(Arc::new(CacheMarkerSandbox {
            shared_store: Arc::clone(&store),
            marker: "build-1".to_owned(),
        }));
    let out1 = runner1
        .execute_job_for_tenant(
            JobId::new(1, 1),
            77,
            spec1,
            Arc::new(AtomicBool::new(false)),
        )
        .expect("build 1 succeeds");
    let reader1 = ImageReader::load(store.as_ref(), &out1.final_image_id).expect("reader 1");
    let ino1 = reader1
        .resolve_path("/out/cache-seen.txt")
        .expect("resolve 1")
        .expect("cache-seen.txt 1");
    assert_eq!(
        reader1.read_file(store.as_ref(), ino1).expect("read 1"),
        b"prior=EMPTY;marker=build-1"
    );
    assert!(cache_dir.is_dir(), "build cache dir must be created");

    // Build 2: a fresh runner (simulating a new supervisor process) opening the same
    // persisted BuildCacheStore sees build 1's cached state.
    let ctx2_dir = tmp.path().join("ctx2");
    fs::create_dir_all(&ctx2_dir).expect("mkdir ctx2");
    fs::write(
        ctx2_dir.join("Dockerfile"),
        "FROM base:test\nRUN --mount=type=cache,target=/cache/cargo echo build-2\n",
    )
    .expect("write Dockerfile 2");
    let ctx2 =
        ingest_build_context(store.as_ref(), &ctx2_dir, &IngestOptions::default()).expect("ctx2");
    let spec2 = ImageBuildSpec::new(ctx2.image_id)
        .with_stage_base_blob("base:test", base_id)
        .store(store.as_ref())
        .expect("store spec2")
        .0;

    let runner2 = build_image_build_runner(&args, Arc::clone(&store))
        .expect("build runner 2")
        .with_step_sandbox(Arc::new(CacheMarkerSandbox {
            shared_store: Arc::clone(&store),
            marker: "build-2".to_owned(),
        }));
    let out2 = runner2
        .execute_job_for_tenant(
            JobId::new(1, 2),
            77,
            spec2,
            Arc::new(AtomicBool::new(false)),
        )
        .expect("build 2 succeeds");
    let reader2 = ImageReader::load(store.as_ref(), &out2.final_image_id).expect("reader 2");
    let ino2 = reader2
        .resolve_path("/out/cache-seen.txt")
        .expect("resolve 2")
        .expect("cache-seen.txt 2");
    assert_eq!(
        reader2.read_file(store.as_ref(), ino2).expect("read 2"),
        b"prior=EMPTY|build-1;marker=build-2"
    );
}

#[test]
fn launch_image_build_wires_named_registry_base_resolver_and_step_cache() {
    let tmp = TempDir::new().expect("tempdir");
    let blob_dir = tmp.path().join("blobs");
    let registry_dir = tmp.path().join("registry");
    let store = LocalDirStore::open(&blob_dir).expect("open blob store");
    let base_id = commit_base_image(&store, "tenant-99-base");

    let registry = ManifestRegistry::open(&registry_dir).expect("open registry");
    registry
        .put_named_image(NamedImageEntry {
            tenant_id: 99,
            name: "app-base".into(),
            image_blob: base_id,
            created_unix_ms: 0,
            updated_unix_ms: 0,
            description: None,
            labels: BTreeMap::new(),
        })
        .expect("put named image");
    drop(registry);

    let ctx_dir = tmp.path().join("ctx");
    fs::create_dir_all(&ctx_dir).expect("mkdir ctx");
    fs::write(
        ctx_dir.join("Dockerfile"),
        "FROM image:app-base\nCOPY payload.txt /app/payload.txt\n",
    )
    .expect("write Dockerfile");
    fs::write(ctx_dir.join("payload.txt"), b"hello-named-base").expect("write payload");
    let ctx = ingest_build_context(&store, &ctx_dir, &IngestOptions::default()).expect("ctx");

    // Build 1: resolves `FROM image:app-base` through NamedRegistryBaseResolver for tenant 99.
    let spec1_id = ImageBuildSpec::new(ctx.image_id)
        .store(&store)
        .expect("store spec1")
        .0;
    let args = make_supervisor_args(tmp.path(), None, Some(registry_dir.clone()), 99);
    let (rx1, _cancel1) = launch_image_build(&args, &make_start(1, spec1_id)).expect("launch 1");
    let out1 = rx1
        .recv_timeout(Duration::from_secs(10))
        .expect("recv 1")
        .expect("build 1 succeeds");
    assert_eq!(out1.cache_hits, 0);
    assert!(out1.cache_misses > 0);
    assert!(
        default_build_cache_dir(&blob_dir).is_dir(),
        "default build-cache directory must be initialized under blob_dir"
    );

    let reader = ImageReader::load(&store, &out1.final_image_id).expect("load final image");
    let base_ino = reader
        .resolve_path("/etc/base-marker")
        .expect("resolve base marker")
        .expect("base marker present");
    assert_eq!(
        reader
            .read_file(&store, base_ino)
            .expect("read base marker"),
        b"tenant-99-base"
    );
    let payload_ino = reader
        .resolve_path("/app/payload.txt")
        .expect("resolve payload")
        .expect("payload present");
    assert_eq!(
        reader.read_file(&store, payload_ino).expect("read payload"),
        b"hello-named-base"
    );

    // Build 2: repeated build with build 1's updated_cache_index hits the step cache.
    let spec2_id = ImageBuildSpec::new(ctx.image_id)
        .with_cache_index(out1.updated_cache_index)
        .store(&store)
        .expect("store spec2")
        .0;
    let (rx2, _cancel2) = launch_image_build(&args, &make_start(2, spec2_id)).expect("launch 2");
    let out2 = rx2
        .recv_timeout(Duration::from_secs(10))
        .expect("recv 2")
        .expect("build 2 succeeds");
    assert!(out2.cache_hits > 0, "expected cache hits on repeated build");
    assert_eq!(out2.cache_misses, 0, "expected zero cache misses");
    assert_eq!(out2.final_image_id, out1.final_image_id);

    // Tenant isolation: tenant 100 cannot resolve tenant 99's named image.
    let other_tenant_args = make_supervisor_args(tmp.path(), None, Some(registry_dir), 100);
    let (rx3, _cancel3) =
        launch_image_build(&other_tenant_args, &make_start(3, spec1_id)).expect("launch 3");
    let err3 = rx3
        .recv_timeout(Duration::from_secs(10))
        .expect("recv 3")
        .expect_err("other tenant must not resolve tenant 99 named image");
    assert!(
        err3.to_string().contains("not found for tenant 100"),
        "unexpected error: {err3}"
    );
}

#[test]
fn launch_image_build_auto_discovers_colocated_registry_dir() {
    let tmp = TempDir::new().expect("tempdir");
    let blob_dir = tmp.path().join("blobs");
    let store = LocalDirStore::open(&blob_dir).expect("open blob store");
    let base_id = commit_base_image(&store, "auto-discovered");

    let registry =
        ManifestRegistry::open(default_registry_dir(&blob_dir)).expect("open colocated registry");
    registry
        .put_named_image(NamedImageEntry {
            tenant_id: 5,
            name: "auto-base".into(),
            image_blob: base_id,
            created_unix_ms: 0,
            updated_unix_ms: 0,
            description: None,
            labels: BTreeMap::new(),
        })
        .expect("put auto-base");
    drop(registry);

    let ctx_dir = tmp.path().join("ctx");
    fs::create_dir_all(&ctx_dir).expect("mkdir ctx");
    fs::write(
        ctx_dir.join("Dockerfile"),
        "FROM image:auto-base\nENV A=1\n",
    )
    .expect("write Dockerfile");
    let ctx = ingest_build_context(&store, &ctx_dir, &IngestOptions::default()).expect("ctx");
    let spec_id = ImageBuildSpec::new(ctx.image_id)
        .store(&store)
        .expect("store spec")
        .0;

    // registry_dir = None -> auto-discovers `<blob_dir>/registry`.
    let args = make_supervisor_args(tmp.path(), None, None, 5);
    let (rx, _cancel) = launch_image_build(&args, &make_start(1, spec_id)).expect("launch");
    let out = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("recv")
        .expect("build succeeds via auto-discovered registry");
    let reader = ImageReader::load(&store, &out.final_image_id).expect("load final image");
    let ino = reader
        .resolve_path("/etc/base-marker")
        .expect("resolve base marker")
        .expect("base marker present");
    assert_eq!(
        reader.read_file(&store, ino).expect("read base marker"),
        b"auto-discovered"
    );
}
