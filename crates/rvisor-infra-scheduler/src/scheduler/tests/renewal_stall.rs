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

/// How many reports fill a session backlog.
fn full_backlog(shared: &SchedulerShared) -> u64 {
    let frame = WorkerMessage::TerminateResponse(RESPONSE)
        .encode_frame_with_version(rvisor_protocol::DEFAULT_FRAME_VERSION, 0)
        .unwrap();
    let payload = frame[FrameHeader::WIRE_LEN..].to_vec();
    (shared.session_backlog_bytes / queued_bytes(&payload)) as u64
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
        let watermark = rvisor_protocol::ShardWatermark {
            shard_id: 0,
            last_applied_sequence: 0,
        };
        let telemetry = WorkerMessage::TelemetryBatch(rvisor_protocol::TelemetryBatch {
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
            watermarks: vec![watermark; 6_000],
        })
        .encode_frame_with_version(rvisor_protocol::DEFAULT_FRAME_VERSION, 2)
        .unwrap();
        // Each is read into 64 KiB; the 16 MiB of a backlog hold 255 of them.
        assert!((60_000..65_536).contains(&telemetry.len()));
        for _ in 0..264 {
            peer.write_all(&telemetry).unwrap();
        }
        starts.recv_timeout(LIMIT).expect("reader blocked");
        drop(pin);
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
