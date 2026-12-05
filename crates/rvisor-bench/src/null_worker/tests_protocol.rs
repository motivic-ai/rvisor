use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    AdmitDecision, Attempt, CancelRequest, CancelStatus, DrainRequest, DrainResponse, JobId,
    JoinResponse, LeaderTerm, LeaseRenewRequest, LeaseRenewResponse, LeaseTerm, PlacementEpoch,
    ReadyOutcome, RefusalReason, SpawnBatch, TerminateRequest, TerminateStatus, WorkerMessage,
};

use super::runner::{flush_outbound, log_line, write_frame};
use super::tests::{hdr, make_state, sample_item};
use super::*;

#[test]
fn fences_stale_lease_and_leader_terms_without_polluting_high_water_mark() {
    let mut st = make_state(NullWorkerConfig::default());
    let now = Instant::now();
    let mut out = Vec::new();

    // Stale LeaseTerm with huge LeaderTerm must be refused with StaleLeaseTerm
    // and MUST NOT advance highest_leader_term.
    st.handle_message(
        hdr(1),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(99),
            lease_term: LeaseTerm(2),
            items: vec![sample_item(1, 1, 1, 500, 128)],
        }),
        now,
        &mut out,
    );
    assert_eq!(out.len(), 1);
    assert!(matches!(
        out[0].message,
        WorkerMessage::SpawnAdmitReply(r)
            if r.decision == AdmitDecision::Refused(RefusalReason::StaleLeaseTerm)
    ));
    assert_eq!(st.highest_leader_term(), LeaderTerm(0));
    out.clear();

    // Valid LeaderTerm(5) advances high-water mark and admits.
    st.handle_message(
        hdr(2),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(5),
            lease_term: LeaseTerm(3),
            items: vec![sample_item(1, 1, 1, 500, 128)],
        }),
        now,
        &mut out,
    );
    assert_eq!(st.highest_leader_term(), LeaderTerm(5));
    assert!(matches!(
        out[0].message,
        WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
    ));
    assert!(matches!(out[1].message, WorkerMessage::SpawnReadyEvent(_)));
    out.clear();

    // Stale LeaderTerm(4) is refused with StaleLeaderTerm.
    st.handle_message(
        hdr(3),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(4),
            lease_term: LeaseTerm(3),
            items: vec![sample_item(2, 2, 1, 500, 128)],
        }),
        now,
        &mut out,
    );
    assert_eq!(out.len(), 1);
    assert!(matches!(
        out[0].message,
        WorkerMessage::SpawnAdmitReply(r)
            if r.decision == AdmitDecision::Refused(RefusalReason::StaleLeaderTerm)
    ));
}

#[test]
fn enforces_capacity_cpu_memory_and_idempotency() {
    let cfg = NullWorkerConfig {
        capacity: 2,
        cpu_millis: Some(1000),
        memory_mib: Some(256),
        ..NullWorkerConfig::default()
    };
    let mut st = make_state(cfg);
    let now = Instant::now();
    let mut out = Vec::new();

    // Admit item 1 (600m CPU, 128 MiB).
    st.handle_message(
        hdr(1),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![sample_item(1, 1, 1, 600, 128)],
        }),
        now,
        &mut out,
    );
    assert_eq!(st.active_count(), 1);
    out.clear();

    // Duplicate spawn of item 1 does NOT double-count capacity.
    st.handle_message(
        hdr(2),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![sample_item(1, 1, 1, 600, 128)],
        }),
        now,
        &mut out,
    );
    assert_eq!(st.active_count(), 1);
    assert!(matches!(
        out[0].message,
        WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
    ));
    out.clear();

    // Item 2 exceeds CPU budget (600 + 500 > 1000) -> NoCapacity.
    st.handle_message(
        hdr(3),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![sample_item(2, 2, 1, 500, 64)],
        }),
        now,
        &mut out,
    );
    assert!(matches!(
        out[0].message,
        WorkerMessage::SpawnAdmitReply(r)
            if r.decision == AdmitDecision::Refused(RefusalReason::NoCapacity)
    ));
    out.clear();

    // Item 3 exceeds memory budget (128 + 200 > 256) -> NoCapacity.
    st.handle_message(
        hdr(4),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![sample_item(3, 3, 1, 200, 200)],
        }),
        now,
        &mut out,
    );
    assert!(matches!(
        out[0].message,
        WorkerMessage::SpawnAdmitReply(r)
            if r.decision == AdmitDecision::Refused(RefusalReason::NoCapacity)
    ));
    out.clear();

    // Item 4 fits (400m CPU, 128 MiB) -> Admitted, now at capacity == 2.
    st.handle_message(
        hdr(5),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![sample_item(4, 4, 1, 400, 128)],
        }),
        now,
        &mut out,
    );
    assert_eq!(st.active_count(), 2);
    assert!(matches!(
        out[0].message,
        WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
    ));
    out.clear();

    // Item 5 with 0 resources still refused because active count == capacity (2).
    st.handle_message(
        hdr(6),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![sample_item(5, 5, 1, 0, 0)],
        }),
        now,
        &mut out,
    );
    assert!(matches!(
        out[0].message,
        WorkerMessage::SpawnAdmitReply(r)
            if r.decision == AdmitDecision::Refused(RefusalReason::NoCapacity)
    ));
}

#[test]
fn tombstone_blocks_until_deadline_expiry() {
    let cfg = NullWorkerConfig {
        tombstone_ttl: Duration::from_millis(100),
        ..NullWorkerConfig::default()
    };
    let mut st = make_state(cfg);
    let t0 = Instant::now();
    let base_ms = 2_000_000_000_000u64;
    let mut out = Vec::new();

    // 1. Zero deadline_unix_ms falls back to monotonic tombstone_ttl.
    st.handle_message_at(
        hdr(1),
        WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            request_id: [9; 16],
            attempt: Attempt(1),
            deadline_unix_ms: 0,
        }),
        t0,
        base_ms,
        &mut out,
    );
    assert!(matches!(
        out[0].message,
        WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Cancelled
    ));
    out.clear();

    // Spawn before fallback TTL expiry -> Tombstoned.
    let mut zero_dl_item = sample_item(9, 10, 1, 100, 64);
    zero_dl_item.deadline_unix_ms = 0;
    st.handle_message_at(
        hdr(2),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![zero_dl_item.clone()],
        }),
        t0 + Duration::from_millis(50),
        base_ms + 50,
        &mut out,
    );
    assert!(matches!(
        out[0].message,
        WorkerMessage::SpawnAdmitReply(r)
            if r.decision == AdmitDecision::Refused(RefusalReason::Tombstoned)
    ));
    out.clear();

    // Duplicate zero-deadline cancel at t0 + 60ms extends monotonic expiry to t0 + 160ms.
    st.handle_message_at(
        hdr(3),
        WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            request_id: [9; 16],
            attempt: Attempt(1),
            deadline_unix_ms: 0,
        }),
        t0 + Duration::from_millis(60),
        base_ms + 60,
        &mut out,
    );
    assert!(matches!(
        out[0].message,
        WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Cancelled
    ));
    out.clear();

    // Still tombstoned at t0 + 120ms (< t0 + 160ms).
    st.handle_message_at(
        hdr(4),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![zero_dl_item.clone()],
        }),
        t0 + Duration::from_millis(120),
        base_ms + 120,
        &mut out,
    );
    assert!(matches!(
        out[0].message,
        WorkerMessage::SpawnAdmitReply(r)
            if r.decision == AdmitDecision::Refused(RefusalReason::Tombstoned)
    ));
    out.clear();

    // After t0 + 160ms expires -> Admitted (since item.deadline_unix_ms == 0).
    st.handle_message_at(
        hdr(5),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![zero_dl_item],
        }),
        t0 + Duration::from_millis(170),
        base_ms + 170,
        &mut out,
    );
    assert!(matches!(
        out[0].message,
        WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
    ));
    out.clear();

    // 2. Non-zero deadline_unix_ms honors wall-clock deadline (longer than tombstone_ttl).
    let cancel_deadline = base_ms + 5_000;
    st.handle_message_at(
        hdr(6),
        WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            request_id: [11; 16],
            attempt: Attempt(1),
            deadline_unix_ms: cancel_deadline,
        }),
        t0,
        base_ms,
        &mut out,
    );
    assert!(matches!(
        out[0].message,
        WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Cancelled
    ));
    out.clear();

    // Duplicate cancel with EARLIER deadline must preserve the later deadline.
    st.handle_message_at(
        hdr(7),
        WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            request_id: [11; 16],
            attempt: Attempt(1),
            deadline_unix_ms: base_ms + 1_000,
        }),
        t0,
        base_ms,
        &mut out,
    );
    out.clear();

    // Even after monotonic tombstone_ttl (100ms) and earlier deadline (1000ms) have passed,
    // the tombstone remains active until cancel_deadline (5000ms).
    let mut live_item = sample_item(11, 11, 1, 100, 64);
    live_item.deadline_unix_ms = base_ms + 10_000;
    st.handle_message_at(
        hdr(8),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![live_item],
        }),
        t0 + Duration::from_secs(2),
        base_ms + 2_000,
        &mut out,
    );
    assert!(matches!(
        out[0].message,
        WorkerMessage::SpawnAdmitReply(r)
            if r.decision == AdmitDecision::Refused(RefusalReason::Tombstoned)
    ));
    out.clear();

    // Delayed original spawn carrying the original expired deadline_unix_ms CANNOT bypass
    // an expired tombstone.
    let mut delayed_item = sample_item(11, 11, 1, 100, 64);
    delayed_item.deadline_unix_ms = cancel_deadline;
    st.handle_message_at(
        hdr(9),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![delayed_item],
        }),
        t0 + Duration::from_secs(6),
        cancel_deadline + 1,
        &mut out,
    );
    assert!(matches!(
        out[0].message,
        WorkerMessage::SpawnAdmitReply(r)
            if r.decision == AdmitDecision::Refused(RefusalReason::Tombstoned)
    ));
    out.clear();

    // Even without any prior cancel, a fresh spawn whose non-zero deadline_unix_ms <= now_ms
    // is refused as Tombstoned.
    let mut expired_fresh = sample_item(12, 12, 1, 100, 64);
    expired_fresh.deadline_unix_ms = cancel_deadline;
    st.handle_message_at(
        hdr(10),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![expired_fresh],
        }),
        t0 + Duration::from_secs(6),
        cancel_deadline,
        &mut out,
    );
    assert!(matches!(
        out[0].message,
        WorkerMessage::SpawnAdmitReply(r)
            if r.decision == AdmitDecision::Refused(RefusalReason::Tombstoned)
    ));
}

#[test]
fn negotiated_protocol_version_validated_on_join_and_used_for_outbound_frames() {
    // 1. State construction rejects unsupported negotiated_protocol_version.
    let bad_join = JoinResponse {
        negotiated_protocol_version: rvisor_protocol::PROTOCOL_VERSION + 1,
        worker_id: 1,
        lease_term: LeaseTerm(1),
        lease_duration_ms: 30_000,
        fence_margin_ms: 5_000,
        tunnel_key: [0; 32],
        telemetry_interval_ms: 500,
    };
    let err = NullWorkerState::new(
        NullWorkerConfig::default(),
        "127.0.0.1:9000".to_owned(),
        &bad_join,
    )
    .unwrap_err();
    assert!(
        err.contains("unsupported protocol version"),
        "unexpected error: {err}"
    );

    // 2. run_null_worker fails join when control plane replies with unsupported version (0 or 99).
    for bad_ver in [0u16, 99u16] {
        let cp = TcpListener::bind("127.0.0.1:0").unwrap();
        let cp_addr = cp.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut conn, _) = cp.accept().unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let (hdr, msg) = read_frame_or_eof(&mut conn).unwrap().unwrap();
            assert!(matches!(msg, WorkerMessage::JoinRequest(_)));
            let resp = WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: bad_ver,
                worker_id: 1,
                lease_term: LeaseTerm(1),
                lease_duration_ms: 30_000,
                fence_margin_ms: 5_000,
                tunnel_key: [0; 32],
                telemetry_interval_ms: 500,
            });
            write_frame(&mut conn, hdr.correlation_id, &resp).unwrap();
        });

        let res = run_null_worker(NullWorkerConfig {
            control_plane: cp_addr.to_string(),
            ..NullWorkerConfig::default()
        });
        server.join().unwrap();
        let err = res.expect_err("expected join to fail on unsupported version");
        assert!(
            err.contains("unsupported protocol version"),
            "unexpected join error for version {bad_ver}: {err}"
        );
    }

    // 3. Valid negotiated version succeeds and is stamped on outbound frame headers.
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();
    let negotiated = rvisor_protocol::PROTOCOL_VERSION;
    let server = thread::spawn(move || {
        let (mut conn, _) = cp.accept().unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let (hdr, msg) = read_frame_or_eof(&mut conn).unwrap().unwrap();
        assert!(matches!(msg, WorkerMessage::JoinRequest(_)));
        let resp = WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: negotiated,
            worker_id: 7,
            lease_term: LeaseTerm(2),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0; 32],
            telemetry_interval_ms: 500,
        });
        write_frame(&mut conn, hdr.correlation_id, &resp).unwrap();

        let drain = WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(2),
            deadline_ms: 5_000,
        });
        write_frame(&mut conn, 42, &drain).unwrap();
        let (reply_hdr, reply_msg) = read_frame_or_eof(&mut conn).unwrap().unwrap();
        assert_eq!(reply_hdr.version, negotiated);
        assert_eq!(reply_hdr.correlation_id, 42);
        assert!(matches!(
            reply_msg,
            WorkerMessage::DrainResponse(r) if r.accepted
        ));
    });

    run_null_worker(NullWorkerConfig {
        control_plane: cp_addr.to_string(),
        ..NullWorkerConfig::default()
    })
    .expect("valid negotiated version should run cleanly");
    server.join().unwrap();

    // 4. flush_outbound encodes with the passed protocol_version (not hardcoded PROTOCOL_VERSION).
    let sink = TcpListener::bind("127.0.0.1:0").unwrap();
    let sink_addr = sink.local_addr().unwrap();
    let mut client = TcpStream::connect(sink_addr).unwrap();
    let (_peer, _) = sink.accept().unwrap();
    let mut out = vec![OutboundFrame {
        correlation_id: 1,
        message: WorkerMessage::DrainResponse(DrainResponse {
            worker_id: 1,
            active_jobs: 0,
            pending_exits: 0,
            accepted: true,
        }),
    }];
    let mut write_buf = Vec::new();
    let err = flush_outbound(&mut client, 99, &mut out, &mut write_buf)
        .expect_err("flush_outbound must reject unsupported version rather than hardcoding");
    assert_eq!(err.kind(), ErrorKind::InvalidData);
}

#[test]
fn tombstone_pruning_ratchets_threshold_without_quadratic_rescans() {
    let mut st = make_state(NullWorkerConfig::default());
    let t0 = Instant::now();
    let base_ms = 2_000_000_000_000u64;
    let mut out = Vec::new();

    // Insert 5,000 active tombstones (far above 1024). With a fixed >= 1024 threshold,
    // this would trigger ~3,977 full-map scans; with ratcheting it triggers only 3 scans
    // (at 1024, 2048, and 4096).
    for i in 0u32..5_000 {
        let mut req_id = [0u8; 16];
        req_id[0..4].copy_from_slice(&i.to_le_bytes());
        st.handle_message_at(
            hdr(u64::from(i) + 1),
            WorkerMessage::CancelRequest(CancelRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                request_id: req_id,
                attempt: Attempt(1),
                deadline_unix_ms: base_ms + 10_000,
            }),
            t0,
            base_ms,
            &mut out,
        );
        out.clear();
    }

    assert_eq!(st.tombstone_count(), 5_000);
    assert!(
        st.tombstone_prune_scans() <= 4,
        "expected O(log N) prune scans, got {}",
        st.tombstone_prune_scans()
    );

    // Once the first 5,000 tombstones expire and new cancels reach the ratcheted
    // threshold (8192), pruning reclaims the expired entries cleanly.
    let expired_ms = base_ms + 20_000;
    for i in 5_000u32..8_200 {
        let mut req_id = [0u8; 16];
        req_id[0..4].copy_from_slice(&i.to_le_bytes());
        st.handle_message_at(
            hdr(u64::from(i) + 1),
            WorkerMessage::CancelRequest(CancelRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                request_id: req_id,
                attempt: Attempt(1),
                deadline_unix_ms: expired_ms + 10_000,
            }),
            t0 + Duration::from_secs(20),
            expired_ms,
            &mut out,
        );
        out.clear();
    }
    assert_eq!(st.tombstone_count(), 3_200);
}

#[test]
fn terminate_on_exited_job_distinguishes_less_equal_and_greater_epoch() {
    let mut st = make_state(NullWorkerConfig::default());
    let now = Instant::now();
    let now_ms = 2_000_000_000_000u64;
    let mut out = Vec::new();

    // Spawn job at epoch 2.
    let mut item = sample_item(1, 42, 1, 100, 64);
    item.epoch = PlacementEpoch(2);
    st.handle_message_at(
        hdr(1),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![item],
        }),
        now,
        now_ms,
        &mut out,
    );
    out.clear();

    // Terminate at epoch 2 -> Delivered.
    st.handle_message_at(
        hdr(2),
        WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            job_id: JobId::new(0, 42),
            epoch: PlacementEpoch(2),
            grace_ms: 500,
        }),
        now,
        now_ms,
        &mut out,
    );
    assert!(matches!(
        out[0].message,
        WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered
    ));
    out.clear();

    // Terminate exited job with req.epoch < exited.epoch -> StaleTerm.
    st.handle_message_at(
        hdr(3),
        WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            job_id: JobId::new(0, 42),
            epoch: PlacementEpoch(1),
            grace_ms: 500,
        }),
        now,
        now_ms,
        &mut out,
    );
    assert!(matches!(
        out[0].message,
        WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::StaleTerm
    ));
    out.clear();

    // Terminate exited job with req.epoch == exited.epoch -> AlreadyExited.
    st.handle_message_at(
        hdr(4),
        WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            job_id: JobId::new(0, 42),
            epoch: PlacementEpoch(2),
            grace_ms: 500,
        }),
        now,
        now_ms,
        &mut out,
    );
    assert!(matches!(
        out[0].message,
        WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::AlreadyExited
    ));
    out.clear();

    // Terminate exited job with req.epoch > exited.epoch -> NotFound.
    st.handle_message_at(
        hdr(5),
        WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            job_id: JobId::new(0, 42),
            epoch: PlacementEpoch(3),
            grace_ms: 500,
        }),
        now,
        now_ms,
        &mut out,
    );
    assert!(matches!(
        out[0].message,
        WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::NotFound
    ));
}

#[test]
fn exit_report_retries_until_exit_ack_and_delayed_ready_is_non_blocking() {
    let cfg = NullWorkerConfig {
        startup_delay: Duration::from_millis(40),
        exit_retry_interval: Duration::from_millis(50),
        ..NullWorkerConfig::default()
    };
    let mut st = make_state(cfg);
    let t0 = Instant::now();
    let mut out = Vec::new();

    // Batch of 2 items -> both admit immediately without waiting for startup_delay.
    st.handle_message(
        hdr(1),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![sample_item(1, 1, 1, 100, 64), sample_item(2, 2, 1, 100, 64)],
        }),
        t0,
        &mut out,
    );
    assert_eq!(out.len(), 2);
    assert!(matches!(out[0].message, WorkerMessage::SpawnAdmitReply(_)));
    assert!(matches!(out[1].message, WorkerMessage::SpawnAdmitReply(_)));
    st.note_sent(&out);
    out.clear();

    // Terminate sandbox 1 BEFORE its startup delay expires -> Delivered + ExitReport,
    // and its delayed ready event is suppressed!
    st.handle_message(
        hdr(2),
        WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            job_id: JobId::new(0, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 500,
        }),
        t0 + Duration::from_millis(10),
        &mut out,
    );
    assert_eq!(out.len(), 2);
    assert!(matches!(
        out[0].message,
        WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered
    ));
    assert!(matches!(
        out[1].message,
        WorkerMessage::ExitReport(r) if r.record.job_id == JobId::new(0, 1)
    ));
    assert_eq!(st.pending_exits_count(), 1);
    st.note_sent(&out);
    out.clear();

    // At t0 + 45ms: only sandbox 2 emits SpawnReadyEvent (sandbox 1 already exited).
    st.poll_timers(t0 + Duration::from_millis(45), &mut out);
    assert_eq!(out.len(), 1);
    assert!(matches!(
        out[0].message,
        WorkerMessage::SpawnReadyEvent(ref r)
            if r.job_id == JobId::new(0, 2)
                && matches!(r.outcome, ReadyOutcome::Ready { .. })
    ));
    st.note_sent(&out);
    out.clear();

    // At t0 + 65ms: ExitReport for sandbox 1 is retried (10ms + 50ms = 60ms).
    st.poll_timers(t0 + Duration::from_millis(65), &mut out);
    assert_eq!(out.len(), 1);
    assert!(matches!(
        out[0].message,
        WorkerMessage::ExitReport(r) if r.record.job_id == JobId::new(0, 1)
    ));
    st.note_sent(&out);
    out.clear();

    // Send ExitAck -> outbox clears and no further retries fire.
    st.handle_message(
        hdr(3),
        WorkerMessage::ExitAck {
            job_id: JobId::new(0, 1),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
        },
        t0 + Duration::from_millis(70),
        &mut out,
    );
    assert_eq!(st.pending_exits_count(), 0);
    st.poll_timers(t0 + Duration::from_millis(500), &mut out);
    assert!(out.is_empty());

    st.poll_timers(
        st.lease_granted_at() + Duration::from_millis(12_500),
        &mut out,
    );
    st.note_sent(&out);
    let f = &st.frames;
    assert_eq!(
        st.sent_frames,
        f.renewals + f.admits + f.readies + f.exits_first + f.exits_resent + f.other
    );
    let mut stderr = Vec::new();
    log_line(&mut stderr, st.worker_id, Duration::from_millis(12_500), f);
    assert_eq!(stderr, b"null-worker 7: t_ms=12500 frames renewals=1 admits=2 readies=1 exits_first=1 exits_resent=1 other=1 exit_acks=1\n");
}

#[test]
fn a_drain_that_flushes_a_due_exit_counts_it_as_resent() {
    let mut st = make_state(NullWorkerConfig {
        exit_retry_interval: Duration::from_millis(50),
        ..NullWorkerConfig::default()
    });
    let t0 = Instant::now();
    let mut out = Vec::new();
    st.handle_message(
        hdr(1),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![sample_item(1, 1, 1, 100, 64)],
        }),
        t0,
        &mut out,
    );
    st.handle_message(
        hdr(2),
        WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            job_id: JobId::new(0, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 0,
        }),
        t0,
        &mut out,
    );
    st.handle_message(
        hdr(3),
        WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(3),
            deadline_ms: 0,
        }),
        t0 + Duration::from_millis(60),
        &mut out,
    );
    st.note_sent(&out);
    let exits = out
        .iter()
        .filter(|f| matches!(f.message, WorkerMessage::ExitReport(_)));
    assert_eq!(exits.count(), 2);
    assert_eq!((st.frames.exits_first, st.frames.exits_resent), (1, 1));
    assert_eq!(st.sent_frames, out.len() as u64);
}

#[test]
fn lease_renewal_emits_before_expiry_retries_and_updates_window() {
    let t0 = Instant::now();
    let join = JoinResponse {
        negotiated_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        worker_id: 7,
        lease_term: LeaseTerm(3),
        lease_duration_ms: 2_000,
        fence_margin_ms: 400,
        tunnel_key: [0; 32],
        telemetry_interval_ms: 500,
    };
    let mut st = NullWorkerState::new_at(
        NullWorkerConfig::default(),
        "127.0.0.1:9000".to_owned(),
        &join,
        t0,
    )
    .unwrap();
    let mut out = Vec::new();

    // Fenced window = 1600ms, renew_offset = 800ms, retry_step = 400ms.
    assert_eq!(
        st.next_timer_deadline(),
        Some(t0 + Duration::from_millis(800))
    );

    // Just before renew_offset -> no renewal yet.
    st.poll_timers(t0 + Duration::from_millis(799), &mut out);
    assert!(out.is_empty());
    assert!(!st.is_self_fenced());

    // At renew_offset (800ms) -> emits first LeaseRenewRequest.
    let t_renew1 = t0 + Duration::from_millis(800);
    st.poll_timers(t_renew1, &mut out);
    assert_eq!(out.len(), 1);
    let corr1 = out[0].correlation_id;
    assert_eq!(
        out[0].message,
        WorkerMessage::LeaseRenewRequest(LeaseRenewRequest {
            worker_id: 7,
            current_lease_term: LeaseTerm(3),
            draining: false,
            drain_until_ms: 0,
        })
    );
    out.clear();

    // Before retry_step (400ms) -> no duplicate renewal.
    assert_eq!(
        st.next_timer_deadline(),
        Some(t_renew1 + Duration::from_millis(400))
    );
    st.poll_timers(t_renew1 + Duration::from_millis(399), &mut out);
    assert!(out.is_empty());

    // At retry_step (1200ms) -> emits retry LeaseRenewRequest with new correlation_id.
    let t_renew2 = t_renew1 + Duration::from_millis(400);
    st.poll_timers(t_renew2, &mut out);
    assert_eq!(out.len(), 1);
    let corr2 = out[0].correlation_id;
    assert_ne!(corr2, corr1);
    assert!(matches!(
        out[0].message,
        WorkerMessage::LeaseRenewRequest(_)
    ));
    out.clear();

    // Unknown correlation_id is ignored.
    st.handle_message(
        hdr(999_999),
        WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
            worker_id: 7,
            lease_term: LeaseTerm(3),
            lease_duration_ms: 5_000,
            fence_margin_ms: 500,
            accepted: true,
        }),
        t_renew2 + Duration::from_millis(20),
        &mut out,
    );
    assert_eq!(st.lease_granted_at(), t0);
    assert_eq!(st.lease_duration_ms(), 2_000);

    // Accepted response matching corr2 anchors lease_granted_at to t_renew2 and updates window.
    st.handle_message(
        hdr(corr2),
        WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
            worker_id: 7,
            lease_term: LeaseTerm(3),
            lease_duration_ms: 3_000,
            fence_margin_ms: 500,
            accepted: true,
        }),
        t_renew2 + Duration::from_millis(50),
        &mut out,
    );
    assert!(!st.is_self_fenced());
    assert_eq!(st.lease_granted_at(), t_renew2);
    assert_eq!(st.lease_duration_ms(), 3_000);
    assert_eq!(st.fence_margin_ms(), 500);

    // Superseded late response for corr1 is ignored and does not regress lease_granted_at.
    st.handle_message(
        hdr(corr1),
        WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
            worker_id: 7,
            lease_term: LeaseTerm(3),
            lease_duration_ms: 2_000,
            fence_margin_ms: 400,
            accepted: true,
        }),
        t_renew2 + Duration::from_millis(60),
        &mut out,
    );
    assert_eq!(st.lease_granted_at(), t_renew2);
    assert_eq!(st.lease_duration_ms(), 3_000);

    // Drain the worker, then verify next renewal at t_renew2 + 1250ms carries draining=true.
    let t_drain = t_renew2 + Duration::from_millis(250);
    st.handle_message(
        hdr(50),
        WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(3),
            deadline_ms: 5_000,
        }),
        t_drain,
        &mut out,
    );
    assert!(matches!(
        out[0].message,
        WorkerMessage::DrainResponse(r) if r.accepted
    ));
    out.clear();

    let t_renew3 = t_renew2 + Duration::from_millis(1_250);
    st.poll_timers(t_renew3, &mut out);
    assert_eq!(out.len(), 1);
    let corr3 = out[0].correlation_id;
    assert_eq!(
        out[0].message,
        WorkerMessage::LeaseRenewRequest(LeaseRenewRequest {
            worker_id: 7,
            current_lease_term: LeaseTerm(3),
            draining: true,
            drain_until_ms: 4_000,
        })
    );
    out.clear();

    // Stale lease_term (< current) in an accepted response is ignored without mutating grant.
    st.handle_message(
        hdr(corr3),
        WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
            worker_id: 7,
            lease_term: LeaseTerm(2),
            lease_duration_ms: 10_000,
            fence_margin_ms: 500,
            accepted: true,
        }),
        t_renew3 + Duration::from_millis(10),
        &mut out,
    );
    assert!(!st.is_self_fenced());
    assert_eq!(st.lease_granted_at(), t_renew2);
    assert_eq!(st.lease_duration_ms(), 3_000);
}

#[test]
fn lease_renewal_refusal_and_expiry_trigger_self_fence() {
    let t0 = Instant::now();
    let join = JoinResponse {
        negotiated_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        worker_id: 7,
        lease_term: LeaseTerm(3),
        lease_duration_ms: 2_000,
        fence_margin_ms: 400,
        tunnel_key: [0; 32],
        telemetry_interval_ms: 500,
    };

    // 1. Refused LeaseRenewResponse immediately self-fences and clears active sandboxes.
    let mut st = NullWorkerState::new_at(
        NullWorkerConfig::default(),
        "127.0.0.1:9000".to_owned(),
        &join,
        t0,
    )
    .unwrap();
    let mut out = Vec::new();
    st.handle_message(
        hdr(1),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![sample_item(1, 1, 1, 100, 64)],
        }),
        t0,
        &mut out,
    );
    assert_eq!(st.active_count(), 1);
    out.clear();

    st.poll_timers(t0 + Duration::from_millis(800), &mut out);
    let corr = out[0].correlation_id;
    out.clear();

    st.handle_message(
        hdr(corr),
        WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
            worker_id: 7,
            lease_term: LeaseTerm(3),
            lease_duration_ms: 2_000,
            fence_margin_ms: 400,
            accepted: false,
        }),
        t0 + Duration::from_millis(820),
        &mut out,
    );
    assert!(st.is_self_fenced());
    assert_eq!(st.active_count(), 0);
    assert_eq!(st.next_timer_deadline(), None);

    // Fenced worker refuses subsequent spawns with StaleLeaseTerm and rejects drain.
    st.handle_message(
        hdr(2),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(2),
            lease_term: LeaseTerm(3),
            items: vec![sample_item(2, 2, 1, 100, 64)],
        }),
        t0 + Duration::from_millis(830),
        &mut out,
    );
    assert!(matches!(
        out[0].message,
        WorkerMessage::SpawnAdmitReply(r)
            if r.decision == AdmitDecision::Refused(RefusalReason::StaleLeaseTerm)
    ));
    out.clear();

    st.handle_message(
        hdr(3),
        WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(3),
            deadline_ms: 1_000,
        }),
        t0 + Duration::from_millis(840),
        &mut out,
    );
    assert!(matches!(
        out[0].message,
        WorkerMessage::DrainResponse(r) if !r.accepted
    ));

    // 2. Monotonic expiry without any renewal reply triggers self-fence.
    let mut st2 = NullWorkerState::new_at(
        NullWorkerConfig::default(),
        "127.0.0.1:9000".to_owned(),
        &join,
        t0,
    )
    .unwrap();
    out.clear();
    st2.handle_message(
        hdr(1),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![sample_item(3, 3, 1, 100, 64)],
        }),
        t0,
        &mut out,
    );
    assert_eq!(st2.active_count(), 1);
    out.clear();

    st2.poll_timers(t0 + Duration::from_millis(1_600), &mut out);
    assert!(st2.is_self_fenced());
    assert_eq!(st2.active_count(), 0);
    assert!(out.is_empty());
}
