#![forbid(unsafe_code)]

use super::*;
use crate::diagnostics::CAPACITY;
use crate::wire::{read_worker_frame_after_magic, write_worker_frame};
use rvisor_infra_log::rpc::{ControlMessage, read_control_frame, write_control_frame};
use rvisor_protocol::{JoinRequest, PROTOCOL_VERSION, TerminateStatus};
use std::sync::Weak;

const LIMIT: Duration = Duration::from_secs(5);

fn fixture(
    before_send: impl Fn(&SchedulerShared) + Send + Sync + 'static,
) -> (
    Arc<SchedulerShared>,
    mpsc::Receiver<Option<String>>,
    mpsc::Receiver<Instant>,
) {
    let (diagnostics, lines) = Diagnostics::channel();
    let (started, waits) = mpsc::channel();
    let shared = Arc::new_cyclic(|weak: &Weak<SchedulerShared>| {
        let mut shared = test_shared(
            SchedulerState::new(0, LeaderTerm(1), diagnostics),
            LogHandle::embedded_log(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)))),
        );
        shared.stall_started = Some(started);
        let weak = weak.clone();
        shared.diagnostics.before_send =
            Some(Arc::new(move || before_send(&weak.upgrade().unwrap())));
        shared
    });
    (shared, lines, waits)
}

fn assert_unlocked(shared: &SchedulerShared) {
    assert!(
        shared.state.try_lock().is_ok(),
        "state held at diagnostic send"
    );
}

fn try_read(stream: &mut TcpStream) -> io::Result<(u64, WorkerMessage)> {
    let mut magic = [0; 4];
    stream.read_exact(&mut magic)?;
    let (header, msg) = read_worker_frame_after_magic(stream, magic)?;
    Ok((header.correlation_id, msg))
}

fn renew(stream: &mut TcpStream, join: &JoinResponse) {
    write_worker_frame(
        stream,
        &WorkerMessage::LeaseRenewRequest(LeaseRenewRequest {
            worker_id: join.worker_id,
            current_lease_term: join.lease_term,
            draining: false,
            drain_until_ms: 0,
        }),
        9,
    )
    .unwrap();
}

fn accepted(stream: &mut TcpStream) {
    let (corr, reply) = try_read(stream).expect("worker reply");
    assert_eq!(corr, 9);
    assert!(matches!(reply, WorkerMessage::LeaseRenewResponse(r) if r.accepted));
}

fn with_worker<T>(
    shared: &Arc<SchedulerShared>,
    test: impl FnOnce(&mut TcpStream, JoinResponse) -> T,
) -> T {
    with_identity(shared, "", test)
}

fn with_identity<T>(
    shared: &Arc<SchedulerShared>,
    identity: &str,
    test: impl FnOnce(&mut TcpStream, JoinResponse) -> T,
) -> T {
    with_join(shared, identity, |peer, join| {
        renew(peer, &join);
        accepted(peer);
        test(peer, join)
    })
}

fn with_join<T>(
    shared: &Arc<SchedulerShared>,
    identity: &str,
    test: impl FnOnce(&mut TcpStream, JoinResponse) -> T,
) -> T {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    peer.set_read_timeout(Some(LIMIT)).unwrap();
    peer.set_write_timeout(Some(LIMIT)).unwrap();
    let (stream, _) = listener.accept().unwrap();
    thread::scope(|scope| {
        scope.spawn(|| handle_accepted_stream(stream, shared.clone()));
        let mut peer = peer;
        write_worker_frame(
            &mut peer,
            &WorkerMessage::JoinRequest(JoinRequest {
                min_protocol_version: PROTOCOL_VERSION,
                max_protocol_version: PROTOCOL_VERSION,
                identity: identity.into(),
                listen_addr: String::new(),
                tunnel_addr: String::new(),
                probe: test_probe(),
            }),
            1,
        )
        .unwrap();
        let (_, WorkerMessage::JoinResponse(join)) = try_read(&mut peer).unwrap() else {
            panic!("expected join reply")
        };
        // Also when the test panics, so its failure is reported instead of a reader that
        // never ends.
        let _stop = StopOnDrop(shared);
        test(&mut peer, join)
    })
}

struct StopOnDrop<'a>(&'a SchedulerShared);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        stop_shared(self.0);
    }
}

// The producer timestamps its blocking operation before notifying us. Hold the
// resource through the production threshold, even if the notification arrived late.
fn hold_through_threshold(starts: &mpsc::Receiver<Instant>) {
    let start = starts.recv_timeout(LIMIT).expect("operation started");
    thread::sleep((start + SLOW_RENEWAL_PATH).saturating_duration_since(Instant::now()));
}

const RESPONSE: TerminateResponse = TerminateResponse {
    job_id: JobId::ZERO,
    status: TerminateStatus::Delivered,
};

fn report(peer: &mut TcpStream, corr: u64) {
    write_worker_frame(peer, &WorkerMessage::TerminateResponse(RESPONSE), corr).unwrap();
}

/// How many reports fill a session backlog.
fn full_backlog(shared: &SchedulerShared) -> u64 {
    let frame = WorkerMessage::TerminateResponse(RESPONSE)
        .encode_frame_with_version(rvisor_protocol::PROTOCOL_VERSION, 0)
        .unwrap();
    let payload = frame[FrameHeader::WIRE_LEN..].to_vec();
    (shared.session_backlog_bytes / queued_bytes(&payload)) as u64
}

fn telemetry(join: &JoinResponse, watermarks: usize) -> WorkerMessage {
    let watermark = rvisor_protocol::ShardWatermark {
        shard_id: 0,
        last_applied_sequence: 0,
    };
    WorkerMessage::TelemetryBatch(rvisor_protocol::TelemetryBatch {
        worker_id: join.worker_id,
        lease_term: join.lease_term,
        region_id: 0,
        az_id: 0,
        vpc_id: 0,
        free_cpu_millis: 0,
        free_memory_mib: 0,
        active_jobs: 0,
        pending_exits: 0,
        draining: false,
        drain_deadline_ms: 0,
        reclaim_notice_received: false,
        reclaim_deadline_ms: 0,
        exposure_bytes: 0,
        drain_rate_bps: 0,
        watermarks: vec![watermark; watermarks],
        job_activity: Vec::new(),
    })
}

fn duration_field(text: &str) {
    let seconds: f64 = text.strip_suffix('s').unwrap().parse().unwrap();
    assert!(seconds >= 1.0, "{text}");
}

fn with_blocked_stderr<T>(
    diagnostics: &Diagnostics,
    lines: mpsc::Receiver<Option<String>>,
    test: impl FnOnce() -> T,
) -> (T, String) {
    let (writing, entered) = mpsc::channel();
    let (resume, paused) = mpsc::channel();
    let drops = diagnostics.dropped.clone();
    let writer = thread::spawn(move || {
        let mut output = String::new();
        write_lines(lines, &drops, |line| {
            if output.is_empty() {
                let _stderr = io::stderr().lock();
                writing.send(()).unwrap();
                paused.recv_timeout(3 * LIMIT).expect("sink released");
            }
            use std::fmt::Write as _;
            output.write_fmt(line).unwrap();
            Ok(())
        });
        output
    });
    diagnostics.send("first".into());
    entered.recv_timeout(LIMIT).expect("writer holds stderr");
    let result = test();
    resume.send(()).unwrap();
    diagnostics.stop();
    (result, writer.join().unwrap())
}

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-sched-exit-batch-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A scheduler on a durable log in `dir`.
fn durable(dir: &TempDir) -> (SharedShardLog, Arc<SchedulerShared>) {
    let log = SharedShardLog::new(ShardLog::open(&dir.0, 0, LeaderTerm(1)).unwrap());
    let (diagnostics, _lines) = Diagnostics::channel();
    let shared = Arc::new(test_shared(
        SchedulerState::new(0, LeaderTerm(1), diagnostics),
        LogHandle::embedded_log(log.clone()),
    ));
    (log, shared)
}

/// `n` jobs created and placed on `worker_id` in the log.
fn placed_jobs(log: &SharedShardLog, worker_id: WorkerId, n: u16) -> Vec<JobId> {
    (1..=n)
        .map(|i| {
            let mut request = sample_create_request(JobKind::Sandbox);
            request.request_id = u128::from(i).to_le_bytes();
            let job_id = log
                .append_create(Some(LeaderTerm(1)), request, 100)
                .unwrap()
                .job_id;
            log.append_placement(
                LeaderTerm(1),
                PlacementRecord::assigned(
                    job_id,
                    worker_id,
                    Attempt(1),
                    PlacementEpoch(1),
                    1,
                    1,
                    1_000,
                ),
            )
            .unwrap();
            job_id
        })
        .collect()
}

/// A worker's session held at its first frame until `release` is called.
fn with_held_session(
    shared: &Arc<SchedulerShared>,
    test: impl FnOnce(&mut TcpStream, &JoinResponse, &dyn Fn()),
) {
    with_worker(shared, |peer, join| {
        let first = ReplySlot::new();
        shared
            .lock_state()
            .pending_terminates
            .insert((join.worker_id, join.lease_term, 1), first.clone());
        // The session clones the first waiter, then blocks delivering its reply.
        let pin = Mutex::new(Some(first.state.lock().unwrap()));
        report(peer, 1);
        let deadline = Instant::now() + LIMIT;
        while Arc::strong_count(&first) != 3 {
            assert!(
                Instant::now() < deadline,
                "session did not reach first waiter"
            );
            thread::yield_now();
        }
        test(peer, &join, &|| {
            pin.lock().unwrap().take();
        });
    });
}

fn with_placed_jobs(
    n: u16,
    test: impl FnOnce(&mut TcpStream, &JoinResponse, &SharedShardLog, &[JobId], &dyn Fn()),
) {
    let dir = TempDir::new();
    let (log, shared) = durable(&dir);
    with_held_session(&shared, |peer, join, release| {
        let jobs = placed_jobs(&log, join.worker_id, n);
        test(peer, join, &log, &jobs, release);
    });
}

fn exit_report(
    peer: &mut TcpStream,
    corr: u64,
    job_id: JobId,
    join: &JoinResponse,
    worker_id: WorkerId,
) {
    let report = exited(job_id, join.lease_term, worker_id);
    write_worker_frame(peer, &WorkerMessage::ExitReport(report), corr).unwrap();
}

fn exited(job_id: JobId, lease_term: LeaseTerm, worker_id: WorkerId) -> ExitReport {
    ExitReport {
        lease_term,
        record: ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            reason: ExitReason::Exited,
            worker_id,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 300,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
        result: BlobId::ZERO,
    }
}

fn exit_ack(peer: &mut TcpStream, corr: u64, job_id: JobId) {
    let (got, ack) = try_read(peer).expect("exit ack");
    assert_eq!(got, corr);
    assert!(
        matches!(ack, WorkerMessage::ExitAck { job_id: acked, attempt: Attempt(1), epoch: PlacementEpoch(1) } if acked == job_id),
        "{ack:?}"
    );
}

// Dropping the release sender also opens the gate during assertion unwinding.
fn gate() -> (
    mpsc::Receiver<()>,
    mpsc::Sender<()>,
    impl Fn() + Send + Sync,
) {
    let (at, reached) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    (reached, release, move || {
        let _ = at.send(());
        match wait.lock().unwrap().recv_timeout(LIMIT * 2) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("gate was never released"),
        }
    })
}

fn open_gate(release: mpsc::Sender<()>) {
    release.send(()).unwrap();
}

fn hold_decode(
    shared: &mut Arc<SchedulerShared>,
    corr: u64,
) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (reached, release, wait) = gate();
    Arc::get_mut(shared).unwrap().before_session_decode = Some(Box::new(move |id| {
        if id == corr {
            wait();
        }
    }));
    (reached, release)
}

fn track_placement(
    shared: &SchedulerShared,
    log: &SharedShardLog,
    join: &JoinResponse,
    job_id: JobId,
) -> JobCreateRequest {
    let request = log.query_job(job_id).create_request.unwrap();
    shared.lock_state().jobs.insert(
        job_id,
        TrackedJob {
            create_log_index: 1,
            request,
            next_attempt: 2,
            next_epoch: PlacementEpoch(2),
            excluded_workers: HashMap::new(),
            all_excluded_since: None,
            last_committed_placement: None,
            phase: JobPhase::Placed,
            queued: false,
            exiting: false,
            retry_after: None,
            consecutive_failures: 0,
            active_placement: Some(ActivePlacement {
                worker_id: join.worker_id,
                lease_term: join.lease_term,
                leader_term: LeaderTerm(1),
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                reserved: false,
                reservation_seq: None,
                committing: false,
                admitted: false,
                ready: false,
                control_endpoint: None,
            }),
            batch_promote_at: None,
            gpu_exact_class: None,
            vivid_snapshot_view: None,
        },
    );
    request
}

fn stop_report(
    shared: &SchedulerShared,
    log: &SharedShardLog,
    join: &JoinResponse,
    job: JobId,
) -> ExitReport {
    let req = track_placement(shared, log, join, job);
    let mut stop = exited(job, join.lease_term, join.worker_id);
    stop.record.reason = ExitReason::Moved;
    stop.result = BlobId::new(req.blob_tag, [0x44; 32]);
    stop
}

fn assert_reopened_stop(dir: &TempDir, stop: ExitReport) {
    let reopened = SharedShardLog::new(ShardLog::open(&dir.0, 0, LeaderTerm(1)).unwrap());
    let job = reopened.query_job(stop.record.job_id);
    assert_eq!(job.exit, Some(stop.record));
    assert_eq!(job.last_snapshot, Some(stop.result.digest));
    assert!(reopened.manifest_owned(job.create_request.unwrap().tenant_id, &stop.result.digest));
}

fn queue_due_kill(
    shared: &SchedulerShared,
    log: &SharedShardLog,
    peer: &mut TcpStream,
    job: JobId,
) {
    let req = log.query_job(job).create_request.unwrap();
    log.advance_leader_term(LeaderTerm(2)).unwrap();
    let refusal = WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
        request_id: req.request_id,
        job_id: job,
        attempt: Attempt(1),
        decision: AdmitDecision::Refused(RefusalReason::Tombstoned),
    });
    write_worker_frame(peer, &refusal, 600).unwrap();
    let deadline = Instant::now() + LIMIT;
    loop {
        if let Some(retry) = shared
            .lock_state()
            .pending_exits
            .get_mut(&(job, PlacementEpoch(1)))
        {
            assert_eq!(retry.record.reason, ExitReason::Killed);
            retry.retry_after = Instant::now();
            break;
        }
        assert!(Instant::now() < deadline, "missing tombstone retry");
        thread::yield_now();
    }
}

fn drive_log(log: &SharedShardLog, term: LeaderTerm) {
    let mut req = sample_create_request(JobKind::Sandbox);
    req.request_id = [0xab; 16];
    log.append_create(Some(term), req, 101).unwrap();
}

fn hold_first_exit(
    shared: &mut Arc<SchedulerShared>,
    enabled: bool,
) -> (
    mpsc::Receiver<()>,
    mpsc::Sender<()>,
    mpsc::Receiver<PipelineEvent>,
) {
    let (held, release, wait) = gate();
    let (seen, events) = mpsc::channel();
    Arc::get_mut(shared).unwrap().pipeline_event = Some(Box::new(move |event| match event {
        PipelineEvent::BeforeWait(10) if enabled => wait(),
        PipelineEvent::Fenced(_) | PipelineEvent::Skipped(_) => {
            let _ = seen.send(event);
        }
        _ => {}
    }));
    (held, release, events)
}

fn bounded_child(test: impl FnOnce()) {
    // A broken scope join cannot be cancelled. Contain it in this single-test process.
    const CHILD: &str = "RVISOR_TEST_SESSION_UNWIND_CHILD";
    if std::env::var_os(CHILD).is_some() {
        test();
        return;
    }
    struct TestChild(std::process::Child);
    impl Drop for TestChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let scratch = TempDir::new();
    let name = thread::current().name().unwrap().to_owned();
    let mut child = TestChild(
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env(CHILD, "1")
            .env("TMPDIR", &scratch.0)
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + LIMIT * 4;
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            assert!(status.success(), "child test failed: {status}");
            return;
        }
        assert!(
            Instant::now() < deadline,
            "connection failed to join the unwinding session"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn caller_server(shared: &Arc<SchedulerShared>, peer: &TcpStream) -> SchedulerServer {
    SchedulerServer {
        addr: peer.local_addr().unwrap(),
        shared: shared.clone(),
        diagnostic_thread: None,
        accept_thread: None,
        poller_thread: None,
        placer_thread: None,
        lease_reaper_thread: None,
        shard_discovery_thread: None,
        membership_bridge: Mutex::new(None),
    }
}

mod backlog_and_diagnostics;
mod draining_ordering;
mod exit_pipeline_batch;
mod exit_pipeline_fencing;
mod exit_pipeline_ordering;
