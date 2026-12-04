use std::fs;
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_blob::{BlobStore, IndexEnvelope, IndexKind, LocalDirStore};
use rvisor_protocol::{
    AdmitDecision, BlobId, ExitReason, JobId, JoinResponse, LeaderTerm, LeaseTerm,
    PROTOCOL_VERSION, PlacementEpoch, ReadyOutcome, RefusalReason, SnapshotMode, SnapshotParts,
    SnapshotRequest, SnapshotStatus, SpawnBatch, TerminateRequest, WorkerMessage,
};
use rvisor_worker::{SnapshotCommitEvent, SnapshotCommittedHook};

use crate::harness::{
    TempDir, accept_with_timeout, make_in_process_worker_config, make_item, read_frame_raw,
    spawn_worker_with_args, write_m5_warden_launcher, write_msg_ver,
};

#[test]
fn exposure_budget_enforcement_and_snapshot_rpc_fencing() {
    let tmp = TempDir::new("rvisor-m5-exposure-snap");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // Reclaimable worker: 10s notice - 2s reserve = 8s usable at 10 MiB/s -> 80 MiB budget.
    let extra = vec![
        "--reclaimable".into(),
        "--reclaim-notice-ms".into(),
        "10000".into(),
        "--exposure-reserve-ms".into(),
        "2000".into(),
        "--initial-drain-rate-bps".into(),
        (10 * 1024 * 1024u64).to_string(),
    ];
    let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &extra);
    let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));

    let (hdr, _) = read_frame_raw(&mut conn).unwrap();
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 505,
            lease_term: LeaseTerm(2),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x55; 32],
            telemetry_interval_ms: 60,
        }),
        hdr.correlation_id,
    );

    // 1. Admit Job 1 (64 MiB <= 80 MiB budget).
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            items: vec![make_item(0x51, 1, 1, 100, 64)],
        }),
        300,
    );
    let mut ready1 = false;
    while !ready1 {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SpawnReadyEvent(ev) = m {
            assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
            ready1 = true;
        }
    }

    // 2. Job 2 (32 MiB -> 64 + 32 = 96 MiB > 80 MiB) must be refused with NoCapacity!
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            items: vec![make_item(0x52, 1, 2, 100, 32)],
        }),
        301,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SpawnAdmitReply(r) = m {
            assert_eq!(
                r.decision,
                AdmitDecision::Refused(RefusalReason::NoCapacity)
            );
            break;
        }
    }

    // 3. Verify SnapshotRequest fencing: stale LeaseTerm, stale LeaderTerm, stale Epoch, NotFound.
    let fencing_cases = [
        (
            302,
            SnapshotRequest {
                leader_term: LeaderTerm(3),
                lease_term: LeaseTerm(1),
                job_id: JobId::new(1, 1),
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Pass,
                parts: SnapshotParts::FS_AND_MEMORY,
            },
            SnapshotStatus::StaleTerm,
        ),
        (
            303,
            SnapshotRequest {
                leader_term: LeaderTerm(2),
                lease_term: LeaseTerm(2),
                job_id: JobId::new(1, 1),
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Pass,
                parts: SnapshotParts::FS_AND_MEMORY,
            },
            SnapshotStatus::StaleTerm,
        ),
        (
            304,
            SnapshotRequest {
                leader_term: LeaderTerm(3),
                lease_term: LeaseTerm(2),
                job_id: JobId::new(1, 1),
                epoch: PlacementEpoch(99),
                mode: SnapshotMode::Pass,
                parts: SnapshotParts::FS_AND_MEMORY,
            },
            SnapshotStatus::StaleTerm,
        ),
        (
            305,
            SnapshotRequest {
                leader_term: LeaderTerm(3),
                lease_term: LeaseTerm(2),
                job_id: JobId::new(1, 999),
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Pass,
                parts: SnapshotParts::FS_AND_MEMORY,
            },
            SnapshotStatus::NotFound,
        ),
    ];
    for (corr, req, expected) in fencing_cases {
        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::SnapshotRequest(req),
            corr,
        );
        loop {
            let (_, m) = read_frame_raw(&mut conn).unwrap();
            if let WorkerMessage::SnapshotResponse(r) = m {
                assert_eq!(r.status, expected);
                assert_eq!(r.captured_parts, SnapshotParts::NONE);
                assert_eq!(r.manifest, BlobId::ZERO);
                break;
            }
        }
    }

    // 4. Commit a Pass snapshot on Job 1 -> writes valid RVIX manifest blob and resets Job 1 exposure to 0!
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            job_id: JobId::new(1, 1),
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Pass,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        306,
    );
    let pass_manifest = loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SnapshotResponse(r) = m {
            assert_eq!(r.status, SnapshotStatus::Committed);
            assert_eq!(r.captured_parts, SnapshotParts::FS_AND_MEMORY);
            assert_eq!(r.dirty_bytes, 64 * 1024 * 1024);
            assert!(!r.manifest.is_zero());
            break r.manifest;
        }
    };
    let store = LocalDirStore::open(&blob_dir).unwrap();
    let env = IndexEnvelope::decode(&store.get(&pass_manifest).unwrap()).unwrap();
    assert_eq!(env.kind, IndexKind::Manifest);

    // Confirm LocalSnapshotBackend did NOT poison EWMA `drain_rate_bps` (remains 10 MiB/s)
    // and exposure dropped to 0 after the committed Pass.
    let post_pass_tb = loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::TelemetryBatch(tb) = m
            && tb.exposure_bytes == 0
        {
            break tb;
        }
    };
    assert_eq!(
        post_pass_tb.drain_rate_bps,
        10 * 1024 * 1024,
        "LocalSnapshotBackend metadata-only Pass must NOT inflate EWMA drain_rate_bps"
    );

    // 5. With Job 1's exposure reset to 0, Job 2 (32 MiB) is now admitted!
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            items: vec![make_item(0x53, 1, 2, 100, 32)],
        }),
        307,
    );
    let mut admitted2 = false;
    let mut ready2 = false;
    while !admitted2 || !ready2 {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        match m {
            WorkerMessage::SpawnAdmitReply(r) => {
                assert_eq!(r.decision, AdmitDecision::Admitted);
                admitted2 = true;
            }
            WorkerMessage::SpawnReadyEvent(ev) => {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                ready2 = true;
            }
            _ => {}
        }
    }

    // 6. SnapshotMode::Stop on Job 2 commits a manifest and kills Job 2; its exit reads Moved.
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            job_id: JobId::new(1, 2),
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FILESYSTEM,
        }),
        308,
    );
    let mut stop_committed = false;
    let mut job2_exited = false;
    while !stop_committed || !job2_exited {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        match m {
            WorkerMessage::SnapshotResponse(r) => {
                assert_eq!(r.job_id, JobId::new(1, 2));
                assert_eq!(r.status, SnapshotStatus::Committed);
                assert_eq!(r.captured_parts, SnapshotParts::FILESYSTEM);
                stop_committed = true;
            }
            WorkerMessage::ExitReport(rep) if rep.record.job_id == JobId::new(1, 2) => {
                assert_eq!(rep.record.reason, ExitReason::Moved);
                job2_exited = true;
            }
            _ => {}
        }
    }

    // Cleanly terminate Job 1.
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            job_id: JobId::new(1, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        309,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::ExitReport(rep) = m
            && rep.record.job_id == JobId::new(1, 1)
        {
            break;
        }
    }

    drop(conn);
    worker.kill_and_reap();
}

#[test]
fn snapshot_committed_hook_fires_only_on_committed_snapshots() {
    struct RecordingSnapshotHook {
        events: Mutex<Vec<(SnapshotCommitEvent, Option<String>)>>,
    }

    impl SnapshotCommittedHook for RecordingSnapshotHook {
        fn on_snapshot_committed(&self, event: SnapshotCommitEvent) {
            let thread_name = thread::current().name().map(str::to_owned);
            self.events.lock().unwrap().push((event, thread_name));
        }
    }

    let tmp = TempDir::new("rvisor-m5-snap-hook");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let hook = Arc::new(RecordingSnapshotHook {
        events: Mutex::new(Vec::new()),
    });
    let cfg = make_in_process_worker_config(cp_addr, &blob_dir, &journal_dir, &warden_bin)
        .with_snapshot_committed_hook(Arc::clone(&hook) as Arc<dyn SnapshotCommittedHook>);
    let worker_thread = thread::spawn(move || rvisor_worker::worker::run(cfg));

    let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr, _) = read_frame_raw(&mut conn).unwrap();
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 905,
            lease_term: LeaseTerm(2),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x95; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr.correlation_id,
    );

    // 1. Spawn and ready a real sandbox (JobId 1:1).
    let job_id = JobId::new(1, 1);
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            items: vec![make_item(0xB1, 1, 1, 100, 64)],
        }),
        900,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SpawnReadyEvent(ev) = m {
            assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
            break;
        }
    }

    // 2. Non-committed requests (NotFound and StaleTerm) must NEVER trigger the hook.
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            job_id: JobId::new(1, 999),
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Pass,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        9001,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SnapshotResponse(r) = m {
            assert_eq!(r.status, SnapshotStatus::NotFound);
            break;
        }
    }

    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(99), // stale/wrong lease term -> StaleTerm
            job_id,
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Pass,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        9002,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SnapshotResponse(r) = m {
            assert_eq!(r.status, SnapshotStatus::StaleTerm);
            break;
        }
    }
    assert!(
        hook.events.lock().unwrap().is_empty(),
        "NotFound and StaleTerm snapshots must NEVER invoke SnapshotCommittedHook"
    );

    // 3. Committed snapshot (FILESYSTEM | MEMORY) must fire the hook ONCE with exact fields
    //    on the off-loop snapshot worker thread.
    let expected_parts = SnapshotParts::FILESYSTEM.union(SnapshotParts::MEMORY);
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            job_id,
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Pass,
            parts: expected_parts,
        }),
        9003,
    );
    let committed_resp = loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SnapshotResponse(r) = m {
            assert_eq!(r.status, SnapshotStatus::Committed);
            assert_eq!(r.captured_parts, expected_parts);
            assert!(!r.manifest.is_zero());
            break r;
        }
    };

    let events = hook.events.lock().unwrap().clone();
    assert_eq!(
        events.len(),
        1,
        "SnapshotCommittedHook must fire ONCE for the committed snapshot"
    );
    let (event, thread_name) = &events[0];
    assert_eq!(event.job_id, job_id);
    assert_eq!(
        event.snapshot_id, 1,
        "first committed snapshot must receive monotonic worker-local snapshot_id=1"
    );
    assert_eq!(event.epoch, PlacementEpoch(1));
    assert_eq!(event.mode, SnapshotMode::Pass);
    assert_eq!(event.manifest_blob_id, committed_resp.manifest);
    assert_eq!(event.captured_parts, expected_parts);
    assert!(
        thread_name
            .as_deref()
            .is_some_and(|n| n.starts_with("snap-")),
        "hook must run on the off-loop snapshot thread, got thread name: {thread_name:?}"
    );

    // A second committed snapshot (Fork, FILESYSTEM-only) must receive strictly monotonic
    // snapshot_id=2 independent of caller correlation_id (even reusing correlation_id=9003).
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            job_id,
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Fork,
            parts: SnapshotParts::FILESYSTEM,
        }),
        9003,
    );
    let fork_resp = loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SnapshotResponse(r) = m {
            assert_eq!(r.status, SnapshotStatus::Committed);
            assert_eq!(r.captured_parts, SnapshotParts::FILESYSTEM);
            assert!(!r.manifest.is_zero());
            break r;
        }
    };
    {
        let events = hook.events.lock().unwrap();
        assert_eq!(events.len(), 2);
        let (ev2, _) = &events[1];
        assert_eq!(ev2.job_id, job_id);
        assert_eq!(ev2.snapshot_id, 2);
        assert_eq!(ev2.epoch, PlacementEpoch(1));
        assert_eq!(ev2.mode, SnapshotMode::Fork);
        assert_eq!(ev2.manifest_blob_id, fork_resp.manifest);
        assert_eq!(ev2.captured_parts, SnapshotParts::FILESYSTEM);
    }

    // Verify the committed manifest blob exists and decodes cleanly in blob_dir.
    let store = LocalDirStore::open(&blob_dir).unwrap();
    let decoded = IndexEnvelope::decode(&store.get(&event.manifest_blob_id).unwrap()).unwrap();
    assert_eq!(decoded.kind, IndexKind::Manifest);

    // Cleanly terminate sandbox and shut down worker.
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            job_id,
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        9004,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::ExitReport(rep) = m
            && rep.record.job_id == job_id
        {
            write_msg_ver(
                &mut conn,
                PROTOCOL_VERSION,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                9005,
            );
            break;
        }
    }

    // 4. SnapshotRequest after sandbox exit returns AlreadyExited and must NOT invoke the hook.
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            job_id,
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Pass,
            parts: expected_parts,
        }),
        9006,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SnapshotResponse(r) = m {
            assert_eq!(r.status, SnapshotStatus::AlreadyExited);
            break;
        }
    }
    assert_eq!(
        hook.events.lock().unwrap().len(),
        2,
        "AlreadyExited snapshot must NEVER invoke SnapshotCommittedHook"
    );

    drop(conn);
    worker_thread
        .join()
        .expect("worker thread panicked")
        .expect("in-process worker should exit cleanly on EOF");
}
