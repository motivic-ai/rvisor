use std::fs;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    ExitReason, JobId, JoinResponse, LeaderTerm, LeaseRenewResponse, LeaseTerm, PROTOCOL_VERSION,
    PlacementEpoch, ReadyOutcome, SpawnBatch, TerminateRequest, TerminateStatus, WorkerMessage,
};

use crate::harness::{
    TempDir, accept_with_timeout, assert_fenced_spawn_refused_or_closed, make_item,
    read_frame_before, read_frame_raw, spawn_worker_with_args, wait_for_file, wait_for_pid_exit,
    write_m5_warden_launcher, write_msg_ver,
};

#[test]
fn monotonic_lease_renewal_extends_warden_fence_and_survives_past_initial_lease() {
    lease_renewal_case(false);
}

#[test]
fn spawn_admitted_before_a_lease_renewal_starts_under_the_renewed_lease() {
    lease_renewal_case(true);
}

/// `slow_start`: the warden binds its socket only once the fence of the lease the spawn was
/// admitted under has passed, after a renewal was accepted. Otherwise the initial lease is kept
/// alive at its own length until the warden is `Ready` and only then renewed for long, so the
/// long renewal has to reach a live warden as `RenewLease`.
fn lease_renewal_case(slow_start: bool) {
    const LEASE_MS: u64 = 10_000;
    const MARGIN_MS: u64 = 2_000;
    let fenced_window = Duration::from_millis(LEASE_MS - MARGIN_MS);
    let tmp = TempDir::new("rvisor-m5-lease-renew");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let mode = if slow_start { "slow_bind" } else { "standard" };
    let warden_bin = write_m5_warden_launcher(&tmp.0, mode);

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
    let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));

    let (hdr, msg) = read_frame_raw(&mut conn).unwrap();
    assert!(matches!(msg, WorkerMessage::JoinRequest(_)));
    let join_time = Instant::now();
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 303,
            lease_term: LeaseTerm(1),
            lease_duration_ms: LEASE_MS,
            fence_margin_ms: MARGIN_MS,
            tunnel_key: [0x33; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr.correlation_id,
    );

    // Spawn a live warden backed by real `WardenControlServer`.
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_item(0x31, 1, 1, 100, 32)],
        }),
        100,
    );
    let renew = |conn: &mut TcpStream, corr: u64, term: u64, duration_ms: u64, margin_ms: u64| {
        write_msg_ver(
            conn,
            PROTOCOL_VERSION,
            &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                worker_id: 303,
                lease_term: LeaseTerm(term),
                lease_duration_ms: duration_ms,
                fence_margin_ms: margin_ms,
                accepted: true,
            }),
            corr,
        );
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut got_ready = false;
    let mut renewed_at: Option<Instant> = None;
    while !got_ready || renewed_at.is_none() {
        let (rhdr, msg) = read_frame_before(&mut conn, deadline);
        match msg {
            WorkerMessage::SpawnReadyEvent(ev) => {
                assert!(
                    matches!(ev.outcome, ReadyOutcome::Ready { .. }),
                    "{:?} after {:?}",
                    ev.outcome,
                    join_time.elapsed()
                );
                got_ready = true;
            }
            WorkerMessage::LeaseRenewRequest(req) if renewed_at.is_none() => {
                assert_eq!(req.worker_id, 303);
                assert_eq!(req.current_lease_term, LeaseTerm(1));
                if !got_ready && !slow_start {
                    renew(&mut conn, rhdr.correlation_id, 1, LEASE_MS, MARGIN_MS);
                    continue;
                }
                renew(&mut conn, rhdr.correlation_id, 2, 30_000, 5_000);
                renewed_at = Some(Instant::now());
                if slow_start {
                    let past_admitted_fence =
                        join_time + fenced_window + Duration::from_millis(200);
                    thread::sleep(past_admitted_fence.saturating_duration_since(Instant::now()));
                    fs::write(blob_dir.join("bind"), b"").unwrap();
                }
            }
            _ => {}
        }
    }
    let renewed_at = renewed_at.unwrap();

    let start_lease_ms: u64 = fs::read_to_string(blob_dir.join("start-lease-1-1.txt"))
        .expect("warden records the lease its start carried")
        .parse()
        .unwrap();
    if slow_start {
        assert!(
            start_lease_ms > fenced_window.as_millis() as u64,
            "a start sent after a renewal must carry the renewed lease, got {start_lease_ms} ms"
        );
    } else {
        assert!(
            start_lease_ms <= fenced_window.as_millis() as u64,
            "a start must never carry more than the fenced lease in force, got {start_lease_ms} ms"
        );
        // The live warden's real `LeaseFence` was extended via `RuntimeControlMessage::RenewLease`.
        assert!(
            wait_for_file(&blob_dir.join("renewed-1-1.txt"), Duration::from_secs(30)),
            "worker must forward RuntimeControlMessage::RenewLease to live warden on accepted LeaseRenewResponse"
        );
    }

    // Any fence the warden held before the long renewal ends within one fenced window of it:
    // outlive that, so only the long renewal can be keeping the warden alive.
    let past_old_fence = renewed_at + fenced_window + Duration::from_millis(100);
    thread::sleep(past_old_fence.saturating_duration_since(Instant::now()));

    // Terminate at the new LeaseTerm(2) and verify clean delivery + exit.
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(2),
            job_id: JobId::new(1, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 20_000,
        }),
        101,
    );
    let mut delivered = false;
    let mut exited = false;
    while !delivered || !exited {
        let (_, m) = read_frame_before(&mut conn, deadline);
        match m {
            WorkerMessage::TerminateResponse(r) => {
                assert_eq!(r.status, TerminateStatus::Delivered);
                delivered = true;
            }
            WorkerMessage::ExitReport(rep) => {
                assert_eq!(rep.lease_term, LeaseTerm(2));
                assert_eq!(rep.record.job_id, JobId::new(1, 1));
                assert_eq!(rep.record.reason, ExitReason::Exited);
                exited = true;
            }
            _ => {}
        }
    }

    drop(conn);
    worker.kill_and_reap();
}

#[test]
fn lease_renew_rejects_inbound_peers_wrong_worker_unknown_corr_and_anchors_per_retry() {
    let tmp = TempDir::new("rvisor-m5-lease-hardening");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    let addr_file = tmp.0.join("listen.addr");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "ignore_terminate");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let extra = vec![
        "--addr-file".into(),
        addr_file.to_string_lossy().into_owned(),
    ];
    let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &extra);
    let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr, _) = read_frame_raw(&mut conn).unwrap();

    // Initial lease: 1600ms total / 200ms margin => 1400ms fenced window.
    // Retry #1 fires at ~700ms, retry #2 at ~1050ms (retry_step = 350ms).
    let join_start = Instant::now();
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 801,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 1_600,
            fence_margin_ms: 200,
            tunnel_key: [0x81; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr.correlation_id,
    );

    // Spawn Job 1 (unresponsive to Terminate, so only worker self-fence kills it).
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_item(0x81, 1, 1, 100, 32)],
        }),
        700,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SpawnReadyEvent(ev) = m {
            assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
            break;
        }
    }
    let warden_pid: u32 = fs::read_to_string(blob_dir.join("job-1-1.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    // 1. Connect as an untrusted inbound `--listen` peer and send spoofed
    //    `LeaseRenewResponse { accepted: false }` AND `{ accepted: true, lease_duration_ms: u64::MAX }`.
    assert!(wait_for_file(&addr_file, Duration::from_secs(2)));
    let listen_addr: SocketAddr = fs::read_to_string(&addr_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    {
        let mut peer = TcpStream::connect(listen_addr).unwrap();
        peer.set_nodelay(true).unwrap();
        write_msg_ver(
            &mut peer,
            PROTOCOL_VERSION,
            &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                worker_id: 801,
                lease_term: LeaseTerm(1),
                lease_duration_ms: 0,
                fence_margin_ms: 0,
                accepted: false,
            }),
            1_000_000,
        );
        write_msg_ver(
            &mut peer,
            PROTOCOL_VERSION,
            &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                worker_id: 801,
                lease_term: LeaseTerm(99),
                lease_duration_ms: u64::MAX,
                fence_margin_ms: 0,
                accepted: true,
            }),
            1_000_001,
        );
    }

    // 2. Wait for retry #1 (`corr1`) and send wrong `worker_id` + unknown `correlation_id` on CP:
    //    ALL of these must be ignored without fencing or extending!
    let corr1 = loop {
        let (rhdr, m) = read_frame_raw(&mut conn).unwrap();
        if matches!(m, WorkerMessage::LeaseRenewRequest(_)) {
            break rhdr.correlation_id;
        }
    };
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
            worker_id: 999, // wrong worker_id with valid corr1
            lease_term: LeaseTerm(1),
            lease_duration_ms: 0,
            fence_margin_ms: 0,
            accepted: false,
        }),
        corr1,
    );
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
            worker_id: 801,
            lease_term: LeaseTerm(2),
            lease_duration_ms: 60_000,
            fence_margin_ms: 1_000,
            accepted: true,
        }),
        0xDEAD_BEEF, // unknown correlation_id
    );

    // 3. Wait for retry #2 (`corr2`, ~350ms after `corr1`) -> proves worker was NOT
    //    self-fenced by inbound peer / wrong worker_id AND was NOT extended by unknown corr / inbound peer!
    let corr2 = loop {
        let (rhdr, m) = read_frame_raw(&mut conn).unwrap();
        if matches!(m, WorkerMessage::LeaseRenewRequest(_)) && rhdr.correlation_id != corr1 {
            break rhdr.correlation_id;
        }
    };
    assert_ne!(corr1, corr2);
    assert!(
        !wait_for_pid_exit(warden_pid, Duration::from_millis(20)),
        "live warden must still be alive after spoofed inbound/wrong-worker/unknown-corr replies"
    );

    // 4. Sleep 60ms so `now - t1 >= 410ms` while `now - t2 ~ 60ms`, then reply to `corr1`
    //    with a 350ms fenced window (`550ms - 200ms`):
    //    - Anchoring to `corr1`'s `sent_at` (`t1`) immediately detects `remaining == 0` -> self-fence NOW!
    //    - Erroneously anchoring to `corr2` (`t2`) or `Instant::now()` would leave >= 290ms!
    thread::sleep(Duration::from_millis(60));
    let reply_sent = Instant::now();
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
            worker_id: 801,
            lease_term: LeaseTerm(2),
            lease_duration_ms: 550,
            fence_margin_ms: 200,
            accepted: true,
        }),
        corr1,
    );

    assert!(
        wait_for_pid_exit(warden_pid, Duration::from_millis(250)),
        "delayed reply to retry #1 must anchor to retry #1's sent_at and self-fence immediately"
    );
    assert!(
        reply_sent.elapsed() < Duration::from_millis(260)
            && join_start.elapsed() < Duration::from_millis(1_380),
        "self-fence must trigger immediately from retry #1 anchor rather than waiting for retry #2 or initial fence"
    );

    assert_fenced_spawn_refused_or_closed(
        &mut conn,
        SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(2),
            items: vec![make_item(0x82, 1, 2, 100, 32)],
        },
        701,
    );

    drop(conn);
    worker.kill_and_reap();
}
