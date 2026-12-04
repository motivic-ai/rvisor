#![forbid(unsafe_code)]

//! Integration and unit tests for the per-job worker lifecycle seam
//! (`JobLifecycleHook`, `JobSpawnContext`) and cgroup v2 isolation (`CgroupV2Hook`,
//! issue #464).

use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, FrameHeader,
    HashAlgorithm, JobId, JobLimits, JobRuntime, JoinResponse, LeaderTerm, LeaseTerm,
    PROTOCOL_VERSION, PlacementEpoch, RECORD_VERSION, ReadyOutcome, SpawnBatch, SpawnItem,
    SpawnMode, SpawnSource, TerminateRequest, WardenControlMessage, WorkerMessage,
};
use rvisor_worker::{
    CgroupPolicy, CgroupSeriesFds, CgroupTelemetrySample, CgroupV2Hook,
    DEFAULT_IMDS_POLL_INTERVAL_MS, DEFAULT_WARDEN_MEMORY_RESERVE_MIB, JobLifecycleHook,
    JobSpawnContext, PsiLine, PsiMetrics, WorkerConfig, detect_delegated_cgroup_root,
    job_cgroup_dir_name, parse_psi_pressure, read_cgroup_telemetry,
};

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

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn send_worker_msg(stream: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    let frame = msg
        .encode_frame_with_version(PROTOCOL_VERSION, corr)
        .expect("encode worker msg");
    stream.write_all(&frame).expect("write worker frame");
    stream.flush().expect("flush");
}

fn recv_worker_msg(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read hdr");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode hdr");
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload).expect("read payload");
    let msg = WorkerMessage::decode_payload(hdr.version, hdr.msg_type, &payload)
        .expect("decode worker msg");
    (hdr, msg)
}

fn send_warden_msg(stream: &mut UnixStream, msg: &WardenControlMessage, corr: u64) {
    let frame = msg.encode_frame(corr).expect("encode warden msg");
    stream.write_all(&frame).expect("write warden frame");
    stream.flush().expect("flush warden");
}

fn recv_warden_msg(stream: &mut UnixStream) -> io::Result<(FrameHeader, WardenControlMessage)> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf)?;
    let hdr = FrameHeader::decode(&hdr_buf).map_err(|e| io::Error::other(format!("{e:?}")))?;
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload)?;
    let msg = WardenControlMessage::decode_payload(hdr.version, hdr.msg_type, &payload)
        .map_err(|e| io::Error::other(format!("{e:?}")))?;
    Ok((hdr, msg))
}

/// Stand-in warden helper invoked via `exec` from a launcher script so
/// `rvisor-worker` owns the helper PID directly.
#[test]
fn lifecycle_fake_warden_helper() {
    let Ok(sock_path) = std::env::var("RVISOR_LC_WARDEN_SOCKET") else {
        return;
    };
    let mode = std::env::var("RVISOR_LC_WARDEN_MODE").unwrap_or_else(|_| "exit_clean".into());
    let marker_dir = std::env::var("RVISOR_LC_WARDEN_MARKER_DIR").ok();

    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind fake warden socket");
    let (mut stream, _) = listener.accept().expect("accept worker connection");

    let (_, first) = match recv_warden_msg(&mut stream) {
        Ok(m) => m,
        Err(_) => return,
    };

    let (job_id, worker_id, attempt, epoch) = match first {
        WardenControlMessage::StartColdBoot(s) => (s.job_id, s.worker_id, s.attempt, s.epoch),
        WardenControlMessage::StartFromManifest(s) => (s.job_id, s.worker_id, s.attempt, s.epoch),
        _ => return,
    };

    // Record that `Start*` was received (including whether `after_spawn` marker already existed).
    if let Some(ref dir) = marker_dir {
        let hook_marker = Path::new(dir).join(format!("hook-{}-{}", job_id.shard, job_id.sequence));
        let saw_hook_before_start = hook_marker.exists();
        let start_marker =
            Path::new(dir).join(format!("start-{}-{}", job_id.shard, job_id.sequence));
        let _ = fs::write(
            &start_marker,
            format!(
                "pid={} saw_hook_before_start={}\n",
                std::process::id(),
                saw_hook_before_start
            ),
        );
    }

    match mode.as_str() {
        "fail_start" => {
            send_warden_msg(
                &mut stream,
                &WardenControlMessage::Error {
                    code: 42,
                    message: "simulated start failure".into(),
                },
                1,
            );
        }
        "exit_clean" => {
            send_warden_msg(&mut stream, &WardenControlMessage::Ready, 1);
            thread::sleep(Duration::from_millis(20));
            send_warden_msg(
                &mut stream,
                &WardenControlMessage::Exited(ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    reason: ExitReason::Exited,
                    worker_id,
                    epoch,
                    attempt,
                    exit_code: 0,
                    exited_at_unix_ms: now_unix_ms(),
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                }),
                2,
            );
        }
        "wait_terminate" => {
            send_warden_msg(&mut stream, &WardenControlMessage::Ready, 1);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            while let Ok((_, msg)) = recv_warden_msg(&mut stream) {
                if matches!(msg, WardenControlMessage::Terminate(_)) {
                    send_warden_msg(
                        &mut stream,
                        &WardenControlMessage::Exited(ExitRecord {
                            record_version: RECORD_VERSION,
                            job_id,
                            reason: ExitReason::Killed,
                            worker_id,
                            epoch,
                            attempt,
                            exit_code: -15,
                            exited_at_unix_ms: now_unix_ms(),
                            cpu_usec_total: 0,
                            mem_byte_ms_total: 0,
                        }),
                        3,
                    );
                    return;
                }
            }
        }
        _ => {}
    }
}

fn write_warden_launcher(dir: &Path, mode: &str, marker_dir: &Path) -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    let script_path = dir.join(format!("lc-warden-{mode}.sh"));
    let script = format!(
        "#!/bin/sh\n\
         SOCK=\"\"\n\
         while [ $# -gt 0 ]; do\n\
           case \"$1\" in\n\
             --control-socket) SOCK=\"$2\"; shift 2 ;;\n\
             --blob-dir|--exit-journal) shift 2 ;;\n\
             *) shift ;;\n\
           esac\n\
         done\n\
         export RVISOR_LC_WARDEN_SOCKET=\"$SOCK\"\n\
         export RVISOR_LC_WARDEN_MODE=\"{mode}\"\n\
         export RVISOR_LC_WARDEN_MARKER_DIR=\"{}\"\n\
         exec \"{}\" --exact lifecycle_fake_warden_helper --nocapture\n",
        marker_dir.display(),
        exe.display()
    );
    fs::write(&script_path, script).expect("write launcher");
    let mut perms = fs::metadata(&script_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms).expect("chmod launcher");
    script_path
}

fn make_worker_config(
    cp_addr: SocketAddr,
    tmp: &Path,
    warden_bin: PathBuf,
    warden_pool_size: usize,
) -> WorkerConfig {
    let blob_dir = tmp.join("blobs");
    let journal_dir = tmp.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    WorkerConfig {
        control_plane: cp_addr.to_string(),
        listen: "127.0.0.1:0".into(),
        blob_dir,
        journal_dir,
        warden_bin: Some(warden_bin),
        identity: Some("lc-test-worker".into()),
        reclaimable: false,
        reclaim_notice_ms: 0,
        addr_file: None,
        region_id: 0,
        az_id: 0,
        vpc_id: 0,
        imds_endpoint: None,
        imds_poll_interval_ms: DEFAULT_IMDS_POLL_INTERVAL_MS,
        warden_pool_size,
        exposure_reserve_ms: None,
        initial_drain_rate_bps: None,
        pass_interval_ms: 0,
        inherit_warden_stdout: false,
        peer_key_file: None,
        cgroup_root: None,
        pager_admin_sock: None,
        data_socket: None,
        data_worker_socket: None,
        data_namespace_prefix: None,
        gpu_scrub_command: None,
        gpu_scrub_timeout_ms: 60_000,
        gpu_broker_cgroup_parent: None,
        gpu_broker_uid: None,
        gpu_broker_gid: None,
        nvidia_driver_layer: None,
        net: None,
        vivid: None,
        tls: None,
        upgrade_handover_sock: None,
        spec_validator: None,
        snapshot_committed_hook: None,
        job_lifecycle_hooks: Vec::new(),
        gpu_broker_manager: None,
        gpu_scrub_adapter: None,
    }
}

fn accept_and_join(listener: &TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut stream = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("accept worker failed: {e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let (hdr, msg) = recv_worker_msg(&mut stream);
    assert!(matches!(msg, WorkerMessage::JoinRequest(_)));
    send_worker_msg(
        &mut stream,
        &WorkerMessage::JoinResponse(JoinResponse {
            worker_id: 7,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            telemetry_interval_ms: 60_000,
            tunnel_key: [0u8; 32],
            negotiated_protocol_version: PROTOCOL_VERSION,
        }),
        hdr.correlation_id,
    );
    stream
}

fn make_spawn_item(job_id: JobId, tenant_id: u64, epoch: u64) -> SpawnItem {
    let mut request_id = [0u8; 16];
    request_id[..8].copy_from_slice(&job_id.sequence.to_le_bytes());
    request_id[8..].copy_from_slice(&epoch.to_le_bytes());
    SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id,
        job_id,
        attempt: Attempt(1),
        epoch: PlacementEpoch(epoch),
        source: SpawnSource::ColdBoot {
            spec: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0xAA; 32],
            ),
        },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Rvisor,
        limits: JobLimits {
            cpu_millis: 1500,
            memory_mib: 128,
        },
        deadline_unix_ms: now_unix_ms() + 60_000,
        tenant_id,
        environment_id: 0,
        mesh_ids: [0; 4],
    }
}

fn wait_for_ready_or_fail(stream: &mut TcpStream, job_id: JobId) -> ReadyOutcome {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let (_, msg) = recv_worker_msg(stream);
        if let WorkerMessage::SpawnReadyEvent(ev) = msg
            && ev.job_id == job_id
        {
            return ev.outcome;
        }
    }
    panic!("timed out waiting for SpawnReadyEvent for {job_id:?}");
}

fn wait_for_exit_report(stream: &mut TcpStream, job_id: JobId) -> ExitRecord {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let (hdr, msg) = recv_worker_msg(stream);
        if let WorkerMessage::ExitReport(rep) = msg
            && rep.record.job_id == job_id
        {
            send_worker_msg(
                stream,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                hdr.correlation_id,
            );
            return rep.record;
        }
    }
    panic!("timed out waiting for ExitReport for {job_id:?}");
}

#[derive(Clone, Debug)]
enum HookEvent {
    AfterSpawn {
        hook: &'static str,
        ctx: JobSpawnContext,
        start_marker_existed_before_hook: bool,
    },
    OnExitCommitted {
        hook: &'static str,
        job_id: JobId,
        attempt: u32,
        epoch: PlacementEpoch,
    },
}

struct RecordingHook {
    name: &'static str,
    marker_dir: PathBuf,
    events: Arc<Mutex<Vec<HookEvent>>>,
    fail_after_spawn: AtomicBool,
}

impl RecordingHook {
    fn new(name: &'static str, marker_dir: PathBuf, events: Arc<Mutex<Vec<HookEvent>>>) -> Self {
        Self {
            name,
            marker_dir,
            events,
            fail_after_spawn: AtomicBool::new(false),
        }
    }

    fn failing(
        name: &'static str,
        marker_dir: PathBuf,
        events: Arc<Mutex<Vec<HookEvent>>>,
    ) -> Self {
        Self {
            name,
            marker_dir,
            events,
            fail_after_spawn: AtomicBool::new(true),
        }
    }
}

impl JobLifecycleHook for RecordingHook {
    fn after_spawn(&self, ctx: &JobSpawnContext) -> io::Result<()> {
        let start_marker = self.marker_dir.join(format!(
            "start-{}-{}",
            ctx.job_id.shard, ctx.job_id.sequence
        ));
        let start_marker_existed_before_hook = start_marker.exists();
        let hook_marker = self
            .marker_dir
            .join(format!("hook-{}-{}", ctx.job_id.shard, ctx.job_id.sequence));
        let _ = fs::write(&hook_marker, format!("pid={}\n", ctx.pid));

        self.events.lock().unwrap().push(HookEvent::AfterSpawn {
            hook: self.name,
            ctx: *ctx,
            start_marker_existed_before_hook,
        });

        if self.fail_after_spawn.load(Ordering::Acquire) {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "injected after_spawn failure",
            ));
        }
        Ok(())
    }

    fn on_exit_committed(&self, job_id: JobId, attempt: u32, epoch: PlacementEpoch) {
        self.events
            .lock()
            .unwrap()
            .push(HookEvent::OnExitCommitted {
                hook: self.name,
                job_id,
                attempt,
                epoch,
            });
    }
}

fn wait_until<F: Fn() -> bool>(timeout: Duration, f: F) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    f()
}

#[test]
fn lifecycle_hook_runs_before_start_and_commits_on_normal_exit() {
    let tmp = TempDir::new("rvisor-lc-normal");
    let marker_dir = tmp.0.join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let launcher = write_warden_launcher(&tmp.0, "exit_clean", &marker_dir);

    let events = Arc::new(Mutex::new(Vec::new()));
    let hook = Arc::new(RecordingHook::new(
        "primary",
        marker_dir.clone(),
        Arc::clone(&events),
    ));

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = make_worker_config(cp_listener.local_addr().unwrap(), &tmp.0, launcher, 0)
        .with_job_lifecycle_hook(hook);

    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = accept_and_join(&cp_listener);

    let job_id = JobId::new(1, 101);
    let item = make_spawn_item(job_id, 99, 1);
    send_worker_msg(
        &mut cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![item],
        }),
        10,
    );

    let (_, admit) = recv_worker_msg(&mut cp);
    assert!(matches!(
        admit,
        WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
    ));
    let outcome = wait_for_ready_or_fail(&mut cp, job_id);
    assert!(matches!(outcome, ReadyOutcome::Ready { .. }));

    let exit_rec = wait_for_exit_report(&mut cp, job_id);
    assert_eq!(exit_rec.reason, ExitReason::Exited);
    assert_eq!(exit_rec.exit_code, 0);

    // Wait for hook on_exit_committed to be recorded.
    assert!(wait_until(Duration::from_secs(2), || {
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, HookEvent::OnExitCommitted { job_id: j, .. } if *j == job_id))
    }));

    drop(cp);
    worker.join().unwrap().unwrap();

    // Verify ordering: after_spawn ran strictly BEFORE StartColdBoot arrived at the warden.
    let start_marker = marker_dir.join("start-1-101");
    let start_contents = fs::read_to_string(&start_marker).expect("start marker written");
    assert!(
        start_contents.contains("saw_hook_before_start=true"),
        "expected warden to see after_spawn marker before StartColdBoot, got: {start_contents}"
    );

    let recorded = events.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    match &recorded[0] {
        HookEvent::AfterSpawn {
            ctx,
            start_marker_existed_before_hook,
            ..
        } => {
            assert!(!start_marker_existed_before_hook);
            assert_eq!(ctx.job_id, job_id);
            assert_eq!(ctx.tenant_id, 99);
            assert_eq!(ctx.attempt, Attempt(1));
            assert_eq!(ctx.epoch, PlacementEpoch(1));
            assert!(ctx.pid > 0);
            assert_eq!(ctx.cpu_millis, 1500);
            assert_eq!(ctx.memory_mib, 128);
            assert_eq!(ctx.runtime, JobRuntime::Rvisor);
            assert!(!ctx.is_prestarted_pool);
        }
        other => panic!("expected AfterSpawn first, got {other:?}"),
    }
    assert!(matches!(
        recorded[1],
        HookEvent::OnExitCommitted { job_id: j, .. } if j == job_id
    ));
}

#[test]
fn lifecycle_hook_commits_on_terminate() {
    let tmp = TempDir::new("rvisor-lc-term");
    let marker_dir = tmp.0.join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let launcher = write_warden_launcher(&tmp.0, "wait_terminate", &marker_dir);

    let events = Arc::new(Mutex::new(Vec::new()));
    let hook = Arc::new(RecordingHook::new(
        "term",
        marker_dir.clone(),
        Arc::clone(&events),
    ));

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = make_worker_config(cp_listener.local_addr().unwrap(), &tmp.0, launcher, 0)
        .with_job_lifecycle_hook(hook);

    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = accept_and_join(&cp_listener);

    let job_id = JobId::new(2, 202);
    send_worker_msg(
        &mut cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item(job_id, 5, 1)],
        }),
        20,
    );
    let outcome = wait_for_ready_or_fail(&mut cp, job_id);
    assert!(matches!(outcome, ReadyOutcome::Ready { .. }));

    send_worker_msg(
        &mut cp,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id,
            epoch: PlacementEpoch(1),
            grace_ms: 1000,
        }),
        21,
    );

    let exit_rec = wait_for_exit_report(&mut cp, job_id);
    assert_eq!(exit_rec.reason, ExitReason::Killed);

    assert!(wait_until(Duration::from_secs(2), || {
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, HookEvent::OnExitCommitted { job_id: j, .. } if *j == job_id))
    }));

    drop(cp);
    worker.join().unwrap().unwrap();

    let recorded = events.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert!(matches!(recorded[0], HookEvent::AfterSpawn { .. }));
    assert!(matches!(
        recorded[1],
        HookEvent::OnExitCommitted { job_id: j, .. } if j == job_id
    ));
}

#[test]
fn lifecycle_hook_commits_on_failed_start() {
    let tmp = TempDir::new("rvisor-lc-fail-start");
    let marker_dir = tmp.0.join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let launcher = write_warden_launcher(&tmp.0, "fail_start", &marker_dir);

    let events = Arc::new(Mutex::new(Vec::new()));
    let hook = Arc::new(RecordingHook::new(
        "fail_start",
        marker_dir.clone(),
        Arc::clone(&events),
    ));

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = make_worker_config(cp_listener.local_addr().unwrap(), &tmp.0, launcher, 0)
        .with_job_lifecycle_hook(hook);

    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = accept_and_join(&cp_listener);

    let job_id = JobId::new(3, 303);
    send_worker_msg(
        &mut cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item(job_id, 7, 1)],
        }),
        30,
    );
    let outcome = wait_for_ready_or_fail(&mut cp, job_id);
    assert!(matches!(outcome, ReadyOutcome::Failed { code: 42, .. }));

    assert!(wait_until(Duration::from_secs(2), || {
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, HookEvent::OnExitCommitted { job_id: j, .. } if *j == job_id))
    }));

    drop(cp);
    worker.join().unwrap().unwrap();

    let recorded = events.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert!(matches!(recorded[0], HookEvent::AfterSpawn { .. }));
    assert!(matches!(
        recorded[1],
        HookEvent::OnExitCommitted { job_id: j, .. } if j == job_id
    ));
}

#[test]
fn failing_after_spawn_aborts_before_start_and_runs_lifo_cleanup() {
    let tmp = TempDir::new("rvisor-lc-fail-hook");
    let marker_dir = tmp.0.join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let launcher = write_warden_launcher(&tmp.0, "exit_clean", &marker_dir);

    let events = Arc::new(Mutex::new(Vec::new()));
    let hook1 = Arc::new(RecordingHook::new(
        "hook1",
        marker_dir.clone(),
        Arc::clone(&events),
    ));
    let hook2 = Arc::new(RecordingHook::failing(
        "hook2",
        marker_dir.clone(),
        Arc::clone(&events),
    ));

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = make_worker_config(cp_listener.local_addr().unwrap(), &tmp.0, launcher, 0)
        .with_job_lifecycle_hook(hook1)
        .with_job_lifecycle_hook(hook2);

    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = accept_and_join(&cp_listener);

    let job_id = JobId::new(4, 404);
    send_worker_msg(
        &mut cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item(job_id, 11, 2)],
        }),
        40,
    );
    let outcome = wait_for_ready_or_fail(&mut cp, job_id);
    assert!(
        matches!(outcome, ReadyOutcome::Failed { ref message, .. } if message.contains("injected after_spawn failure")),
        "expected ReadyOutcome::Failed from after_spawn, got {outcome:?}"
    );

    assert!(wait_until(Duration::from_secs(2), || {
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, HookEvent::OnExitCommitted { job_id: j, .. } if *j == job_id))
            .count()
            == 2
    }));

    drop(cp);
    worker.join().unwrap().unwrap();

    // Critical invariant: StartColdBoot MUST NEVER have been sent to the warden!
    let start_marker = marker_dir.join("start-4-404");
    assert!(
        !start_marker.exists(),
        "warden must never receive StartColdBoot when after_spawn fails"
    );

    // Verify FIFO after_spawn and LIFO on_exit_committed across both hooks.
    let recorded = events.lock().unwrap();
    assert_eq!(recorded.len(), 4);
    assert!(matches!(
        recorded[0],
        HookEvent::AfterSpawn { hook: "hook1", .. }
    ));
    assert!(matches!(
        recorded[1],
        HookEvent::AfterSpawn { hook: "hook2", .. }
    ));
    assert!(matches!(
        recorded[2],
        HookEvent::OnExitCommitted { hook: "hook2", .. }
    ));
    assert!(matches!(
        recorded[3],
        HookEvent::OnExitCommitted { hook: "hook1", .. }
    ));
}

#[test]
fn lifecycle_hook_runs_for_prestarted_pooled_warden_before_start() {
    let tmp = TempDir::new("rvisor-lc-pool");
    let marker_dir = tmp.0.join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let launcher = write_warden_launcher(&tmp.0, "exit_clean", &marker_dir);

    let events = Arc::new(Mutex::new(Vec::new()));
    let hook = Arc::new(RecordingHook::new(
        "pool",
        marker_dir.clone(),
        Arc::clone(&events),
    ));

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = make_worker_config(cp_listener.local_addr().unwrap(), &tmp.0, launcher, 1)
        .with_job_lifecycle_hook(hook);

    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = accept_and_join(&cp_listener);

    // Give the background WardenPool replenisher a brief moment to pre-start 1 idle warden.
    let journal_dir = tmp.0.join("journal");
    assert!(
        wait_until(Duration::from_secs(5), || {
            fs::read_dir(&journal_dir)
                .map(|rd| {
                    rd.flatten()
                        .any(|e| e.file_name().to_string_lossy().starts_with("p-"))
                })
                .unwrap_or(false)
        }),
        "expected WardenPool to pre-start an idle warden"
    );
    // Wait briefly for the pool replenisher to finish connecting the socket and enqueueing.
    thread::sleep(Duration::from_millis(100));

    let job_id = JobId::new(5, 505);
    send_worker_msg(
        &mut cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item(job_id, 77, 1)],
        }),
        50,
    );
    let outcome = wait_for_ready_or_fail(&mut cp, job_id);
    assert!(matches!(outcome, ReadyOutcome::Ready { .. }));

    let exit_rec = wait_for_exit_report(&mut cp, job_id);
    assert_eq!(exit_rec.reason, ExitReason::Exited);

    assert!(wait_until(Duration::from_secs(2), || {
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, HookEvent::OnExitCommitted { job_id: j, .. } if *j == job_id))
    }));

    drop(cp);
    worker.join().unwrap().unwrap();

    let start_contents = fs::read_to_string(marker_dir.join("start-5-505")).unwrap();
    assert!(
        start_contents.contains("saw_hook_before_start=true"),
        "pooled warden must see after_spawn before StartColdBoot: {start_contents}"
    );

    let recorded = events.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    match &recorded[0] {
        HookEvent::AfterSpawn {
            ctx,
            start_marker_existed_before_hook,
            ..
        } => {
            assert!(!start_marker_existed_before_hook);
            assert_eq!(ctx.job_id, job_id);
            assert!(ctx.pid > 0);
            assert!(
                ctx.is_prestarted_pool,
                "expected pooled warden assignment to set is_prestarted_pool=true"
            );
        }
        other => panic!("expected AfterSpawn, got {other:?}"),
    }
    assert!(matches!(
        recorded[1],
        HookEvent::OnExitCommitted { job_id: j, .. } if j == job_id
    ));
}

#[test]
fn cgroup_v2_hook_mock_filesystem_writes_exact_limits_kill_and_cleans_up() {
    let tmp = TempDir::new("rvisor-cgroup-mock");
    let root = tmp.0.join("cg-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
    fs::write(root.join("cgroup.subtree_control"), "cpu memory pids\n").unwrap();
    fs::write(root.join("cgroup.procs"), "").unwrap();

    let policy = CgroupPolicy {
        pids_max_override: None,
        kill_drain_timeout: Duration::from_millis(5),
        ..CgroupPolicy::default()
    };
    let hook = CgroupV2Hook::open(&root, policy).expect("open mock cgroup v2 root");
    assert!(hook.controllers().pids);
    assert!(hook.controllers().memory);
    assert!(hook.controllers().cpu);
    assert_eq!(hook.active_count(), 0);

    let job_id = JobId::new(2, 11);
    let epoch = PlacementEpoch(3);
    let ctx = JobSpawnContext {
        job_id,
        tenant_id: 42,
        attempt: Attempt(1),
        epoch,
        pid: 42424,
        uid: 1000,
        cpu_millis: 2000,
        memory_mib: 256,
        runtime: JobRuntime::Rvisor,
        is_prestarted_pool: false,
    };

    hook.after_spawn(&ctx).expect("after_spawn");
    assert_eq!(hook.active_count(), 1);

    let job_dir = root.join(job_cgroup_dir_name(job_id, 1, epoch));
    assert_eq!(hook.job_dir_for(job_id, 1, epoch), Some(job_dir.clone()));
    assert!(job_dir.is_dir());
    assert_eq!(
        fs::read_to_string(job_dir.join("pids.max")).unwrap(),
        "256\n"
    );
    assert_eq!(
        fs::read_to_string(job_dir.join("memory.max")).unwrap(),
        format!("{}\n", 256u64 * 1024 * 1024)
    );
    assert_eq!(
        fs::read_to_string(job_dir.join("cpu.max")).unwrap(),
        "200000 100000\n"
    );
    assert_eq!(
        fs::read_to_string(job_dir.join("cgroup.procs")).unwrap(),
        "42424\n"
    );

    hook.on_exit_committed(job_id, 1, epoch);
    assert_eq!(hook.active_count(), 0);
    assert_eq!(hook.job_dir_for(job_id, 1, epoch), None);
    assert_eq!(
        fs::read_to_string(job_dir.join("cgroup.kill")).unwrap(),
        "1\n"
    );

    // Idempotent second call must not panic or fail.
    hook.on_exit_committed(job_id, 1, epoch);

    // Clean up mock regular files and verify `remove_dir` removes an empty cgroup dir
    // (as happens on real Linux cgroupfs where virtual files don't block rmdir).
    for f in [
        "pids.max",
        "memory.max",
        "cpu.max",
        "cgroup.procs",
        "cgroup.kill",
    ] {
        let _ = fs::remove_file(job_dir.join(f));
    }
    fs::remove_dir(&job_dir).expect("empty job dir removable");
    assert!(!job_dir.exists());

    // Verify partial controller delegation (only `pids` enabled): memory.max and cpu.max
    // must NOT be written.
    let partial_root = tmp.0.join("cg-partial");
    fs::create_dir_all(&partial_root).unwrap();
    fs::write(partial_root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
    fs::write(partial_root.join("cgroup.subtree_control"), "pids\n").unwrap();
    let partial_hook = CgroupV2Hook::open(
        &partial_root,
        CgroupPolicy {
            pids_max_override: Some(16),
            kill_drain_timeout: Duration::from_millis(5),
            ..CgroupPolicy::default()
        },
    )
    .unwrap();
    assert!(partial_hook.controllers().pids);
    assert!(!partial_hook.controllers().memory);
    assert!(!partial_hook.controllers().cpu);

    partial_hook.after_spawn(&ctx).unwrap();
    let partial_job_dir = partial_root.join("job-2-11-1-3");
    assert_eq!(
        fs::read_to_string(partial_job_dir.join("pids.max")).unwrap(),
        "16\n"
    );
    assert!(!partial_job_dir.join("memory.max").exists());
    assert!(!partial_job_dir.join("cpu.max").exists());
    assert_eq!(
        fs::read_to_string(partial_job_dir.join("cgroup.procs")).unwrap(),
        "42424\n"
    );
}

#[test]
fn worker_startup_rejects_unusable_explicit_cgroup_root_and_accepts_valid_mock_root() {
    let tmp = TempDir::new("rvisor-cgroup-worker");
    let marker_dir = tmp.0.join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let launcher = write_warden_launcher(&tmp.0, "exit_clean", &marker_dir);

    // 1. Nonexistent --cgroup-root fails immediately at startup.
    let missing_cfg = make_worker_config(
        "127.0.0.1:1".parse().unwrap(),
        &tmp.0.join("missing"),
        launcher.clone(),
        0,
    )
    .with_cgroup_root(tmp.0.join("does-not-exist"));
    let err = rvisor_worker::worker::run(missing_cfg).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotFound);

    // 2. Plain directory missing cgroup.controllers/cgroup.procs fails immediately.
    let plain_dir = tmp.0.join("plain");
    fs::create_dir_all(&plain_dir).unwrap();
    let plain_cfg = make_worker_config(
        "127.0.0.1:1".parse().unwrap(),
        &tmp.0.join("plain-work"),
        launcher.clone(),
        0,
    )
    .with_cgroup_root(&plain_dir);
    let err = rvisor_worker::worker::run(plain_cfg).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);

    // 2b. Directory with empty `cgroup.subtree_control` (no `pids` controller enabled)
    //     must fail explicit `--cgroup-root` startup cleanly.
    let empty_sub_dir = tmp.0.join("empty-subtree");
    fs::create_dir_all(&empty_sub_dir).unwrap();
    fs::write(
        empty_sub_dir.join("cgroup.controllers"),
        "cpu memory pids\n",
    )
    .unwrap();
    fs::write(empty_sub_dir.join("cgroup.subtree_control"), "").unwrap();
    fs::write(empty_sub_dir.join("cgroup.procs"), "").unwrap();
    let empty_sub_cfg = make_worker_config(
        "127.0.0.1:1".parse().unwrap(),
        &tmp.0.join("empty-sub-work"),
        launcher.clone(),
        0,
    )
    .with_cgroup_root(&empty_sub_dir);
    let err = rvisor_worker::worker::run(empty_sub_cfg).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert!(
        err.to_string().contains("pids"),
        "expected error to mention missing pids controller: {err}"
    );

    // 3. Valid mock cgroup root wired via `with_cgroup_root` into a real worker run.
    let mock_cg = tmp.0.join("mock-cg");
    fs::create_dir_all(&mock_cg).unwrap();
    fs::write(mock_cg.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
    fs::write(mock_cg.join("cgroup.subtree_control"), "cpu memory pids\n").unwrap();
    fs::write(mock_cg.join("cgroup.procs"), "").unwrap();

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = make_worker_config(
        cp_listener.local_addr().unwrap(),
        &tmp.0.join("valid-work"),
        launcher,
        0,
    )
    .with_cgroup_root(&mock_cg);

    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = accept_and_join(&cp_listener);

    let job_id = JobId::new(6, 606);
    send_worker_msg(
        &mut cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item(job_id, 13, 4)],
        }),
        60,
    );
    let outcome = wait_for_ready_or_fail(&mut cp, job_id);
    assert!(matches!(outcome, ReadyOutcome::Ready { .. }));
    let _ = wait_for_exit_report(&mut cp, job_id);

    let job_dir = mock_cg.join("job-6-606-1-4");
    assert!(wait_until(Duration::from_secs(2), || {
        fs::read_to_string(job_dir.join("cgroup.kill")).is_ok_and(|s| s == "1\n")
    }));

    assert_eq!(
        fs::read_to_string(job_dir.join("pids.max")).unwrap(),
        "192\n"
    );
    assert_eq!(
        fs::read_to_string(job_dir.join("memory.max")).unwrap(),
        format!("{}\n", 128u64 * 1024 * 1024)
    );
    assert_eq!(
        fs::read_to_string(job_dir.join("cpu.max")).unwrap(),
        "150000 100000\n"
    );
    let procs_pid: u32 = fs::read_to_string(job_dir.join("cgroup.procs"))
        .unwrap()
        .trim()
        .parse()
        .expect("numeric pid in cgroup.procs");
    assert!(procs_pid > 0);
    assert_eq!(
        fs::read_to_string(job_dir.join("cgroup.kill")).unwrap(),
        "1\n"
    );

    drop(cp);
    worker.join().unwrap().unwrap();
}

#[test]
fn live_linux_cgroup_v2_pids_max_caps_fork_bomb_and_cgroup_kill_reaps_all() {
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("SKIP: live Linux cgroup v2 test requires Linux");
        return;
    }

    #[cfg(target_os = "linux")]
    {
        use std::process::{Command, Stdio};

        let root_candidate = std::env::var_os("RVISOR_TEST_CGROUP_ROOT")
            .map(PathBuf::from)
            .or_else(detect_delegated_cgroup_root);

        let Some(delegated_root) = root_candidate else {
            eprintln!(
                "SKIP: no writable delegated cgroup v2 subtree available on this host \
                 (set RVISOR_TEST_CGROUP_ROOT to run live cgroup v2 test)"
            );
            return;
        };

        let policy = CgroupPolicy {
            pids_max_override: Some(6),
            kill_drain_timeout: Duration::from_secs(2),
            ..CgroupPolicy::default()
        };
        let hook = match CgroupV2Hook::open(&delegated_root, policy) {
            Ok(h) if h.controllers().pids => h,
            Ok(_) => {
                eprintln!(
                    "SKIP: delegated cgroup `{}` does not have `pids` enabled in subtree_control",
                    delegated_root.display()
                );
                return;
            }
            Err(err) => {
                eprintln!(
                    "SKIP: delegated cgroup `{}` is not usable: {err}",
                    delegated_root.display()
                );
                return;
            }
        };

        static LIVE_SEQ: AtomicUsize = AtomicUsize::new(1);
        let seq = LIVE_SEQ.fetch_add(1, Ordering::Relaxed) as u64;
        let job_id = JobId::new(9, seq);
        let epoch = PlacementEpoch(1);

        struct LiveGuard {
            child: Option<std::process::Child>,
            hook: Arc<CgroupV2Hook>,
            job_id: JobId,
            attempt: u32,
            epoch: PlacementEpoch,
        }
        impl Drop for LiveGuard {
            fn drop(&mut self) {
                self.hook
                    .on_exit_committed(self.job_id, self.attempt, self.epoch);
                if let Some(mut c) = self.child.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        }

        let hook = Arc::new(hook);
        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg(
                "sleep 0.1; \
                 i=0; \
                 while [ $i -lt 25 ]; do \
                   sleep 30 & \
                   i=$((i + 1)); \
                 done; \
                 sleep 30",
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn fork-bomb test shell");
        let pid = child.id();
        let mut guard = LiveGuard {
            child: Some(child),
            hook: Arc::clone(&hook),
            job_id,
            attempt: 1,
            epoch,
        };

        let ctx = JobSpawnContext {
            job_id,
            tenant_id: 1,
            attempt: Attempt(1),
            epoch,
            pid,
            uid: 0,
            cpu_millis: 1000,
            memory_mib: 64,
            runtime: JobRuntime::Rvisor,
            is_prestarted_pool: false,
        };

        hook.after_spawn(&ctx)
            .expect("move child into live cgroup v2");
        let job_dir = hook.job_dir_for(job_id, 1, epoch).expect("tracked job dir");

        // Give the fork-bomb loop time to hit pids.max.
        thread::sleep(Duration::from_millis(400));
        let pids_current: u32 = fs::read_to_string(job_dir.join("pids.current"))
            .expect("read pids.current")
            .trim()
            .parse()
            .expect("parse pids.current");
        assert!(
            pids_current <= 6,
            "pids.max=6 must cap fork bomb, observed pids.current={pids_current}"
        );

        // Tear down via on_exit_committed -> cgroup.kill -> remove_dir.
        hook.on_exit_committed(job_id, 1, epoch);
        if let Some(mut c) = guard.child.take() {
            let _ = c.wait();
        }

        assert!(
            !job_dir.exists(),
            "live cgroup v2 directory `{}` must be removed after cgroup.kill",
            job_dir.display()
        );
    }
}

#[test]
fn cgroup_v2_hook_on_exit_committed_prevents_aba_across_epochs_and_attempts() {
    let tmp = TempDir::new("rvisor-cgroup-aba");
    let root = tmp.0.join("cg-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
    fs::write(root.join("cgroup.subtree_control"), "cpu memory pids\n").unwrap();
    fs::write(root.join("cgroup.procs"), "").unwrap();

    let hook = CgroupV2Hook::open(
        &root,
        CgroupPolicy {
            pids_max_override: Some(32),
            kill_drain_timeout: Duration::from_millis(5),
            ..CgroupPolicy::default()
        },
    )
    .unwrap();

    let job_id = JobId::new(7, 707);
    let mk_ctx = |attempt: u32, epoch: u64, pid: u32| JobSpawnContext {
        job_id,
        tenant_id: 1,
        attempt: Attempt(attempt),
        epoch: PlacementEpoch(epoch),
        pid,
        uid: 1000,
        cpu_millis: 1000,
        memory_mib: 64,
        runtime: JobRuntime::Rvisor,
        is_prestarted_pool: false,
    };

    hook.after_spawn(&mk_ctx(1, 1, 1001)).unwrap();
    hook.after_spawn(&mk_ctx(1, 2, 1002)).unwrap();
    hook.after_spawn(&mk_ctx(2, 1, 1003)).unwrap();
    assert_eq!(hook.active_count(), 3);

    let dir_a1_e1 = root.join(job_cgroup_dir_name(job_id, 1, PlacementEpoch(1)));
    let dir_a1_e2 = root.join(job_cgroup_dir_name(job_id, 1, PlacementEpoch(2)));
    let dir_a2_e1 = root.join(job_cgroup_dir_name(job_id, 2, PlacementEpoch(1)));
    assert!(dir_a1_e1.is_dir());
    assert!(dir_a1_e2.is_dir());
    assert!(dir_a2_e1.is_dir());

    // Delayed exit for (attempt=1, epoch=1) MUST NOT touch (attempt=1, epoch=2) or (attempt=2, epoch=1).
    hook.on_exit_committed(job_id, 1, PlacementEpoch(1));
    assert_eq!(hook.active_count(), 2);
    assert_eq!(hook.job_dir_for(job_id, 1, PlacementEpoch(1)), None);
    assert_eq!(
        hook.job_dir_for(job_id, 1, PlacementEpoch(2)),
        Some(dir_a1_e2.clone())
    );
    assert_eq!(
        hook.job_dir_for(job_id, 2, PlacementEpoch(1)),
        Some(dir_a2_e1.clone())
    );
    assert_eq!(
        fs::read_to_string(dir_a1_e1.join("cgroup.kill")).unwrap(),
        "1\n"
    );
    assert!(
        !dir_a1_e2.join("cgroup.kill").exists(),
        "newer epoch placement must not be killed by older epoch teardown"
    );
    assert!(
        !dir_a2_e1.join("cgroup.kill").exists(),
        "newer attempt placement must not be killed by older attempt teardown"
    );

    // Even a repeated/untracked call for (1, PlacementEpoch(1)) must not scan or touch siblings.
    hook.on_exit_committed(job_id, 1, PlacementEpoch(1));
    assert!(!dir_a1_e2.join("cgroup.kill").exists());
    assert!(!dir_a2_e1.join("cgroup.kill").exists());
    assert_eq!(hook.active_count(), 2);
}

#[test]
fn lifecycle_hook_commits_on_self_fence() {
    let tmp = TempDir::new("rvisor-lc-self-fence");
    let marker_dir = tmp.0.join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let launcher = write_warden_launcher(&tmp.0, "wait_terminate", &marker_dir);

    let events = Arc::new(Mutex::new(Vec::new()));
    let hook = Arc::new(RecordingHook::new(
        "fence",
        marker_dir.clone(),
        Arc::clone(&events),
    ));

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = make_worker_config(cp_listener.local_addr().unwrap(), &tmp.0, launcher, 0)
        .with_job_lifecycle_hook(hook);

    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));

    // Join with a short lease window and ignore LeaseRenewRequest so the worker self-fences.
    cp_listener.set_nonblocking(false).unwrap();
    let (mut cp, _) = cp_listener.accept().unwrap();
    cp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let (hdr, msg) = recv_worker_msg(&mut cp);
    assert!(matches!(msg, WorkerMessage::JoinRequest(_)));
    send_worker_msg(
        &mut cp,
        &WorkerMessage::JoinResponse(JoinResponse {
            worker_id: 7,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 800,
            fence_margin_ms: 200,
            telemetry_interval_ms: 60_000,
            tunnel_key: [0u8; 32],
            negotiated_protocol_version: PROTOCOL_VERSION,
        }),
        hdr.correlation_id,
    );

    let job_id = JobId::new(8, 808);
    send_worker_msg(
        &mut cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item(job_id, 21, 3)],
        }),
        80,
    );
    let outcome = wait_for_ready_or_fail(&mut cp, job_id);
    assert!(matches!(outcome, ReadyOutcome::Ready { .. }));

    // Wait for lease expiry -> self-fence -> kill -> on_exit_committed with exact (job_id, 1, 3).
    assert!(
        wait_until(Duration::from_secs(5), || {
            events.lock().unwrap().iter().any(|e| {
                matches!(
                    e,
                    HookEvent::OnExitCommitted {
                        job_id: j,
                        attempt: 1,
                        epoch: PlacementEpoch(3),
                        ..
                    } if *j == job_id
                )
            })
        }),
        "expected self-fence to trigger on_exit_committed for active job"
    );

    // After self-fence ends all active sandboxes, the worker closes the fenced session
    // and rejoins (#2228). Accept the rejoin with a fresh lease and close that session
    // cleanly so the in-process worker thread exits.
    drop(cp);
    let (mut cp2, _) = cp_listener.accept().unwrap();
    cp2.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let (hdr2, msg2) = recv_worker_msg(&mut cp2);
    assert!(matches!(msg2, WorkerMessage::JoinRequest(_)));
    send_worker_msg(
        &mut cp2,
        &WorkerMessage::JoinResponse(JoinResponse {
            worker_id: 7,
            lease_term: LeaseTerm(2),
            lease_duration_ms: 60_000,
            fence_margin_ms: 5_000,
            telemetry_interval_ms: 60_000,
            tunnel_key: [0u8; 32],
            negotiated_protocol_version: PROTOCOL_VERSION,
        }),
        hdr2.correlation_id,
    );
    drop(cp2);
    worker.join().unwrap().unwrap();
}

#[test]
fn lifecycle_hook_panic_in_on_exit_committed_is_isolated() {
    let tmp = TempDir::new("rvisor-lc-panic-iso");
    let marker_dir = tmp.0.join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let launcher = write_warden_launcher(&tmp.0, "exit_clean", &marker_dir);

    struct PanickingHook;
    impl JobLifecycleHook for PanickingHook {
        fn after_spawn(&self, _ctx: &JobSpawnContext) -> io::Result<()> {
            Ok(())
        }
        fn on_exit_committed(&self, _job_id: JobId, _attempt: u32, _epoch: PlacementEpoch) {
            panic!("intentional test panic in on_exit_committed");
        }
    }

    let events = Arc::new(Mutex::new(Vec::new()));
    let hook1 = Arc::new(RecordingHook::new(
        "hook1",
        marker_dir.clone(),
        Arc::clone(&events),
    ));
    let hook3 = Arc::new(RecordingHook::new(
        "hook3",
        marker_dir.clone(),
        Arc::clone(&events),
    ));

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = make_worker_config(cp_listener.local_addr().unwrap(), &tmp.0, launcher, 0)
        .with_job_lifecycle_hook(hook1)
        .with_job_lifecycle_hook(Arc::new(PanickingHook))
        .with_job_lifecycle_hook(hook3);

    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = accept_and_join(&cp_listener);

    let job_id = JobId::new(10, 1001);
    send_worker_msg(
        &mut cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item(job_id, 3, 2)],
        }),
        90,
    );
    assert!(matches!(
        wait_for_ready_or_fail(&mut cp, job_id),
        ReadyOutcome::Ready { .. }
    ));
    let _ = wait_for_exit_report(&mut cp, job_id);

    assert!(wait_until(Duration::from_secs(2), || {
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, HookEvent::OnExitCommitted { .. }))
            .count()
            == 2
    }));

    drop(cp);
    worker.join().unwrap().unwrap();

    let exit_hooks: Vec<&'static str> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            HookEvent::OnExitCommitted {
                hook,
                job_id: j,
                attempt: 1,
                epoch: PlacementEpoch(2),
            } if *j == job_id => Some(*hook),
            _ => None,
        })
        .collect();
    assert_eq!(exit_hooks, vec!["hook3", "hook1"]);
}

#[test]
fn restart_removes_job_dir_for_committed_exit() {
    use rvisor_worker::journal::{ExitOutboxRecord, JournalData, JournalStore};

    let tmp = TempDir::new("rvisor-outbox");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = make_worker_config(
        listener.local_addr().unwrap(),
        &tmp.0,
        tmp.0.join("unused"),
        0,
    );
    let record = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: JobId::new(11, 1101),
        worker_id: 7,
        attempt: Attempt(2),
        epoch: PlacementEpoch(3),
        reason: ExitReason::Exited,
        exit_code: 42,
        exited_at_unix_ms: now_unix_ms(),
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    JournalStore::open(cfg.journal_dir.clone())
        .unwrap()
        .save(&JournalData {
            exit_outbox: vec![ExitOutboxRecord {
                record,
                result: BlobId::ZERO,
            }],
            ..Default::default()
        })
        .unwrap();
    let dir = cfg.journal_dir.join("s-b-44d-2-3.d");
    let sibling = cfg.journal_dir.join("s-b-44d-2-4.d");
    fs::create_dir(&dir).unwrap();
    fs::create_dir(&sibling).unwrap();
    fs::write(dir.join("upper.ext4"), b"disk").unwrap();

    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = accept_and_join(&listener);
    let reported = wait_for_exit_report(&mut cp, record.job_id);
    drop(cp);
    assert!(wait_until(Duration::from_secs(10), || worker.is_finished()));
    worker.join().unwrap().unwrap();
    assert_eq!(reported, record);
    assert!(!dir.exists());
    assert!(!sibling.exists());
}

#[test]
fn restart_recovered_exit_cleans_up_exact_stale_cgroup_dir() {
    use rvisor_worker::journal::{ActiveSandboxRecord, JournalData, JournalStore};

    let tmp = TempDir::new("rvisor-lc-restart-cg");
    let marker_dir = tmp.0.join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let launcher = write_warden_launcher(&tmp.0, "exit_clean", &marker_dir);

    let mock_cg = tmp.0.join("mock-cg");
    fs::create_dir_all(&mock_cg).unwrap();
    fs::write(mock_cg.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
    fs::write(mock_cg.join("cgroup.subtree_control"), "cpu memory pids\n").unwrap();
    fs::write(mock_cg.join("cgroup.procs"), "").unwrap();

    let job_id = JobId::new(11, 1101);
    let recovered_attempt = Attempt(2);
    let recovered_epoch = PlacementEpoch(3);

    // Pre-create stale cgroup dir for the exact recovered placement AND a sibling epoch dir
    // that must remain untouched.
    let stale_dir = mock_cg.join(job_cgroup_dir_name(
        job_id,
        recovered_attempt.0,
        recovered_epoch,
    ));
    let sibling_dir = mock_cg.join(job_cgroup_dir_name(
        job_id,
        recovered_attempt.0,
        PlacementEpoch(4),
    ));
    fs::create_dir_all(&stale_dir).unwrap();
    fs::write(stale_dir.join("cgroup.procs"), "").unwrap();
    fs::create_dir_all(&sibling_dir).unwrap();
    fs::write(sibling_dir.join("cgroup.procs"), "").unwrap();

    // Persist an active job in the worker journal whose socket & exit journal are gone
    // (so restart recovery produces a RecoveredExit for (job_id, Attempt(2), PlacementEpoch(3))).
    let journal_dir = tmp.0.join("journal");
    JournalStore::open(journal_dir.clone())
        .unwrap()
        .save(&JournalData {
            highest_leader_term: LeaderTerm(1),
            tombstones: Vec::new(),
            active_jobs: vec![ActiveSandboxRecord {
                job_id,
                request_id: [0x99; 16],
                attempt: recovered_attempt,
                epoch: recovered_epoch,
                worker_id: 7,
                limits: JobLimits {
                    cpu_millis: 500,
                    memory_mib: 64,
                },
                deadline_unix_ms: now_unix_ms() + 60_000,
                control_socket_path: journal_dir.join("missing.sock"),
                exit_journal_path: journal_dir.join("missing.exit"),
                runtime: JobRuntime::Rvisor,
                is_image_build: false,
                process_pid: 0,
                process_start_ticks: 0,
            }],
            completed_requests: Vec::new(),
            exit_outbox: Vec::new(),
        })
        .unwrap();

    let events = Arc::new(Mutex::new(Vec::new()));
    let hook = Arc::new(RecordingHook::new(
        "restart",
        marker_dir.clone(),
        Arc::clone(&events),
    ));

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = make_worker_config(cp_listener.local_addr().unwrap(), &tmp.0, launcher, 0)
        .with_cgroup_root(&mock_cg)
        .with_job_lifecycle_hook(hook);

    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = accept_and_join(&cp_listener);

    let exit_rec = wait_for_exit_report(&mut cp, job_id);
    assert_eq!(exit_rec.attempt, recovered_attempt);
    assert_eq!(exit_rec.epoch, recovered_epoch);

    assert!(wait_until(Duration::from_secs(2), || {
        fs::read_to_string(stale_dir.join("cgroup.kill")).is_ok_and(|s| s == "1\n")
    }));
    assert_eq!(
        fs::read_to_string(stale_dir.join("cgroup.kill")).unwrap(),
        "1\n"
    );
    assert!(
        !sibling_dir.join("cgroup.kill").exists(),
        "restart recovery must not touch sibling epoch cgroup directory"
    );

    drop(cp);
    worker.join().unwrap().unwrap();

    let recorded = events.lock().unwrap();
    assert!(recorded.iter().any(|e| matches!(
        e,
        HookEvent::OnExitCommitted {
            hook: "restart",
            job_id: j,
            attempt: 2,
            epoch: PlacementEpoch(3),
        } if *j == job_id
    )));
}

#[test]
fn nested_warden_guest_cgroup_layout_limits_pid_placement_and_teardown() {
    let tmp = TempDir::new("rvisor-cgroup-nested");
    let root = tmp.0.join("cg-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
    fs::write(root.join("cgroup.subtree_control"), "cpu memory pids\n").unwrap();
    fs::write(root.join("cgroup.procs"), "").unwrap();

    let default_policy = CgroupPolicy::default();
    assert!(!default_policy.nested_warden_guest);
    assert_eq!(
        default_policy.warden_memory_reserve_mib,
        DEFAULT_WARDEN_MEMORY_RESERVE_MIB
    );

    let policy = CgroupPolicy {
        kill_drain_timeout: Duration::from_millis(5),
        ..CgroupPolicy::default()
    }
    .with_nested_warden_guest(true);
    assert!(policy.nested_warden_guest);
    assert_eq!(policy.warden_memory_reserve_mib, 64);

    let hook = CgroupV2Hook::open(&root, policy).expect("open nested mock cgroup root");
    let job_id = JobId::new(4, 21);
    let epoch = PlacementEpoch(2);
    let ctx = JobSpawnContext {
        job_id,
        tenant_id: 99,
        attempt: Attempt(1),
        epoch,
        pid: 51515,
        uid: 1000,
        cpu_millis: 2000,
        memory_mib: 256,
        runtime: JobRuntime::Rvisor,
        is_prestarted_pool: false,
    };

    hook.after_spawn(&ctx).expect("after_spawn nested");
    let job_dir = root.join(job_cgroup_dir_name(job_id, 1, epoch));
    let warden_dir = job_dir.join("warden");
    let guest_dir = job_dir.join("guest");

    assert!(job_dir.is_dir());
    assert!(warden_dir.is_dir());
    assert!(guest_dir.is_dir());
    assert_eq!(hook.job_dir_for(job_id, 1, epoch), Some(job_dir.clone()));
    assert_eq!(
        hook.guest_cgroup_path(job_id, 1, epoch),
        Some(guest_dir.clone())
    );

    // Parent aggregate limits and subtree_control.
    assert_eq!(
        fs::read_to_string(job_dir.join("pids.max")).unwrap(),
        "256\n"
    );
    assert_eq!(
        fs::read_to_string(job_dir.join("cpu.max")).unwrap(),
        "200000 100000\n"
    );
    assert_eq!(
        fs::read_to_string(job_dir.join("memory.max")).unwrap(),
        format!("{}\n", (256u64 + 64u64) * 1024 * 1024)
    );
    let subtree = fs::read_to_string(job_dir.join("cgroup.subtree_control")).unwrap();
    assert!(subtree.contains("+pids"));
    assert!(subtree.contains("+memory"));
    assert!(subtree.contains("+cpu"));

    // Separate warden and guest memory.max limits, and PID placed in warden/cgroup.procs.
    assert_eq!(
        fs::read_to_string(warden_dir.join("memory.max")).unwrap(),
        format!("{}\n", 64u64 * 1024 * 1024)
    );
    assert_eq!(
        fs::read_to_string(guest_dir.join("memory.max")).unwrap(),
        format!("{}\n", 256u64 * 1024 * 1024)
    );
    assert_eq!(
        fs::read_to_string(warden_dir.join("cgroup.procs")).unwrap(),
        "51515\n"
    );
    assert!(!job_dir.join("cgroup.procs").exists());
    assert!(!guest_dir.join("cgroup.procs").exists());

    // Only a warden has a guest to put in a cgroup of its own: bare and vivid jobs stay
    // flat even when nested_warden_guest is enabled.
    for (sequence, runtime) in [(22, JobRuntime::Bare), (23, JobRuntime::Vivid)] {
        let flat_job_id = JobId::new(4, sequence);
        let flat_ctx = JobSpawnContext {
            job_id: flat_job_id,
            tenant_id: 99,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            pid: 61616,
            uid: 1000,
            cpu_millis: 1000,
            memory_mib: 128,
            runtime,
            is_prestarted_pool: false,
        };
        hook.after_spawn(&flat_ctx).expect("after_spawn flat");
        let flat_dir = root.join(job_cgroup_dir_name(flat_job_id, 1, PlacementEpoch(1)));
        assert!(!flat_dir.join("warden").exists(), "{runtime:?}");
        assert!(!flat_dir.join("guest").exists(), "{runtime:?}");
        assert_eq!(
            hook.guest_cgroup_path(flat_job_id, 1, PlacementEpoch(1)),
            Some(flat_dir.clone())
        );
        assert_eq!(
            fs::read_to_string(flat_dir.join("cgroup.procs")).unwrap(),
            "61616\n"
        );
        assert_eq!(
            hook.existing_guest_cgroup_path(flat_job_id, 1, PlacementEpoch(1)),
            Some(flat_dir)
        );
        hook.on_exit_committed(flat_job_id, 1, PlacementEpoch(1));
    }

    // Teardown writes cgroup.kill and removes child sub-cgroups then parent.
    hook.on_exit_committed(job_id, 1, epoch);
    assert_eq!(hook.active_count(), 0);
    assert_eq!(hook.guest_cgroup_path(job_id, 1, epoch), None);
    assert_eq!(
        fs::read_to_string(job_dir.join("cgroup.kill")).unwrap(),
        "1\n"
    );

    // Clear synthetic regular files in child dirs (simulating virtual cgroupfs files)
    // and verify on_exit_committed removes guest and warden subdirs cleanly.
    let _ = fs::remove_file(guest_dir.join("memory.max"));
    let _ = fs::remove_file(warden_dir.join("memory.max"));
    let _ = fs::remove_file(warden_dir.join("cgroup.procs"));
    hook.on_exit_committed(job_id, 1, epoch);
    assert!(!guest_dir.exists(), "guest sub-cgroup must be removed");
    assert!(!warden_dir.exists(), "warden sub-cgroup must be removed");

    // Clear synthetic regular files in parent job_dir and remove it.
    for f in [
        "pids.max",
        "cpu.max",
        "memory.max",
        "cgroup.subtree_control",
        "cgroup.kill",
    ] {
        let _ = fs::remove_file(job_dir.join(f));
    }
    fs::remove_dir(&job_dir).expect("parent job_dir removable once children are gone");
    assert!(!job_dir.exists());
}

#[test]
fn parse_psi_pressure_valid_and_malformed_inputs() {
    let memory_raw = "\
some avg10=0.50 avg60=1.25 avg300=12.34 total=12345
full avg10=0.05 avg60=100.00 avg300=0.00 total=67890
";
    let mem = parse_psi_pressure(memory_raw).expect("valid memory.pressure");
    assert_eq!(
        mem,
        PsiMetrics {
            some: PsiLine {
                avg10_bps: 50,
                avg60_bps: 125,
                avg300_bps: 1234,
                total_us: 12_345,
            },
            full: Some(PsiLine {
                avg10_bps: 5,
                avg60_bps: 10_000,
                avg300_bps: 0,
                total_us: 67_890,
            }),
        }
    );

    let cpu_raw = "some avg10=2.5 avg60=0 avg300=0.00 total=999\n";
    let cpu = parse_psi_pressure(cpu_raw).expect("valid some-only cpu.pressure");
    assert_eq!(
        cpu,
        PsiMetrics {
            some: PsiLine {
                avg10_bps: 250,
                avg60_bps: 0,
                avg300_bps: 0,
                total_us: 999,
            },
            full: None,
        }
    );

    for bad in [
        "",
        "   \n",
        "full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        "bogus avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        "some avg10=0.00 avg60=0.00 total=0\n",
        "some avg10=-1.00 avg60=0.00 avg300=0.00 total=0\n",
        "some avg10=1.234 avg60=0.00 avg300=0.00 total=0\n",
        "some avg10=0.00 avg60=0.00 avg300=0.00 total=nan\n",
        "some avg10=0.00 avg60=0.00 avg300=0.00 total=1 extra=2\n",
        "some avg10=0.00 avg60=0.00 avg300=0.00 total=1\nsome avg10=0.00 avg60=0.00 avg300=0.00 total=2\n",
    ] {
        let err = parse_psi_pressure(bad).expect_err(&format!("must reject `{bad:?}`"));
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }
}

#[test]
fn read_cgroup_telemetry_and_hook_sample_telemetry() {
    let tmp = TempDir::new("rvisor-cgroup-telemetry");
    let root = tmp.0.join("cg-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
    fs::write(root.join("cgroup.subtree_control"), "cpu memory pids\n").unwrap();
    fs::write(root.join("cgroup.procs"), "").unwrap();

    let hook = CgroupV2Hook::open(
        &root,
        CgroupPolicy::default().with_nested_warden_guest(true),
    )
    .expect("open nested hook");
    let job_id = JobId::new(8, 88);
    let epoch = PlacementEpoch(3);
    assert!(hook.sample_telemetry(job_id, 1, epoch).is_none());

    hook.after_spawn(&JobSpawnContext {
        job_id,
        tenant_id: 7,
        attempt: Attempt(1),
        epoch,
        pid: 77777,
        uid: 1000,
        cpu_millis: 1000,
        memory_mib: 128,
        runtime: JobRuntime::Rvisor,
        is_prestarted_pool: false,
    })
    .expect("after_spawn");

    let guest_dir = hook
        .guest_cgroup_path(job_id, 1, epoch)
        .expect("guest cgroup path");
    fs::write(guest_dir.join("memory.current"), "41943040\n").unwrap();
    fs::write(guest_dir.join("memory.peak"), "67108864\n").unwrap();
    fs::write(
        guest_dir.join("cpu.stat"),
        "usage_usec 2500000\nuser_usec 2000000\nsystem_usec 500000\n",
    )
    .unwrap();
    fs::write(
        guest_dir.join("memory.pressure"),
        "some avg10=0.50 avg60=1.25 avg300=0.00 total=12345\n\
         full avg10=0.10 avg60=0.20 avg300=0.00 total=678\n",
    )
    .unwrap();
    fs::write(
        guest_dir.join("cpu.pressure"),
        "some avg10=3.45 avg60=1.00 avg300=0.25 total=98765\n",
    )
    .unwrap();

    let expected = CgroupTelemetrySample {
        current_memory_bytes: Some(41_943_040),
        lifetime_peak_bytes: Some(67_108_864),
        cpu_usage_usec: Some(2_500_000),
        memory_psi: Some(PsiMetrics {
            some: PsiLine {
                avg10_bps: 50,
                avg60_bps: 125,
                avg300_bps: 0,
                total_us: 12_345,
            },
            full: Some(PsiLine {
                avg10_bps: 10,
                avg60_bps: 20,
                avg300_bps: 0,
                total_us: 678,
            }),
        }),
        cpu_psi: Some(PsiMetrics {
            some: PsiLine {
                avg10_bps: 345,
                avg60_bps: 100,
                avg300_bps: 25,
                total_us: 98_765,
            },
            full: None,
        }),
    };

    // Path-based read_cgroup_telemetry reads lifetime_peak_bytes and never writes to memory.peak.
    let sample = hook
        .sample_telemetry(job_id, 1, epoch)
        .expect("tracked job")
        .expect("read telemetry");
    assert_eq!(sample, expected);
    assert_eq!(
        fs::read_to_string(guest_dir.join("memory.peak")).unwrap(),
        "67108864\n"
    );

    // Read-only memory.peak is readable via path-based telemetry.
    let ro_dir = tmp.0.join("ro-peak-cg");
    fs::create_dir_all(&ro_dir).unwrap();
    let ro_peak = ro_dir.join("memory.peak");
    fs::write(&ro_peak, "8388608\n").unwrap();
    let mut perms = fs::metadata(&ro_peak).unwrap().permissions();
    perms.set_mode(0o444);
    fs::set_permissions(&ro_peak, perms).unwrap();

    let ro_sample = read_cgroup_telemetry(&ro_dir).expect("read with read-only peak");
    assert_eq!(ro_sample.current_memory_bytes, None);
    assert_eq!(ro_sample.lifetime_peak_bytes, Some(8_388_608));
    assert_eq!(ro_sample.cpu_usage_usec, None);
    assert_eq!(ro_sample.memory_psi, None);
    assert_eq!(ro_sample.cpu_psi, None);

    // Restore permissions so TempDir Drop cleans up cleanly.
    let mut perms = fs::metadata(&ro_peak).unwrap().permissions();
    perms.set_mode(0o644);
    fs::set_permissions(&ro_peak, perms).unwrap();
}

/// Child helper for `live_linux_cgroup_v2_memory_peak_interval_reset_per_fd`.
#[test]
fn cgroup_memory_peak_alloc_helper() {
    if std::env::var_os("RVISOR_TEST_CGROUP_MEM_ALLOC").is_none() {
        return;
    }
    let mut go = [0u8; 1];
    if io::stdin().read_exact(&mut go).is_err() {
        return;
    }

    // Allocate, dirty every page, and free 100 MiB (glibc mmaps large Vecs and
    // unmaps them immediately on drop).
    let mut buf = vec![0u8; 100 * 1024 * 1024];
    for idx in (0..buf.len()).step_by(4096) {
        buf[idx] = 1;
    }
    std::hint::black_box(&buf);
    drop(buf);

    let mut out = io::stdout();
    let _ = out.write_all(b"RVISOR_ALLOC_DONE\n");
    let _ = out.flush();

    let mut done = [0u8; 1];
    let _ = io::stdin().read(&mut done);
}

#[test]
fn live_linux_cgroup_v2_memory_peak_interval_reset_per_fd() {
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("SKIP: live Linux cgroup v2 memory.peak interval test requires Linux");
        return;
    }

    #[cfg(target_os = "linux")]
    {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};

        let root_candidate = std::env::var_os("RVISOR_TEST_CGROUP_ROOT")
            .map(PathBuf::from)
            .or_else(detect_delegated_cgroup_root);

        let Some(delegated_root) = root_candidate else {
            eprintln!(
                "SKIP: no writable delegated cgroup v2 subtree available on this host \
                 (set RVISOR_TEST_CGROUP_ROOT or run inside a delegated scope to run live cgroup v2 test)"
            );
            return;
        };

        let policy = CgroupPolicy {
            kill_drain_timeout: Duration::from_secs(2),
            ..CgroupPolicy::default()
        };
        let hook = match CgroupV2Hook::open(&delegated_root, policy) {
            Ok(h) if h.controllers().memory => h,
            Ok(_) => {
                eprintln!(
                    "SKIP: delegated cgroup `{}` does not have `memory` enabled in subtree_control",
                    delegated_root.display()
                );
                return;
            }
            Err(err) => {
                eprintln!(
                    "SKIP: delegated cgroup `{}` is not usable: {err}",
                    delegated_root.display()
                );
                return;
            }
        };

        static LIVE_PEAK_SEQ: AtomicUsize = AtomicUsize::new(1);
        let seq = LIVE_PEAK_SEQ.fetch_add(1, Ordering::Relaxed) as u64;
        let job_id = JobId::new(12, seq);
        let epoch = PlacementEpoch(1);

        struct LiveGuard {
            child: Option<std::process::Child>,
            hook: Arc<CgroupV2Hook>,
            job_id: JobId,
            attempt: u32,
            epoch: PlacementEpoch,
        }
        impl Drop for LiveGuard {
            fn drop(&mut self) {
                if let Some(mut c) = self.child.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                self.hook
                    .on_exit_committed(self.job_id, self.attempt, self.epoch);
            }
        }

        let hook = Arc::new(hook);
        let exe = std::env::current_exe().expect("current_exe");
        let mut child = Command::new(&exe)
            .args(["--exact", "cgroup_memory_peak_alloc_helper", "--nocapture"])
            .env("RVISOR_TEST_CGROUP_MEM_ALLOC", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn memory-peak alloc helper");
        let pid = child.id();
        let mut child_stdin = child.stdin.take().expect("child stdin");
        let child_stdout = child.stdout.take().expect("child stdout");
        let mut guard = LiveGuard {
            child: Some(child),
            hook: Arc::clone(&hook),
            job_id,
            attempt: 1,
            epoch,
        };

        hook.after_spawn(&JobSpawnContext {
            job_id,
            tenant_id: 1,
            attempt: Attempt(1),
            epoch,
            pid,
            uid: 0,
            cpu_millis: 1000,
            memory_mib: 512,
            runtime: JobRuntime::Rvisor,
            is_prestarted_pool: false,
        })
        .expect("move helper child into live cgroup v2");

        let job_dir = hook.job_dir_for(job_id, 1, epoch).expect("tracked job dir");
        let Some(fds) = CgroupSeriesFds::open(&job_dir) else {
            eprintln!(
                "SKIP: `{}` missing memory.current or cpu.stat (memory/cpu controllers unavailable)",
                job_dir.display()
            );
            return;
        };
        if !fds.has_exact_peak() {
            eprintln!(
                "SKIP: `{}/memory.peak` could not be opened read-write (kernel older than 6.12 or missing)",
                job_dir.display()
            );
            return;
        }

        // Tell child to allocate, touch, and free 100 MiB, then wait for completion.
        child_stdin.write_all(b"g").expect("signal child");
        child_stdin.flush().expect("flush child stdin");
        let mut reader = BufReader::new(child_stdout);
        let mut line = String::new();
        let mut saw_done = false;
        loop {
            line.clear();
            let n = reader.read_line(&mut line).expect("read child stdout");
            if n == 0 {
                break;
            }
            if line.trim() == "RVISOR_ALLOC_DONE" {
                saw_done = true;
                break;
            }
        }
        assert!(
            saw_done,
            "helper child exited without printing RVISOR_ALLOC_DONE"
        );

        // Sample 1: reads interval peak (> 90 MiB) and resets the per-FD watermark.
        let s1 = fds.sample(true);
        // Sample 2: reads reset watermark through the same FD (far below 90 MiB).
        let s2 = fds.sample(true);
        // Fresh open still reads the cgroup's lifetime peak (> 90 MiB).
        let fresh = read_cgroup_telemetry(&job_dir).expect("fresh read_cgroup_telemetry");

        let peak1 = s1.interval_peak_bytes.expect("sample1 interval peak");
        let peak2 = s2.interval_peak_bytes.expect("sample2 interval peak");
        let lifetime = fresh.lifetime_peak_bytes.expect("fresh lifetime peak");
        eprintln!(
            "live cgroup memory.peak interval test: sample1={} B ({:.1} MiB), \
             sample2={} B ({:.1} MiB), lifetime={} B ({:.1} MiB), cur2={:?}",
            peak1,
            peak1 as f64 / (1024.0 * 1024.0),
            peak2,
            peak2 as f64 / (1024.0 * 1024.0),
            lifetime,
            lifetime as f64 / (1024.0 * 1024.0),
            s2.current_memory_bytes,
        );

        assert!(
            peak1 > 90 * 1024 * 1024,
            "first interval peak must exceed 90 MiB after 100 MiB alloc+free, got {peak1}"
        );
        assert!(
            peak2 < 30 * 1024 * 1024,
            "second interval peak after per-FD reset must be far below 90 MiB, got {peak2}"
        );
        assert!(
            lifetime > 90 * 1024 * 1024,
            "fresh open must still report lifetime peak > 90 MiB, got {lifetime}"
        );

        drop(fds);
        drop(child_stdin);
        if let Some(mut c) = guard.child.take() {
            let _ = c.wait();
        }
        hook.on_exit_committed(job_id, 1, epoch);
        assert!(
            !job_dir.exists(),
            "live cgroup v2 directory `{}` must be removed after teardown",
            job_dir.display()
        );
    }
}
