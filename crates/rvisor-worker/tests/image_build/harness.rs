use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rvisor_blob::{BlobId, BlobStore, LocalDirStore};
use rvisor_image::{
    ImageConfig, ImageError, ImageOverlay, ImageReader, IngestOptions, RunStepContext,
    RunStepOutput, StepRunner, apply_overlay_to_image, ingest_build_context, ingest_dir,
};
use rvisor_protocol::JobId;
use rvisor_worker::{
    StepNetwork, StepSandbox, StepSandboxError, StepSandboxExit, StepSandboxRequest,
};

pub(crate) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub(crate) fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-worker-imgbuild-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(crate) fn dir_entries(dir: &Path) -> Vec<PathBuf> {
    if !dir.exists() {
        return Vec::new();
    }
    fs::read_dir(dir)
        .expect("read_dir")
        .map(|entry| entry.expect("dir entry").path())
        .collect()
}

pub(crate) fn build_base_image(store: &LocalDirStore, root: &Path) -> BlobId {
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

pub(crate) fn test_job_id(seq: u64) -> JobId {
    JobId {
        shard: 1,
        sequence: seq,
    }
}

/// Multi-stage runner that writes a large dead intermediate artifact in stage 0
/// alongside a small final binary copied into stage 1.
pub(crate) struct MultiStageDeadArtifactRunner {
    pub(crate) fail_on_run: bool,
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RecordedSandboxRequest {
    pub(crate) image: BlobId,
    pub(crate) export_blob_dir: Option<PathBuf>,
    pub(crate) argv: Vec<String>,
    pub(crate) env: Vec<String>,
    pub(crate) cwd: String,
    pub(crate) network: StepNetwork,
}

pub(crate) type SandboxHandler = Box<
    dyn Fn(&StepSandboxRequest<'_>, &dyn BlobStore) -> Result<StepSandboxExit, StepSandboxError>
        + Send
        + Sync,
>;

pub(crate) struct FakeStepSandbox {
    store: Arc<dyn BlobStore>,
    requests: Mutex<Vec<RecordedSandboxRequest>>,
    handler: SandboxHandler,
}

impl FakeStepSandbox {
    pub(crate) fn new(store: Arc<dyn BlobStore>, handler: SandboxHandler) -> Self {
        Self {
            store,
            requests: Mutex::new(Vec::new()),
            handler,
        }
    }

    pub(crate) fn requests(&self) -> Vec<RecordedSandboxRequest> {
        self.requests.lock().expect("lock requests").clone()
    }

    pub(crate) fn clear_requests(&self) {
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

pub(crate) fn commit_sandbox_overlay(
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

pub(crate) fn make_spec_for_dockerfile(
    store: &LocalDirStore,
    ctx_dir: &Path,
    dockerfile: &str,
    base_id: BlobId,
) -> BlobId {
    fs::create_dir_all(ctx_dir).expect("mkdir context");
    fs::write(ctx_dir.join("Dockerfile"), dockerfile).expect("write Dockerfile");
    let ctx =
        ingest_build_context(store, ctx_dir, &IngestOptions::default()).expect("ingest context");
    let spec =
        rvisor_image::ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:test", base_id);
    let (spec_id, _) = spec.store(store).expect("store spec");
    spec_id
}

/// Write an executable script via a short-lived `/bin/sh` child so the
/// multi-threaded test process never holds a writable fd to the script
/// (avoiding the Linux `fork`+`exec` `ETXTBSY` race across parallel tests).
#[cfg(unix)]
pub(crate) fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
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
