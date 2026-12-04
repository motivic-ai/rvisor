#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! Black-box integration tests for `rvisor-worker --personality image-build`
//! driven by a real `rvisor-worker` process against a mock control plane.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::process::{Pid, Signal, kill_process_group};
use rvisor_blob::{
    BlobClass, BlobId, BlobStore, BlobTag, ColdBootSpec, HashAlgorithm, LocalDirStore,
};
use rvisor_image::{
    BuildIndex, ImageBuildReceipt, ImageBuildSpec, ImageConfig, ImageReader, IngestOptions,
    ingest_build_context, ingest_dir,
};
use rvisor_infra_log::{JobState, LogClient};
use rvisor_protocol::{
    AdmitDecision, AffinityHint, Attempt, CancelRequest, CancelStatus, CreateFlags, CreateMode,
    DrainRequest, ExitReason, ExitRecord, ExitReport, FrameHeader, JobCreateRequest, JobId,
    JobKind, JobLimits, JobRuntime, JobTier, JoinResponse, LeaderTerm, LeaseTerm, PROTOCOL_VERSION,
    PlacementEpoch, PreemptionOutcome, RECORD_VERSION, ReadyOutcome, SnapshotMode, SnapshotParts,
    SnapshotRequest, SnapshotStatus, SpawnBatch, SpawnItem, SpawnMode, SpawnSource,
    TerminateRequest, TerminateStatus, WardenControlMessage, WardenTerminate, WorkerMessage,
};
use rvisor_warden_control::{ControlCommand, ExitJournal, WardenControlServer};

const STOP_WAIT: Duration = Duration::from_secs(3);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Stack {
    worker: Option<Child>,
    cp: TcpListener,
    store: LocalDirStore,
    warden_bin: PathBuf,
    tmp: TempDir,
}

impl Drop for Stack {
    fn drop(&mut self) {
        if let Ok(entries) = fs::read_dir(self.journal_dir()) {
            for sock in entries.flatten().map(|e| e.path()) {
                if sock.extension().is_some_and(|ext| ext == "sock") {
                    stop_supervisor(&sock);
                }
            }
        }
        if let Some(mut worker) = self.worker.take() {
            let _ = kill_process_group(Pid::from_child(&worker), Signal::KILL);
            let _ = worker.wait();
        }
    }
}

fn stop_supervisor(sock: &Path) {
    let Ok(mut conn) = UnixStream::connect(sock) else {
        return;
    };
    let terminate = WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 });
    let _ = conn.write_all(&terminate.encode_frame(1).unwrap());
    let _ = conn.set_read_timeout(Some(STOP_WAIT));
    let mut reply = [0u8; 256];
    while matches!(conn.read(&mut reply), Ok(n) if n > 0) {}
    drop(conn);
    let _ = wait_until(STOP_WAIT, || (!sock.exists()).then_some(()));
}

impl Stack {
    fn new(prefix: &str) -> Self {
        let tmp = TempDir::new(prefix);
        let store = LocalDirStore::open(tmp.0.join("blobs")).expect("open blob dir");
        let cp = TcpListener::bind("127.0.0.1:0").expect("bind mock control plane");
        let warden_bin = tmp.0.join("no-warden");
        Self {
            worker: None,
            cp,
            store,
            warden_bin,
            tmp,
        }
    }

    fn with_fake_warden(prefix: &str) -> Self {
        let mut stack = Self::new(prefix);
        stack.warden_bin = write_fake_warden_launcher(&stack.tmp.0);
        stack
    }

    fn journal_dir(&self) -> PathBuf {
        self.tmp.0.join("journal")
    }

    fn start_worker(&mut self) {
        assert!(self.worker.is_none(), "previous worker still running");
        let child = Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
            .arg("--control-plane")
            .arg(self.cp.local_addr().unwrap().to_string())
            .args(["--listen", "127.0.0.1:0", "--blob-dir"])
            .arg(self.tmp.0.join("blobs"))
            .arg("--journal-dir")
            .arg(self.journal_dir())
            .arg("--warden-bin")
            .arg(&self.warden_bin)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .process_group(0)
            .spawn()
            .expect("spawn worker");
        self.worker = Some(child);
    }

    fn crash_worker(&mut self) {
        let mut worker = self.worker.take().expect("worker is running");
        let _ = worker.kill();
        let _ = worker.wait();
    }

    fn join(&self, lease_term: u64, lease_ms: u64, margin_ms: u64) -> TcpStream {
        self.cp.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut conn = loop {
            match self.cp.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(e) => panic!("worker did not connect: {e}"),
            }
        };
        conn.set_nonblocking(false).unwrap();
        conn.set_nodelay(true).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        conn.set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let (hdr, msg) = read_frame(&mut conn);
        assert!(
            matches!(msg, WorkerMessage::JoinRequest(_)),
            "expected JoinRequest, got {msg:?}"
        );
        send_frame(
            &mut conn,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 1,
                lease_term: LeaseTerm(lease_term),
                lease_duration_ms: lease_ms,
                fence_margin_ms: margin_ms,
                tunnel_key: [0x24; 32],
                telemetry_interval_ms: 500,
            }),
            hdr.correlation_id,
        );
        conn
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn wait_until<T>(timeout: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(v) = f() {
            return Some(v);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn send_frame(stream: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    let frame = msg
        .encode_frame_with_version(PROTOCOL_VERSION, corr)
        .expect("encode frame");
    stream.write_all(&frame).expect("write frame");
}

fn read_frame(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
    loop {
        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
        stream.read_exact(&mut hdr_buf).expect("read header");
        let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
        let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
        full.extend_from_slice(&hdr_buf);
        let mut payload = vec![0u8; hdr.payload_len as usize];
        stream.read_exact(&mut payload).expect("read payload");
        full.extend_from_slice(&payload);
        let (hdr, msg) = WorkerMessage::decode_frame(&full).expect("decode message");
        if matches!(msg, WorkerMessage::TelemetryBatch(_)) {
            continue;
        }
        return (hdr, msg);
    }
}

fn read_exit_report(stream: &mut TcpStream, expected_job: JobId) -> (u64, ExitReport) {
    loop {
        let (hdr, msg) = read_frame(stream);
        if let WorkerMessage::ExitReport(rep) = msg
            && rep.record.job_id == expected_job
        {
            return (hdr.correlation_id, rep);
        }
    }
}

fn build_base_image(store: &LocalDirStore, root: &Path) -> BlobId {
    let base_dir = root.join("base-rootfs");
    fs::create_dir_all(base_dir.join("etc")).expect("mkdir base etc");
    fs::write(base_dir.join("etc/os-release"), b"NAME=rvisor-test-base\n")
        .expect("write os-release");
    ingest_dir(
        store,
        &base_dir,
        ImageConfig {
            env: vec!["BASE_ENV=from-base".into()],
            ..ImageConfig::default()
        },
        &IngestOptions::default(),
    )
    .expect("ingest base image")
    .image_id
}

fn put_run_free_build_spec(store: &LocalDirStore, root: &Path, label: &str) -> BlobId {
    let base_id = build_base_image(store, &root.join(format!("base-{label}")));
    let ctx_dir = root.join(format!("ctx-{label}"));
    fs::create_dir_all(&ctx_dir).expect("mkdir ctx");
    fs::write(
        ctx_dir.join("Dockerfile"),
        "FROM base:test\nCOPY hello.txt /app/hello.txt\nENV BUILT=yes\n",
    )
    .expect("write Dockerfile");
    fs::write(ctx_dir.join("hello.txt"), b"hello-from-image-build").expect("write hello.txt");
    let ctx = ingest_build_context(store, &ctx_dir, &IngestOptions::default())
        .expect("ingest build context");
    let spec = ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:test", base_id);
    spec.store(store).expect("store ImageBuildSpec").0
}

fn put_slow_copy_build_spec(store: &LocalDirStore, root: &Path, steps: usize) -> BlobId {
    let base_id = build_base_image(store, &root.join("base-slow"));
    let ctx_dir = root.join("ctx-slow");
    fs::create_dir_all(&ctx_dir).expect("mkdir slow ctx");
    let mut dockerfile = String::from("FROM base:test\n");
    for i in 0..steps {
        dockerfile.push_str(&format!("COPY payload.bin /out/f{i:04}.bin\n"));
    }
    fs::write(ctx_dir.join("Dockerfile"), dockerfile).expect("write slow Dockerfile");
    let payload: Vec<u8> = (0..64 * 1024).map(|i| (i % 251) as u8).collect();
    fs::write(ctx_dir.join("payload.bin"), payload).expect("write payload.bin");
    let ctx = ingest_build_context(store, &ctx_dir, &IngestOptions::default())
        .expect("ingest slow build context");
    let spec = ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:test", base_id);
    spec.store(store).expect("store slow ImageBuildSpec").0
}

fn make_image_build_item(seq: u64, spec: BlobId) -> SpawnItem {
    let mut request_id = [0u8; 16];
    request_id[..8].copy_from_slice(&seq.to_le_bytes());
    SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id,
        job_id: JobId::new(1, seq),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        source: SpawnSource::ImageBuild { spec },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Rvisor,
        limits: JobLimits {
            cpu_millis: 500,
            memory_mib: 128,
        },
        deadline_unix_ms: now_unix_ms() + 60_000,
        tenant_id: 7,
        environment_id: 0,
        mesh_ids: [0; 4],
    }
}

fn spawn_and_wait_ready(
    conn: &mut TcpStream,
    lease_term: u64,
    corr: u64,
    item: SpawnItem,
) -> ReadyOutcome {
    send_frame(
        conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(lease_term),
            items: vec![item],
        }),
        corr,
    );
    let mut admitted = false;
    loop {
        let (_, msg) = read_frame(conn);
        match msg {
            WorkerMessage::SpawnAdmitReply(reply) if reply.job_id == item.job_id => {
                assert_eq!(reply.decision, AdmitDecision::Admitted);
                admitted = true;
            }
            WorkerMessage::SpawnReadyEvent(reply) if reply.job_id == item.job_id => {
                assert!(admitted, "SpawnReadyEvent before SpawnAdmitReply");
                return reply.outcome;
            }
            _ => {}
        }
    }
}

fn ack_exit(conn: &mut TcpStream, corr: u64, record: ExitRecord) {
    send_frame(
        conn,
        &WorkerMessage::ExitAck {
            job_id: record.job_id,
            attempt: record.attempt,
            epoch: record.epoch,
        },
        corr,
    );
}

fn write_fake_warden_launcher(dir: &Path) -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    let script_path = dir.join("fake-warden.sh");
    let script = format!(
        "#!/bin/sh\n\
         SOCK=\"\"\n\
         JOURNAL=\"\"\n\
         while [ $# -gt 0 ]; do\n\
           case \"$1\" in\n\
             --control-socket) SOCK=\"$2\"; shift 2 ;;\n\
             --exit-journal) JOURNAL=\"$2\"; shift 2 ;;\n\
             *) shift ;;\n\
           esac\n\
         done\n\
         export RVISOR_IMG_DISPATCH_FAKE_WARDEN_SOCK=\"$SOCK\"\n\
         export RVISOR_IMG_DISPATCH_FAKE_WARDEN_JOURNAL=\"$JOURNAL\"\n\
         exec \"{}\" --exact fake_warden_exit_zero_helper --nocapture\n",
        exe.display()
    );
    fs::write(&script_path, script).expect("write fake warden launcher");
    let mut perms = fs::metadata(&script_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms).expect("chmod launcher");
    script_path
}

/// Self-reexeced fake warden for `sandbox_job_exit_report_carries_zero_result`.
/// No-op when run directly by the test harness.
#[test]
fn fake_warden_exit_zero_helper() {
    let Ok(sock) = std::env::var("RVISOR_IMG_DISPATCH_FAKE_WARDEN_SOCK") else {
        return;
    };
    let journal = std::env::var("RVISOR_IMG_DISPATCH_FAKE_WARDEN_JOURNAL").expect("journal env");
    let server = WardenControlServer::bind(&sock).expect("bind fake warden");
    let start = match server
        .recv_command_timeout(Duration::from_secs(5))
        .expect("recv start")
    {
        Some(ControlCommand::StartColdBoot(s)) => s,
        other => panic!("expected StartColdBoot, got {other:?}"),
    };
    server.notify_ready().expect("notify ready");
    let record = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: start.job_id,
        attempt: start.attempt,
        epoch: start.epoch,
        worker_id: start.worker_id,
        reason: ExitReason::Exited,
        exit_code: 0,
        exited_at_unix_ms: now_unix_ms(),
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    ExitJournal::write_atomic(&journal, &record).expect("write fake warden exit journal");
    let _ = server.notify_exited(record);
    let flush_deadline = Instant::now() + Duration::from_secs(1);
    while server.connected_clients() > 0 && Instant::now() < flush_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    server.shutdown();
}

#[test]
fn run_free_build_succeeds_with_receipt_in_shared_store() {
    let mut stack = Stack::new("imgbuild-ok");
    let spec_id = put_run_free_build_spec(&stack.store, &stack.tmp.0, "ok");

    stack.start_worker();
    let mut conn = stack.join(1, 30_000, 2_000);

    let item = make_image_build_item(1, spec_id);
    let outcome = spawn_and_wait_ready(&mut conn, 1, 10, item);
    assert!(matches!(outcome, ReadyOutcome::Ready { .. }), "{outcome:?}");

    let (corr, report) = read_exit_report(&mut conn, item.job_id);
    assert_eq!(report.record.reason, ExitReason::Exited);
    assert_eq!(report.record.exit_code, 0);
    assert_ne!(
        report.result,
        BlobId::ZERO,
        "successful image build must carry receipt BlobId"
    );

    // Receipt, final image, and build index must all live in the shared store.
    let receipt = ImageBuildReceipt::load(&stack.store, &report.result)
        .expect("load ImageBuildReceipt from shared store");
    let reader = ImageReader::load(&stack.store, &receipt.image)
        .expect("load final image from shared store");
    let ino = reader
        .resolve_path("/app/hello.txt")
        .expect("resolve path")
        .expect("/app/hello.txt present");
    assert_eq!(
        reader.read_file(&stack.store, ino).expect("read file"),
        b"hello-from-image-build"
    );
    let _ = BuildIndex::load(&stack.store, &receipt.build_index)
        .expect("load BuildIndex from shared store");

    ack_exit(&mut conn, corr, report.record);
    send_frame(
        &mut conn,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(1),
            deadline_ms: 5_000,
        }),
        11,
    );
    let (_, drain) = read_frame(&mut conn);
    assert!(
        matches!(
            drain,
            WorkerMessage::DrainResponse(r)
                if r.accepted && r.active_jobs == 0 && r.pending_exits == 0
        ),
        "expected clean DrainResponse, got {drain:?}"
    );
}

#[test]
fn missing_or_non_build_spec_exits_failed_with_zero_result() {
    let mut stack = Stack::new("imgbuild-bad-spec");
    // Store a ColdBootSpec (valid index blob, wrong kind for an image build).
    let (img_blob, _) = stack.store.put_data(b"not-an-image").expect("put data");
    let (cold_spec_id, _) = stack
        .store
        .put_cold_boot_spec(&ColdBootSpec {
            image: img_blob,
            argv: vec!["/bin/true".into()],
            env: Vec::new(),
            tty: false,
            options: Default::default(),
        })
        .expect("put cold boot spec");
    let missing_spec_id = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0xCD; 32],
    );

    stack.start_worker();
    let mut conn = stack.join(1, 30_000, 2_000);

    for (seq, spec) in [(1, missing_spec_id), (2, cold_spec_id)] {
        let item = make_image_build_item(seq, spec);
        let outcome = spawn_and_wait_ready(&mut conn, 1, 20 + seq, item);
        assert!(
            matches!(outcome, ReadyOutcome::Ready { .. }),
            "seq={seq}: {outcome:?}"
        );
        let (corr, report) = read_exit_report(&mut conn, item.job_id);
        assert_eq!(
            report.record.reason,
            ExitReason::Failed,
            "seq={seq} must exit Failed"
        );
        assert_eq!(
            report.result,
            BlobId::ZERO,
            "seq={seq} failed build must carry BlobId::ZERO"
        );
        ack_exit(&mut conn, corr, report.record);
    }
}

#[test]
fn terminate_mid_build_yields_killed_with_zero_result_and_supervisor_exits() {
    let mut stack = Stack::new("imgbuild-term");
    let spec_id = put_slow_copy_build_spec(&stack.store, &stack.tmp.0, 600);

    stack.start_worker();
    let mut conn = stack.join(1, 30_000, 2_000);

    let item = make_image_build_item(1, spec_id);
    let outcome = spawn_and_wait_ready(&mut conn, 1, 30, item);
    assert!(matches!(outcome, ReadyOutcome::Ready { .. }), "{outcome:?}");

    // Snapshots are refused for image builds while running.
    send_frame(
        &mut conn,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: item.job_id,
            epoch: item.epoch,
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FILESYSTEM,
        }),
        31,
    );
    let (_, snap_reply) = read_frame(&mut conn);
    assert!(
        matches!(
            snap_reply,
            WorkerMessage::SnapshotResponse(ref r) if r.status == SnapshotStatus::Failed
        ),
        "expected Failed SnapshotResponse for image build, got {snap_reply:?}"
    );

    // Terminate immediately while the build is still executing COPY steps.
    send_frame(
        &mut conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: item.job_id,
            epoch: item.epoch,
            grace_ms: 50,
        }),
        32,
    );
    let (_, term_reply) = read_frame(&mut conn);
    assert!(
        matches!(
            term_reply,
            WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered
        ),
        "expected Delivered TerminateResponse, got {term_reply:?}"
    );

    let (corr, report) = read_exit_report(&mut conn, item.job_id);
    assert_eq!(report.record.reason, ExitReason::Killed);
    assert_eq!(report.result, BlobId::ZERO);
    ack_exit(&mut conn, corr, report.record);

    // Supervisor socket must be gone once the build exits.
    let gone = wait_until(Duration::from_secs(3), || {
        let has_sock = fs::read_dir(stack.journal_dir())
            .ok()?
            .flatten()
            .any(|e| e.path().extension().is_some_and(|ext| ext == "sock"));
        (!has_sock).then_some(())
    });
    assert!(gone.is_some(), "supervisor socket must be cleaned up");
}

#[test]
fn worker_crash_before_exit_ack_preserves_result_after_restart() {
    let mut stack = Stack::new("imgbuild-crash-ack");
    let spec_id = put_run_free_build_spec(&stack.store, &stack.tmp.0, "crash");

    stack.start_worker();
    let mut conn1 = stack.join(1, 30_000, 2_000);

    let item = make_image_build_item(1, spec_id);
    let outcome = spawn_and_wait_ready(&mut conn1, 1, 40, item);
    assert!(matches!(outcome, ReadyOutcome::Ready { .. }), "{outcome:?}");

    // Receive ExitReport but do NOT send ExitAck; SIGKILL the worker immediately.
    let (_, first_report) = read_exit_report(&mut conn1, item.job_id);
    assert_eq!(first_report.record.reason, ExitReason::Exited);
    assert_eq!(first_report.record.exit_code, 0);
    assert_ne!(first_report.result, BlobId::ZERO);

    stack.crash_worker();
    drop(conn1);

    // Restart the worker against the same journal and blob directories.
    stack.start_worker();
    let mut conn2 = stack.join(2, 30_000, 2_000);

    let (corr2, second_report) = read_exit_report(&mut conn2, item.job_id);
    assert_eq!(second_report.record, first_report.record);
    assert_eq!(
        second_report.result, first_report.result,
        "restarted worker must replay the exact same receipt BlobId"
    );

    // Receipt is still readable in the shared store.
    let _ = ImageBuildReceipt::load(&stack.store, &second_report.result)
        .expect("load receipt after restart");

    ack_exit(&mut conn2, corr2, second_report.record);
    send_frame(
        &mut conn2,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(2),
            deadline_ms: 5_000,
        }),
        41,
    );
    let (_, drain) = read_frame(&mut conn2);
    assert!(
        matches!(
            drain,
            WorkerMessage::DrainResponse(r)
                if r.accepted && r.active_jobs == 0 && r.pending_exits == 0
        ),
        "expected empty DrainResponse after ack, got {drain:?}"
    );
}

#[test]
fn sandbox_job_exit_report_carries_zero_result() {
    let mut stack = Stack::with_fake_warden("imgbuild-sandbox-zero");
    let (img_blob, _) = stack.store.put_data(b"dummy-img").expect("put data");
    let (spec_id, _) = stack
        .store
        .put_cold_boot_spec(&ColdBootSpec {
            image: img_blob,
            argv: vec!["/bin/true".into()],
            env: Vec::new(),
            tty: false,
            options: Default::default(),
        })
        .expect("put cold boot spec");

    stack.start_worker();
    let mut conn = stack.join(1, 30_000, 2_000);

    let item = SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id: [0x55; 16],
        job_id: JobId::new(1, 1),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        source: SpawnSource::ColdBoot { spec: spec_id },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Rvisor,
        limits: JobLimits {
            cpu_millis: 500,
            memory_mib: 64,
        },
        deadline_unix_ms: now_unix_ms() + 60_000,
        tenant_id: 1,
        environment_id: 0,
        mesh_ids: [0; 4],
    };
    let outcome = spawn_and_wait_ready(&mut conn, 1, 50, item);
    assert!(matches!(outcome, ReadyOutcome::Ready { .. }), "{outcome:?}");

    let (corr, report) = read_exit_report(&mut conn, item.job_id);
    assert_eq!(report.record.reason, ExitReason::Exited);
    assert_eq!(report.record.exit_code, 0);
    assert_eq!(
        report.result,
        BlobId::ZERO,
        "sandbox job exit report must carry BlobId::ZERO"
    );
    ack_exit(&mut conn, corr, report.record);
}

#[test]
fn recovered_build_exit_without_result_file_downgrades_to_failed() {
    use rvisor_protocol::JobRuntime;
    use rvisor_worker::journal::{ActiveSandboxRecord, JournalData, JournalStore};

    let mut stack = Stack::new("imgbuild-missing-res");
    let job_id = JobId::new(1, 77);
    let attempt = Attempt(1);
    let epoch = PlacementEpoch(1);
    let journal_dir = stack.journal_dir();
    fs::create_dir_all(&journal_dir).expect("mkdir journal dir");
    let exit_journal_path = journal_dir.join("s-1-4d-1-1.exit");
    let control_socket_path = journal_dir.join("s-1-4d-1-1.sock");

    // Persist an active image build in worker-journal.bin and a matching Exited(0)
    // exit journal on disk, intentionally omitting `<job_dir>/result`.
    let exit_rec = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        attempt,
        epoch,
        worker_id: 1,
        reason: ExitReason::Exited,
        exit_code: 0,
        exited_at_unix_ms: now_unix_ms(),
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    ExitJournal::write_atomic(&exit_journal_path, &exit_rec).expect("write exit journal");
    JournalStore::open(journal_dir)
        .expect("open worker journal")
        .save(&JournalData {
            highest_leader_term: LeaderTerm(1),
            tombstones: Vec::new(),
            active_jobs: vec![ActiveSandboxRecord {
                job_id,
                request_id: [0x77; 16],
                attempt,
                epoch,
                worker_id: 1,
                limits: JobLimits {
                    cpu_millis: 500,
                    memory_mib: 128,
                },
                deadline_unix_ms: now_unix_ms() + 60_000,
                control_socket_path,
                exit_journal_path,
                runtime: JobRuntime::Bare,
                is_image_build: true,
                process_pid: 0,
                process_start_ticks: 0,
            }],
            completed_requests: Vec::new(),
            exit_outbox: Vec::new(),
        })
        .expect("save worker journal");

    stack.start_worker();
    let mut conn = stack.join(1, 30_000, 2_000);

    let (corr, report) = read_exit_report(&mut conn, job_id);
    assert_eq!(
        report.record.reason,
        ExitReason::Failed,
        "successful image build exit without readable result must be reported as Failed"
    );
    assert_eq!(report.result, BlobId::ZERO);
    ack_exit(&mut conn, corr, report.record);
}

#[test]
fn worker_restart_mid_build_reattaches_and_reports_receipt() {
    let mut stack = Stack::new("imgbuild-reattach");
    let steps = 400;
    let spec_id = put_slow_copy_build_spec(&stack.store, &stack.tmp.0, steps);

    stack.start_worker();
    let mut conn1 = stack.join(1, 30_000, 2_000);

    let item = make_image_build_item(1, spec_id);
    let outcome = spawn_and_wait_ready(&mut conn1, 1, 60, item);
    let control_endpoint = match outcome {
        ReadyOutcome::Ready { control_endpoint } => control_endpoint,
        other => panic!("expected Ready, got {other:?}"),
    };
    let sock_path = PathBuf::from(&control_endpoint);
    let exit_journal_path = sock_path.with_extension("exit");

    // SIGKILL the tracked worker process while the image-build supervisor is still running.
    stack.crash_worker();
    drop(conn1);
    assert!(
        sock_path.exists() && !exit_journal_path.exists(),
        "image-build supervisor must still be running when worker is killed"
    );

    // Restart a new worker on the same state directory and verify it re-attaches while running.
    stack.start_worker();
    let mut conn2 = stack.join(2, 30_000, 2_000);
    conn2
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();

    send_frame(
        &mut conn2,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(2),
            request_id: item.request_id,
            attempt: item.attempt,
            deadline_unix_ms: item.deadline_unix_ms,
        }),
        61,
    );
    let (_, cancel_reply) = read_frame(&mut conn2);
    assert!(
        matches!(
            cancel_reply,
            WorkerMessage::CancelResponse(ref r) if r.status == CancelStatus::Running
        ),
        "restarted worker must re-attach while build is still running, got {cancel_reply:?}"
    );

    let (corr2, report) = read_exit_report(&mut conn2, item.job_id);
    assert_eq!(report.record.reason, ExitReason::Exited);
    assert_eq!(report.record.exit_code, 0);
    assert_ne!(
        report.result,
        BlobId::ZERO,
        "re-attached image build must report its receipt BlobId"
    );

    let receipt = ImageBuildReceipt::load(&stack.store, &report.result)
        .expect("load ImageBuildReceipt from shared store");
    let reader = ImageReader::load(&stack.store, &receipt.image).expect("load final image");
    assert!(
        reader
            .resolve_path("/out/f0000.bin")
            .expect("resolve first output")
            .is_some()
    );
    let last_path = format!("/out/f{:04}.bin", steps - 1);
    assert!(
        reader
            .resolve_path(&last_path)
            .expect("resolve last output")
            .is_some()
    );
    let _ = BuildIndex::load(&stack.store, &receipt.build_index).expect("load BuildIndex");

    ack_exit(&mut conn2, corr2, report.record);
    send_frame(
        &mut conn2,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(2),
            deadline_ms: 5_000,
        }),
        62,
    );
    let (_, drain) = read_frame(&mut conn2);
    assert!(
        matches!(
            drain,
            WorkerMessage::DrainResponse(r)
                if r.accepted && r.active_jobs == 0 && r.pending_exits == 0
        ),
        "expected clean DrainResponse after ack, got {drain:?}"
    );
}

#[test]
fn worker_restart_after_build_exits_recovers_result_from_job_dir() {
    use rvisor_worker::journal::JournalStore;

    let mut stack = Stack::new("imgbuild-recover-res");
    let steps = 200;
    let spec_id = put_slow_copy_build_spec(&stack.store, &stack.tmp.0, steps);

    stack.start_worker();
    let mut conn1 = stack.join(1, 30_000, 2_000);

    let item = make_image_build_item(1, spec_id);
    let outcome = spawn_and_wait_ready(&mut conn1, 1, 70, item);
    let control_endpoint = match outcome {
        ReadyOutcome::Ready { control_endpoint } => control_endpoint,
        other => panic!("expected Ready, got {other:?}"),
    };
    let sock_path = PathBuf::from(&control_endpoint);
    let exit_journal_path = sock_path.with_extension("exit");
    let job_dir = exit_journal_path.with_extension("d");
    let result_file = job_dir.join("result");

    // SIGKILL the tracked worker while the build is still running so worker-journal.bin
    // still holds the job as active with an empty exit outbox.
    stack.crash_worker();
    drop(conn1);

    // Wait for the surviving image-build supervisor to finish and write `<job_dir>/result`
    // and the exit journal while no worker is running.
    let finished = wait_until(Duration::from_secs(30), || {
        (exit_journal_path.exists() && !sock_path.exists()).then_some(())
    });
    assert!(
        finished.is_some(),
        "image-build supervisor did not finish while worker was down"
    );
    assert!(
        result_file.exists(),
        "<job_dir>/result must exist before worker recovery"
    );
    let result_bytes: [u8; BlobId::WIRE_LEN] = fs::read(&result_file)
        .expect("read <job_dir>/result")
        .try_into()
        .expect("result file length");
    let expected_receipt = BlobId::from_bytes(result_bytes);
    assert_ne!(expected_receipt, BlobId::ZERO);

    let loaded = JournalStore::open(stack.journal_dir())
        .expect("open worker journal")
        .load()
        .expect("load worker journal");
    assert_eq!(
        loaded.active_jobs.len(),
        1,
        "worker journal must still record the build as active before restart"
    );
    assert_eq!(loaded.active_jobs[0].job_id, item.job_id);
    assert!(loaded.active_jobs[0].is_image_build);
    assert!(
        loaded.exit_outbox.is_empty(),
        "worker journal must not yet contain the recovered exit"
    );

    // Restart the worker: it must recover Exited(0) together with `<job_dir>/result`.
    stack.start_worker();
    let mut conn2 = stack.join(2, 30_000, 2_000);

    let (corr2, report) = read_exit_report(&mut conn2, item.job_id);
    assert_eq!(report.record.reason, ExitReason::Exited);
    assert_eq!(report.record.exit_code, 0);
    assert_eq!(
        report.result, expected_receipt,
        "recovered exit report must carry the receipt BlobId from <job_dir>/result"
    );

    let receipt = ImageBuildReceipt::load(&stack.store, &report.result)
        .expect("load recovered ImageBuildReceipt from shared store");
    let reader = ImageReader::load(&stack.store, &receipt.image).expect("load final image");
    assert!(
        reader
            .resolve_path("/out/f0000.bin")
            .expect("resolve output file")
            .is_some()
    );
    let _ = BuildIndex::load(&stack.store, &receipt.build_index).expect("load BuildIndex");

    assert!(
        !exit_journal_path.exists(),
        "exit journal must be cleaned up after worker recovery persists it"
    );
    assert!(
        !job_dir.exists(),
        "job directory must be cleaned up after worker recovery persists it"
    );

    ack_exit(&mut conn2, corr2, report.record);
    send_frame(
        &mut conn2,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(2),
            deadline_ms: 5_000,
        }),
        71,
    );
    let (_, drain) = read_frame(&mut conn2);
    assert!(
        matches!(
            drain,
            WorkerMessage::DrainResponse(r)
                if r.accepted && r.active_jobs == 0 && r.pending_exits == 0
        ),
        "expected clean DrainResponse after ack, got {drain:?}"
    );
}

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
    let tmp = TempDir::new("imgbuild-e2e");
    let sched_dir = tmp.0.join("sched");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&sched_dir).expect("mkdir sched");
    fs::create_dir_all(&blob_dir).expect("mkdir blobs");
    fs::create_dir_all(&journal_dir).expect("mkdir journal");

    let store = LocalDirStore::open(&blob_dir).expect("open blob store");
    let spec_id = put_run_free_build_spec(&store, &tmp.0, "e2e");

    let sched_addr_file = tmp.0.join("sched.addr");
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
            .arg(tmp.0.join("no-warden")),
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
        runtime: JobRuntime::Rvisor,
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
