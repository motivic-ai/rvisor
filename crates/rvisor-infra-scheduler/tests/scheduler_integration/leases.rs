use std::net::TcpStream;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::JobState;
use rvisor_infra_scheduler::{CancelPlacementOutcome, SchedulerConfig, SchedulerServer};
use rvisor_protocol::{
    ExitReason, HostArch, JobTier, LeaseRenewRequest, LeaseRenewResponse, LeaseTerm, ReadyOutcome,
    SpawnReadyEvent, WorkerMessage,
};

use crate::harness::{
    default_probe, join_worker, make_create, now_unix_ms, read_frame, read_frame_with_hdr,
    send_frame, wait_for_socket_eof, wait_for_worker_count,
};

/// A worker whose session drops ends its placements once that session's lease lapses, unless a
/// later session joined meanwhile, even if the later one has dropped too: that one's own lapse
/// sweeps them. Otherwise a crash-looping worker gets `Killed` written for wardens still alive.
#[test]
fn departure_sweep_waits_for_the_latest_session_of_a_flapping_worker() {
    let mut config = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    config.lease_duration_ms = 2_000;
    config.fence_margin_ms = 500;
    let sched = SchedulerServer::start(config).expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut first, _) = join_worker(
        sched.local_addr(),
        "flapping-host",
        default_probe(HostArch::Arm64, false),
    );
    let first_joined = Instant::now();
    let now = now_unix_ms();
    let job_id = shared_log
        .append_create(
            None,
            make_create([0xD7; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create")
        .job_id;
    let item = match read_frame(&mut first) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    send_frame(
        &mut first,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: item.request_id,
            job_id,
            attempt: item.attempt,
            epoch: item.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///nonexistent/ready.sock".into(),
            },
        }),
        2,
    );
    let ready = shared_log.wait_ready(job_id, 5_000);
    assert!(ready.ready, "{ready:?}");

    drop(first);
    wait_for_worker_count(&sched, 0, Duration::from_secs(1));
    thread::sleep(
        (first_joined + Duration::from_millis(1_000)).saturating_duration_since(Instant::now()),
    );
    let (second, _) = join_worker(
        sched.local_addr(),
        "flapping-host",
        default_probe(HostArch::Arm64, false),
    );
    let second_joined = Instant::now();
    drop(second);
    wait_for_worker_count(&sched, 0, Duration::from_secs(1));

    let past_first_lease = first_joined + Duration::from_millis(2_300);
    thread::sleep(past_first_lease.saturating_duration_since(Instant::now()));
    let q = shared_log.query_job(job_id);
    assert!(
        Instant::now() + Duration::from_millis(200) < second_joined + Duration::from_millis(2_000),
        "the host stalled past the second lease; nothing was tested"
    );
    assert_ne!(
        q.state,
        JobState::Exited,
        "the first session's lapse must not end a placement a later session holds"
    );

    let deadline = second_joined + Duration::from_secs(10);
    loop {
        let q = shared_log.query_job(job_id);
        if q.state == JobState::Exited {
            let exit = q.exit.expect("exit record");
            assert_eq!(exit.reason, ExitReason::Killed);
            assert_eq!(q.exit_count, 1);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the latest session's lapse never ended it: {q:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn renew(
    stream: &mut TcpStream,
    worker_id: u64,
    lease_term: LeaseTerm,
    corr: u64,
) -> LeaseRenewResponse {
    send_frame(
        stream,
        &WorkerMessage::LeaseRenewRequest(LeaseRenewRequest {
            worker_id,
            current_lease_term: lease_term,
            draining: false,
            drain_until_ms: 0,
        }),
        corr,
    );
    loop {
        if let (hdr, WorkerMessage::LeaseRenewResponse(resp)) = read_frame_with_hdr(stream)
            && hdr.correlation_id == corr
        {
            return resp;
        }
    }
}

#[test]
fn lease_renewal_keeps_a_session_live_and_refuses_stale_foreign_or_lapsed_terms() {
    const LEASE_MS: u64 = 600;
    let mut cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    cfg.lease_duration_ms = LEASE_MS;
    cfg.fence_margin_ms = 150;
    let sched = SchedulerServer::start(cfg).expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();
    let probe = default_probe(HostArch::Arm64, false);
    let (mut w, join) = join_worker(sched.local_addr(), "renew-a", probe.clone());
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));
    let (wid, term) = (join.worker_id, join.lease_term);

    assert_eq!(
        renew(&mut w, wid, term, 100),
        LeaseRenewResponse {
            worker_id: wid,
            lease_term: term,
            lease_duration_ms: LEASE_MS,
            fence_margin_ms: 150,
            accepted: true,
        }
    );
    assert!(!renew(&mut w, wid, LeaseTerm(term.0 + 1), 101).accepted);
    assert!(!renew(&mut w, wid + 1000, term, 102).accepted);

    let mut corr = 200;
    let mut keep_renewing = |w: &mut TcpStream, periods: u64| {
        let until = Instant::now() + Duration::from_millis(periods * LEASE_MS);
        while Instant::now() < until {
            corr += 1;
            assert!(renew(w, wid, term, corr).accepted, "live session refused");
            thread::sleep(Duration::from_millis(LEASE_MS / 4));
        }
    };
    keep_renewing(&mut w, 3);

    let now = now_unix_ms();
    let job = shared_log
        .append_create(
            None,
            make_create([0xE1; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create after three lease periods")
        .job_id;
    match read_frame(&mut w) {
        WorkerMessage::SpawnBatch(b) => assert_eq!(b.items[0].job_id, job),
        other => panic!("a renewed worker must still be placed on, got {other:?}"),
    }

    keep_renewing(&mut w, 2);
    assert_eq!(
        sched
            .cancel_placement(job, Duration::from_millis(100))
            .unwrap(),
        CancelPlacementOutcome::TimedOutLeaseLive,
        "a placement on a renewed session must not be freed on its placement-time lease"
    );

    // Once the worker stops renewing and leaves the socket open, the scheduler closes the
    // lapsed session and its departure sweep ends the unready placement (`Failed`).
    wait_for_socket_eof(&mut w, Duration::from_secs(3));
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let q = shared_log.query_job(job);
        if q.state == JobState::Exited {
            assert_eq!(q.exit.expect("exit record").reason, ExitReason::Failed);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "job never exited after w lease lapse: {q:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(sched.worker_count(), 0);

    let (mut w2, join2) = join_worker(sched.local_addr(), "renew-a", probe);
    assert_eq!(join2.worker_id, wid);
    assert!(join2.lease_term > term);
    assert!(
        !renew(&mut w2, wid, term, 1000).accepted,
        "old term is void"
    );
    assert!(renew(&mut w2, wid, join2.lease_term, 1001).accepted);
}

/// A session that renewed its lease and then dropped keeps its placements until the renewed lease
/// lapses, not the one it joined with, and then they end: the sweep is armed at the last renewal.

#[test]
fn departure_sweep_waits_for_the_renewed_lease_of_a_dropped_session() {
    const LEASE_MS: u64 = 1_000;
    let mut cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    cfg.lease_duration_ms = LEASE_MS;
    cfg.fence_margin_ms = 250;
    let sched = SchedulerServer::start(cfg).expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();
    let (mut w, join) = join_worker(
        sched.local_addr(),
        "renew-then-drop",
        default_probe(HostArch::Arm64, false),
    );
    let joined = Instant::now();
    let (wid, term) = (join.worker_id, join.lease_term);

    let now = now_unix_ms();
    let job_id = shared_log
        .append_create(
            None,
            make_create([0xE2; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create")
        .job_id;
    let item = match read_frame(&mut w) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    send_frame(
        &mut w,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: item.request_id,
            job_id,
            attempt: item.attempt,
            epoch: item.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///nonexistent/ready.sock".into(),
            },
        }),
        2,
    );
    let ready = shared_log.wait_ready(job_id, 5_000);
    assert!(ready.ready, "{ready:?}");

    // Renew past the lease the session joined with, then drop the connection.
    let mut corr = 100;
    let mut last_renewal_sent = Instant::now();
    while Instant::now() < joined + Duration::from_millis(LEASE_MS + LEASE_MS / 2) {
        corr += 1;
        last_renewal_sent = Instant::now();
        assert!(
            renew(&mut w, wid, term, corr).accepted,
            "live session refused"
        );
        thread::sleep(Duration::from_millis(LEASE_MS / 4));
    }
    drop(w);
    wait_for_worker_count(&sched, 0, Duration::from_secs(1));

    // The scheduler counted the renewed lease from no earlier than the request was sent.
    let renewed_lapse = last_renewal_sent + Duration::from_millis(LEASE_MS);
    while Instant::now() + Duration::from_millis(100) < renewed_lapse {
        assert_ne!(
            shared_log.query_job(job_id).state,
            JobState::Exited,
            "a placement must outlive the dropped session's renewed lease"
        );
        thread::sleep(Duration::from_millis(20));
    }

    let deadline = renewed_lapse + Duration::from_secs(10);
    loop {
        let q = shared_log.query_job(job_id);
        if q.state == JobState::Exited {
            let exit = q.exit.expect("exit record");
            assert_eq!(exit.reason, ExitReason::Killed);
            assert_eq!(q.exit_count, 1);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the renewed lease's lapse never ended it: {q:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn lapsed_connected_session_is_closed_and_placements_reach_terminal_state() {
    const LEASE_MS: u64 = 350;
    let mut cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    cfg.lease_duration_ms = LEASE_MS;
    cfg.fence_margin_ms = 80;
    let sched = SchedulerServer::start(cfg).expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut w, join) = join_worker(
        sched.local_addr(),
        "lapsed-open-socket",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(2));
    assert!(renew(&mut w, join.worker_id, join.lease_term, 10).accepted);
    let last_renew = Instant::now();

    let now = now_unix_ms();
    let job_ready = shared_log
        .append_create(
            None,
            make_create([0xF1; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create ready job")
        .job_id;
    let item_ready = match read_frame(&mut w) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected SpawnBatch for job_ready, got {other:?}"),
    };
    send_frame(
        &mut w,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: item_ready.request_id,
            job_id: job_ready,
            attempt: item_ready.attempt,
            epoch: item_ready.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///nonexistent/lapsed-ready.sock".into(),
            },
        }),
        11,
    );
    assert!(shared_log.wait_ready(job_ready, 2_000).ready);

    let job_unready = shared_log
        .append_create(
            None,
            make_create([0xF2; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create unready job")
        .job_id;
    let _item_unready = match read_frame(&mut w) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected SpawnBatch for job_unready, got {other:?}"),
    };

    // Keep the TCP socket open without renewing. The scheduler must close the connection
    // and end both placements promptly once the lease lapses.
    wait_for_socket_eof(&mut w, Duration::from_secs(3));

    let deadline = last_renew + Duration::from_millis(LEASE_MS + 1_500);
    loop {
        let qr = shared_log.query_job(job_ready);
        let qu = shared_log.query_job(job_unready);
        if qr.state == JobState::Exited && qu.state == JobState::Exited {
            assert_eq!(qr.exit.expect("ready exit").reason, ExitReason::Killed);
            assert_eq!(qu.exit.expect("unready exit").reason, ExitReason::Failed);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "placements did not reach Exited in time: ready={qr:?} unready={qu:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(sched.worker_count(), 0);
    // Terminating an already-exited job has no live placement to dial.
    assert_eq!(
        sched
            .terminate_job(job_ready, 1_000, Duration::from_millis(200))
            .expect("terminate exited job"),
        None
    );
}

#[test]
fn late_renewal_accepted_before_lapse_keeps_session_open() {
    const LEASE_MS: u64 = 450;
    let mut cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    cfg.lease_duration_ms = LEASE_MS;
    cfg.fence_margin_ms = 100;
    let sched = SchedulerServer::start(cfg).expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut w, join) = join_worker(
        sched.local_addr(),
        "late-renew-worker",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(2));

    let now = now_unix_ms();
    let job_id = shared_log
        .append_create(
            None,
            make_create([0xF3; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create job")
        .job_id;
    let _ = match read_frame(&mut w) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected SpawnBatch, got {other:?}"),
    };

    // Wait ~70% of the initial lease (late renewal, still before expiry) and renew.
    thread::sleep(Duration::from_millis((LEASE_MS * 7) / 10));
    assert!(
        renew(&mut w, join.worker_id, join.lease_term, 50).accepted,
        "late renewal before deadline must be accepted"
    );

    // Continue renewing across two more full lease periods; the session must stay open and live.
    for step in 0..6u64 {
        thread::sleep(Duration::from_millis(LEASE_MS / 3));
        assert!(
            renew(&mut w, join.worker_id, join.lease_term, 51 + step).accepted,
            "subsequent renewal {step} after late renewal must stay open and accepted"
        );
    }
    assert_eq!(sched.worker_count(), 1);
    assert_eq!(shared_log.query_job(job_id).state, JobState::Placed);
}
