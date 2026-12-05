use std::fs;
use std::net::SocketAddr;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process_group};
use rvisor_blob::{BlobId, LocalDirStore};
use rvisor_image::{BuildIndex, ImageBuildReceipt, ImageReader};
use rvisor_infra_log::{JobState, LogClient};
use rvisor_protocol::{
    AffinityHint, CreateFlags, CreateMode, ExitReason, JobCreateRequest, JobId, JobKind,
    JobRuntime, JobTier, PreemptionOutcome, RECORD_VERSION,
};

use crate::harness::{new_temp_dir, now_unix_ms, put_run_free_build_spec, wait_until};

struct ProcGroupGuard(Option<Child>);

impl ProcGroupGuard {
    fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .process_group(0)
            .spawn()
            .expect("spawn child");
        Self(Some(child))
    }
}

impl Drop for ProcGroupGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = kill_process_group(Pid::from_child(&child), Signal::KILL);
            let _ = child.wait();
        }
    }
}

fn scheduler_bin() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let worker = PathBuf::from(env!("CARGO_BIN_EXE_rvisor-worker"));
        let dir = worker.parent().expect("profile dir").to_path_buf();
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut cmd = Command::new(env!("CARGO"));
        cmd.current_dir(root)
            .args(["build", "-p", "rvisor-infra-scheduler"]);
        if dir.file_name().is_some_and(|n| n == "release") {
            cmd.arg("--release");
        }
        let status = cmd.status().expect("build rvisor-infra-scheduler");
        assert!(status.success(), "building scheduler failed: {status}");
        dir.join("rvisor-infra-scheduler")
    })
    .clone()
}

fn wait_for_addr(path: &Path) -> SocketAddr {
    wait_until(Duration::from_secs(10), || {
        fs::read_to_string(path).ok()?.trim().parse().ok()
    })
    .unwrap_or_else(|| panic!("address file {} did not appear", path.display()))
}

#[test]
fn end_to_end_scheduler_and_worker_build_records_exit_with_result() {
    let tmp = new_temp_dir("imgbuild-e2e");
    let sched_dir = tmp.path().join("sched");
    let blob_dir = tmp.path().join("blobs");
    let journal_dir = tmp.path().join("journal");
    fs::create_dir_all(&sched_dir).expect("mkdir sched");
    fs::create_dir_all(&blob_dir).expect("mkdir blobs");
    fs::create_dir_all(&journal_dir).expect("mkdir journal");

    let store = LocalDirStore::open(&blob_dir).expect("open blob store");
    let spec_id = put_run_free_build_spec(&store, tmp.path(), "e2e");

    let sched_addr_file = tmp.path().join("sched.addr");
    let _scheduler = ProcGroupGuard::spawn(
        Command::new(scheduler_bin())
            .args(["--listen", "127.0.0.1:0", "--lease-duration-ms", "60000"])
            .arg("--state-dir")
            .arg(&sched_dir)
            .arg("--addr-file")
            .arg(&sched_addr_file),
    );
    let sched_addr = wait_for_addr(&sched_addr_file);

    let _worker = ProcGroupGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
            .arg("--control-plane")
            .arg(sched_addr.to_string())
            .args(["--listen", "127.0.0.1:0"])
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--journal-dir")
            .arg(&journal_dir)
            .arg("--warden-bin")
            .arg(tmp.path().join("no-warden")),
    );

    let mut log = LogClient::connect(sched_addr, Duration::from_secs(5)).expect("connect log");
    let joined = wait_until(Duration::from_secs(15), || {
        let workers = log.list_workers().ok()?;
        (!workers.is_empty()).then_some(())
    });
    assert!(joined.is_some(), "real worker did not join real scheduler");

    let now = now_unix_ms();
    let req = JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: spec_id.tag,
        kind: JobKind::ImageBuild,
        runtime: JobRuntime::Warden,
        shape_class: 1,
        tenant_id: 9,
        request_id: [0x9A; 16],
        manifest_digest: [0u8; 32],
        spec_digest: spec_id.digest,
        cpu_millis: 500,
        memory_mib: 128,
        deadline_unix_ms: now + 60_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Terminate,
            false,
        ),
        policy_id: 1,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    };
    let job_id = log
        .append_create(None, req, now)
        .expect("append_create rpc")
        .expect("append_create")
        .job_id;

    let final_status = wait_until(Duration::from_secs(20), || {
        let status = log.query_job(job_id).ok()?;
        (status.state == JobState::Exited).then_some(status)
    })
    .expect("image build job did not reach Exited in scheduler log");

    let exit = final_status.exit.expect("exit record present");
    assert_eq!(exit.reason, ExitReason::Exited);
    assert_eq!(exit.exit_code, 0);
    let receipt_id = final_status
        .result
        .expect("image build receipt BlobId recorded in log");
    assert_ne!(receipt_id, BlobId::ZERO);

    // Receipt and its referenced final image + build index are present in the shared store.
    let receipt = ImageBuildReceipt::load(&store, &receipt_id)
        .expect("load ImageBuildReceipt from shared store");
    let reader = ImageReader::load(&store, &receipt.image).expect("load built image");
    let ino = reader
        .resolve_path("/app/hello.txt")
        .expect("resolve /app/hello.txt")
        .expect("/app/hello.txt exists");
    assert_eq!(
        reader.read_file(&store, ino).expect("read /app/hello.txt"),
        b"hello-from-image-build"
    );
    let _ = BuildIndex::load(&store, &receipt.build_index).expect("load BuildIndex");
}
