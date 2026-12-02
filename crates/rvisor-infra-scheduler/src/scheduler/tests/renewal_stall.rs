#![forbid(unsafe_code)]

use super::*;
use crate::diagnostics::CAPACITY;
use crate::wire::{read_worker_frame_after_magic, write_worker_frame};
use rvisor_protocol::{JoinRequest, PROTOCOL_VERSION, TerminateStatus};
use std::sync::Weak;

const LIMIT: Duration = Duration::from_secs(5);

fn fixture(
    check_lock: bool,
) -> (
    Arc<SchedulerShared>,
    mpsc::Receiver<Option<String>>,
    mpsc::Receiver<Instant>,
) {
    let (diagnostics, lines) = Diagnostics::channel();
    let (started, waits) = mpsc::channel();
    let shared = Arc::new_cyclic(|weak: &Weak<SchedulerShared>| {
        let mut shared = test_shared(
            SchedulerState::new(0, LeaderTerm(1)),
            LogHandle::embedded_log(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)))),
        );
        shared.diagnostics = diagnostics;
        shared.stall_started = Some(started);
        let weak = weak.clone();
        if check_lock {
            shared.diagnostics.before_send = Some(Arc::new(move || {
                assert!(
                    weak.upgrade().unwrap().state.try_lock().is_ok(),
                    "state held at diagnostic send"
                );
            }));
        }
        shared
    });
    (shared, lines, waits)
}

fn read(stream: &mut TcpStream) -> (u64, WorkerMessage) {
    let mut magic = [0; 4];
    stream.read_exact(&mut magic).expect("worker reply");
    let (header, msg) = read_worker_frame_after_magic(stream, magic).unwrap();
    (header.correlation_id, msg)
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
    let (corr, reply) = read(stream);
    assert_eq!(corr, 9);
    assert!(matches!(reply, WorkerMessage::LeaseRenewResponse(r) if r.accepted));
}

fn with_worker(shared: &Arc<SchedulerShared>, test: impl FnOnce(&mut TcpStream, JoinResponse)) {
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
        let (_, WorkerMessage::JoinResponse(join)) = read(&mut peer) else {
            panic!("expected join reply")
        };
        renew(&mut peer, &join);
        accepted(&mut peer);
        test(&mut peer, join);
        shared.stop.store(true, Ordering::Release);
    });
}

// The producer timestamps its blocking operation before notifying us. Hold the
// resource through the production threshold, even if the notification arrived late.
fn hold_through_threshold(starts: &mpsc::Receiver<Instant>) {
    let start = starts.recv_timeout(LIMIT).expect("operation started");
    thread::sleep((start + SLOW_RENEWAL_PATH).saturating_duration_since(Instant::now()));
}

fn duration_field(text: &str) {
    let seconds: f64 = text.strip_suffix('s').unwrap().parse().unwrap();
    assert!(seconds >= 1.0, "{text}");
}

#[test]
fn contended_renewal() {
    let (shared, lines, starts) = fixture(true);
    with_worker(&shared, |peer, join| {
        starts.recv_timeout(LIMIT).unwrap(); // Initial renewal.
        let holder_line = line!() + 1;
        let state = shared.lock_state();
        renew(peer, &join);
        hold_through_threshold(&starts);
        drop(state);
        accepted(peer);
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
    let (shared, lines, starts) = fixture(true);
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
        assert!(scheduler.state.try_lock().is_ok());
        assert_eq!(scheduler.diagnostics.dropped.load(Ordering::Relaxed), 1);
    });
    shared.diagnostics.stop();
    writer.join().unwrap();
}

#[test]
fn session_backlog() {
    let (shared, lines, starts) = fixture(false);
    with_worker(&shared, |peer, join| {
        starts.recv_timeout(LIMIT).unwrap();
        let mut state = shared.lock_state();
        let first = ReplySlot::new();
        state
            .pending_terminates
            .insert((join.worker_id, join.lease_term, 1), first.clone());
        let overflow = SESSION_BACKLOG_FRAMES as u64 + 2;
        let slot = ReplySlot::new();
        state
            .pending_terminates
            .insert((join.worker_id, join.lease_term, overflow), slot.clone());
        let response = TerminateResponse {
            job_id: JobId::ZERO,
            status: TerminateStatus::Delivered,
        };
        drop(state);
        // The session clones the first waiter, then blocks delivering its reply.
        let pin = first.state.lock().unwrap();
        write_worker_frame(peer, &WorkerMessage::TerminateResponse(response), 1).unwrap();
        let deadline = Instant::now() + LIMIT;
        while Arc::strong_count(&first) != 3 {
            assert!(
                Instant::now() < deadline,
                "session did not reach first waiter"
            );
            thread::yield_now();
        }
        for corr in 2..=overflow {
            write_worker_frame(peer, &WorkerMessage::TerminateResponse(response), corr).unwrap();
        }
        renew(peer, &join);
        hold_through_threshold(&starts);
        drop(pin);
        assert_eq!(
            slot.wait_until(Instant::now() + LIMIT, &shared.stop),
            Some(response),
            "overflow frame missing"
        );
        accepted(peer);
        let line = lines.recv_timeout(LIMIT).unwrap().unwrap();
        let prefix = format!(
            "rvisor-infra-scheduler: worker {}: handing a frame to its full session backlog of 4096 frames took ",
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
fn placement_pass() {
    let (shared, lines, _) = fixture(true);
    let (_resume, pause) = mpsc::channel();
    shared.lock_state().pause_dispatches = Some(pause);
    let placer = thread::spawn({
        let shared = shared.clone();
        move || run_placement_loop(shared)
    });
    let line = lines.recv_timeout(LIMIT);
    stop_shared(&shared);
    placer.join().unwrap();
    let line = line.unwrap().unwrap();
    let held = line
        .strip_prefix("rvisor-infra-scheduler: a placement pass held the scheduler's state for ")
        .unwrap()
        .strip_suffix(" (0 dispatches, 0 jobs pending)")
        .unwrap();
    duration_field(held);
}
