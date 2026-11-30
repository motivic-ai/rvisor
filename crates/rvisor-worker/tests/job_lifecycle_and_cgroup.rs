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
    AdmitDecision, Attempt, BlobId, ExitReason, ExitRecord, FrameHeader, JobId, JobLimits,
    JobRuntime, JoinResponse, LeaderTerm, LeaseTerm, PROTOCOL_VERSION, PlacementEpoch,
    RECORD_VERSION, ReadyOutcome, SpawnBatch, SpawnItem, SpawnMode, SpawnSource, TerminateRequest,
    WardenControlMessage, WorkerMessage,
};
use rvisor_worker::{
    CgroupPolicy, CgroupV2Hook, DEFAULT_IMDS_POLL_INTERVAL_MS, JobLifecycleHook, JobSpawnContext,
    WorkerConfig, detect_delegated_cgroup_root, job_cgroup_dir_name,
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
        spec_validator: None,
        snapshot_committed_hook: None,
        job_lifecycle_hooks: Vec::new(),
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
        request_id,
        job_id,
        attempt: Attempt(1),
        epoch: PlacementEpoch(epoch),
        source: SpawnSource::ColdBoot { spec: BlobId::ZERO },
        mode: SpawnMode::Clone,
        limits: JobLimits {
            cpu_millis: 1500,
            memory_mib: 128,
        },
        deadline_unix_ms: now_unix_ms() + 60_000,
        tenant_id,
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

    fn on_exit_committed(&self, job_id: JobId) {
        self.events
            .lock()
            .unwrap()
            .push(HookEvent::OnExitCommitted {
                hook: self.name,
                job_id,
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

    let job_dir = root.join(job_cgroup_dir_name(job_id, epoch));
    assert_eq!(hook.job_dir_for(job_id), Some(job_dir.clone()));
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

    hook.on_exit_committed(job_id);
    assert_eq!(hook.active_count(), 0);
    assert_eq!(hook.job_dir_for(job_id), None);
    assert_eq!(
        fs::read_to_string(job_dir.join("cgroup.kill")).unwrap(),
        "1\n"
    );

    // Idempotent second call must not panic or fail.
    hook.on_exit_committed(job_id);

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
        },
    )
    .unwrap();
    assert!(partial_hook.controllers().pids);
    assert!(!partial_hook.controllers().memory);
    assert!(!partial_hook.controllers().cpu);

    partial_hook.after_spawn(&ctx).unwrap();
    let partial_job_dir = partial_root.join("job-2-11-3");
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

    let job_dir = mock_cg.join("job-6-606-4");
    assert!(wait_until(Duration::from_secs(2), || {
        job_dir.join("cgroup.kill").exists()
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
        }
        impl Drop for LiveGuard {
            fn drop(&mut self) {
                self.hook.on_exit_committed(self.job_id);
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
        let job_dir = hook.job_dir_for(job_id).expect("tracked job dir");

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
        hook.on_exit_committed(job_id);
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
