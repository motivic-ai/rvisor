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
                identity: String::new(),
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
        renew(&mut peer, &join);
        accepted(&mut peer);
        // Also when the test panics, so its failure is reported instead of a reader that
        // never ends.
        let _stop = StopOnDrop(shared);
        test(&mut peer, join)
    })
}

struct StopOnDrop<'a>(&'a SchedulerShared);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::Release);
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

#[test]
fn the_frame_types_read_past_are_the_protocols() {
    let report = WorkerMessage::ExitReport(exited(JobId::new(0, 1), LeaseTerm(1), 1));
    let reply = WorkerMessage::TerminateResponse(RESPONSE);
    for (msg, msg_type) in [(report, EXIT_REPORT), (reply, TERMINATE_RESPONSE)] {
        let frame = msg.encode_frame_with_version(PROTOCOL_VERSION, 0).unwrap();
        assert_eq!(FrameHeader::decode(&frame).unwrap().msg_type, msg_type);
    }
}

/// How many reports fill a session backlog.
fn full_backlog(shared: &SchedulerShared) -> u64 {
    let frame = WorkerMessage::TerminateResponse(RESPONSE)
        .encode_frame_with_version(rvisor_protocol::DEFAULT_FRAME_VERSION, 0)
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
    })
}

fn duration_field(text: &str) {
    let seconds: f64 = text.strip_suffix('s').unwrap().parse().unwrap();
    assert!(seconds >= 1.0, "{text}");
}

#[test]
fn contended_renewal_replies_before_reporting_its_wait() {
    let (resume, paused) = mpsc::channel::<()>();
    let paused = Mutex::new(paused);
    let (shared, lines, starts) = fixture(move |shared| {
        assert_unlocked(shared);
        paused
            .lock()
            .unwrap()
            .recv_timeout(3 * LIMIT)
            .expect("reply read before diagnostic");
    });
    with_worker(&shared, |peer, join| {
        starts.recv_timeout(LIMIT).unwrap(); // Initial renewal.
        let holder_line = line!() + 1;
        let state = shared.lock_state();
        renew(peer, &join);
        hold_through_threshold(&starts);
        drop(state);
        accepted(peer);
        resume.send(()).unwrap();
        let line = lines.recv_timeout(LIMIT).unwrap().unwrap();
        let fields = line
            .strip_prefix(&format!(
                "rvisor-infra-scheduler: worker {}: a lease renewal waited ",
                join.worker_id
            ))
            .unwrap();
        let (wait, rest) = fields
            .split_once(" for the scheduler's state; its last recorded acquisition was ")
            .unwrap();
        let (age, location) = rest.split_once(" earlier at ").unwrap();
        duration_field(wait);
        duration_field(age);
        let (site, column) = location.rsplit_once(':').unwrap();
        assert_eq!(site, format!("{}:{holder_line}", file!()));
        assert!(column.parse::<u32>().unwrap() > 0);
    });
}

#[test]
fn blocked_sink() {
    let (shared, lines, starts) = fixture(assert_unlocked);
    let (writing, entered) = mpsc::channel();
    let (resume, paused) = mpsc::channel::<()>();
    let drops = shared.diagnostics.dropped.clone();
    let writer = thread::spawn(move || {
        let mut first = Some(writing);
        write_lines(lines, &drops, |_| {
            if let Some(first) = first.take() {
                first.send(()).unwrap();
                let _ = paused.recv_timeout(3 * LIMIT);
            }
            Ok(())
        });
    });
    shared.diagnostics.send("first".into());
    entered.recv_timeout(LIMIT).expect("writer reached sink");
    let scheduler = shared.clone();
    with_worker(&shared, move |peer, join| {
        let _resume_on_return = resume;
        starts.recv_timeout(LIMIT).unwrap();
        for _ in 0..CAPACITY {
            scheduler.diagnostics.send("queued".into());
        }
        let state = scheduler.lock_state();
        let lease_deadline = state.workers[&join.worker_id].lease_expires_at;
        renew(peer, &join);
        hold_through_threshold(&starts);
        drop(state);
        accepted(peer);
        assert!(Instant::now() < lease_deadline);
        let deadline = Instant::now() + LIMIT;
        while scheduler.diagnostics.dropped.load(Ordering::Relaxed) == 0 {
            assert!(
                Instant::now() < deadline,
                "renewal diagnostic did not overflow"
            );
            thread::yield_now();
        }
        assert_eq!(scheduler.diagnostics.dropped.load(Ordering::Relaxed), 1);
        assert!(scheduler.state.try_lock().is_ok());
    });
    shared.diagnostics.stop();
    writer.join().unwrap();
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

#[test]
fn poller_refusal_allows_renewal_while_stderr_is_blocked() {
    let (shared, lines, _) = fixture(|_| {});
    let poller = thread::spawn({
        let shared = shared.clone();
        move || run_log_poller(shared)
    });

    let ((reply, within_lease), output) = with_worker(&shared, |peer, join| {
        let lease_deadline = shared.lock_state().workers[&join.worker_id].lease_expires_at;
        with_blocked_stderr(&shared.diagnostics, lines, || {
            shared
                .log
                .embedded()
                .unwrap()
                .append_create(
                    Some(LeaderTerm(1)),
                    sample_create_request(JobKind::Workflow),
                    100,
                )
                .unwrap();
            let deadline = Instant::now() + LIMIT;
            while shared.unsupported_kind_refusals.load(Ordering::Relaxed) == 0 {
                assert!(
                    Instant::now() < deadline,
                    "poller did not reach its refusal"
                );
                thread::yield_now();
            }
            renew(peer, &join);
            let reply = try_read(peer);
            let within_lease = Instant::now() < lease_deadline;
            (reply, within_lease)
        })
    });
    stop_shared(&shared);
    poller.join().unwrap();
    let (corr, msg) = reply.expect("worker reply while the sink held stderr");
    assert_eq!(corr, 9);
    assert!(matches!(msg, WorkerMessage::LeaseRenewResponse(r) if r.accepted));
    assert!(within_lease);
    assert!(
        output.contains("unsupported job kind JobKind::Workflow"),
        "{output}"
    );
}

#[test]
fn slow_log_write_allows_the_next_renewal_while_stderr_is_blocked() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (drain_replied, drain_reply) = mpsc::channel();
    let log_peer = thread::spawn(move || {
        let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(LIMIT)).unwrap();
        stream.set_write_timeout(Some(LIMIT)).unwrap();
        loop {
            let (header, msg) = read_control_frame(&mut stream).unwrap();
            let draining =
                matches!(&msg, ControlMessage::RegisterWorker { worker } if worker.draining);
            if draining {
                // The RPC is already inside the timer. Keep it there through the bound.
                drain_reply
                    .recv_timeout(LIMIT)
                    .expect("draining renewal answered");
                thread::sleep(Duration::from_millis(251));
            }
            let reply = log.handle_control_message(msg).unwrap();
            write_control_frame(&mut stream, header.correlation_id, &reply).unwrap();
            if draining {
                break;
            }
        }
    });
    let (remote, _) = RemoteLogHandle::connect(&addr.to_string()).unwrap();
    let (diagnostics, lines) = Diagnostics::channel();
    let log = LogHandle::remote(remote).with_diagnostics(diagnostics.clone());
    let shared = Arc::new(test_shared(
        SchedulerState::new(0, LeaderTerm(1), diagnostics),
        log,
    ));
    let ((reply, within_lease), output) = with_worker(&shared, |peer, join| {
        with_blocked_stderr(&shared.diagnostics, lines, || {
            write_worker_frame(
                peer,
                &WorkerMessage::LeaseRenewRequest(LeaseRenewRequest {
                    worker_id: join.worker_id,
                    current_lease_term: join.lease_term,
                    draining: true,
                    drain_until_ms: 0,
                }),
                10,
            )
            .unwrap();
            let (corr, msg) = try_read(peer).expect("draining renewal reply");
            assert_eq!(corr, 10);
            assert!(matches!(msg, WorkerMessage::LeaseRenewResponse(r) if r.accepted));
            let deadline = shared.lock_state().workers[&join.worker_id].lease_expires_at;
            drain_replied.send(()).unwrap();
            renew(peer, &join);
            let reply = try_read(peer);
            (reply, Instant::now() < deadline)
        })
    });
    log_peer.join().unwrap();
    let (corr, msg) = reply.expect("following renewal reply while the sink held stderr");
    assert_eq!(corr, 9);
    assert!(matches!(msg, WorkerMessage::LeaseRenewResponse(r) if r.accepted));
    assert!(within_lease);
    assert!(
        output.split_once("first\n").unwrap().1.lines().any(
            |line| line.starts_with("rvisor-infra-scheduler: slow log write register_worker: ")
        ),
        "{output}"
    );
}

#[test]
fn session_backlog() {
    let (shared, lines, starts) = fixture(|_| {});
    with_worker(&shared, |peer, join| {
        starts.recv_timeout(LIMIT).unwrap();
        let mut state = shared.lock_state();
        let first = ReplySlot::new();
        state
            .pending_terminates
            .insert((join.worker_id, join.lease_term, 1), first.clone());
        let overflow = full_backlog(&shared) + 2;
        let slot = ReplySlot::new();
        state
            .pending_terminates
            .insert((join.worker_id, join.lease_term, overflow), slot.clone());
        drop(state);
        // The session clones the first waiter, then blocks delivering its reply.
        let pin = first.state.lock().unwrap();
        report(peer, 1);
        let deadline = Instant::now() + LIMIT;
        while Arc::strong_count(&first) != 3 {
            assert!(
                Instant::now() < deadline,
                "session did not reach first waiter"
            );
            thread::yield_now();
        }
        for corr in 2..=overflow {
            report(peer, corr);
        }
        renew(peer, &join);
        hold_through_threshold(&starts);
        drop(pin);
        assert_eq!(
            slot.wait_until(Instant::now() + LIMIT, &shared.stop),
            Some(RESPONSE),
            "overflow frame missing"
        );
        accepted(peer);
        let line = lines.recv_timeout(LIMIT).unwrap().unwrap();
        let prefix = format!(
            "rvisor-infra-scheduler: worker {}: handing a frame to its full session backlog of 16777216 bytes took ",
            join.worker_id
        );
        let wait = line
            .strip_prefix(&prefix)
            .unwrap()
            .strip_suffix("; no lease renewal was read meanwhile")
            .unwrap();
        duration_field(wait);
    });
}

#[test]
fn a_renewal_behind_a_burst_of_reports_is_answered_while_the_session_thread_is_held() {
    let (shared, _lines, _starts) = fixture(|_| {});
    with_worker(&shared, |peer, join| {
        let first = ReplySlot::new();
        shared
            .lock_state()
            .pending_terminates
            .insert((join.worker_id, join.lease_term, 1), first.clone());
        // The session clones the first waiter, then blocks delivering its reply.
        let pin = first.state.lock().unwrap();
        report(peer, 1);
        let deadline = Instant::now() + LIMIT;
        while Arc::strong_count(&first) != 3 {
            assert!(
                Instant::now() < deadline,
                "session did not reach first waiter"
            );
            thread::yield_now();
        }
        // More reports than a worker of 12,500 jobs sends when they all exit and are terminated.
        for corr in 2..=32_768 {
            report(peer, corr);
        }
        renew(peer, &join);
        accepted(peer);
        drop(pin);
    });
}

#[test]
fn stopping_a_scheduler_ends_a_reader_that_waits_for_room_without_queueing_its_frame() {
    let (shared, _lines, starts) = fixture(|_| {});
    with_worker(&shared, |peer, join| {
        starts.recv_timeout(LIMIT).unwrap();
        let first = ReplySlot::new();
        shared
            .lock_state()
            .pending_terminates
            .insert((join.worker_id, join.lease_term, 1), first.clone());
        // The session clones the first waiter, then blocks delivering its reply.
        let pin = first.state.lock().unwrap();
        report(peer, 1);
        let deadline = Instant::now() + LIMIT;
        while Arc::strong_count(&first) != 3 {
            assert!(
                Instant::now() < deadline,
                "session did not reach first waiter"
            );
            thread::yield_now();
        }
        for corr in 2..=full_backlog(&shared) + 2 {
            report(peer, corr);
        }
        starts.recv_timeout(LIMIT).expect("reader blocked");
        shared.stop.store(true, Ordering::Release);
        let deadline = Instant::now() + LIMIT;
        while shared.lock_state().workers.contains_key(&join.worker_id) {
            assert!(Instant::now() < deadline, "reader did not leave its wait");
            thread::yield_now();
        }
        // The session now handles what was queued; a frame it never counted would panic it,
        // and the connection's thread passes that panic on to this test.
        drop(pin);
    });
}

#[test]
fn a_frame_larger_than_the_backlog_is_queued_alone_and_nothing_is_counted_twice() {
    let backlog = SessionBacklog::new(100);
    assert!(backlog.try_add(60));
    assert!(!backlog.try_add(41));
    assert!(backlog.try_add(40));
    assert!(!backlog.try_add(1));
    assert!(!backlog.add(1, || false), "counted without room");
    backlog.remove(60);
    backlog.remove(40);
    assert!(backlog.try_add(usize::MAX), "a frame alone is refused");
    assert!(!backlog.try_add(1));
    backlog.remove(usize::MAX);
    assert_eq!(*backlog.bytes.lock().unwrap(), 0);
}

#[test]
fn a_backlog_is_full_by_its_bytes_however_few_frames_hold_them() {
    let (shared, _lines, starts) = fixture(|_| {});
    with_worker(&shared, |peer, join| {
        starts.recv_timeout(LIMIT).unwrap();
        let first = ReplySlot::new();
        shared
            .lock_state()
            .pending_terminates
            .insert((join.worker_id, join.lease_term, 1), first.clone());
        // The session clones the first waiter, then blocks delivering its reply.
        let pin = first.state.lock().unwrap();
        report(peer, 1);
        let deadline = Instant::now() + LIMIT;
        while Arc::strong_count(&first) != 3 {
            assert!(
                Instant::now() < deadline,
                "session did not reach first waiter"
            );
            thread::yield_now();
        }
        let telemetry = telemetry(&join, 6_000)
            .encode_frame_with_version(rvisor_protocol::DEFAULT_FRAME_VERSION, 2)
            .unwrap();
        // Each is read into 64 KiB or 96 KiB; the 16 MiB of a backlog hold 255 at most. The
        // writer may block on a full socket once the reader has stopped, so it is not this thread.
        assert!((60_000..65_536).contains(&telemetry.len()));
        let mut writer = peer.try_clone().unwrap();
        let written = thread::spawn(move || {
            (0..264)
                .take_while(|_| writer.write_all(&telemetry).is_ok())
                .count()
        });
        starts.recv_timeout(LIMIT).expect("reader blocked");
        drop(pin);
        assert_eq!(written.join().unwrap(), 264);
    });
}

#[test]
fn the_frame_a_session_thread_is_handling_is_off_the_backlog() {
    let (shared, _lines, _starts) = fixture(|_| {});
    with_worker(&shared, |peer, join| {
        let first = ReplySlot::new();
        shared
            .lock_state()
            .pending_terminates
            .insert((join.worker_id, join.lease_term, 1), first.clone());
        // The session clones the first waiter, then blocks delivering its reply.
        let pin = first.state.lock().unwrap();
        report(peer, 1);
        let deadline = Instant::now() + LIMIT;
        while Arc::strong_count(&first) != 3 {
            assert!(
                Instant::now() < deadline,
                "session did not reach first waiter"
            );
            thread::yield_now();
        }
        // Exactly a backlog's worth behind the frame in hand: the reader gets through them all.
        for corr in 2..=full_backlog(&shared) + 1 {
            report(peer, corr);
        }
        renew(peer, &join);
        accepted(peer);
        drop(pin);
    });
}

#[test]
fn a_queued_frame_is_counted_by_the_capacity_of_its_buffer() {
    let mut payload = Vec::with_capacity(4096);
    payload.extend_from_slice(&[0; 11]);
    assert_eq!(queued_bytes(&payload), size_of::<QueuedFrame>() + 4096);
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

#[test]
fn queued_exits_share_a_wait_across_replies_until_a_job_repeats() {
    with_placed_jobs(3, |peer, join, log, jobs, release| {
        // Three exits and a repeat of the first, with terminate replies between them and one
        // exit that names another worker.
        exit_report(peer, 10, jobs[0], join, join.worker_id);
        report(peer, 2);
        exit_report(peer, 11, jobs[1], join, join.worker_id);
        exit_report(peer, 12, jobs[0], join, join.worker_id);
        exit_report(peer, 13, jobs[2], join, join.worker_id + 1);
        report(peer, 3);
        exit_report(peer, 14, jobs[2], join, join.worker_id);
        // A renewal is answered by the reader once it has read everything before it.
        renew(peer, join);
        accepted(peer);
        let syncs = log.wal_sync_count();
        release();
        for (corr, job_id) in [(10, jobs[0]), (11, jobs[1]), (12, jobs[0]), (14, jobs[2])] {
            exit_ack(peer, corr, job_id);
        }
        assert_eq!(log.wal_sync_count() - syncs, 2);
        for &job_id in jobs {
            assert!(log.query_job(job_id).exit.is_some());
        }
    });
}

#[test]
fn the_acks_of_one_batch_are_one_entry_of_the_outbound_queue() {
    let dir = TempDir::new();
    let (log, shared) = durable(&dir);
    let jobs = placed_jobs(&log, 7, crate::wire::MAX_OUTBOUND_FRAMES as u16 + 1);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (stream, _) = listener.accept().unwrap();
    let (outbound, writer) = WorkerOutbound::spawn(stream, PROTOCOL_VERSION).unwrap();
    // The writer is in a write the peer does not drain, so nothing leaves the queue.
    let stall = 16 << 20;
    outbound.enqueue_raw(vec![0; stall]);
    peer.set_read_timeout(Some(LIMIT)).unwrap();
    peer.read_exact(&mut [0]).unwrap();

    let mut reports = (10..)
        .zip(&jobs)
        .map(|(corr, &job_id)| {
            let rec = exited(job_id, LeaseTerm(1), 7).record;
            ((corr, rec), submit_exit(&shared, rec, None))
        })
        .collect();
    finish_exit_reports(&shared, &outbound, &mut reports);
    // One more ack than the queue holds frames did not close it as a stalled worker's.
    let last = WorkerMessage::ExitAck {
        job_id: JobId::new(9, 9),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
    };
    outbound.enqueue(&last, 9).unwrap();

    std::io::copy(&mut (&peer).take(stall as u64 - 1), &mut std::io::sink()).unwrap();
    for (corr, &job_id) in (10..).zip(&jobs) {
        exit_ack(&mut peer, corr, job_id);
    }
    assert_eq!(try_read(&mut peer).unwrap(), (9, last));
    outbound.shutdown();
    writer.join().unwrap();
}

/// The log writes that `exits` exit reports cause, with `replies` terminate replies queued
/// after the first of them.
fn syncs_of_a_burst(exits: u16, replies: u64) -> u64 {
    let mut syncs = 0;
    with_placed_jobs(exits, |peer, join, log, jobs, release| {
        for (corr, &job_id) in (10..).zip(jobs) {
            exit_report(peer, corr, job_id, join, join.worker_id);
            if corr == 10 {
                (0..replies).for_each(|_| report(peer, 2));
            }
        }
        renew(peer, join);
        accepted(peer);
        let before = log.wal_sync_count();
        release();
        for (corr, &job_id) in (10..).zip(jobs) {
            exit_ack(peer, corr, job_id);
        }
        syncs = log.wal_sync_count() - before;
    });
    syncs
}

#[test]
fn fresh_exits_past_the_cap_require_a_second_sync() {
    let cap = MAX_EXIT_BATCH as u16;
    assert_eq!(syncs_of_a_burst(cap, 0), 1);
    assert_eq!(syncs_of_a_burst(cap + 1, 0), 2);
    // Set-aside replies count toward the same cap.
    assert_eq!(syncs_of_a_burst(2, u64::from(cap) - 2), 1);
    assert_eq!(syncs_of_a_burst(2, u64::from(cap) - 1), 2);
}

/// The reviewer's probe of #2488: a terminate reply whose delivery blocks must not hold back
/// an exit read before it.
#[test]
fn an_exit_is_recorded_before_a_terminate_reply_read_after_it_is_delivered() {
    let dir = TempDir::new();
    let (log, shared) = durable(&dir);
    with_held_session(&shared, |peer, join, release| {
        let job_id = placed_jobs(&log, join.worker_id, 1)[0];
        let second = ReplySlot::new();
        shared
            .lock_state()
            .pending_terminates
            .insert((join.worker_id, join.lease_term, 2), second.clone());
        let undelivered = second.state.lock().unwrap();
        exit_report(peer, 10, job_id, join, join.worker_id);
        report(peer, 2);
        renew(peer, join);
        accepted(peer);
        release();
        exit_ack(peer, 10, job_id);
        assert!(log.query_job(job_id).exit.is_some());
        assert!(undelivered.value.is_none());
        drop(undelivered);
        let reply = second.wait_until(Instant::now() + LIMIT, &shared.stop);
        assert_eq!(reply, Some(RESPONSE));
    });
}

#[test]
fn an_admission_or_a_ready_event_is_handled_after_the_exits_read_before_it() {
    with_placed_jobs(3, |peer, join, log, jobs, release| {
        let other = JobId::new(9, 9);
        let admitted = WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: [0; 16],
            job_id: other,
            attempt: Attempt(1),
            decision: AdmitDecision::Admitted,
        });
        let ready = WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: [0; 16],
            job_id: other,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            outcome: ReadyOutcome::Ready {
                control_endpoint: String::new(),
            },
        });
        exit_report(peer, 10, jobs[0], join, join.worker_id);
        write_worker_frame(peer, &admitted, 2).unwrap();
        exit_report(peer, 11, jobs[1], join, join.worker_id);
        write_worker_frame(peer, &ready, 3).unwrap();
        exit_report(peer, 12, jobs[2], join, join.worker_id);
        renew(peer, join);
        accepted(peer);
        let syncs = log.wal_sync_count();
        release();
        for (corr, &job_id) in (10..).zip(jobs) {
            exit_ack(peer, corr, job_id);
        }
        assert_eq!(log.wal_sync_count() - syncs, 3);
    });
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
        },
    );
    request
}

/// A worker that reports an attempt's exit and then refuses the same attempt: the exit is
/// the record, whatever the refusal would have written.
#[test]
fn a_refusal_read_after_a_jobs_exit_does_not_replace_the_exit() {
    let dir = TempDir::new();
    let (log, shared) = durable(&dir);
    with_held_session(&shared, |peer, join, release| {
        let job_id = placed_jobs(&log, join.worker_id, 1)[0];
        let request = track_placement(&shared, &log, join, job_id);
        let mut report = exited(job_id, join.lease_term, join.worker_id);
        report.record.exit_code = 37;
        write_worker_frame(peer, &WorkerMessage::ExitReport(report), 10).unwrap();
        let refusal = SpawnAdmitReply {
            request_id: request.request_id,
            job_id,
            attempt: Attempt(1),
            decision: AdmitDecision::Refused(RefusalReason::Tombstoned),
        };
        write_worker_frame(peer, &WorkerMessage::SpawnAdmitReply(refusal), 11).unwrap();
        renew(peer, join);
        accepted(peer);
        release();
        exit_ack(peer, 10, job_id);
        let exit = log.query_job(job_id).exit.unwrap();
        assert_eq!((exit.reason, exit.exit_code), (ExitReason::Exited, 37));
        assert_eq!(
            (exit.worker_id, exit.attempt, exit.epoch),
            (join.worker_id, Attempt(1), PlacementEpoch(1))
        );
    });
}

#[test]
fn a_second_exit_is_prepared_after_the_first_evicts_tracking() {
    let dir = TempDir::new();
    let (log, shared) = durable(&dir);
    with_held_session(&shared, |peer, join, release| {
        let jobs = placed_jobs(&log, join.worker_id, 2);
        let req = track_placement(&shared, &log, join, jobs[0]);
        let mut stop = exited(jobs[0], join.lease_term, join.worker_id);
        stop.record.reason = ExitReason::Moved;
        stop.result = BlobId::new(req.blob_tag, [0x44; 32]);
        let mut kill = stop;
        kill.record.reason = ExitReason::Killed;
        write_worker_frame(peer, &WorkerMessage::ExitReport(stop), 10).unwrap();
        write_worker_frame(peer, &WorkerMessage::ExitReport(kill), 11).unwrap();
        // The unrelated ack proves the session has passed the rejected kill.
        exit_report(peer, 12, jobs[1], join, join.worker_id);
        renew(peer, join);
        accepted(peer);
        release();
        exit_ack(peer, 10, jobs[0]);
        exit_ack(peer, 12, jobs[1]);
        let job = log.query_job(jobs[0]);
        assert_eq!(job.exit, Some(stop.record));
        assert_eq!(job.last_snapshot, Some(stop.result.digest));
    });
}

#[test]
fn set_aside_replies_reach_live_waiters_in_order_before_ready() {
    let dir = TempDir::new();
    let (log, shared) = durable(&dir);
    with_held_session(&shared, |peer, join, release| {
        let jobs = placed_jobs(&log, join.worker_id, 2);
        track_placement(&shared, &log, join, jobs[0]);
        let req = track_placement(&shared, &log, join, jobs[1]);
        let [first, second] = [20, 21].map(|corr| {
            let slot = ReplySlot::new();
            shared
                .lock_state()
                .pending_terminates
                .insert((join.worker_id, join.lease_term, corr), slot.clone());
            slot
        });
        let deadline = Instant::now() + LIMIT;
        thread::scope(|scope| {
            let pin = second.state.lock().unwrap();
            let first_waiter = scope.spawn(|| first.wait_until(deadline, &shared.stop));
            let second_waiter = scope.spawn(|| second.wait_until(deadline, &shared.stop));
            let already_exited = TerminateResponse {
                job_id: jobs[0],
                status: TerminateStatus::AlreadyExited,
            };
            exit_report(peer, 10, jobs[0], join, join.worker_id);
            report(peer, 20);
            write_worker_frame(peer, &WorkerMessage::TerminateResponse(already_exited), 21)
                .unwrap();
            let ready = SpawnReadyEvent {
                request_id: req.request_id,
                job_id: jobs[1],
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                outcome: ReadyOutcome::Ready {
                    control_endpoint: "ready".into(),
                },
            };
            write_worker_frame(peer, &WorkerMessage::SpawnReadyEvent(ready), 22).unwrap();
            renew(peer, join);
            accepted(peer);
            release();
            exit_ack(peer, 10, jobs[0]);
            assert_eq!(first_waiter.join().unwrap(), Some(RESPONSE));
            assert!(!shared.lock_state().jobs.contains_key(&jobs[0]));
            assert!(!log.query_job(jobs[1]).ready);
            drop(pin);
            assert_eq!(second_waiter.join().unwrap(), Some(already_exited));
            assert_eq!(
                log.wait_ready(jobs[1], LIMIT.as_millis() as u64)
                    .control_endpoint,
                "ready"
            );
        });
    });
}

#[test]
fn a_submitted_exit_fences_expiry_before_the_next_decode() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (at_decode, decoding) = mpsc::channel();
    let (resume, gate) = mpsc::channel();
    let gate = Mutex::new(gate);
    Arc::get_mut(&mut shared).unwrap().before_session_decode = Some(Box::new(move |corr| {
        if matches!(corr, 20 | 21) {
            at_decode.send(corr).unwrap();
            gate.lock()
                .unwrap()
                .recv_timeout(LIMIT)
                .expect("resume decode");
        }
    }));
    with_held_session(&shared, |peer, join, release| {
        with_worker(&shared, |replacement, other| {
            let server = SchedulerServer {
                addr: peer.local_addr().unwrap(),
                shared: shared.clone(),
                diagnostic_thread: None,
                accept_thread: None,
                poller_thread: None,
                placer_thread: None,
                shard_discovery_thread: None,
                membership_bridge: Mutex::new(None),
            };
            let job = placed_jobs(&log, join.worker_id, 1)[0];
            track_placement(&shared, &log, join, job);
            let mut exit = exited(job, join.lease_term, join.worker_id);
            exit.record.exit_code = 37;
            write_worker_frame(peer, &WorkerMessage::ExitReport(exit), 10).unwrap();
            report(peer, 20);
            let WorkerMessage::TelemetryBatch(mut batch) = telemetry(join, 750_000) else {
                unreachable!()
            };
            batch.lease_term = LeaseTerm(0);
            write_worker_frame(peer, &WorkerMessage::TelemetryBatch(batch), 21).unwrap();
            renew(peer, join);
            accepted(peer);
            // Start the cancel only after the reader has queued the whole sequence.
            let expiry = Instant::now() + Duration::from_millis(500);
            shared
                .lock_state()
                .session_leases
                .insert((join.worker_id, join.lease_term), expiry);
            thread::scope(|scope| {
                let cancel = scope.spawn(|| server.cancel_placement(job, LIMIT).unwrap());
                assert!(matches!(
                    try_read(peer).unwrap().1,
                    WorkerMessage::CancelRequest(_)
                ));
                release();
                assert_eq!(decoding.recv_timeout(LIMIT).unwrap(), 20);
                assert_eq!(
                    cancel.join().unwrap(),
                    CancelPlacementOutcome::LeaseExpiredAndRequeued
                );
                let (dispatches, _, _) = shared.lock_state().prepare_dispatches(
                    &shared.plugin_host,
                    &shared.unsupported_kind_refusals,
                    1,
                    Instant::now(),
                );
                assert_eq!(
                    dispatches.len(),
                    1,
                    "expiry must really attempt re-placement"
                );
                assert_eq!(dispatches[0].worker_id, other.worker_id);
                shared.execute_dispatches(dispatches);
                assert_eq!(log.query_job(job).exit, Some(exit.record));
                // An ordinary entry behind any spawn the placement pass enqueued.
                let marker = WorkerMessage::TerminateResponse(RESPONSE);
                shared.lock_state().workers[&other.worker_id]
                    .outbound
                    .enqueue(&marker, 22)
                    .unwrap();
                assert_eq!(try_read(replacement).unwrap(), (22, marker));
                resume.send(()).unwrap();
                assert_eq!(decoding.recv_timeout(LIMIT).unwrap(), 21);
                exit_ack(peer, 10, job);
                resume.send(()).unwrap();
            });
        });
    });
}

#[test]
fn an_exit_report_is_recorded_before_the_telemetry_read_after_it() {
    with_placed_jobs(2, |peer, join, log, jobs, release| {
        exit_report(peer, 10, jobs[0], join, join.worker_id);
        write_worker_frame(peer, &telemetry(join, 0), 2).unwrap();
        exit_report(peer, 11, jobs[1], join, join.worker_id);
        renew(peer, join);
        accepted(peer);
        let syncs = log.wal_sync_count();
        release();
        exit_ack(peer, 10, jobs[0]);
        exit_ack(peer, 11, jobs[1]);
        assert_eq!(log.wal_sync_count() - syncs, 2);
    });
}

#[test]
fn backlog_waits_under_a_second_each_are_reported_once_they_add_up_to_one() {
    let short = SLOW_RENEWAL_PATH * 6 / 10;
    let mut sum = BacklogWait::default();
    sum.add(short);
    assert_eq!(sum.take(), None);
    // The renewal above started the sum again.
    sum.add(short);
    assert_eq!(sum.take(), None);
    sum.add(short);
    sum.add(short);
    assert_eq!(sum.take(), Some((2, short * 2)));
    assert_eq!(sum.take(), None);
}

#[test]
fn session_backlog_waits_add_up_ahead_of_a_renewal() {
    let (shared, lines, starts) = fixture(|_| {});
    with_worker(&shared, |peer, join| {
        starts.recv_timeout(LIMIT).unwrap();
        // The session blocks delivering to a pinned waiter: at frame 1, and again at frame 3.
        let waiters = [1, 3].map(|corr| {
            let slot = ReplySlot::new();
            shared
                .lock_state()
                .pending_terminates
                .insert((join.worker_id, join.lease_term, corr), slot.clone());
            slot
        });
        let pins = waiters.each_ref().map(|slot| slot.state.lock().unwrap());
        report(peer, 1);
        let deadline = Instant::now() + LIMIT;
        while Arc::strong_count(&waiters[0]) != 3 {
            assert!(
                Instant::now() < deadline,
                "session did not reach first waiter"
            );
            thread::yield_now();
        }
        // Frames 2.. fill the backlog; the reader blocks on the first that finds it full, and
        // again two frames after the session has moved on to frame 3.
        for corr in 2..=full_backlog(&shared) + 8 {
            report(peer, corr);
        }
        renew(peer, &join);
        // Two waits of the reader, a second and more together.
        for pin in pins {
            starts.recv_timeout(LIMIT).expect("reader blocked");
            thread::sleep(SLOW_RENEWAL_PATH * 6 / 10);
            drop(pin);
        }
        accepted(peer);
        let prefix = format!(
            "rvisor-infra-scheduler: worker {}: a lease renewal was read after ",
            join.worker_id
        );
        let line = loop {
            let line = lines.recv_timeout(LIMIT).unwrap().unwrap();
            if line.starts_with(&prefix) {
                break line;
            }
        };
        let (frames, rest) = line[prefix.len()..]
            .split_once(" frames ahead of it waited ")
            .unwrap();
        assert!(frames.parse::<u64>().unwrap() >= 2, "{line}");
        duration_field(
            rest.strip_suffix(" in all for room in its full session backlog of 16777216 bytes")
                .unwrap(),
        );
    });
}

#[test]
fn slow_empty_placement_pass_waits_and_records_the_return_before_reporting() {
    let (reported, records) = mpsc::channel();
    let (shared, lines, _) = fixture(move |shared| {
        let state = shared
            .state
            .try_lock()
            .expect("state held at placement diagnostic");
        reported.send(state.taken).unwrap();
    });
    let (observe, events) = mpsc::channel();
    let (_resume, pause) = mpsc::channel();
    {
        let mut state = shared.lock_state();
        state.placement_events = Some(observe);
        state.pause_dispatches = Some(pause);
    }
    let started = Instant::now();
    let placer = thread::spawn({
        let shared = shared.clone();
        move || run_placement_loop(shared)
    });
    let line = lines.recv_timeout(LIMIT);
    let first = events.recv_timeout(LIMIT);
    let second = events.recv_timeout(LIMIT);
    let next = events.recv_timeout(LIMIT);
    stop_shared(&shared);
    placer.join().unwrap();
    assert!(matches!(first.unwrap(), PlacementEvent::Pass));
    let PlacementEvent::WaitReturned(acquired, timed_out) = second.unwrap() else {
        panic!("another placement pass before the idle wait returned");
    };
    if timed_out {
        assert!(acquired.0 - started >= SLOW_RENEWAL_PATH + Duration::from_millis(200));
    }
    assert!(matches!(next.unwrap(), PlacementEvent::Pass));
    assert_eq!(
        records.recv_timeout(LIMIT).unwrap(),
        acquired,
        "diagnostic did not observe the condition-variable return's acquisition"
    );
    let line = line.unwrap().unwrap();
    let held = line
        .strip_prefix("rvisor-infra-scheduler: a placement pass held the scheduler's state for ")
        .unwrap()
        .strip_suffix(" (0 dispatches, 0 jobs pending)")
        .unwrap();
    duration_field(held);
}
