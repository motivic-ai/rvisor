#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]

//! Acceptance join tests for real-guest `ImageBuildJobRunner` execution via
//! `WardenStepSandbox` (`rvisor-warden --image ... --export-root ...`).
//!
//! Uses the static musl `busybox` fixture built by `cargo xtask fixtures`
//! (invoked automatically by `cargo xtask test rvisor-warden image_build_run`).

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobClass, BlobId, BlobStore, IndexKind, LocalDirStore};
use rvisor_image::{
    ImageBuildReceipt, ImageBuildSpec, ImageConfig, ImageError, ImageReader, IngestOptions,
    ingest_build_context, ingest_dir,
};
use rvisor_protocol::JobId;
use rvisor_warden::guestfs_bridge::format_blob_id_hex;
use rvisor_worker::{
    ImageBuildConfig, ImageBuildError, ImageBuildJobRunner, StepNetwork, StepSandbox,
    StepSandboxError, StepSandboxExit, StepSandboxRequest, WardenStepSandbox,
};

const GUEST_TIMEOUT: Duration = Duration::from_secs(60);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-imgbuild-run-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-warden");
        Self(Some(child))
    }

    fn wait_output(mut self, timeout: Duration) -> Output {
        let deadline = Instant::now() + timeout;
        let child = self.0.as_mut().expect("child present");
        while child.try_wait().expect("try_wait").is_none() {
            assert!(Instant::now() < deadline, "rvisor-warden timed out");
            thread::sleep(Duration::from_millis(20));
        }
        self.0
            .take()
            .expect("child present")
            .wait_with_output()
            .expect("wait_with_output")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// The busybox fixture. Missing, it fails the test under `CI` or `cargo xtask
/// test` (which names the fixture directory) and skips it otherwise.
fn busybox_bytes() -> Option<Vec<u8>> {
    let (var, subdir) = if cfg!(target_arch = "x86_64") {
        ("RVISOR_X86_64_FIXTURES_DIR", "x86_64-linux-musl")
    } else {
        ("RVISOR_FIXTURES_DIR", "aarch64-linux-musl")
    };
    let configured = std::env::var_os(var).map(PathBuf::from);
    let dir = configured.clone().unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/fixtures")
            .join(subdir)
    });
    let bin = dir.join("busybox");
    match fs::read(&bin) {
        Ok(b) => Some(b),
        Err(_) if std::env::var_os("CI").is_some() || configured.is_some() => {
            panic!(
                "{} missing: run `cargo xtask fixtures` first",
                bin.display()
            );
        }
        Err(_) => {
            eprintln!(
                "SKIPPED: {} not built; run `cargo xtask fixtures` to enable image_build_run",
                bin.display()
            );
            None
        }
    }
}

fn warden_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rvisor-warden"))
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

fn build_busybox_base_image(store: &LocalDirStore, root_parent: &Path, busybox: &[u8]) -> BlobId {
    let root = root_parent.join("base-rootfs");
    let bin = root.join("bin");
    fs::create_dir_all(&bin).expect("mkdir base /bin");
    fs::create_dir_all(root.join("etc")).expect("mkdir base /etc");
    fs::create_dir_all(root.join("tmp")).expect("mkdir base /tmp");
    let bb_path = bin.join("busybox");
    fs::write(&bb_path, busybox).expect("write /bin/busybox");
    fs::set_permissions(&bb_path, fs::Permissions::from_mode(0o755)).expect("chmod busybox");
    for applet in ["sh", "cat", "mkdir", "sleep", "echo", "pwd", "printf"] {
        symlink("busybox", bin.join(applet)).expect("symlink busybox applet");
    }
    fs::write(root.join("etc/base-marker"), b"base-v1\n").expect("write base marker");

    ingest_dir(
        store,
        &root,
        ImageConfig {
            env: vec!["PATH=/bin".into(), "BASE_ENV=from-base".into()],
            ..ImageConfig::default()
        },
        &IngestOptions::default(),
    )
    .expect("ingest busybox base image")
    .image_id
}

fn store_spec(
    store: &LocalDirStore,
    ctx_dir: &Path,
    dockerfile: &str,
    extra_files: &[(&str, &[u8])],
    base_id: BlobId,
    cache_index: Option<BlobId>,
) -> BlobId {
    fs::create_dir_all(ctx_dir).expect("mkdir context");
    fs::write(ctx_dir.join("Dockerfile"), dockerfile).expect("write Dockerfile");
    for &(rel, bytes) in extra_files {
        let dest = ctx_dir.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).expect("mkdir context parent");
        }
        fs::write(&dest, bytes).expect("write context file");
    }
    let ctx =
        ingest_build_context(store, ctx_dir, &IngestOptions::default()).expect("ingest context");
    let mut spec = ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:test", base_id);
    if let Some(idx) = cache_index {
        spec = spec.with_cache_index(idx);
    }
    let (spec_id, _) = spec.store(store).expect("store ImageBuildSpec");
    spec_id
}

fn boot_and_cat(blob_dir: &Path, image_id: &BlobId, guest_path: &str) -> Vec<u8> {
    let out = ChildGuard::spawn(
        Command::new(warden_bin())
            .arg("--image")
            .arg(format_blob_id_hex(image_id))
            .arg("--blob-dir")
            .arg(blob_dir)
            .args(["--", "/bin/cat", guest_path]),
    )
    .wait_output(GUEST_TIMEOUT);
    assert!(
        out.status.success(),
        "boot image {} cat {guest_path} failed: status={} stderr={}",
        format_blob_id_hex(image_id),
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn read_image_file(store: &dyn BlobStore, image_id: &BlobId, path: &str) -> Vec<u8> {
    let reader = ImageReader::load(store, image_id).expect("load RVIM image");
    let ino = reader
        .resolve_path(path)
        .unwrap_or_else(|e| panic!("resolve {path}: {e}"))
        .unwrap_or_else(|| panic!("missing {path} in image"));
    reader
        .read_file(store, ino)
        .unwrap_or_else(|e| panic!("read {path}: {e}"))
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

struct CountingStepSandbox {
    inner: WardenStepSandbox,
    spawns: AtomicUsize,
}

impl CountingStepSandbox {
    fn new(inner: WardenStepSandbox) -> Self {
        Self {
            inner,
            spawns: AtomicUsize::new(0),
        }
    }

    fn spawns(&self) -> usize {
        self.spawns.load(Ordering::SeqCst)
    }

    fn reset(&self) {
        self.spawns.store(0, Ordering::SeqCst);
    }
}

impl StepSandbox for CountingStepSandbox {
    fn run(&self, request: &StepSandboxRequest<'_>) -> Result<StepSandboxExit, StepSandboxError> {
        self.spawns.fetch_add(1, Ordering::SeqCst);
        self.inner.run(request)
    }
}

/// Cases 1–4: two-stage real-guest build, final image inspection and live warden
/// boot, receipt verification, unchanged warm cache rebuild (0 warden spawns),
/// and single-step invalidation on editing the last command (1 warden spawn).
#[test]
fn two_stage_build_boots_final_image_verifies_receipt_and_cache_reuse() {
    let Some(busybox) = busybox_bytes() else {
        return;
    };
    let tmp = TempDir::new("two-stage");
    let shared_dir = tmp.path().join("shared");
    let scratch_dir = tmp.path().join("scratch");
    fs::create_dir_all(&scratch_dir).expect("mkdir scratch");
    let shared = Arc::new(LocalDirStore::open(&shared_dir).expect("open shared store"));
    let base_id = build_busybox_base_image(&shared, tmp.path(), &busybox);

    let sandbox = Arc::new(CountingStepSandbox::new(WardenStepSandbox::new(
        warden_bin(),
        &shared_dir,
        &scratch_dir,
    )));
    let runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(sandbox.clone());

    let df_v1 = r#"
FROM base:test AS builder
RUN mkdir -p /out && printf 'built-by-real-guest\n' > /out/artifact.txt

FROM base:test
COPY --from=builder /out/artifact.txt /app/artifact.txt
RUN printf 'release-v1\n' > /app/version.txt
"#;
    let spec1_id = store_spec(
        &shared,
        &tmp.path().join("ctx-v1"),
        df_v1,
        &[],
        base_id,
        None,
    );

    // Case 1: cold two-stage build with real guest RUN steps.
    let out1 = runner
        .execute_job(JobId::new(1, 1), spec1_id, Arc::new(AtomicBool::new(false)))
        .expect("cold two-stage build must succeed");

    assert_eq!(sandbox.spawns(), 2, "two uncached RUN steps must run");
    assert_eq!(out1.cache_hits, 0);
    assert_eq!(out1.cache_misses, 3);
    assert_eq!(out1.step_snapshots_written, 3);
    assert!(dir_entries(&scratch_dir).is_empty());

    assert_eq!(
        read_image_file(shared.as_ref(), &out1.final_image_id, "/app/artifact.txt"),
        b"built-by-real-guest\n"
    );
    assert_eq!(
        read_image_file(shared.as_ref(), &out1.final_image_id, "/app/version.txt"),
        b"release-v1\n"
    );

    // Boot the final published image digest with the real warden and read the file back.
    assert_eq!(
        boot_and_cat(&shared_dir, &out1.final_image_id, "/app/artifact.txt"),
        b"built-by-real-guest\n"
    );
    assert_eq!(
        boot_and_cat(&shared_dir, &out1.final_image_id, "/app/version.txt"),
        b"release-v1\n"
    );

    // Case 2: build receipt loads and matches final image, cache index, and step counts.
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

    // Case 3: unchanged rebuild using receipt1.build_index has 0 misses and 0 warden spawns.
    sandbox.reset();
    let spec2_id = store_spec(
        &shared,
        &tmp.path().join("ctx-v1-rebuilt"),
        df_v1,
        &[],
        base_id,
        Some(receipt1.build_index),
    );
    let out2 = runner
        .execute_job(JobId::new(1, 2), spec2_id, Arc::new(AtomicBool::new(false)))
        .expect("unchanged cached rebuild must succeed");

    assert_eq!(
        sandbox.spawns(),
        0,
        "warm rebuild must not start any warden process"
    );
    assert_eq!(out2.final_image_id, out1.final_image_id);
    assert_eq!(out2.cache_hits, 3);
    assert_eq!(out2.cache_misses, 0);
    assert_eq!(out2.step_snapshots_written, 0);
    let receipt2 =
        ImageBuildReceipt::load(shared.as_ref(), &out2.receipt_id).expect("load receipt2");
    assert_eq!(receipt2.image, out2.final_image_id);
    assert_eq!(receipt2.build_index, out2.updated_cache_index);
    assert_eq!(receipt2.cache_hits, 3);
    assert_eq!(receipt2.cache_misses, 0);

    // Case 4: edit only the last step's command -> 2 hits, 1 miss, exactly 1 warden spawn.
    sandbox.reset();
    let df_v2 = df_v1.replace("release-v1", "release-v2");
    let spec3_id = store_spec(
        &shared,
        &tmp.path().join("ctx-v2"),
        &df_v2,
        &[],
        base_id,
        Some(receipt2.build_index),
    );
    let out3 = runner
        .execute_job(JobId::new(1, 3), spec3_id, Arc::new(AtomicBool::new(false)))
        .expect("edited last step rebuild must succeed");

    assert_eq!(
        sandbox.spawns(),
        1,
        "editing only the last step must start exactly one warden"
    );
    assert_eq!(out3.cache_hits, 2);
    assert_eq!(out3.cache_misses, 1);
    assert_eq!(out3.step_snapshots_written, 1);
    assert!(dir_entries(&scratch_dir).is_empty());

    assert_eq!(
        read_image_file(shared.as_ref(), &out3.final_image_id, "/app/artifact.txt"),
        b"built-by-real-guest\n"
    );
    assert_eq!(
        read_image_file(shared.as_ref(), &out3.final_image_id, "/app/version.txt"),
        b"release-v2\n"
    );
    assert_eq!(
        boot_and_cat(&shared_dir, &out3.final_image_id, "/app/version.txt"),
        b"release-v2\n"
    );
}

/// Case 5: isolated per-build step store (`--export-blob-dir`): a `RUN` following a
/// `COPY` reads the copied file from the step store layered over the shared store,
/// and after the build the final image is self-contained in the shared store alone.
#[test]
fn isolated_step_store_copy_then_run_and_shared_only_read() {
    let Some(busybox) = busybox_bytes() else {
        return;
    };
    let tmp = TempDir::new("isolated-step-store");
    let shared_dir = tmp.path().join("shared");
    let step_root = tmp.path().join("step-stores");
    let scratch_dir = tmp.path().join("scratch");
    fs::create_dir_all(&step_root).expect("mkdir step_root");
    fs::create_dir_all(&scratch_dir).expect("mkdir scratch");
    let shared = Arc::new(LocalDirStore::open(&shared_dir).expect("open shared store"));
    let base_id = build_busybox_base_image(&shared, tmp.path(), &busybox);

    let df = r#"
FROM base:test AS builder
COPY src/input.txt /src/input.txt
RUN mkdir -p /out && /bin/cat /src/input.txt > /out/combined.txt && printf 'processed-by-run\n' >> /out/combined.txt

FROM base:test
COPY --from=builder /out/combined.txt /app/combined.txt
"#;
    let spec_id = store_spec(
        &shared,
        &tmp.path().join("ctx"),
        df,
        &[("src/input.txt", b"copied-payload\n")],
        base_id,
        None,
    );

    let runner = ImageBuildJobRunner::new(
        shared.clone(),
        ImageBuildConfig::default().with_step_store_root(&step_root),
    )
    .with_step_sandbox(Arc::new(WardenStepSandbox::new(
        warden_bin(),
        &shared_dir,
        &scratch_dir,
    )));

    let outcome = runner
        .execute_job(JobId::new(2, 1), spec_id, Arc::new(AtomicBool::new(false)))
        .expect("isolated step store build must succeed");

    assert!(
        outcome.copied_out_blobs > 0,
        "final closure must be copied out from isolated step store"
    );
    assert!(
        dir_entries(&step_root).is_empty(),
        "isolated step store directory must be cleaned up"
    );
    assert!(dir_entries(&scratch_dir).is_empty());

    let expected = b"copied-payload\nprocessed-by-run\n";
    assert_eq!(
        read_image_file(
            shared.as_ref(),
            &outcome.final_image_id,
            "/app/combined.txt"
        ),
        expected
    );
    // Boot directly from the shared store alone (step store is already deleted).
    assert_eq!(
        boot_and_cat(&shared_dir, &outcome.final_image_id, "/app/combined.txt"),
        expected
    );
}

/// Case 6: `ENV`, in-scope `ARG` overrides (via `--env`), and `WORKDIR` / explicit
/// `--cwd` reach the real guest and are reflected in its working directory and
/// environment variables.
#[test]
fn env_and_workdir_reach_guest_run_step() {
    let Some(busybox) = busybox_bytes() else {
        return;
    };
    let tmp = TempDir::new("env-workdir");
    let shared_dir = tmp.path().join("shared");
    let scratch_dir = tmp.path().join("scratch");
    fs::create_dir_all(&scratch_dir).expect("mkdir scratch");
    let shared = Arc::new(LocalDirStore::open(&shared_dir).expect("open shared store"));
    let base_id = build_busybox_base_image(&shared, tmp.path(), &busybox);

    // (a) In-scope `ARG` with build-arg override reaches the guest only through `--env`
    //     and must not persist into the final image's `ImageConfig::env`.
    let df = r#"
FROM base:test
ARG BUILD_ARG=default-arg
WORKDIR /work/nested
ENV BUILD_TAG=alpha-42
RUN printf 'cwd=%s\nbase=%s\ntag=%s\narg=%s\n' "$(pwd)" "$BASE_ENV" "$BUILD_TAG" "$BUILD_ARG" > report.txt
"#;
    let ctx_dir = tmp.path().join("ctx");
    fs::create_dir_all(&ctx_dir).expect("mkdir context");
    fs::write(ctx_dir.join("Dockerfile"), df).expect("write Dockerfile");
    let ctx = ingest_build_context(shared.as_ref(), &ctx_dir, &IngestOptions::default())
        .expect("ingest context");
    let spec = ImageBuildSpec::new(ctx.image_id)
        .with_stage_base_blob("base:test", base_id)
        .with_build_arg("BUILD_ARG", "override-99");
    let (spec_id, _) = spec.store(shared.as_ref()).expect("store ImageBuildSpec");

    let sandbox = WardenStepSandbox::new(warden_bin(), &shared_dir, &scratch_dir);
    let runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(Arc::new(sandbox.clone()));

    let outcome = runner
        .execute_job(JobId::new(3, 1), spec_id, Arc::new(AtomicBool::new(false)))
        .expect("ENV + ARG + WORKDIR build must succeed");

    assert!(dir_entries(&scratch_dir).is_empty());
    let expected = b"cwd=/work/nested\nbase=from-base\ntag=alpha-42\narg=override-99\n";
    assert_eq!(
        read_image_file(
            shared.as_ref(),
            &outcome.final_image_id,
            "/work/nested/report.txt"
        ),
        expected
    );
    let reader = ImageReader::load(shared.as_ref(), &outcome.final_image_id).expect("load final");
    assert_eq!(reader.config().working_dir, "/work/nested");
    assert!(
        reader
            .config()
            .env
            .iter()
            .any(|e| e == "BUILD_TAG=alpha-42"),
        "expected BUILD_TAG=alpha-42 in {:?}",
        reader.config().env
    );
    assert!(
        !reader
            .config()
            .env
            .iter()
            .any(|e| e.starts_with("BUILD_ARG=")),
        "ARG override must not persist into final ImageConfig::env: {:?}",
        reader.config().env
    );

    // (b) Direct `WardenStepSandbox::run` with `cwd` differing from the image's configured
    //     working directory (unset on `base_id`), proving `--cwd` reaches the guest.
    let base_reader = ImageReader::load(shared.as_ref(), &base_id).expect("load base");
    assert!(
        base_reader.config().working_dir.is_empty(),
        "base image working_dir expected empty, got {:?}",
        base_reader.config().working_dir
    );
    let cancel = AtomicBool::new(false);
    let direct_req = StepSandboxRequest {
        image: base_id,
        export_blob_dir: None,
        argv: vec![
            "/bin/sh".into(),
            "-c".into(),
            "pwd > /direct-cwd.txt".into(),
        ],
        env: vec!["PATH=/bin".into()],
        cwd: "/tmp",
        network: StepNetwork::None,
        cancel: &cancel,
        deadline: None,
    };
    let direct_exit = sandbox
        .run(&direct_req)
        .expect("direct WardenStepSandbox::run with cwd=/tmp must succeed");
    assert_eq!(
        direct_exit.status, 0,
        "direct run failed: {:?}",
        direct_exit.output_tail
    );
    let exported_id = direct_exit
        .image
        .expect("direct run must export a root image");
    assert!(dir_entries(&scratch_dir).is_empty());
    assert_eq!(
        read_image_file(shared.as_ref(), &exported_id, "/direct-cwd.txt"),
        b"/tmp\n"
    );
}

/// Case 7: a `RUN` whose guest exits 3 fails with `ImageBuildError::Execution`
/// naming status 3 and caches nothing so a rebuild executes the step again.
#[test]
fn failing_run_exits_3_and_is_not_cached() {
    let Some(busybox) = busybox_bytes() else {
        return;
    };
    let tmp = TempDir::new("exit-3");
    let shared_dir = tmp.path().join("shared");
    let scratch_dir = tmp.path().join("scratch");
    fs::create_dir_all(&scratch_dir).expect("mkdir scratch");
    let shared = Arc::new(LocalDirStore::open(&shared_dir).expect("open shared store"));
    let base_id = build_busybox_base_image(&shared, tmp.path(), &busybox);

    let df = r#"
FROM base:test
RUN printf 'guest-exit-3-marker\n' >&2; exit 3
"#;
    let spec_id = store_spec(&shared, &tmp.path().join("ctx"), df, &[], base_id, None);
    let indices_before = build_index_ids_in_store(&shared);

    let sandbox = Arc::new(CountingStepSandbox::new(WardenStepSandbox::new(
        warden_bin(),
        &shared_dir,
        &scratch_dir,
    )));
    let runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(sandbox.clone());

    let err1 = runner
        .execute_job(JobId::new(4, 1), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("exit 3 RUN must fail");
    let msg1 = match err1 {
        ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
        other => panic!("expected Execution(BuildPlan), got {other:?}"),
    };
    assert!(
        msg1.contains("status 3"),
        "error must name status 3: {msg1:?}"
    );
    assert!(
        msg1.contains("guest-exit-3-marker"),
        "error must include guest stderr tail: {msg1:?}"
    );
    assert_eq!(sandbox.spawns(), 1);
    assert_eq!(
        build_index_ids_in_store(&shared),
        indices_before,
        "failed step must not persist a BuildIndex"
    );
    assert!(dir_entries(&scratch_dir).is_empty());

    // Rebuilding the same spec runs the failing step again.
    let err2 = runner
        .execute_job(JobId::new(4, 2), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("second attempt must also fail");
    assert!(matches!(err2, ImageBuildError::Execution(_)));
    assert_eq!(
        sandbox.spawns(),
        2,
        "failed step must not be cached and must execute again on rebuild"
    );
    assert!(dir_entries(&scratch_dir).is_empty());
}

struct CancelJoinGuard<T> {
    cancel: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<T>>,
}

impl<T> CancelJoinGuard<T> {
    fn new(cancel: Arc<AtomicBool>, handle: thread::JoinHandle<T>) -> Self {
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
            .expect("join cancelled build")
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

/// Case 8: cancelling during a long `RUN` returns `ImageBuildError::Cancelled`,
/// kills and reaps the real `rvisor-warden` process, and leaves the stores clean
/// so a subsequent build succeeds.
#[test]
fn cancel_during_long_run_kills_warden_and_subsequent_build_succeeds() {
    let Some(busybox) = busybox_bytes() else {
        return;
    };
    let tmp = TempDir::new("cancel-long-run");
    let shared_dir = tmp.path().join("shared");
    let step_root = tmp.path().join("step-stores");
    let scratch_dir = tmp.path().join("scratch");
    fs::create_dir_all(&step_root).expect("mkdir step_root");
    fs::create_dir_all(&scratch_dir).expect("mkdir scratch");
    let shared = Arc::new(LocalDirStore::open(&shared_dir).expect("open shared store"));
    let base_id = build_busybox_base_image(&shared, tmp.path(), &busybox);

    // Thin exec wrapper that records the exact PID before exec'ing the real rvisor-warden
    // in place (same PID, identical arguments). Written via a short-lived `/bin/sh` child
    // so this multi-threaded test binary never holds a writable fd to it (no `ETXTBSY`).
    let pid_file = tmp.path().join("warden.pid");
    let wrapper = tmp.path().join("warden-exec-wrapper.sh");
    {
        use std::io::Write;
        let body = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$$\" > \"{p}.tmp\"\n/bin/mv \"{p}.tmp\" \"{p}\"\nexec \"{w}\" \"$@\"\n",
            p = pid_file.display(),
            w = warden_bin().display(),
        );
        let mut child = Command::new("/bin/sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "write-wrapper"])
            .arg(&wrapper)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn /bin/sh to write wrapper");
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(body.as_bytes())
            .expect("write wrapper body");
        let out = child.wait_with_output().expect("wait write-wrapper");
        assert!(
            out.status.success(),
            "write wrapper failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let long_df = r#"
FROM base:test
RUN echo guest-ready; exec /bin/sleep 60
"#;
    let long_spec_id = store_spec(
        &shared,
        &tmp.path().join("ctx-long"),
        long_df,
        &[],
        base_id,
        None,
    );

    let runner = Arc::new(
        ImageBuildJobRunner::new(
            shared.clone(),
            ImageBuildConfig::default().with_step_store_root(&step_root),
        )
        .with_step_sandbox(Arc::new(WardenStepSandbox::new(
            &wrapper,
            &shared_dir,
            &scratch_dir,
        ))),
    );

    let cancel = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let runner_bg = Arc::clone(&runner);
    let cancel_bg = Arc::clone(&cancel);
    let done_bg = Arc::clone(&done);
    let build_guard = CancelJoinGuard::new(
        Arc::clone(&cancel),
        thread::spawn(move || {
            let res = runner_bg.execute_job(JobId::new(5, 1), long_spec_id, cancel_bg);
            done_bg.store(true, Ordering::Release);
            res
        }),
    );

    // Wait until the real warden has booted the guest and the guest printed `guest-ready`.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut observed_pid: Option<u32> = None;
    let mut saw_ready = false;
    while Instant::now() < deadline {
        if observed_pid.is_none()
            && let Ok(text) = fs::read_to_string(&pid_file)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            observed_pid = Some(pid);
        }
        if !saw_ready {
            for entry in dir_entries(&scratch_dir) {
                if let Ok(log) = fs::read_to_string(entry.join("output.log"))
                    && log.contains("guest-ready")
                {
                    saw_ready = true;
                    break;
                }
            }
        }
        if observed_pid.is_some() && saw_ready {
            break;
        }
        if done.load(Ordering::Acquire) {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    if !saw_ready || observed_pid.is_none() {
        cancel.store(true, Ordering::Release);
        let early = build_guard.join();
        panic!(
            "guest did not become ready before cancel (pid={observed_pid:?}, saw_ready={saw_ready}, result={early:?})"
        );
    }

    let warden_pid = observed_pid.expect("warden pid");
    let proc_path = PathBuf::from(format!("/proc/{warden_pid}"));
    assert!(
        proc_path.exists(),
        "real rvisor-warden pid {warden_pid} must be alive before cancellation"
    );

    cancel.store(true, Ordering::Release);
    let err = build_guard
        .join()
        .expect_err("cancelled build must return Err");
    assert!(
        matches!(err, ImageBuildError::Cancelled),
        "expected ImageBuildError::Cancelled, got {err:?}"
    );
    assert!(
        !proc_path.exists(),
        "cancelled rvisor-warden pid {warden_pid} must be killed and reaped"
    );
    assert!(dir_entries(&scratch_dir).is_empty());
    assert!(dir_entries(&step_root).is_empty());

    // A following build on the exact same stores succeeds.
    let ok_df = r#"
FROM base:test
RUN mkdir -p /out && printf 'after-cancel-ok\n' > /out/ok.txt
"#;
    let ok_spec_id = store_spec(
        &shared,
        &tmp.path().join("ctx-ok"),
        ok_df,
        &[],
        base_id,
        None,
    );
    let follow_runner = ImageBuildJobRunner::new(
        shared.clone(),
        ImageBuildConfig::default().with_step_store_root(&step_root),
    )
    .with_step_sandbox(Arc::new(WardenStepSandbox::new(
        warden_bin(),
        &shared_dir,
        &scratch_dir,
    )));
    let outcome = follow_runner
        .execute_job(
            JobId::new(5, 2),
            ok_spec_id,
            Arc::new(AtomicBool::new(false)),
        )
        .expect("follow-up build on same stores must succeed");

    assert_eq!(
        read_image_file(shared.as_ref(), &outcome.final_image_id, "/out/ok.txt"),
        b"after-cancel-ok\n"
    );
    assert_eq!(
        boot_and_cat(&shared_dir, &outcome.final_image_id, "/out/ok.txt"),
        b"after-cancel-ok\n"
    );
    assert!(dir_entries(&scratch_dir).is_empty());
    assert!(dir_entries(&step_root).is_empty());
}
