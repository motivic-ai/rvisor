#![forbid(unsafe_code)]

//! Deterministic integration tests for issue #522: a `TerminateRequest` that
//! arrives at `rvisor-worker` before the corresponding `SpawnBatch` must record
//! a bounded `(JobId, PlacementEpoch)` terminate tombstone so the late spawn is
//! refused with `RefusalReason::Tombstoned` without launching a warden or
//! consuming worker capacity.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, FrameHeader,
    HashAlgorithm, JobId, JobLimits, JobRuntime, JoinResponse, LeaderTerm, LeaseTerm,
    PROTOCOL_VERSION, PlacementEpoch, RECORD_VERSION, ReadyOutcome, RefusalReason, SpawnBatch,
    SpawnItem, SpawnMode, SpawnSource, TerminateRequest, TerminateStatus, WorkerMessage,
};
use rvisor_warden_control::{ControlCommand, WardenControlServer};

const MAX_TERMINATE_TOMBSTONES: usize = 8192;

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

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn child");
        Self(Some(child))
    }

    fn kill_and_reap(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn write_fake_warden_launcher(dir: &Path, spawn_log: &Path) -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    let script_path = dir.join("fake-warden-522.sh");
    let script = format!(
        "#!/bin/sh\n\
         echo launched >> \"{}\"\n\
         SOCK=\"\"\n\
         JOURNAL=\"\"\n\
         while [ $# -gt 0 ]; do\n\
           case \"$1\" in\n\
             --control-socket) SOCK=\"$2\"; shift 2 ;;\n\
             --exit-journal) JOURNAL=\"$2\"; shift 2 ;;\n\
             *) shift ;;\n\
           esac\n\
         done\n\
         export RVISOR_522_WARDEN_CONTROL_SOCKET=\"$SOCK\"\n\
         export RVISOR_522_WARDEN_EXIT_JOURNAL=\"$JOURNAL\"\n\
         exec \"{}\" --exact fake_warden_522_helper --nocapture\n",
        spawn_log.display(),
        exe.display()
    );
    fs::write(&script_path, script).expect("write fake warden launcher");
    let mut perms = fs::metadata(&script_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms).expect("chmod launcher");
    script_path
}

fn write_exit_journal_atomic(path: &Path, rec: &ExitRecord) {
    let tmp = path.with_extension("tmp");
    let buf = rec.encode().expect("encode exit record");
    fs::write(&tmp, buf).expect("write exit journal tmp");
    fs::rename(&tmp, path).expect("rename exit journal");
}

/// Self-reexec helper acting as a minimal v2 warden.
#[test]
fn fake_warden_522_helper() {
    let Ok(sock_path) = std::env::var("RVISOR_522_WARDEN_CONTROL_SOCKET") else {
        return;
    };
    let exit_journal = PathBuf::from(std::env::var("RVISOR_522_WARDEN_EXIT_JOURNAL").unwrap());

    let server = WardenControlServer::bind(&sock_path).expect("bind fake warden server");
    let start = loop {
        match server.recv_command_timeout(Duration::from_millis(20)) {
            Ok(Some(ControlCommand::StartColdBoot(s))) => break s,
            Ok(Some(_)) | Ok(None) => continue,
            Err(_) => return,
        }
    };
    server.notify_ready().expect("notify ready");

    let start_wall = Instant::now();
    while start_wall.elapsed() < Duration::from_secs(20) {
        match server.recv_command_timeout(Duration::from_millis(10)) {
            Ok(Some(ControlCommand::Terminate(_))) => {
                let rec = ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: start.job_id,
                    reason: ExitReason::Killed,
                    worker_id: start.worker_id,
                    epoch: start.epoch,
                    attempt: start.attempt,
                    exit_code: 9,
                    exited_at_unix_ms: now_unix_ms(),
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                };
                write_exit_journal_atomic(&exit_journal, &rec);
                let _ = server.notify_exited(rec);
                thread::sleep(Duration::from_millis(15));
                break;
            }
            Ok(Some(_)) | Ok(None) => continue,
            Err(_) => break,
        }
    }
}

fn accept_with_timeout(listener: &TcpListener, timeout: Duration) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream.set_nodelay(true).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                return stream;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(e) => panic!("worker did not connect within {timeout:?}: {e}"),
        }
    }
}

fn read_worker_frame(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
    loop {
        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
        stream.read_exact(&mut hdr_buf).expect("read frame header");
        let hdr = FrameHeader::decode(&hdr_buf).expect("decode frame header");
        let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
        full.extend_from_slice(&hdr_buf);
        let mut payload = vec![0u8; hdr.payload_len as usize];
        stream.read_exact(&mut payload).expect("read frame payload");
        full.extend_from_slice(&payload);
        let (hdr, msg) = WorkerMessage::decode_frame(&full).expect("decode WorkerMessage");
        if matches!(msg, WorkerMessage::TelemetryBatch(_)) {
            continue;
        }
        return (hdr, msg);
    }
}

fn write_worker_msg(stream: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    stream
        .write_all(&msg.encode_frame(corr).unwrap())
        .expect("write WorkerMessage");
}

fn send_inbound(addr: SocketAddr, msg: &WorkerMessage, corr: u64) -> WorkerMessage {
    let mut stream = TcpStream::connect(addr).expect("connect worker inbound");
    stream.set_nodelay(true).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write_worker_msg(&mut stream, msg, corr);
    let (_, resp) = read_worker_frame(&mut stream);
    resp
}

fn spawn_and_join_worker(
    tmp: &TempDir,
    launcher: &Path,
    telemetry_interval_ms: u32,
) -> (ChildGuard, TcpStream, SocketAddr, LeaseTerm) {
    let cp_listener = TcpListener::bind("127.0.0.1:0").expect("bind fake cp");
    let cp_addr = cp_listener.local_addr().unwrap();

    let journal_dir = tmp.0.join("journal");
    let blob_dir = tmp.0.join("blobs");
    fs::create_dir_all(&blob_dir).unwrap();
    let worker_bin = env!("CARGO_BIN_EXE_rvisor-worker");

    let mut cmd = Command::new(worker_bin);
    cmd.args([
        "--control-plane",
        &cp_addr.to_string(),
        "--listen",
        "127.0.0.1:0",
        "--journal-dir",
        journal_dir.to_str().unwrap(),
        "--blob-dir",
        blob_dir.to_str().unwrap(),
        "--warden-bin",
        launcher.to_str().unwrap(),
    ]);
    let child = ChildGuard::spawn(&mut cmd);

    let mut cp_stream = accept_with_timeout(&cp_listener, Duration::from_secs(5));
    let (hdr, msg) = read_worker_frame(&mut cp_stream);
    let listen_addr: SocketAddr = match msg {
        WorkerMessage::JoinRequest(req) => req.listen_addr.parse().expect("parse worker listen"),
        other => panic!("expected JoinRequest, got {other:?}"),
    };
    let lease_term = LeaseTerm(1);
    write_worker_msg(
        &mut cp_stream,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 7,
            lease_term,
            lease_duration_ms: 60_000,
            fence_margin_ms: 2_000,
            tunnel_key: [0x24; 32],
            telemetry_interval_ms,
        }),
        hdr.correlation_id,
    );

    (child, cp_stream, listen_addr, lease_term)
}

fn make_spawn_item(job_id: JobId, epoch: PlacementEpoch, req_seed: u64) -> SpawnItem {
    let mut req_id = [0u8; 16];
    req_id[..8].copy_from_slice(&req_seed.to_le_bytes());
    req_id[8..].copy_from_slice(&epoch.0.to_le_bytes());
    SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id: req_id,
        job_id,
        attempt: Attempt(1),
        epoch,
        tenant_id: 1,
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Rvisor,
        source: SpawnSource::ColdBoot {
            spec: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0x42; 32],
            ),
        },
        limits: JobLimits {
            cpu_millis: 500,
            memory_mib: 256,
        },
        deadline_unix_ms: now_unix_ms() + 60_000,
        environment_id: 0,
        mesh_ids: [0; 4],
    }
}

fn send_spawn_item(
    cp_stream: &mut TcpStream,
    leader_term: LeaderTerm,
    lease_term: LeaseTerm,
    item: SpawnItem,
    corr: u64,
) -> AdmitDecision {
    write_worker_msg(
        cp_stream,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term,
            lease_term,
            items: vec![item],
        }),
        corr,
    );
    let (_, ack) = read_worker_frame(cp_stream);
    match ack {
        WorkerMessage::SpawnAdmitReply(r) => {
            assert_eq!(r.job_id, item.job_id);
            r.decision
        }
        other => panic!("expected SpawnAdmitReply, got {other:?}"),
    }
}

fn expect_ready(cp_stream: &mut TcpStream, job_id: JobId) {
    let (_, ready) = read_worker_frame(cp_stream);
    match ready {
        WorkerMessage::SpawnReadyEvent(ev) => {
            assert_eq!(ev.job_id, job_id);
            assert!(
                matches!(ev.outcome, ReadyOutcome::Ready { .. }),
                "expected Ready outcome, got {:?}",
                ev.outcome
            );
        }
        other => panic!("expected SpawnReadyEvent, got {other:?}"),
    }
}

fn terminate_and_ack(
    cp_stream: &mut TcpStream,
    listen_addr: SocketAddr,
    leader_term: LeaderTerm,
    lease_term: LeaseTerm,
    job_id: JobId,
    epoch: PlacementEpoch,
    corr: u64,
) {
    let resp = send_inbound(
        listen_addr,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term,
            lease_term,
            job_id,
            epoch,
            grace_ms: 500,
        }),
        corr,
    );
    match resp {
        WorkerMessage::TerminateResponse(r) => {
            assert_eq!(r.job_id, job_id);
            assert_eq!(r.status, TerminateStatus::Delivered);
        }
        other => panic!("expected TerminateResponse, got {other:?}"),
    }
    let (hdr, exit_msg) = read_worker_frame(cp_stream);
    match exit_msg {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.record.job_id, job_id);
            write_worker_msg(
                cp_stream,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                hdr.correlation_id,
            );
        }
        other => panic!("expected ExitReport, got {other:?}"),
    }
}

fn read_telemetry_sample(stream: &mut TcpStream) -> rvisor_protocol::TelemetryBatch {
    loop {
        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
        stream.read_exact(&mut hdr_buf).expect("read frame header");
        let hdr = FrameHeader::decode(&hdr_buf).expect("decode frame header");
        let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
        full.extend_from_slice(&hdr_buf);
        let mut payload = vec![0u8; hdr.payload_len as usize];
        stream.read_exact(&mut payload).expect("read frame payload");
        full.extend_from_slice(&payload);
        let (_, msg) = WorkerMessage::decode_frame(&full).expect("decode WorkerMessage");
        if let WorkerMessage::TelemetryBatch(tb) = msg {
            return tb;
        }
    }
}

/// Core #522 regression: a `TerminateRequest` that beats `SpawnBatch` tombstones
/// `(job_id, epoch)` so the late spawn is refused with `RefusalReason::Tombstoned`
/// without launching a warden or consuming capacity, while a subsequent spawn for
/// the same `job_id` at `epoch + 1` succeeds normally.
#[test]
fn terminate_before_spawn_tombstones_epoch_and_allows_higher_epoch() {
    let tmp = TempDir::new("rvisor-522-pre-spawn");
    let spawn_log = tmp.0.join("warden-launches.log");
    let launcher = write_fake_warden_launcher(&tmp.0, &spawn_log);
    let (_child, mut cp_stream, listen_addr, lease_term) =
        spawn_and_join_worker(&tmp, &launcher, 50);
    let baseline = read_telemetry_sample(&mut cp_stream);
    assert_eq!(baseline.active_jobs, 0);

    let job_id = JobId::new(1, 522);
    let epoch1 = PlacementEpoch(1);

    // 1. Pre-spawn TerminateRequest arrives via inbound `--listen` (API path).
    let term_resp = send_inbound(
        listen_addr,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term,
            job_id,
            epoch: epoch1,
            grace_ms: 500,
        }),
        10,
    );
    match term_resp {
        WorkerMessage::TerminateResponse(r) => {
            assert_eq!(r.job_id, job_id);
            assert_eq!(r.status, TerminateStatus::NotFound);
        }
        other => panic!("expected TerminateResponse, got {other:?}"),
    }

    // 2. Late SpawnBatch for the same `(job_id, epoch1)` is refused with Tombstoned.
    let decision = send_spawn_item(
        &mut cp_stream,
        LeaderTerm(1),
        lease_term,
        make_spawn_item(job_id, epoch1, 1001),
        11,
    );
    assert_eq!(
        decision,
        AdmitDecision::Refused(RefusalReason::Tombstoned),
        "late spawn for tombstoned (job_id, epoch) must be refused"
    );

    // 3. No warden was spawned and zero capacity was consumed.
    assert!(
        !spawn_log.exists(),
        "warden must never be launched for a tombstoned spawn"
    );
    let telemetry = read_telemetry_sample(&mut cp_stream);
    assert_eq!(telemetry.active_jobs, 0);
    assert_eq!(telemetry.free_cpu_millis, baseline.free_cpu_millis);
    assert_eq!(telemetry.free_memory_mib, baseline.free_memory_mib);

    // 4. A subsequent spawn for the same `job_id` at `epoch + 1` succeeds normally.
    let epoch2 = PlacementEpoch(2);
    let decision2 = send_spawn_item(
        &mut cp_stream,
        LeaderTerm(1),
        lease_term,
        make_spawn_item(job_id, epoch2, 1002),
        12,
    );
    assert_eq!(decision2, AdmitDecision::Admitted);
    expect_ready(&mut cp_stream, job_id);
    assert!(
        spawn_log.exists(),
        "higher-epoch spawn must launch the warden"
    );

    terminate_and_ack(
        &mut cp_stream,
        listen_addr,
        LeaderTerm(1),
        lease_term,
        job_id,
        epoch2,
        13,
    );
}

/// Wrong `lease_term` or stale `leader_term` terminates must NOT insert a tombstone:
/// a subsequent `SpawnBatch` for that `(job_id, epoch)` must still be admitted and run.
#[test]
fn fenced_or_stale_terminate_does_not_tombstone_late_spawn() {
    let tmp = TempDir::new("rvisor-522-fenced");
    let spawn_log = tmp.0.join("warden-launches.log");
    let launcher = write_fake_warden_launcher(&tmp.0, &spawn_log);
    let (_child, mut cp_stream, listen_addr, lease_term) =
        spawn_and_join_worker(&tmp, &launcher, 60_000);

    // Advance worker's highest_leader_term to 5 via an empty SpawnBatch.
    write_worker_msg(
        &mut cp_stream,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(5),
            lease_term,
            items: Vec::new(),
        }),
        1,
    );

    let epoch1 = PlacementEpoch(1);
    let job_wrong_lease = JobId::new(1, 601);
    let job_stale_leader = JobId::new(1, 602);

    // 1. Wrong lease_term on inbound `--listen` returns NotFound (no oracle) and does not tombstone.
    let resp_wrong_lease = send_inbound(
        listen_addr,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(5),
            lease_term: LeaseTerm(lease_term.0 + 99),
            job_id: job_wrong_lease,
            epoch: epoch1,
            grace_ms: 500,
        }),
        2,
    );
    match resp_wrong_lease {
        WorkerMessage::TerminateResponse(r) => {
            assert_eq!(r.status, TerminateStatus::NotFound);
        }
        other => panic!("expected TerminateResponse, got {other:?}"),
    }

    // 2. Stale leader_term (< 5) returns StaleTerm and does not tombstone.
    let resp_stale_leader = send_inbound(
        listen_addr,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(4),
            lease_term,
            job_id: job_stale_leader,
            epoch: epoch1,
            grace_ms: 500,
        }),
        3,
    );
    match resp_stale_leader {
        WorkerMessage::TerminateResponse(r) => {
            assert_eq!(r.status, TerminateStatus::StaleTerm);
        }
        other => panic!("expected TerminateResponse, got {other:?}"),
    }

    // 3. Late SpawnBatch for both jobs at LeaderTerm(5) must still succeed!
    for (idx, job_id) in [job_wrong_lease, job_stale_leader].into_iter().enumerate() {
        let decision = send_spawn_item(
            &mut cp_stream,
            LeaderTerm(5),
            lease_term,
            make_spawn_item(job_id, epoch1, 2000 + idx as u64),
            10 + idx as u64,
        );
        assert_eq!(
            decision,
            AdmitDecision::Admitted,
            "fenced/stale terminate must not tombstone {job_id:?}"
        );
        expect_ready(&mut cp_stream, job_id);
        terminate_and_ack(
            &mut cp_stream,
            listen_addr,
            LeaderTerm(5),
            lease_term,
            job_id,
            epoch1,
            20 + idx as u64,
        );
    }
}

/// Inserting more than `MAX_TERMINATE_TOMBSTONES` distinct `(job_id, epoch)` entries
/// evicts the oldest tombstones in FIFO order without panicking, keeping memory bounded
/// while retaining the newest `MAX_TERMINATE_TOMBSTONES` entries.
#[test]
fn terminate_tombstones_bounded_eviction_over_wire() {
    let tmp = TempDir::new("rvisor-522-bounded");
    let spawn_log = tmp.0.join("warden-launches.log");
    let launcher = write_fake_warden_launcher(&tmp.0, &spawn_log);
    let (_child, mut cp_stream, listen_addr, lease_term) =
        spawn_and_join_worker(&tmp, &launcher, 60_000);

    let overflow = 16usize;
    let total = MAX_TERMINATE_TOMBSTONES + overflow;
    let epoch1 = PlacementEpoch(1);

    // Send `total` distinct pre-spawn TerminateRequests in chunks over the CP stream
    // so both send and receive buffers stay drained without deadlock.
    const CHUNK: usize = 256;
    let mut seq = 1usize;
    while seq <= total {
        let end = (seq + CHUNK - 1).min(total);
        for i in seq..=end {
            write_worker_msg(
                &mut cp_stream,
                &WorkerMessage::TerminateRequest(TerminateRequest {
                    leader_term: LeaderTerm(1),
                    lease_term,
                    job_id: JobId::new(1, i as u64),
                    epoch: epoch1,
                    grace_ms: 0,
                }),
                i as u64,
            );
        }
        for i in seq..=end {
            let (_, msg) = read_worker_frame(&mut cp_stream);
            match msg {
                WorkerMessage::TerminateResponse(r) => {
                    assert_eq!(r.job_id, JobId::new(1, i as u64));
                    assert_eq!(r.status, TerminateStatus::NotFound);
                }
                other => panic!("expected TerminateResponse, got {other:?}"),
            }
        }
        seq = end + 1;
    }

    // The newest entry (`total`) is still tombstoned -> refused with Tombstoned.
    let newest_job = JobId::new(1, total as u64);
    let newest_decision = send_spawn_item(
        &mut cp_stream,
        LeaderTerm(1),
        lease_term,
        make_spawn_item(newest_job, epoch1, 9001),
        100_001,
    );
    assert_eq!(
        newest_decision,
        AdmitDecision::Refused(RefusalReason::Tombstoned)
    );

    // The oldest entry (`1`) was evicted -> spawn is admitted normally.
    let oldest_job = JobId::new(1, 1);
    let oldest_decision = send_spawn_item(
        &mut cp_stream,
        LeaderTerm(1),
        lease_term,
        make_spawn_item(oldest_job, epoch1, 9002),
        100_002,
    );
    assert_eq!(oldest_decision, AdmitDecision::Admitted);
    expect_ready(&mut cp_stream, oldest_job);
    terminate_and_ack(
        &mut cp_stream,
        listen_addr,
        LeaderTerm(1),
        lease_term,
        oldest_job,
        epoch1,
        100_003,
    );
}
