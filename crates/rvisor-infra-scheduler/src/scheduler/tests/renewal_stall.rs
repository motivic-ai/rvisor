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
            .encode_frame_with_version(rvisor_protocol::PROTOCOL_VERSION, 2)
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

#[test]
fn repeated_and_foreign_exits_among_replies_receive_only_the_eligible_acks() {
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
        release();
        for (corr, job_id) in [(10, jobs[0]), (11, jobs[1]), (12, jobs[0]), (14, jobs[2])] {
            exit_ack(peer, corr, job_id);
        }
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

    // Leave exactly two slots: one for this take and one for the final sentinel.
    let filler = WorkerMessage::TerminateResponse(RESPONSE);
    let fillers = crate::wire::MAX_OUTBOUND_FRAMES - 2;
    for _ in 0..fillers {
        outbound.enqueue(&filler, 8).unwrap();
    }
    // A reply nobody waits for before each exit: every ack is enqueued by a call of its own.
    let mut reports = (10..)
        .zip(&jobs)
        .flat_map(|(corr, &job_id)| {
            let rec = exited(job_id, LeaseTerm(1), 7).record;
            let flight = submit_exit(&shared, &mut shared.lock_state(), job_id);
            [
                SessionItem::Reply(corr, RESPONSE),
                SessionItem::Exit(corr, rec, flight.write(rec, None), flight),
            ]
        })
        .collect();
    finish_session_items(&shared, &outbound, 7, LeaseTerm(1), &mut reports);
    // One more ack than the queue holds frames did not close it as a stalled worker's.
    let last = WorkerMessage::ExitAck {
        job_id: JobId::new(9, 9),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
    };
    outbound.enqueue(&last, 9).unwrap();

    std::io::copy(&mut (&peer).take(stall as u64 - 1), &mut std::io::sink()).unwrap();
    for _ in 0..fillers {
        assert_eq!(try_read(&mut peer).unwrap(), (8, filler.clone()));
    }
    for (corr, &job_id) in (10..).zip(&jobs) {
        exit_ack(&mut peer, corr, job_id);
    }
    assert_eq!(try_read(&mut peer).unwrap(), (9, last));
    outbound.shutdown();
    writer.join().unwrap();
}

#[test]
fn held_exits_share_one_sync_and_serial_exits_each_sync() {
    for serial in [false, true] {
        let dir = TempDir::new();
        let (log, mut shared) = durable(&dir);
        let (_, release, wait) = gate();
        let (blocked, blocking) = mpsc::channel();
        let state = Arc::get_mut(&mut shared).unwrap();
        state.serial_exits.store(serial, Ordering::Release);
        state.pipeline_event = Some(Box::new(move |event| match event {
            PipelineEvent::BeforeWait(10) => wait(),
            PipelineEvent::Blocked(n) => {
                let _ = blocked.send(n);
            }
            _ => {}
        }));
        with_worker(&shared, move |peer, join| {
            let jobs = placed_jobs(&log, join.worker_id, 4);
            let before = log.wal_sync_count();
            for (corr, &job) in (10..).zip(&jobs) {
                exit_report(peer, corr, job, &join, join.worker_id);
            }
            write_worker_frame(peer, &telemetry(&join, 0), 20).unwrap();
            assert_eq!(
                blocking.recv_timeout(LIMIT).unwrap(),
                if serial { 1 } else { 4 }
            );
            release.send(()).unwrap();
            for (corr, &job) in (10..).zip(&jobs) {
                exit_ack(peer, corr, job);
            }
            assert_eq!(log.wal_sync_count() - before, if serial { 4 } else { 1 });
        });
    }
}

#[test]
fn the_cap_counts_the_finishers_take_and_queued_replies() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (_, release, wait) = gate();
    let (progress, events) = mpsc::channel();
    let decoded = progress.clone();
    let state = Arc::get_mut(&mut shared).unwrap();
    state.before_session_decode = Some(Box::new(move |corr| {
        if corr == 100 {
            let _ = decoded.send(false);
        }
    }));
    state.pipeline_event = Some(Box::new(move |event| match event {
        PipelineEvent::BeforeWait(10) => wait(),
        PipelineEvent::Blocked(MAX_EXIT_BATCH) => {
            let _ = progress.send(true);
        }
        _ => {}
    }));
    with_worker(&shared, move |peer, join| {
        let jobs = placed_jobs(&log, join.worker_id, MAX_EXIT_BATCH as u16);
        exit_report(peer, 10, jobs[0], &join, join.worker_id);
        report(peer, 2);
        for (corr, &job) in (11..).zip(&jobs[1..jobs.len() - 1]) {
            exit_report(peer, corr, job, &join, join.worker_id);
        }
        let last = *jobs.last().unwrap();
        exit_report(peer, 100, last, &join, join.worker_id);
        assert!(events.recv_timeout(LIMIT).unwrap(), "decoded past the cap");
        release.send(()).unwrap();
        for (corr, &job) in (10..).zip(&jobs[..jobs.len() - 1]) {
            exit_ack(peer, corr, job);
        }
        exit_ack(peer, 100, last);
    });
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

#[test]
fn a_ready_event_read_after_its_own_jobs_exit_does_not_mark_the_exited_job_ready() {
    let dir = TempDir::new();
    let (log, shared) = durable(&dir);
    with_held_session(&shared, |peer, join, release| {
        let jobs = placed_jobs(&log, join.worker_id, 2);
        let job_id = jobs[0];
        let sentinel_job = jobs[1];
        let request = track_placement(&shared, &log, join, job_id);
        let ready = WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: request.request_id,
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///late-ready".into(),
            },
        });
        // Queue job 0's exit ahead of a stale ready event for the same tracked job, followed
        // by job 1's exit as a strict FIFO session-thread barrier: receiving job 1's ExitAck
        // deterministically proves the session thread already handled job 0's ready event.
        exit_report(peer, 10, job_id, join, join.worker_id);
        write_worker_frame(peer, &ready, 11).unwrap();
        exit_report(peer, 12, sentinel_job, join, join.worker_id);
        renew(peer, join);
        accepted(peer);

        release();
        exit_ack(peer, 10, job_id);
        exit_ack(peer, 12, sentinel_job);

        let status = log.wait_ready(job_id, 5_000);
        assert!(
            status.exit.is_some(),
            "exit must be durably recorded: {status:?}"
        );
        assert!(
            !status.ready,
            "a ready event following the job's exit must not mark the exited job ready: {status:?}"
        );
        assert!(
            status.control_endpoint.is_empty(),
            "a ready event following the job's exit must not record a control_endpoint: {status:?}"
        );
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

#[test]
fn the_poller_reads_other_creates_and_revisits_a_job_after_its_exit_finishes() {
    let dir = TempDir::new();
    let (log, shared) = durable(&dir);
    let [first, second] = [1, 2].map(|id| {
        let mut req = sample_create_request(JobKind::Sandbox);
        req.request_id = [id; 16];
        log.append_create(Some(LeaderTerm(1)), req, 100)
            .unwrap()
            .job_id
    });
    let rec = exited(first, LeaseTerm(1), 7).record;
    let flight = submit_exit(&shared, &mut shared.lock_state(), first);
    let write = flight.write(rec, None);
    thread::scope(|scope| {
        scope.spawn(|| run_log_poller(shared.clone()));
        let _stop = StopOnDrop(&shared);
        let wait = |id| {
            let (state, _) = shared
                .placement_cv
                .wait_timeout_while(shared.lock_state(), LIMIT, |s| !s.jobs.contains_key(&id))
                .unwrap();
            assert!(state.jobs.contains_key(&id));
            state
        };
        assert!(!wait(second).jobs.contains_key(&first));
        let answer = write.wait();
        finish_exit(flight, rec, answer, None);
        drop(wait(first));
    });
}

#[test]
fn a_stop_recorded_by_the_api_survives_a_stale_report_and_the_pollers_retry() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (_, finish, events) = hold_first_exit(&mut shared, true);
    let (handed_over, resume) = hold_decode(&mut shared, 12);
    let stop = with_worker(&shared, |peer, join| {
        let jobs = placed_jobs(&log, join.worker_id, 2);
        let job = jobs[0];
        let stop = stop_report(&shared, &log, &join, job);
        log.append_exit_with_result(LeaderTerm(1), stop.record, Some(stop.result))
            .unwrap();
        queue_due_kill(&shared, &log, peer, job);
        let mut stale = exited(job, join.lease_term, join.worker_id);
        stale.record.attempt = Attempt(2);
        write_worker_frame(peer, &WorkerMessage::ExitReport(stale), 10).unwrap();
        exit_report(peer, 11, jobs[1], &join, join.worker_id);
        report(peer, 12);
        handed_over.recv_timeout(LIMIT).unwrap();
        drive_log(&log, LeaderTerm(2));
        assert!(log.query_job(jobs[1]).exit.is_some());
        retry_pending_exits(&shared);
        assert_eq!(
            events.recv_timeout(LIMIT).unwrap(),
            PipelineEvent::Skipped(job)
        );
        assert!(
            shared
                .lock_state()
                .pending_exits
                .contains_key(&(job, PlacementEpoch(1)))
        );
        open_gate(finish);
        let ack = WorkerMessage::ExitAck {
            job_id: job,
            attempt: Attempt(2),
            epoch: PlacementEpoch(1),
        };
        assert_eq!(try_read(peer).unwrap(), (10, ack));
        exit_ack(peer, 11, jobs[1]);
        assert!(shared.lock_state().pending_exits.is_empty());
        open_gate(resume);
        stop
    });
    drop((log, shared));
    assert_reopened_stop(&dir, stop);
}

#[test]
fn a_due_refusal_retry_cannot_replace_the_stop_before_a_later_logged_exit() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (held, release) = hold_decode(&mut shared, 604);
    let stop = with_worker(&shared, |peer, join| {
        let jobs = placed_jobs(&log, join.worker_id, 2);
        let stop = stop_report(&shared, &log, &join, jobs[0]);
        queue_due_kill(&shared, &log, peer, jobs[0]);
        write_worker_frame(peer, &WorkerMessage::ExitReport(stop), 601).unwrap();
        exit_report(peer, 603, jobs[1], &join, join.worker_id);
        report(peer, 604);
        held.recv_timeout(LIMIT).unwrap();
        let deadline = Instant::now() + LIMIT;
        while log.query_job(jobs[1]).exit.is_none() {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        assert_eq!(log.query_job(jobs[0]).exit, Some(stop.record));
        retry_pending_exits(&shared);
        exit_ack(peer, 601, jobs[0]);
        exit_ack(peer, 603, jobs[1]);
        open_gate(release);
        stop
    });
    drop((log, shared));
    assert_reopened_stop(&dir, stop);
}

#[test]
fn rejoining_after_a_stop_and_a_later_exit_only_acks_the_sentinel() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (held, release) = hold_decode(&mut shared, 812);
    let stop = with_identity(&shared, "returning-worker", |peer, join| {
        let jobs = placed_jobs(&log, join.worker_id, 3);
        let stop = stop_report(&shared, &log, &join, jobs[0]);
        write_worker_frame(peer, &WorkerMessage::ExitReport(stop), 810).unwrap();
        exit_report(peer, 811, jobs[1], &join, join.worker_id);
        report(peer, 812);
        held.recv_timeout(LIMIT).unwrap();
        exit_ack(peer, 810, jobs[0]);
        exit_ack(peer, 811, jobs[1]);
        assert_eq!(log.query_job(jobs[0]).exit, Some(stop.record));
        assert!(log.query_job(jobs[1]).exit.is_some());
        with_identity(&shared, "returning-worker", |next, rejoin| {
            assert_eq!(join.worker_id, rejoin.worker_id);
            assert!(rejoin.lease_term > join.lease_term);
            let mut kill = stop;
            kill.lease_term = rejoin.lease_term;
            kill.record.reason = ExitReason::Killed;
            kill.record.exit_code = 94;
            write_worker_frame(next, &WorkerMessage::ExitReport(kill), 813).unwrap();
            exit_report(next, 814, jobs[2], &rejoin, rejoin.worker_id);
            exit_ack(next, 814, jobs[2]);
        });
        open_gate(release);
        stop
    });
    drop((log, shared));
    assert_reopened_stop(&dir, stop);
}

#[test]
fn dropped_reports_do_not_delay_an_exit_while_later_frames_are_unread() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (held, release, wait) = gate();
    let (last, resume, final_frame) = gate();
    Arc::get_mut(&mut shared).unwrap().before_session_decode =
        Some(Box::new(move |corr| match corr {
            32 => wait(),
            52 => final_frame(),
            _ => {}
        }));
    with_held_session(&shared, |peer, join, start| {
        let jobs = placed_jobs(&log, join.worker_id, 2);
        exit_report(peer, 10, jobs[0], join, join.worker_id);
        for i in 0..32 {
            let mut dropped = exited(JobId::new(0, 999), join.lease_term, join.worker_id);
            if i % 2 == 0 {
                dropped.record.worker_id += 1;
            } else {
                dropped.record.reason = ExitReason::Moved;
            }
            write_worker_frame(peer, &WorkerMessage::ExitReport(dropped), 20 + i).unwrap();
        }
        report(peer, 52);
        exit_report(peer, 53, jobs[1], join, join.worker_id);
        renew(peer, join);
        accepted(peer);
        start();
        held.recv_timeout(LIMIT).unwrap();
        exit_ack(peer, 10, jobs[0]);
        assert!(log.query_job(jobs[0]).exit.is_some());
        open_gate(release);
        last.recv_timeout(LIMIT).unwrap();
        open_gate(resume);
        exit_ack(peer, 53, jobs[1]);
    });
}

#[test]
fn a_stop_is_finished_and_acked_before_the_next_decode() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (point, events) = mpsc::channel();
    let decoded = point.clone();
    let (_, release, wait) = gate();
    let state = Arc::get_mut(&mut shared).unwrap();
    state.pipeline_event = Some(Box::new(move |event| match event {
        PipelineEvent::BeforeWait(10) => wait(),
        PipelineEvent::Blocked(1) => {
            let _ = point.send(false);
        }
        _ => {}
    }));
    let (held, resume, pause) = gate();
    state.before_session_decode = Some(Box::new(move |corr| {
        if corr == 20 {
            let _ = decoded.send(true);
            pause();
        }
    }));
    with_worker(&shared, |peer, join| {
        let job = placed_jobs(&log, join.worker_id, 1)[0];
        let stop = stop_report(&shared, &log, &join, job);
        write_worker_frame(peer, &WorkerMessage::ExitReport(stop), 10).unwrap();
        report(peer, 20);
        assert!(
            !events.recv_timeout(LIMIT).unwrap(),
            "read past pending stop"
        );
        open_gate(release);
        held.recv_timeout(LIMIT).unwrap();
        assert!(!shared.lock_state().jobs.contains_key(&job));
        exit_ack(peer, 10, job);
        open_gate(resume);
    });
}

#[test]
fn a_repeat_uses_the_refreshed_term_even_for_a_different_attempt() {
    for first_attempt in [Attempt(1), Attempt(2)] {
        let dir = TempDir::new();
        let (log, mut shared) = durable(&dir);
        let (_, release, wait) = gate();
        let (point, events) = mpsc::channel();
        let decoded = point.clone();
        let state = Arc::get_mut(&mut shared).unwrap();
        state.pipeline_event = Some(Box::new(move |event| match event {
            PipelineEvent::BeforeWait(10) => wait(),
            PipelineEvent::Fenced(_) => {
                let _ = point.send(false);
            }
            _ => {}
        }));
        state.before_session_decode = Some(Box::new(move |corr| {
            if corr == 12 {
                let _ = decoded.send(true);
            }
        }));
        with_worker(&shared, |peer, join| {
            let job = placed_jobs(&log, join.worker_id, 1)[0];
            track_placement(&shared, &log, &join, job);
            log.advance_leader_term(LeaderTerm(2)).unwrap();
            let mut first = exited(job, join.lease_term, join.worker_id);
            first.record.attempt = first_attempt;
            write_worker_frame(peer, &WorkerMessage::ExitReport(first), 10).unwrap();
            exit_report(peer, 11, job, &join, join.worker_id);
            report(peer, 12);
            assert!(
                !events.recv_timeout(LIMIT).unwrap(),
                "prepared a repeat before refresh"
            );
            open_gate(release);
            exit_ack(peer, 11, job);
            assert!(!shared.lock_state().jobs.contains_key(&job));
            assert_eq!(log.query_job(job).exit.unwrap().attempt, Attempt(1));
        });
    }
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
    let (log, mut shared) = durable(&dir);
    let (waiting, release, wait) = gate();
    let (before_ack, enqueue, hold_ack) = gate();
    let (boundary, blocked) = mpsc::channel();
    Arc::get_mut(&mut shared).unwrap().pipeline_event = Some(Box::new(move |event| match event {
        PipelineEvent::BeforeWait(9) => wait(),
        PipelineEvent::Blocked(4) => {
            let _ = boundary.send(());
        }
        PipelineEvent::BeforeAcks(10) => hold_ack(),
        _ => {}
    }));
    with_worker(&shared, |peer, join| {
        let join = &join;
        let jobs = placed_jobs(&log, join.worker_id, 3);
        exit_report(peer, 9, jobs[2], join, join.worker_id);
        waiting.recv_timeout(LIMIT).unwrap();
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
            let first_pin = first.state.lock().unwrap();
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
            blocked
                .recv_timeout(LIMIT)
                .expect("session waiting at the ready boundary");
            open_gate(release);
            exit_ack(peer, 9, jobs[2]);
            before_ack
                .recv_timeout(LIMIT)
                .expect("ack enqueue before first delivery");
            open_gate(enqueue);
            exit_ack(peer, 10, jobs[0]);
            drop(first_pin);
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
fn a_take_still_occupies_the_pipeline_until_its_acks_are_enqueued() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (at_ack, enqueue, pause) = gate();
    let (point, events) = mpsc::channel();
    let decoded = point.clone();
    let state = Arc::get_mut(&mut shared).unwrap();
    state.pipeline_event = Some(Box::new(move |event| match event {
        PipelineEvent::BeforeAcks(10) => pause(),
        PipelineEvent::Blocked(1) => {
            let _ = point.send(false);
        }
        _ => {}
    }));
    state.before_session_decode = Some(Box::new(move |corr| {
        if corr == 20 {
            let _ = decoded.send(true);
        }
    }));
    with_worker(&shared, |peer, join| {
        let job = placed_jobs(&log, join.worker_id, 1)[0];
        exit_report(peer, 10, job, &join, join.worker_id);
        at_ack.recv_timeout(LIMIT).unwrap();
        write_worker_frame(peer, &telemetry(&join, 0), 20).unwrap();
        assert!(
            !events.recv_timeout(LIMIT).unwrap(),
            "decoded before ack enqueue"
        );
        open_gate(enqueue);
        exit_ack(peer, 10, job);
    });
}

fn drain_while_leaving_session(panic_at_decode: bool) {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (waiting, release, wait) = gate();
    let (decoded, passed) = mpsc::channel();
    let state = Arc::get_mut(&mut shared).unwrap();
    state.pipeline_event = Some(Box::new(move |event| {
        if event == PipelineEvent::BeforeWait(10) {
            wait();
        }
    }));
    state.before_session_decode = Some(Box::new(move |corr| {
        if corr == 20 {
            decoded.send(()).unwrap();
            assert!(!panic_at_decode, "injected session panic");
        }
    }));
    let mut jobs = Vec::new();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        with_worker(&shared, |peer, join| {
            jobs = placed_jobs(&log, join.worker_id, 3);
            for (corr, &job) in (10..).zip(&jobs) {
                track_placement(&shared, &log, &join, job);
                exit_report(peer, corr, job, &join, join.worker_id);
            }
            report(peer, 20);
            waiting.recv_timeout(LIMIT).unwrap();
            passed.recv_timeout(LIMIT).unwrap();
            peer.shutdown(Shutdown::Both).unwrap();
            // Retirement happens before the connection thread joins the session.
            let deadline = Instant::now() + LIMIT;
            while shared.lock_state().workers.contains_key(&join.worker_id) {
                assert!(Instant::now() < deadline, "connection has not retired");
                thread::yield_now();
            }
            open_gate(release);
        });
    }));
    assert_eq!(result.is_err(), panic_at_decode);
    assert_eq!(jobs.len(), 3);
    for job in jobs {
        assert!(log.query_job(job).exit.is_some());
        assert!(!shared.lock_state().jobs.contains_key(&job));
    }
}

#[test]
fn eof_drains_submitted_exits_and_evicts_tracking() {
    drain_while_leaving_session(false);
}

#[test]
fn unwinding_session_drains_and_joins_its_finisher() {
    bounded_child(|| drain_while_leaving_session(true));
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

#[test]
fn terminate_job_sends_nothing_for_a_job_whose_exit_is_in_flight() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (_, finish, events) = hold_first_exit(&mut shared, true);
    let (handed_over, resume) = hold_decode(&mut shared, 12);
    with_worker(&shared, |peer, join| {
        let server = caller_server(&shared, peer);
        let jobs = placed_jobs(&log, join.worker_id, 2);
        track_placement(&shared, &log, &join, jobs[0]);
        for (corr, &job) in (10..).zip(&jobs) {
            exit_report(peer, corr, job, &join, join.worker_id);
        }
        report(peer, 12);
        handed_over.recv_timeout(LIMIT).unwrap();
        drive_log(&log, LeaderTerm(1));
        assert!(jobs.iter().all(|&job| log.query_job(job).exit.is_some()));
        thread::scope(|scope| {
            let (done, result) = mpsc::channel();
            let server = &server;
            let job = jobs[0];
            scope.spawn(move || {
                let _ = done.send(server.terminate_job(job, 53, Duration::ZERO));
            });
            let _stop = StopOnDrop(&shared);
            let (finish, resume) = (finish, resume);
            assert_eq!(
                events.recv_timeout(LIMIT).unwrap(),
                PipelineEvent::Fenced(jobs[0])
            );
            open_gate(finish);
            assert_eq!(result.recv_timeout(LIMIT).unwrap().unwrap(), None);
            for (corr, &job) in (10..).zip(&jobs) {
                exit_ack(peer, corr, job);
            }
            let marker = WorkerMessage::TerminateResponse(RESPONSE);
            shared.lock_state().workers[&join.worker_id]
                .outbound
                .enqueue(&marker, 13)
                .unwrap();
            assert_eq!(try_read(peer).unwrap(), (13, marker));
            open_gate(resume);
        });
    });
}

#[test]
fn a_second_sessions_report_waits_for_the_first_sessions_exit_of_the_job() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (held, release, events) = hold_first_exit(&mut shared, true);
    with_identity(&shared, "returning", |peer, join| {
        let job = placed_jobs(&log, join.worker_id, 1)[0];
        track_placement(&shared, &log, &join, job);
        log.advance_leader_term(LeaderTerm(2)).unwrap();
        exit_report(peer, 10, job, &join, join.worker_id);
        held.recv_timeout(LIMIT).unwrap();
        with_identity(&shared, "returning", |next, rejoin| {
            let release = release;
            assert_eq!(rejoin.worker_id, join.worker_id);
            assert!(rejoin.lease_term > join.lease_term);
            exit_report(next, 11, job, &rejoin, rejoin.worker_id);
            assert_eq!(
                events.recv_timeout(LIMIT).unwrap(),
                PipelineEvent::Fenced(job)
            );
            open_gate(release);
            exit_ack(next, 11, job);
            assert!(!shared.lock_state().jobs.contains_key(&job));
        });
    });
}

#[test]
fn a_repeat_waits_for_the_second_take_after_the_first_has_retired() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (first, resume_a, a) = gate();
    let (second, resume_b, b) = gate();
    let (queued, events) = mpsc::channel();
    Arc::get_mut(&mut shared).unwrap().pipeline_event = Some(Box::new(move |event| match event {
        PipelineEvent::BeforeWait(10) => a(),
        PipelineEvent::BeforeWait(11) => b(),
        PipelineEvent::Fenced(job) => {
            let _ = queued.send(job);
        }
        _ => {}
    }));
    let (marker, resume_marker) = hold_decode(&mut shared, 12);
    with_worker(&shared, |peer, join| {
        let jobs = placed_jobs(&log, join.worker_id, 2);
        exit_report(peer, 10, jobs[0], &join, join.worker_id);
        first.recv_timeout(LIMIT).unwrap();
        exit_report(peer, 11, jobs[1], &join, join.worker_id);
        report(peer, 12);
        marker.recv_timeout(LIMIT).unwrap();
        open_gate(resume_a);
        second.recv_timeout(LIMIT).unwrap();
        exit_report(peer, 13, jobs[1], &join, join.worker_id);
        open_gate(resume_marker);
        assert_eq!(events.recv_timeout(LIMIT).unwrap(), jobs[1]);
        open_gate(resume_b);
        for (corr, job) in [(10, jobs[0]), (11, jobs[1]), (13, jobs[1])] {
            exit_ack(peer, corr, job);
        }
    });
}

#[test]
fn a_handed_over_reply_belongs_to_the_receiving_sessions_lease() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (_, release, _) = hold_first_exit(&mut shared, true);
    let (queued, next_decode) = hold_decode(&mut shared, 12);
    with_identity(&shared, "returning", |peer, join| {
        let jobs = placed_jobs(&log, join.worker_id, 2);
        exit_report(peer, 10, jobs[0], &join, join.worker_id);
        report(peer, 11);
        // This frame proves the reply was handed over before rejoin.
        exit_report(peer, 12, jobs[1], &join, join.worker_id);
        queued.recv_timeout(LIMIT).unwrap();
        with_identity(&shared, "returning", |next, rejoin| {
            let (release, next_decode) = (release, next_decode);
            let newer = ReplySlot::new();
            let old = ReplySlot::new();
            {
                let mut state = shared.lock_state();
                for (lease, slot) in [(join.lease_term, &old), (rejoin.lease_term, &newer)] {
                    state
                        .pending_terminates
                        .insert((join.worker_id, lease, 11), slot.clone());
                }
            }
            open_gate(release);
            assert_eq!(
                old.wait_until(Instant::now() + LIMIT, &shared.stop),
                Some(RESPONSE)
            );
            assert!(newer.state.lock().unwrap().value.is_none());
            let actual = TerminateResponse {
                status: TerminateStatus::AlreadyExited,
                ..RESPONSE
            };
            write_worker_frame(next, &WorkerMessage::TerminateResponse(actual), 11).unwrap();
            assert_eq!(
                newer.wait_until(Instant::now() + LIMIT, &shared.stop),
                Some(actual)
            );
            open_gate(next_decode);
        });
    });
}

#[test]
fn a_job_leaves_the_fence_when_its_pipeline_dies() {
    bounded_child(|| {
        let dir = TempDir::new();
        let (log, mut shared) = durable(&dir);
        let (taken, release, wait) = gate();
        let (seen, events) = mpsc::channel();
        Arc::get_mut(&mut shared).unwrap().pipeline_event =
            Some(Box::new(move |event| match event {
                PipelineEvent::BeforeWait(10) => {
                    wait();
                    panic!("injected finisher panic");
                }
                PipelineEvent::Fenced(job) => {
                    let _ = seen.send(job);
                }
                _ => {}
            }));
        let mut released = false;
        let mut eof = false;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_worker(&shared, |peer, join| {
                let jobs = placed_jobs(&log, join.worker_id, 2);
                exit_report(peer, 10, jobs[0], &join, join.worker_id);
                taken.recv_timeout(LIMIT).unwrap();
                exit_report(peer, 11, jobs[1], &join, join.worker_id);
                exit_report(peer, 12, jobs[1], &join, join.worker_id);
                assert_eq!(events.recv_timeout(LIMIT).unwrap(), jobs[1]);
                thread::scope(|scope| {
                    let waiter = scope.spawn(|| {
                        let state = shared.after_exit(shared.lock_state(), jobs[0]);
                        !state.exits_in_flight.contains(&jobs[0]) && !state.shutdown
                    });
                    let release = release;
                    let deadline = Instant::now() + LIMIT;
                    while events
                        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                        .unwrap()
                        != jobs[0]
                    {}
                    open_gate(release);
                    released = waiter.join().unwrap();
                });
                eof = peer.read(&mut [0]).unwrap() == 0;
            });
        }));
        assert!(result.is_err());
        assert!(released && eof);
        assert!(shared.lock_state().exits_in_flight.is_empty());
    });
}

#[test]
fn a_failed_finisher_start_closes_the_connection_and_retires_the_worker() {
    let (diagnostics, lines) = Diagnostics::channel();
    let mut shared = test_shared(
        SchedulerState::new(0, LeaderTerm(1), diagnostics),
        LogHandle::embedded_log(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)))),
    );
    shared.fail_finisher_start = true;
    let shared = Arc::new(shared);
    with_join(&shared, "", |peer, join| {
        let line = lines.recv_timeout(LIMIT).unwrap().unwrap();
        assert!(line.contains("cannot start exit finisher"));
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        let _ = write_worker_frame(
            peer,
            &WorkerMessage::LeaseRenewRequest(LeaseRenewRequest {
                worker_id: join.worker_id,
                current_lease_term: join.lease_term,
                draining: false,
                drain_until_ms: 0,
            }),
            2,
        );
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    });
    assert!(shared.lock_state().workers.is_empty());
}

#[test]
fn a_submitted_exit_fences_expiry_before_the_next_decode() {
    cancel_at_expiry(false);
}

#[test]
fn a_cancel_at_its_leases_end_waits_for_an_exit_in_flight() {
    cancel_at_expiry(true);
}

fn cancel_at_expiry(before_finish: bool) {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (at_decode, resume) = hold_decode(&mut shared, 20);
    let (_, finish, fenced) = hold_first_exit(&mut shared, before_finish);
    let (_, expire, wait) = gate();
    Arc::get_mut(&mut shared).unwrap().cancel_wait_deadline = Some(Box::new(move |_deadline| {
        wait();
        Instant::now()
    }));
    with_worker(&shared, |peer, join| {
        with_worker(&shared, |other_peer, other| {
            let server = caller_server(&shared, peer);
            let job = placed_jobs(&log, join.worker_id, 1)[0];
            track_placement(&shared, &log, &join, job);
            let mut exit = exited(job, join.lease_term, join.worker_id);
            exit.record.exit_code = 47;
            exit.record.cpu_usec_total = 859;
            exit.record.mem_byte_ms_total = 6621;
            let lease = (join.worker_id, join.lease_term);
            shared
                .lock_state()
                .session_leases
                .insert(lease, Instant::now() + Duration::from_secs(3600));
            let slot = ReplySlot::new();
            shared
                .lock_state()
                .pending_terminates
                .insert((join.worker_id, join.lease_term, 20), slot.clone());
            thread::scope(|scope| {
                let (done, result) = mpsc::channel();
                let server = &server;
                scope.spawn(move || {
                    let _ = done.send(server.cancel_placement(job, LIMIT).unwrap());
                });
                let _stop = StopOnDrop(&shared);
                let (expire, resume, finish) = (expire, resume, finish);
                assert!(matches!(
                    try_read(peer).unwrap().1,
                    WorkerMessage::CancelRequest(_)
                ));
                write_worker_frame(peer, &WorkerMessage::ExitReport(exit), 10).unwrap();
                report(peer, 20);
                write_worker_frame(peer, &telemetry(&join, 750_000), 21).unwrap();
                at_decode.recv_timeout(LIMIT).unwrap();
                if before_finish {
                    drive_log(&log, LeaderTerm(1));
                    shared
                        .lock_state()
                        .session_leases
                        .insert(lease, Instant::now());
                    open_gate(expire);
                    assert_eq!(
                        fenced.recv_timeout(LIMIT).unwrap(),
                        PipelineEvent::Fenced(job)
                    );
                    open_gate(finish);
                } else {
                    let (mut state, _) = shared
                        .commit_cv
                        .wait_timeout_while(shared.lock_state(), LIMIT, |s| {
                            s.jobs.contains_key(&job)
                        })
                        .unwrap();
                    assert!(!state.jobs.contains_key(&job));
                    state.session_leases.insert(lease, Instant::now());
                    drop(state);
                    open_gate(expire);
                }
                assert_eq!(log.query_job(job).exit, Some(exit.record));
                assert_eq!(
                    result.recv_timeout(LIMIT).unwrap(),
                    CancelPlacementOutcome::NotPlaced
                );
                let (dispatches, _, _) = shared.lock_state().prepare_dispatches(
                    &shared.plugin_host,
                    None,
                    &shared.hook_chain_evals,
                    &shared.unsupported_kind_refusals,
                    1,
                    Instant::now(),
                );
                assert!(dispatches.is_empty());
                let marker = WorkerMessage::TerminateResponse(RESPONSE);
                shared.lock_state().workers[&other.worker_id]
                    .outbound
                    .enqueue(&marker, 22)
                    .unwrap();
                assert_eq!(try_read(other_peer).unwrap(), (22, marker));
                exit_ack(peer, 10, job);
                resume.send(()).unwrap();
                assert_eq!(
                    slot.wait_until(Instant::now() + LIMIT, &shared.stop),
                    Some(RESPONSE)
                );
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

#[test]
fn earliest_pending_exit_retry_skips_jobs_with_exits_in_flight() {
    let dir = TempDir::new();
    let (log, shared) = durable(&dir);
    let job = placed_jobs(&log, 1, 1)[0];
    let rec = exited(job, LeaseTerm(1), 1).record;
    let (flight, before, during) = {
        let mut state = shared.lock_state();
        state.enqueue_pending_exit(rec, None, true, Instant::now());
        let before = state.earliest_pending_exit_retry();
        let flight = submit_exit(&shared, &mut state, job);
        let during = state.earliest_pending_exit_retry();
        (flight, before, during)
    };
    assert!(before.is_some());
    assert!(during.is_none());
    drop(flight);
    assert!(shared.lock_state().earliest_pending_exit_retry().is_some());
}

#[test]
fn prepare_dispatches_skips_pending_jobs_with_exits_in_flight() {
    let dir = TempDir::new();
    let (log, shared) = durable(&dir);
    with_worker(&shared, |_peer, _join| {
        let mut req = sample_create_request(JobKind::Sandbox);
        req.request_id = [0x51; 16];
        let created = log.append_create(Some(LeaderTerm(1)), req, 100).unwrap();
        let job = created.job_id;
        let (flight, dispatches, timed_out, still_queued) = {
            let mut state = shared.lock_state();
            state.jobs.insert(
                job,
                TrackedJob {
                    create_log_index: created.log_index,
                    request: req,
                    next_attempt: 1,
                    next_epoch: PlacementEpoch(1),
                    excluded_workers: HashMap::new(),
                    all_excluded_since: None,
                    last_committed_placement: None,
                    phase: JobPhase::Pending,
                    queued: false,
                    exiting: false,
                    retry_after: None,
                    consecutive_failures: 0,
                    active_placement: None,
                    batch_promote_at: None,
                },
            );
            state.enqueue_pending_back(job);
            let flight = submit_exit(&shared, &mut state, job);
            let (dispatches, _, timed_out) = state.prepare_dispatches(
                &shared.plugin_host,
                None,
                &shared.hook_chain_evals,
                &shared.unsupported_kind_refusals,
                1,
                Instant::now(),
            );
            let still_queued = state.pending_queue.contains(&job);
            (flight, dispatches, timed_out, still_queued)
        };
        assert!(dispatches.is_empty());
        assert!(timed_out.is_empty());
        assert!(still_queued);
        drop(flight);
        let (dispatches, _, _) = shared.lock_state().prepare_dispatches(
            &shared.plugin_host,
            None,
            &shared.hook_chain_evals,
            &shared.unsupported_kind_refusals,
            1,
            Instant::now(),
        );
        assert_eq!(dispatches.len(), 1);
        assert_eq!(dispatches[0].job_id, job);
    });
}

#[test]
fn batch_fill_skips_batch_jobs_with_exits_in_flight() {
    let dir = TempDir::new();
    let (log, shared) = durable(&dir);
    with_worker(&shared, |_peer, _join| {
        let mut req = sample_create_request(JobKind::Sandbox);
        req.request_id = [0x52; 16];
        req.flags = rvisor_protocol::CreateFlags::new(
            rvisor_protocol::CreateMode::Create,
            JobTier::Batch,
            rvisor_protocol::PreemptionOutcome::Move,
            false,
        );
        req.batch_start_deadline_unix_ms = unix_now_ms() + 3_600_000;
        let created = log.append_create(Some(LeaderTerm(1)), req, 100).unwrap();
        let job = created.job_id;
        let (flight, fill) = {
            let mut state = shared.lock_state();
            state.jobs.insert(
                job,
                TrackedJob {
                    create_log_index: created.log_index,
                    request: req,
                    next_attempt: 1,
                    next_epoch: PlacementEpoch(1),
                    excluded_workers: HashMap::new(),
                    all_excluded_since: None,
                    last_committed_placement: None,
                    phase: JobPhase::Pending,
                    queued: false,
                    exiting: false,
                    retry_after: None,
                    consecutive_failures: 0,
                    active_placement: None,
                    batch_promote_at: Some(Instant::now() + Duration::from_secs(3600)),
                },
            );
            state.enqueue_pending_back(job);
            let flight = submit_exit(&shared, &mut state, job);
            let fill = state.batch_fill_candidates(1, Instant::now());
            (flight, fill)
        };
        assert!(fill.is_empty());
        drop(flight);
        let fill = shared.lock_state().batch_fill_candidates(1, Instant::now());
        assert_eq!(fill.len(), 1);
        assert_eq!(fill[0].job_id, job);
    });
}

#[test]
fn reconcile_worker_jobs_waits_for_prior_sessions_exits_in_flight() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (held, finish, events) = hold_first_exit(&mut shared, true);
    with_identity(&shared, "reconcile-worker", |peer, join| {
        let job = placed_jobs(&log, join.worker_id, 1)[0];
        track_placement(&shared, &log, &join, job);
        exit_report(peer, 10, job, &join, join.worker_id);
        held.recv_timeout(LIMIT).unwrap();
        with_identity(&shared, "reconcile-worker", |_next, rejoin| {
            let server = caller_server(&shared, peer);
            assert_eq!(rejoin.worker_id, join.worker_id);
            assert!(rejoin.lease_term > join.lease_term);
            thread::scope(|scope| {
                let (done, count) = mpsc::channel();
                let server = &server;
                scope.spawn(move || {
                    let _ = done.send(server.reconcile_worker_jobs(
                        rejoin.worker_id,
                        rejoin.lease_term,
                        &[],
                    ));
                });
                let _stop = StopOnDrop(&shared);
                let finish = finish;
                assert_eq!(
                    events.recv_timeout(LIMIT).unwrap(),
                    PipelineEvent::Fenced(job)
                );
                open_gate(finish);
                assert_eq!(count.recv_timeout(LIMIT).unwrap(), 0);
            });
            assert_eq!(log.query_job(job).exit.unwrap().reason, ExitReason::Exited);
        });
    });
}

#[test]
fn cancel_placement_waits_before_sending_cancel_for_an_exit_in_flight() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (held, finish, events) = hold_first_exit(&mut shared, true);
    with_worker(&shared, |peer, join| {
        let server = caller_server(&shared, peer);
        let job = placed_jobs(&log, join.worker_id, 1)[0];
        track_placement(&shared, &log, &join, job);
        exit_report(peer, 10, job, &join, join.worker_id);
        held.recv_timeout(LIMIT).unwrap();
        thread::scope(|scope| {
            let (done, outcome) = mpsc::channel();
            let server = &server;
            scope.spawn(move || {
                let _ = done.send(server.cancel_placement(job, LIMIT).unwrap());
            });
            let _stop = StopOnDrop(&shared);
            let finish = finish;
            assert_eq!(
                events.recv_timeout(LIMIT).unwrap(),
                PipelineEvent::Fenced(job)
            );
            open_gate(finish);
            assert_eq!(
                outcome.recv_timeout(LIMIT).unwrap(),
                CancelPlacementOutcome::NotPlaced
            );
            exit_ack(peer, 10, job);
            let marker = WorkerMessage::TerminateResponse(RESPONSE);
            shared.lock_state().workers[&join.worker_id]
                .outbound
                .enqueue(&marker, 11)
                .unwrap();
            assert_eq!(try_read(peer).unwrap(), (11, marker));
        });
    });
}

#[test]
fn zero_job_telemetry_waits_for_prior_sessions_exits_in_flight() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (held, finish, events) = hold_first_exit(&mut shared, true);
    with_identity(&shared, "telemetry-worker", |peer, join| {
        let job = placed_jobs(&log, join.worker_id, 1)[0];
        track_placement(&shared, &log, &join, job);
        exit_report(peer, 10, job, &join, join.worker_id);
        held.recv_timeout(LIMIT).unwrap();
        with_identity(&shared, "telemetry-worker", |next, rejoin| {
            let finish = finish;
            assert_eq!(rejoin.worker_id, join.worker_id);
            assert!(rejoin.lease_term > join.lease_term);
            write_worker_frame(next, &telemetry(&rejoin, 0), 11).unwrap();
            assert_eq!(
                events.recv_timeout(LIMIT).unwrap(),
                PipelineEvent::Fenced(job)
            );
            open_gate(finish);
            let (state, _) = shared
                .commit_cv
                .wait_timeout_while(shared.lock_state(), LIMIT, |s| s.jobs.contains_key(&job))
                .unwrap();
            assert!(!state.jobs.contains_key(&job));
            drop(state);
            let status = log.query_job(job);
            assert_eq!(status.exit.unwrap().reason, ExitReason::Exited);
            assert!(status.failed_message.is_empty());
        });
    });
}

#[test]
fn spawn_admit_reply_waits_for_an_exit_in_flight() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (held, finish, events) = hold_first_exit(&mut shared, true);
    with_worker(&shared, |peer, join| {
        let job = placed_jobs(&log, join.worker_id, 1)[0];
        track_placement(&shared, &log, &join, job);
        let request_id = log.query_job(job).create_request.unwrap().request_id;
        exit_report(peer, 10, job, &join, join.worker_id);
        held.recv_timeout(LIMIT).unwrap();
        thread::scope(|scope| {
            let shared_ref = &shared;
            let admit = scope.spawn(move || {
                handle_spawn_admit_reply(
                    shared_ref,
                    join.worker_id,
                    join.lease_term,
                    SpawnAdmitReply {
                        request_id,
                        job_id: job,
                        attempt: Attempt(1),
                        decision: AdmitDecision::Refused(RefusalReason::Tombstoned),
                    },
                );
            });
            let _stop = StopOnDrop(&shared);
            let finish = finish;
            assert_eq!(
                events.recv_timeout(LIMIT).unwrap(),
                PipelineEvent::Fenced(job)
            );
            open_gate(finish);
            admit.join().unwrap();
            exit_ack(peer, 10, job);
            assert_eq!(log.query_job(job).exit.unwrap().reason, ExitReason::Exited);
            assert!(shared.lock_state().pending_exits.is_empty());
        });
    });
}

#[test]
fn finish_departed_placements_waits_for_worker_exits_in_flight() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (held, finish, events) = hold_first_exit(&mut shared, true);
    with_worker(&shared, |peer, join| {
        let job = placed_jobs(&log, join.worker_id, 1)[0];
        track_placement(&shared, &log, &join, job);
        exit_report(peer, 10, job, &join, join.worker_id);
        held.recv_timeout(LIMIT).unwrap();
        thread::scope(|scope| {
            let shared_ref = &shared;
            let depart = scope.spawn(move || {
                finish_departed_placements(shared_ref, join.worker_id, join.lease_term);
            });
            let _stop = StopOnDrop(&shared);
            let finish = finish;
            assert_eq!(
                events.recv_timeout(LIMIT).unwrap(),
                PipelineEvent::Fenced(job)
            );
            open_gate(finish);
            depart.join().unwrap();
            exit_ack(peer, 10, job);
            let status = log.query_job(job);
            assert_eq!(status.exit.unwrap().reason, ExitReason::Exited);
            assert!(status.failed_message.is_empty());
        });
    });
}

fn send_telemetry(stream: &mut TcpStream, join: &JoinResponse, corr: u64, draining: bool) {
    write_worker_frame(
        stream,
        &WorkerMessage::TelemetryBatch(rvisor_protocol::TelemetryBatch {
            worker_id: join.worker_id,
            lease_term: join.lease_term,
            region_id: 0,
            az_id: 0,
            vpc_id: 0,
            free_cpu_millis: 4_000,
            free_memory_mib: 8_192,
            active_jobs: 0,
            pending_exits: 0,
            draining,
            drain_deadline_ms: 0,
            reclaim_notice_received: false,
            reclaim_deadline_ms: 0,
            exposure_bytes: 0,
            drain_rate_bps: 0,
            watermarks: Vec::new(),
        }),
        corr,
    )
    .unwrap();
}

fn renew_with_draining(stream: &mut TcpStream, join: &JoinResponse, corr: u64, draining: bool) {
    write_worker_frame(
        stream,
        &WorkerMessage::LeaseRenewRequest(LeaseRenewRequest {
            worker_id: join.worker_id,
            current_lease_term: join.lease_term,
            draining,
            drain_until_ms: 0,
        }),
        corr,
    )
    .unwrap();
    let (reply_corr, reply) = try_read(stream).expect("renewal reply");
    assert_eq!(reply_corr, corr);
    assert!(matches!(reply, WorkerMessage::LeaseRenewResponse(r) if r.accepted));
}

fn send_session_sentinel(stream: &mut TcpStream, corr: u64) {
    write_worker_frame(
        stream,
        &WorkerMessage::CancelResponse(rvisor_protocol::CancelResponse {
            request_id: [0u8; 16],
            attempt: Attempt(0),
            status: rvisor_protocol::CancelStatus::Cancelled,
        }),
        corr,
    )
    .unwrap();
}

#[test]
fn stale_telemetry_queued_before_draining_renewal_does_not_clear_draining() {
    let (diagnostics, _lines) = Diagnostics::channel();
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut shared = test_shared(
        SchedulerState::new(0, LeaderTerm(1), diagnostics),
        LogHandle::embedded_log(log.clone()),
    );

    let (hit_tx, hit_rx) = mpsc::channel::<u64>();
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let release_hook = Arc::clone(&release);
    shared.before_session_decode = Some(Box::new(move |corr| {
        let _ = hit_tx.send(corr);
        if corr == 100 {
            let (lock, cv) = &*release_hook;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = cv.wait(open).unwrap();
            }
        }
    }));
    let shared = Arc::new(shared);

    with_join(&shared, "drain-order-worker", |peer, join| {
        // 1. Send non-draining telemetry (corr=100) and wait for the session thread to pause
        //    right before decoding it.
        send_telemetry(peer, &join, 100, false);
        assert_eq!(hit_rx.recv_timeout(LIMIT).unwrap(), 100);

        // 2. Send an authoritative draining renewal (corr=101); the reader thread handles it
        //    immediately ahead of the paused session thread.
        renew_with_draining(peer, &join, 101, true);

        // 3. Release the paused session thread and send a sentinel frame (corr=102) so we know
        //    deterministically that corr=100 has finished applying.
        {
            let (lock, cv) = &*release;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        send_session_sentinel(peer, 102);
        assert_eq!(hit_rx.recv_timeout(LIMIT).unwrap(), 102);

        // 4. The stale non-draining telemetry must NOT have cleared draining in workers,
        //    worker_table, or the shard log summary.
        {
            let state = shared.lock_state();
            assert!(
                state.workers.get(&join.worker_id).unwrap().draining,
                "stale telemetry queued before a draining renewal must not clear worker.draining"
            );
            assert!(
                state
                    .worker_table
                    .row_by_id(join.worker_id)
                    .unwrap()
                    .is_draining(),
                "stale telemetry must not clear worker_table draining"
            );
        }
        let log_worker = log
            .list_workers()
            .into_iter()
            .find(|w| w.worker_id == join.worker_id)
            .expect("worker registered in log");
        assert!(
            log_worker.draining,
            "stale telemetry must not publish draining=false to the log"
        );
    });
}

#[test]
fn stale_draining_telemetry_before_undraining_renewal_does_not_redrain_and_newer_telemetry_applies()
{
    let (diagnostics, _lines) = Diagnostics::channel();
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut shared = test_shared(
        SchedulerState::new(0, LeaderTerm(1), diagnostics),
        LogHandle::embedded_log(log.clone()),
    );

    let (hit_tx, hit_rx) = mpsc::channel::<u64>();
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let release_hook = Arc::clone(&release);
    shared.before_session_decode = Some(Box::new(move |corr| {
        let _ = hit_tx.send(corr);
        if corr == 200 {
            let (lock, cv) = &*release_hook;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = cv.wait(open).unwrap();
            }
        }
    }));
    let shared = Arc::new(shared);

    with_join(&shared, "undrain-order-worker", |peer, join| {
        // Start draining via renewal.
        renew_with_draining(peer, &join, 199, true);

        // 1. Send draining=true telemetry (corr=200) and pause session before decoding it.
        send_telemetry(peer, &join, 200, true);
        assert_eq!(hit_rx.recv_timeout(LIMIT).unwrap(), 200);

        // 2. Send authoritative draining=false renewal (corr=201).
        renew_with_draining(peer, &join, 201, false);

        // 3. Release session and synchronize via sentinel (corr=202).
        {
            let (lock, cv) = &*release;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        send_session_sentinel(peer, 202);
        assert_eq!(hit_rx.recv_timeout(LIMIT).unwrap(), 202);

        {
            let state = shared.lock_state();
            assert!(
                !state.workers.get(&join.worker_id).unwrap().draining,
                "stale draining telemetry queued before an undraining renewal must not re-drain"
            );
            assert!(
                !state
                    .worker_table
                    .row_by_id(join.worker_id)
                    .unwrap()
                    .is_draining(),
                "worker_table must remain not draining after stale draining telemetry"
            );
        }

        // 4. A newer telemetry sent AFTER the renewal (corr=203) does update draining normally.
        send_telemetry(peer, &join, 203, true);
        send_session_sentinel(peer, 204);
        assert_eq!(hit_rx.recv_timeout(LIMIT).unwrap(), 203);
        assert_eq!(hit_rx.recv_timeout(LIMIT).unwrap(), 204);
        {
            let state = shared.lock_state();
            assert!(
                state.workers.get(&join.worker_id).unwrap().draining,
                "newer telemetry arriving after the renewal must apply draining=true"
            );
            assert!(
                state
                    .worker_table
                    .row_by_id(join.worker_id)
                    .unwrap()
                    .is_draining()
            );
        }
    });
}
