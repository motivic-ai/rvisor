use std::fs;
use std::io::Write;
use std::net::TcpListener;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    AdmitDecision, Attempt, CancelRequest, CancelStatus, JobId, JoinResponse, LeaderTerm,
    LeaseTerm, PROTOCOL_VERSION, PlacementEpoch, ReadyOutcome, RefusalReason, ShardWatermark,
    SpawnBatch, TelemetryBatch, TerminateRequest, WorkerMessage,
};

use crate::harness::{
    TempDir, accept_with_timeout, make_item, read_frame_raw, spawn_worker_with_args,
    write_m5_warden_launcher, write_msg_ver,
};

#[test]
fn older_protocol_join_response_is_refused_by_worker() {
    let tmp = TempDir::new("rvisor-m5-old-proto-refuse");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // 1. A JoinResponse framed with an older header version (v4) is refused at header decode.
    {
        let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
        let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
        let (hdr, msg) = read_frame_raw(&mut conn).unwrap();
        assert_eq!(hdr.version, PROTOCOL_VERSION);
        match msg {
            WorkerMessage::JoinRequest(req) => {
                assert_eq!(req.min_protocol_version, PROTOCOL_VERSION);
                assert_eq!(req.max_protocol_version, PROTOCOL_VERSION);
            }
            other => panic!("expected JoinRequest, got {other:?}"),
        }
        let mut raw = WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 101,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 800,
            fence_margin_ms: 100,
            tunnel_key: [0x11; 32],
            telemetry_interval_ms: 40,
        })
        .encode_frame_with_version(PROTOCOL_VERSION, hdr.correlation_id)
        .unwrap();
        raw[4..6].copy_from_slice(&4u16.to_le_bytes());
        conn.write_all(&raw).unwrap();
        let status = worker.0.take().unwrap().wait().unwrap();
        assert!(
            !status.success(),
            "worker must exit with error on v4 JoinResponse header"
        );
    }

    // 2. A v5-framed JoinResponse claiming negotiated_protocol_version = 1 is also refused.
    {
        let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
        let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
        let (hdr, _) = read_frame_raw(&mut conn).unwrap();
        let join_resp = WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: 1,
            worker_id: 101,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 800,
            fence_margin_ms: 100,
            tunnel_key: [0x11; 32],
            telemetry_interval_ms: 40,
        });
        write_msg_ver(&mut conn, PROTOCOL_VERSION, &join_resp, hdr.correlation_id);
        let status = worker.0.take().unwrap().wait().unwrap();
        assert!(
            !status.success(),
            "worker must exit with error on unsupported negotiated_protocol_version"
        );
    }
}

#[test]
fn v2_telemetry_watermarks_reflect_only_admitted_placements_and_locality() {
    let tmp = TempDir::new("rvisor-m5-telemetry");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let extra = vec![
        "--region-id".into(),
        "7".into(),
        "--az-id".into(),
        "13".into(),
        "--vpc-id".into(),
        "9001".into(),
    ];
    let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &extra);
    let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));

    let (hdr, msg) = read_frame_raw(&mut conn).unwrap();
    let probe = match msg {
        WorkerMessage::JoinRequest(req) => req.probe,
        other => panic!("expected JoinRequest, got {other:?}"),
    };
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 202,
            lease_term: LeaseTerm(3),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x22; 32],
            telemetry_interval_ms: 60,
        }),
        hdr.correlation_id,
    );

    // 1. Refuse a high-sequence placement on shard 3 (oversized CPU -> NoCapacity):
    //    its sequence (999) must NEVER advance shard 3's watermark!
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![make_item(0x21, 3, 999, u32::MAX, 64)],
        }),
        20,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        match m {
            WorkerMessage::TelemetryBatch(_) => continue,
            WorkerMessage::SpawnAdmitReply(r) => {
                assert_eq!(
                    r.decision,
                    AdmitDecision::Refused(RefusalReason::NoCapacity)
                );
                break;
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    }

    // 2. Also cancel (tombstone) a request and push a delayed spawn on shard 5 seq 500:
    //    must be refused and must NOT appear in watermarks.
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            request_id: [0x22; 16],
            attempt: Attempt(1),
            deadline_unix_ms: 4_000_000_000_000,
        }),
        21,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::CancelResponse(r) = m {
            assert_eq!(r.status, CancelStatus::Cancelled);
            break;
        }
    }
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![make_item(0x22, 5, 500, 100, 32)],
        }),
        22,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SpawnAdmitReply(r) = m {
            assert_eq!(
                r.decision,
                AdmitDecision::Refused(RefusalReason::Tombstoned)
            );
            break;
        }
    }

    // 3. Admit valid placements across shard 3 (seq 10, then out-of-order seq 7) and shard 1 (seq 5).
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![
                make_item(0x23, 3, 10, 200, 64),
                make_item(0x24, 1, 5, 300, 128),
                make_item(0x25, 3, 7, 100, 32),
            ],
        }),
        23,
    );

    let mut ready_count = 0;
    let mut latest_tel: Option<TelemetryBatch> = None;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        match m {
            WorkerMessage::SpawnReadyEvent(ev) => {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                ready_count += 1;
            }
            WorkerMessage::TelemetryBatch(tb)
                if tb.active_jobs == 3 && tb.watermarks.len() == 2 =>
            {
                latest_tel = Some(tb);
                if ready_count == 3 {
                    break;
                }
            }
            _ => {}
        }
    }

    let tb = latest_tel.expect("expected v2 TelemetryBatch reflecting 3 active jobs");
    assert_eq!(tb.worker_id, 202);
    assert_eq!(tb.lease_term, LeaseTerm(3));
    assert_eq!(tb.region_id, 7);
    assert_eq!(tb.az_id, 13);
    assert_eq!(tb.vpc_id, 9001);
    assert_eq!(tb.active_jobs, 3);
    assert_eq!(tb.free_cpu_millis, probe.total_cpu_millis - 600);
    assert_eq!(tb.free_memory_mib, probe.total_memory_mib - 224);
    assert_eq!(
        tb.watermarks,
        vec![
            ShardWatermark {
                shard_id: 1,
                last_applied_sequence: 5,
            },
            ShardWatermark {
                shard_id: 3,
                last_applied_sequence: 10,
            },
        ],
        "watermarks must be sorted by shard_id, monotonic, and exclude refused placements (3:999, 5:500)"
    );

    // Cleanly terminate all 3 sandboxes.
    for (shard, seq) in [(3, 10), (1, 5), (3, 7)] {
        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                job_id: JobId::new(shard, seq),
                epoch: PlacementEpoch(1),
                grace_ms: 1_000,
            }),
            30 + seq,
        );
    }
    let mut exits = 0;
    while exits < 3 {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::ExitReport(rep) = m {
            write_msg_ver(
                &mut conn,
                PROTOCOL_VERSION,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                50 + exits,
            );
            exits += 1;
        }
    }

    drop(conn);
    worker.kill_and_reap();
}
