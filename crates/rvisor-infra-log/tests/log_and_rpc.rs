#![forbid(unsafe_code)]

//! Thorough integration tests for WAL crash-recovery, compaction, two-phase moves,
//! shard routing, and internal control-plane RPC framing (`RVSC` + `RVSP` multiplexing).

use std::fs::{self, OpenOptions};
use std::io::{Cursor as IoCursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;

use std::time::Duration;

use rvisor_infra_log::rpc::{
    CONTROL_FRAME_MAGIC, ControlFrameHeader, ControlMessage, JobSummary, MAX_CONTROL_FRAME_PAYLOAD,
    PendingCreate, RpcError, WorkerSummary, read_control_frame, read_frame_after_magic,
    write_control_frame,
};
use rvisor_infra_log::{
    CURRENT_SHARD_SM_VERSION, CreateOutcome, ExitOutcome, JobState, LiveJobRoot, LogClient,
    LogError, LogServer, PlacementOutcome, SHARD_SM_VERSION_V2, ShardCapabilities, ShardLog,
    ShardLogConfig, SharedShardLog, SyncMode, handle_control_stream, probe_shard_capabilities,
    route_shard,
};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobId, BlobTag, CreateFlags, CreateMode, ExitReason,
    ExitRecord, FRAME_MAGIC, FrameHeader, HashAlgorithm, HostArch, HostProbe, JobCreateRequest,
    JobId, JobKind, JobTier, JoinRequest, LeaderTerm, LeaseTerm, PROTOCOL_VERSION, PlacementEpoch,
    PlacementKind, PlacementRecord, PreemptionOutcome, RECORD_VERSION, RequestId, WireError,
    WorkerMessage,
};

fn tempdir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .expect("create temp dir")
}

fn make_create(req_id: RequestId, deadline_unix_ms: u64) -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: rvisor_protocol::JobRuntime::Rvisor,
        shape_class: 3,
        tenant_id: 99,
        request_id: req_id,
        manifest_digest: [0x11; 32],
        spec_digest: [0x22; 32],
        cpu_millis: 500,
        memory_mib: 256,
        deadline_unix_ms,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::Spot,
            PreemptionOutcome::Move,
            true,
        ),
        policy_id: 12,
        affinity_hint: AffinityHint {
            worker_id: 5,
            az_id: 2,
            region_id: 1,
            flags: 0,
        },
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    }
}

fn make_resume(req_id: RequestId, sid: JobId, deadline_unix_ms: u64) -> JobCreateRequest {
    JobCreateRequest {
        flags: CreateFlags::new(
            CreateMode::Resume,
            JobTier::OnDemand,
            PreemptionOutcome::Stop,
            false,
        ),
        job_id: sid,
        ..make_create(req_id, deadline_unix_ms)
    }
}

#[test]
fn in_memory_log_refuses_batch_deadline_mismatches_without_spending_a_sequence() {
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(7, term);
    let batch = |seed: u8, deadline: u64| JobCreateRequest {
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::Batch,
            PreemptionOutcome::Move,
            true,
        ),
        batch_start_deadline_unix_ms: deadline,
        ..make_create([seed; 16], 10_000)
    };
    let spot_with_deadline = JobCreateRequest {
        batch_start_deadline_unix_ms: 123,
        ..make_create([2; 16], 10_000)
    };
    for bad in [batch(1, 0), spot_with_deadline] {
        assert!(matches!(
            log.append_create(term, bad, 1_000),
            Err(LogError::Wire(WireError::InvalidField(_)))
        ));
    }
    let ok = log.append_create(term, batch(3, 5_000), 1_000).unwrap();
    assert_eq!(ok.job_id, JobId::new(7, 1));
    assert!(log.encode_snapshot().is_ok());
}

#[test]
fn sequence_counter_is_independent_of_log_index() {
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(7, term);

    let c1 = log
        .append_create(term, make_create([1; 16], 10_000), 1_000)
        .unwrap();
    assert_eq!(c1.job_id, JobId::new(7, 1));
    assert_eq!(c1.log_index, 1);

    // Interleave placement, move intent, move abort, exit, and leader term advance.
    let p1 = log
        .append_placement(
            term,
            PlacementRecord::assigned(c1.job_id, 10, Attempt(1), PlacementEpoch(1), 1, 2, 1_000),
        )
        .unwrap();
    assert_eq!(p1.log_index, 2);

    log.begin_move(term, c1.job_id, 20, Attempt(1), 1, 3)
        .unwrap();
    log.abort_move(term, c1.job_id).unwrap();

    log.append_exit(
        term,
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id: c1.job_id,
            reason: ExitReason::Exited,
            worker_id: 10,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 2_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
    )
    .unwrap();
    log.advance_leader_term(LeaderTerm(2)).unwrap();

    // Next create gets sequence 2 even though log_index is 7.
    let c2 = log
        .append_create(LeaderTerm(2), make_create([2; 16], 10_000), 2_500)
        .unwrap();
    assert_eq!(c2.job_id, JobId::new(7, 2));
    assert_eq!(c2.log_index, 7);
}

#[test]
fn move_intent_commit_abort_and_leader_takeover_fencing() {
    let term1 = LeaderTerm(1);
    let mut log = ShardLog::in_memory(0, term1);

    let s1 = log
        .append_create(term1, make_create([0xA1; 16], 50_000), 1_000)
        .unwrap()
        .job_id;
    let s2 = log
        .append_create(term1, make_create([0xA2; 16], 50_000), 1_000)
        .unwrap()
        .job_id;
    let s3 = log
        .append_create(term1, make_create([0xA3; 16], 50_000), 1_000)
        .unwrap()
        .job_id;

    let src1 = PlacementRecord::assigned(s1, 10, Attempt(1), PlacementEpoch(1), 100, 1, 1_000);
    let src2 = PlacementRecord::assigned(s2, 10, Attempt(1), PlacementEpoch(1), 100, 2, 1_000);
    let src3 = PlacementRecord::assigned(s3, 10, Attempt(1), PlacementEpoch(1), 100, 3, 1_000);
    log.append_placement(term1, src1).unwrap();
    log.append_placement(term1, src2).unwrap();
    log.append_placement(term1, src3).unwrap();

    // --- Path 1 (s1): MoveIntent -> MoveAborted -> taken epoch never reused -> source exit valid ---
    let intent1 = log.begin_move(term1, s1, 20, Attempt(1), 100, 11).unwrap();
    assert_eq!(intent1.kind, PlacementKind::MoveIntent);
    assert_eq!(intent1.epoch, PlacementEpoch(2));
    // Current placement stays on source while move intent is open.
    assert_eq!(log.placement(s1), Some(src1));
    assert_eq!(log.open_move_intent(s1), Some(intent1));
    assert_eq!(log.next_placement_epoch(s1), Some(PlacementEpoch(3)));

    // Opening a second intent while one is open is rejected.
    assert!(matches!(
        log.begin_move(term1, s1, 30, Attempt(1), 100, 12)
            .unwrap_err(),
        LogError::MoveIntentAlreadyOpen { .. }
    ));

    // Abort the move: source placement stays untouched, epoch 2 is NEVER reused.
    let abort1 = log.abort_move(term1, s1).unwrap();
    assert_eq!(abort1.kind, PlacementKind::MoveAborted);
    assert_eq!(abort1.epoch, PlacementEpoch(2));
    assert_eq!(log.open_move_intent(s1), None);
    assert_eq!(log.placement(s1), Some(src1));
    assert_eq!(log.next_placement_epoch(s1), Some(PlacementEpoch(3)));

    // Reusing aborted epoch 2 must fail.
    assert!(matches!(
        log.append_placement(
            term1,
            PlacementRecord::assigned(s1, 20, Attempt(1), PlacementEpoch(2), 100, 11, 1_000),
        )
        .unwrap_err(),
        LogError::StalePlacementEpoch {
            expected_min: PlacementEpoch(3),
            got: PlacementEpoch(2),
            ..
        }
    ));

    // Source exit queued at original epoch 1 remains valid after move abort.
    let exit_s1 = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: s1,
        reason: ExitReason::Exited,
        worker_id: 10,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 2_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        log.append_exit(term1, exit_s1).unwrap(),
        ExitOutcome::Recorded { exit_count: 1, .. }
    ));

    // --- Path 2 (s2): MoveIntent -> Commit -> Moved non-terminal vs stale source exit vs target exit ---
    let intent2 = log.begin_move(term1, s2, 20, Attempt(1), 100, 22).unwrap();
    assert_eq!(intent2.epoch, PlacementEpoch(2));

    // Non-terminal ExitReason::Moved matching current source placement does NOT mark exited.
    let moved_exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: s2,
        reason: ExitReason::Moved,
        worker_id: 10,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 2_100,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        log.append_exit(term1, moved_exit).unwrap(),
        ExitOutcome::NonTerminalMoved { .. }
    ));
    assert_eq!(log.job(s2).unwrap().state, JobState::Placed);
    assert_eq!(log.job(s2).unwrap().exit_count, 0);

    // Mismatched Assigned while MoveIntent is open must fail.
    assert!(matches!(
        log.append_placement(
            term1,
            PlacementRecord::assigned(s2, 99, Attempt(1), PlacementEpoch(2), 100, 22, 1_000),
        )
        .unwrap_err(),
        LogError::MoveIntentMismatch { .. }
    ));

    // Commit move -> placement switches to worker 20 at epoch 2.
    let committed2 = log.commit_move(term1, s2).unwrap();
    assert_eq!(committed2.kind, PlacementKind::Assigned);
    assert_eq!(committed2.worker_id, 20);
    assert_eq!(committed2.epoch, PlacementEpoch(2));
    assert_eq!(log.placement(s2), Some(committed2));
    assert_eq!(log.open_move_intent(s2), None);
    assert_eq!(log.next_placement_epoch(s2), Some(PlacementEpoch(3)));

    // Stale source exit at epoch 1 is now rejected.
    assert!(matches!(
        log.append_exit(
            term1,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: s2,
                reason: ExitReason::Exited,
                worker_id: 10,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2_200,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap_err(),
        LogError::StaleExit { .. }
    ));

    // --- Path 3 (s3): Open MoveIntent auto-aborted on leader term advancement ---
    let intent3 = log.begin_move(term1, s3, 30, Attempt(1), 100, 33).unwrap();
    assert_eq!(intent3.epoch, PlacementEpoch(2));
    assert_eq!(log.placement(s3), Some(src3));

    let term2 = LeaderTerm(2);
    let aborted = log.advance_leader_term(term2).unwrap();
    assert_eq!(aborted.len(), 1);
    assert_eq!(aborted[0].job_id, s3);
    assert_eq!(aborted[0].kind, PlacementKind::MoveAborted);
    assert_eq!(aborted[0].epoch, PlacementEpoch(2));

    // Open intent cleared, source placement untouched, epoch 2 never reused.
    assert_eq!(log.open_move_intent(s3), None);
    assert_eq!(log.placement(s3), Some(src3));
    assert_eq!(log.next_placement_epoch(s3), Some(PlacementEpoch(3)));

    // New leader cannot commit the aborted epoch 2 intent.
    assert!(matches!(
        log.append_placement(
            term2,
            PlacementRecord::assigned(s3, 30, Attempt(1), PlacementEpoch(2), 100, 33, 1_000),
        )
        .unwrap_err(),
        LogError::StalePlacementEpoch {
            expected_min: PlacementEpoch(3),
            got: PlacementEpoch(2),
            ..
        }
    ));

    // Source exit at epoch 1 is still accepted under term2!
    let exit_s3 = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: s3,
        reason: ExitReason::Signaled,
        worker_id: 10,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 15,
        exited_at_unix_ms: 3_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        log.append_exit(term2, exit_s3).unwrap(),
        ExitOutcome::Recorded { exit_count: 1, .. }
    ));
}

#[test]
fn source_exit_while_move_intent_open_clears_intent() {
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(0, term);
    let sid = log
        .append_create(term, make_create([0xB1; 16], 10_000), 1_000)
        .unwrap()
        .job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(sid, 1, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
    )
    .unwrap();
    log.begin_move(term, sid, 2, Attempt(1), 1, 2).unwrap();

    // Source exits before freeze/commit.
    let exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: sid,
        reason: ExitReason::Exited,
        worker_id: 1,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 1_500,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        log.append_exit(term, exit).unwrap(),
        ExitOutcome::Recorded { exit_count: 1, .. }
    ));
    assert_eq!(log.open_move_intent(sid), None);
    assert_eq!(log.placement(sid), None);
    assert!(matches!(
        log.commit_move(term, sid).unwrap_err(),
        LogError::NoOpenMoveIntent(_)
    ));
}

#[test]
fn resume_wrong_shard_and_idempotent_resume_retry() {
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(4, term);

    // Wrong shard rejected.
    let wrong_shard = make_resume([0xC1; 16], JobId::new(9, 1), 10_000);
    assert!(matches!(
        log.append_create(term, wrong_shard, 1_000).unwrap_err(),
        LogError::WrongShard {
            expected: 4,
            got: 9
        }
    ));

    // Sequence 0 rejected.
    let zero_seq = make_resume([0xC2; 16], JobId::new(4, 0), 10_000);
    assert!(matches!(
        log.append_create(term, zero_seq, 1_000).unwrap_err(),
        LogError::InvalidJobId(_)
    ));

    // Create, place, exit, resume, and retry the exact same resume RequestId while live.
    let sid = log
        .append_create(term, make_create([0xC3; 16], 10_000), 1_000)
        .unwrap()
        .job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(sid, 1, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
    )
    .unwrap();
    log.append_exit(
        term,
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id: sid,
            reason: ExitReason::Moved,
            worker_id: 1,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 2_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
    )
    .unwrap();

    let resume_req = make_resume([0xC4; 16], sid, 10_000);
    let r1 = log.append_create(term, resume_req, 3_000).unwrap();
    assert!(!r1.deduplicated);
    assert_eq!(r1.job_id, sid);

    // Retrying the exact same resume RequestId returns deduplicated hit (not JobAlreadyLive).
    let r2 = log.append_create(term, resume_req, 3_500).unwrap();
    assert!(r2.deduplicated);
    assert_eq!(r2.job_id, sid);

    // Stale exit from incarnation 1 must be rejected while incarnation 2 is live.
    let stale_inc1_exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: sid,
        reason: ExitReason::Exited,
        worker_id: 1,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 2_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        log.append_exit(term, stale_inc1_exit).unwrap_err(),
        LogError::StaleExit { .. }
    ));

    // Place incarnation 2 and exit cleanly.
    log.append_placement(
        term,
        PlacementRecord::assigned(sid, 2, Attempt(1), PlacementEpoch(2), 1, 2, 1_000),
    )
    .unwrap();
    let inc2_exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: sid,
        reason: ExitReason::Killed,
        worker_id: 2,
        epoch: PlacementEpoch(2),
        attempt: Attempt(1),
        exit_code: 9,
        exited_at_unix_ms: 4_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        log.append_exit(term, inc2_exit).unwrap(),
        ExitOutcome::Recorded { exit_count: 1, .. }
    ));
    let entry = log.job(sid).unwrap();
    assert_eq!(entry.incarnation, 2);
    assert_eq!(entry.exit_count, 1);
    assert_eq!(entry.total_exits, 2);
}

#[test]
fn wal_crash_recovery_reopen_and_compaction_dedup_retention() {
    let tmp = tempdir("rvisor-n1-wal");
    let shard = 2;
    let term1 = LeaderTerm(1);

    let req_short = make_create([0xD1; 16], 5_000);
    let req_exact = make_create([0xD2; 16], 6_000);
    let req_long = make_create([0xD3; 16], 20_000);

    let (s1, s2, s3) = {
        let mut log = ShardLog::open(tmp.path(), shard, term1).unwrap();
        let s1 = log.append_create(term1, req_short, 1_000).unwrap().job_id;
        let s2 = log.append_create(term1, req_exact, 1_000).unwrap().job_id;
        let s3 = log.append_create(term1, req_long, 1_000).unwrap().job_id;

        log.append_placement(
            term1,
            PlacementRecord::assigned(s1, 10, Attempt(1), PlacementEpoch(1), 11, 22, 1_000),
        )
        .unwrap();
        log.append_placement(
            term1,
            PlacementRecord::assigned(s2, 20, Attempt(1), PlacementEpoch(1), 33, 44, 1_000),
        )
        .unwrap();
        // Open a move intent on s2 before crash!
        log.begin_move(term1, s2, 30, Attempt(1), 33, 55).unwrap();

        log.append_exit(
            term1,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: s1,
                reason: ExitReason::Exited,
                worker_id: 10,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap();
        (s1, s2, s3)
    };

    // Simulate crash & reopen from WAL alone (no snapshot yet).
    {
        let mut log = ShardLog::open(tmp.path(), shard, LeaderTerm(99)).unwrap();
        // Persisted leader term wins over initial_leader_term on recovery.
        assert_eq!(log.leader_term(), term1);
        assert_eq!(log.next_sequence(), 4);
        assert_eq!(log.job(s1).unwrap().state, JobState::Exited);
        assert_eq!(log.job(s1).unwrap().exit_count, 1);
        assert_eq!(log.placement(s1), None);
        assert_eq!(log.placement(s2).unwrap().worker_id, 20);
        assert_eq!(log.open_move_intent(s2).unwrap().worker_id, 30);
        assert_eq!(log.next_placement_epoch(s2), Some(PlacementEpoch(3)));
        assert_eq!(log.job(s3).unwrap().state, JobState::Pending);

        // Compact at t = 6_000:
        // - req_short (deadline 5_000 < 6_000) -> pruned
        // - req_exact (deadline 6_000 == 6_000) -> retained
        // - req_long (deadline 20_000 > 6_000) -> retained
        let stats = log.compact(6_000).unwrap();
        assert_eq!(stats.pruned_dedup_entries, 1);
        assert_eq!(stats.retained_dedup_entries, 2);
        assert_eq!(stats.job_count, 3);
        assert_eq!(log.dedup_len(), 2);

        // Append more mutations AFTER compaction so reopen must replay snapshot + WAL tail.
        let term2 = LeaderTerm(2);
        let aborted = log.advance_leader_term(term2).unwrap();
        assert_eq!(aborted.len(), 1);
        assert_eq!(aborted[0].job_id, s2);

        let s4 = log
            .append_create(term2, make_create([0xD4; 16], 30_000), 6_000)
            .unwrap()
            .job_id;
        assert_eq!(s4, JobId::new(shard, 4));
    }

    // Reopen after snapshot + post-compaction WAL tail.
    {
        let mut log = ShardLog::open(tmp.path(), shard, LeaderTerm(1)).unwrap();
        assert_eq!(log.leader_term(), LeaderTerm(2));
        assert_eq!(log.job_count(), 4);
        assert_eq!(log.open_move_intent(s2), None);
        assert_eq!(log.placement(s2).unwrap().worker_id, 20);
        assert_eq!(log.next_placement_epoch(s2), Some(PlacementEpoch(3)));

        // Unexpired dedup entry req_long survived compaction + reopen -> exact original JobId.
        let retry_long = log.append_create(LeaderTerm(2), req_long, 15_000).unwrap();
        assert!(retry_long.deduplicated);
        assert_eq!(retry_long.job_id, s3);

        // Exact-boundary entry req_exact survived compaction at t=6_000 -> works at 6_000, refused at 6_001.
        let retry_exact = log.append_create(LeaderTerm(2), req_exact, 6_000).unwrap();
        assert!(retry_exact.deduplicated);
        assert_eq!(retry_exact.job_id, s2);
        assert!(matches!(
            log.append_create(LeaderTerm(2), req_exact, 6_001)
                .unwrap_err(),
            LogError::RequestExpired { .. }
        ));

        // Pruned expired entry req_short is refused cleanly (never allocates a duplicate!).
        assert!(matches!(
            log.append_create(LeaderTerm(2), req_short, 6_001)
                .unwrap_err(),
            LogError::RequestExpired { .. }
        ));
        assert_eq!(log.job_count(), 4);
    }
}

#[test]
fn wal_recovers_from_torn_tail_and_detects_crc_corruption() {
    let tmp = tempdir("rvisor-n1-torn");
    let term = LeaderTerm(1);

    {
        let mut cfg = ShardLogConfig::persistent(tmp.path(), 0, term);
        cfg.sync_mode = SyncMode::Buffered;
        let mut log = ShardLog::open_with_config(cfg).unwrap();
        log.append_create(term, make_create([0xE1; 16], 10_000), 1_000)
            .unwrap();
        log.append_create(term, make_create([0xE2; 16], 10_000), 1_000)
            .unwrap();
        log.sync().unwrap();
    }

    // Append a torn partial WAL frame (valid length prefix but truncated body).
    let wal_path = tmp.path().join("wal.log");
    let valid_len = fs::metadata(&wal_path).unwrap().len();
    {
        let mut f = OpenOptions::new().append(true).open(&wal_path).unwrap();
        f.write_all(&214u32.to_le_bytes()).unwrap();
        f.write_all(&0x1234_5678u32.to_le_bytes()).unwrap();
        f.write_all(&[0xAA; 17]).unwrap(); // truncated mid-record
        f.sync_all().unwrap();
    }

    // Reopen truncates torn tail and recovers both committed records intact.
    {
        let mut log = ShardLog::open(tmp.path(), 0, term).unwrap();
        assert_eq!(log.job_count(), 2);
        assert_eq!(fs::metadata(&wal_path).unwrap().len(), valid_len);
        // Subsequent appends continue seamlessly.
        let c3 = log
            .append_create(term, make_create([0xE3; 16], 10_000), 2_000)
            .unwrap();
        assert_eq!(c3.job_id, JobId::new(0, 3));
    }

    // Flip a byte inside a complete WAL record -> CRC mismatch detected as Corruption.
    {
        let mut data = fs::read(&wal_path).unwrap();
        let mid = data.len() - 20;
        data[mid] ^= 0xFF;
        fs::write(&wal_path, &data).unwrap();
    }
    let err = ShardLog::open(tmp.path(), 0, term).err().unwrap();
    assert!(
        matches!(err, LogError::Corruption(_)),
        "expected Corruption, got: {err:?}"
    );
}

#[test]
fn wal_reopen_skips_entries_already_in_snapshot_if_wal_not_rotated() {
    let tmp = tempdir("rvisor-n1-crash-window");
    let term = LeaderTerm(1);

    let mut log = ShardLog::open(tmp.path(), 0, term).unwrap();
    log.append_create(term, make_create([0xF1; 16], 10_000), 1_000)
        .unwrap();
    log.append_create(term, make_create([0xF2; 16], 10_000), 1_000)
        .unwrap();

    // Manually simulate crash right after snapshot.bin rename and BEFORE wal.log rotation:
    // keep the unrotated wal.log with entries 1..=2 alongside snapshot.bin at log_index=2.
    let snap_bytes = log.encode_snapshot().unwrap();
    drop(log);
    fs::write(tmp.path().join("snapshot.bin"), &snap_bytes).unwrap();

    let recovered = ShardLog::open(tmp.path(), 0, term).unwrap();
    assert_eq!(recovered.log_index(), 2);
    assert_eq!(recovered.job_count(), 2);
    assert_eq!(recovered.next_sequence(), 3);
}

#[test]
fn route_shard_is_deterministic_and_pins_resumes() {
    let req = make_create([0x77; 16], 10_000);
    let s_a = route_shard(&req, 16);
    let s_b = route_shard(&req, 16);
    assert_eq!(s_a, s_b);
    assert!(s_a < 16);

    let resume = make_resume([0x88; 16], JobId::new(11, 42), 10_000);
    assert_eq!(route_shard(&resume, 16), 11);
}

#[test]
fn owner_rpc_requires_capture_incarnation() {
    let msg = ControlMessage::RecordManifestOwner {
        job_id: JobId::new(7, 2),
        manifest: [0xAB; 32],
        capture_incarnation: 0x1234_5678_9abc_def0,
    };
    let frame = msg.encode_frame(4).unwrap();
    let (header, decoded) = ControlMessage::decode_frame(&frame).unwrap();
    assert_eq!(decoded, msg);
    let payload = &frame[ControlFrameHeader::WIRE_LEN..];
    assert_eq!(&payload[42..], &0x1234_5678_9abc_def0u64.to_le_bytes());
    assert!(matches!(
        ControlMessage::decode_payload(header.msg_type, &payload[..42]),
        Err(WireError::BufferTooShort { .. })
    ));
}

#[test]
fn rpc_round_trips_all_control_messages_and_rejects_malformed_frames() {
    let placement = PlacementRecord::assigned(
        JobId::new(2, 9),
        100,
        Attempt(3),
        PlacementEpoch(4),
        0x100,
        0x200,
        1_000,
    );
    let exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: JobId::new(2, 9),
        reason: ExitReason::Signaled,
        worker_id: 100,
        epoch: PlacementEpoch(4),
        attempt: Attempt(3),
        exit_code: 15,
        exited_at_unix_ms: 99_999,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };

    let messages = vec![
        ControlMessage::Ping,
        ControlMessage::Pong {
            shard_id: 2,
            leader_term: LeaderTerm(7),
            log_index: 42,
        },
        ControlMessage::Ack,
        ControlMessage::AppendCreate {
            leader_term: None,
            request: make_create([0x55; 16], 123_456),
            now_unix_ms: 5_000,
        },
        ControlMessage::AppendCreate {
            leader_term: Some(LeaderTerm(3)),
            request: make_create([0x56; 16], 123_456),
            now_unix_ms: 5_001,
        },
        ControlMessage::AppendCreateReply {
            outcome: Some(CreateOutcome {
                job_id: JobId::new(2, 9),
                deduplicated: true,
                log_index: 15,
            }),
            error: None,
        },
        ControlMessage::AppendCreateReply {
            outcome: None,
            error: Some("stale leader term".into()),
        },
        ControlMessage::AppendPlacement {
            leader_term: LeaderTerm(3),
            record: placement,
        },
        ControlMessage::AppendPlacementReply {
            outcome: Some(PlacementOutcome {
                record: placement,
                next_epoch: PlacementEpoch(5),
                log_index: 16,
            }),
            error: None,
        },
        ControlMessage::AppendPlacementReply {
            outcome: None,
            error: Some("job not found".into()),
        },
        ControlMessage::AppendExit {
            leader_term: LeaderTerm(3),
            record: exit,
            result: None,
        },
        ControlMessage::AppendExit {
            leader_term: LeaderTerm(3),
            record: exit,
            result: Some(BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0xDD; 32],
            )),
        },
        ControlMessage::AppendExitReply {
            outcome: Some(ExitOutcome::Recorded {
                record: exit,
                exit_count: 1,
                log_index: 17,
            }),
            error: None,
        },
        ControlMessage::AppendExitReply {
            outcome: Some(ExitOutcome::Deduplicated {
                record: exit,
                exit_count: 1,
            }),
            error: None,
        },
        ControlMessage::AppendExitReply {
            outcome: Some(ExitOutcome::NonTerminalMoved { record: exit }),
            error: None,
        },
        ControlMessage::AppendExitReply {
            outcome: None,
            error: Some("stale exit".into()),
        },
        ControlMessage::PollPendingCreates {
            after_log_index: 10,
            wait_ms: 250,
        },
        ControlMessage::PollPendingCreatesReply {
            log_index: 15,
            leader_term: LeaderTerm(3),
            items: vec![PendingCreate {
                job_id: JobId::new(2, 9),
                log_index: 15,
                request: make_create([0x57; 16], 200_000),
                next_epoch: PlacementEpoch(1),
            }],
        },
        ControlMessage::ReportReady {
            job_id: JobId::new(2, 9),
            attempt: Attempt(3),
            epoch: PlacementEpoch(4),
            ready: true,
            control_endpoint: "127.0.0.1:41234".into(),
            error_code: 0,
            error_message: String::new(),
        },
        ControlMessage::WaitReady {
            job_id: JobId::new(2, 9),
            wait_ms: 5_000,
        },
        ControlMessage::WaitReadyReply {
            found: true,
            job_id: JobId::new(2, 9),
            state: JobState::Running,
            placement: Some(placement),
            ready: true,
            control_endpoint: "127.0.0.1:41234".into(),
            failed_code: 0,
            failed_message: String::new(),
            exit: None,
            exit_count: 0,
        },
        ControlMessage::WaitReadyReply {
            found: true,
            job_id: JobId::new(2, 9),
            state: JobState::Exited,
            placement: None,
            ready: false,
            control_endpoint: String::new(),
            failed_code: -1,
            failed_message: "boom".into(),
            exit: Some(exit),
            exit_count: 1,
        },
        ControlMessage::QueryJob {
            job_id: JobId::new(2, 9),
        },
        ControlMessage::QueryJobReply {
            found: true,
            job_id: JobId::new(2, 9),
            state: JobState::Exited,
            create_request: Some(make_create([0x58; 16], 123_456)),
            placement: Some(placement),
            ready: false,
            control_endpoint: "/run/warden-9.sock".into(),
            failed_code: 0,
            failed_message: String::new(),
            exit: Some(exit),
            exit_count: 1,
            last_snapshot: Some([0x77; 32]),
            last_snapshot_incarnation: 1,
            incarnation: 2,
            result: Some(BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0x88; 32],
            )),
        },
        ControlMessage::QueryJobReply {
            found: false,
            job_id: JobId::new(2, 404),
            state: JobState::Pending,
            create_request: None,
            placement: None,
            ready: false,
            control_endpoint: String::new(),
            failed_code: 0,
            failed_message: String::new(),
            exit: None,
            exit_count: 0,
            last_snapshot: None,
            last_snapshot_incarnation: 0,
            incarnation: 0,
            result: None,
        },
        ControlMessage::ListJobs,
        ControlMessage::ListJobsReply {
            jobs: vec![
                JobSummary {
                    job_id: JobId::new(2, 9),
                    tenant_id: 99,
                    runtime: rvisor_protocol::JobRuntime::Rvisor,
                    tier: JobTier::Spot,
                    preemption_outcome: PreemptionOutcome::Stop,
                    cpu_millis: 1500,
                    memory_mib: 512,
                    state: JobState::Exited,
                    worker_id: 100,
                    attempt: Attempt(3),
                    epoch: PlacementEpoch(4),
                    control_endpoint: "unix:///tmp/none".into(),
                    exit_code: Some(0),
                    exit_reason: Some(ExitReason::Exited),
                },
                JobSummary {
                    job_id: JobId::new(2, 10),
                    tenant_id: 100,
                    runtime: rvisor_protocol::JobRuntime::Bare,
                    tier: JobTier::Batch,
                    preemption_outcome: PreemptionOutcome::Terminate,
                    cpu_millis: 2000,
                    memory_mib: 1024,
                    state: JobState::Running,
                    worker_id: 101,
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(1),
                    control_endpoint: "127.0.0.1:50000".into(),
                    exit_code: None,
                    exit_reason: None,
                },
            ],
        },
        ControlMessage::RegisterWorker {
            worker: WorkerSummary {
                worker_id: 100,
                identity: "worker-a".into(),
                spiffe_uri: "spiffe://rvisor.test/region/us-east/worker/worker-a".into(),
                listen_addr: "127.0.0.1:40000".into(),
                tunnel_addr: "10.0.0.7:45000".into(),
                arch: HostArch::Arm64,
                lease_term: LeaseTerm(5),
                total_cpu_millis: 8_000,
                free_cpu_millis: 6_000,
                total_memory_mib: 16_384,
                free_memory_mib: 12_288,
                reclaimable: false,
                draining: false,
                active_jobs: 4,
            },
        },
        ControlMessage::UnregisterWorker { worker_id: 100 },
        ControlMessage::ListWorkers,
        ControlMessage::ListWorkersReply {
            workers: vec![WorkerSummary {
                worker_id: 100,
                identity: "worker-a".into(),
                spiffe_uri: "spiffe://rvisor.test/region/us-east/worker/worker-a".into(),
                listen_addr: "127.0.0.1:40000".into(),
                tunnel_addr: "10.0.0.7:45000".into(),
                arch: HostArch::Arm64,
                lease_term: LeaseTerm(5),
                total_cpu_millis: 8_000,
                free_cpu_millis: 6_000,
                total_memory_mib: 16_384,
                free_memory_mib: 12_288,
                reclaimable: false,
                draining: false,
                active_jobs: 4,
            }],
        },
        ControlMessage::LiveJobRoots,
        ControlMessage::LiveJobRootsReply {
            roots: vec![
                LiveJobRoot {
                    job_id: JobId::new(2, 9),
                    manifest_blob: Some(BlobId::new(
                        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                        [0xAA; 32],
                    )),
                    spec_blob: Some(BlobId::new(
                        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                        [0xBB; 32],
                    )),
                    result_blob: Some(BlobId::new(
                        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                        [0xEE; 32],
                    )),
                },
                LiveJobRoot {
                    job_id: JobId::new(2, 10),
                    manifest_blob: None,
                    spec_blob: None,
                    result_blob: None,
                },
            ],
        },
        ControlMessage::RecordManifestOwner {
            job_id: JobId::new(2, 9),
            manifest: [0xCC; 32],
            capture_incarnation: 1,
        },
        ControlMessage::RecordManifestOwnerReply { error: None },
        ControlMessage::RecordManifestOwnerReply {
            error: Some("job not found".into()),
        },
        ControlMessage::ManifestOwned {
            tenant_id: 99,
            manifest: [0xCC; 32],
        },
        ControlMessage::ManifestOwnedReply { owned: true },
        ControlMessage::ManifestOwnedReply { owned: false },
        ControlMessage::GetShardCapabilities,
        ControlMessage::ShardCapabilitiesReply {
            supported_version: SHARD_SM_VERSION_V2,
            effective_version: SHARD_SM_VERSION_V2,
        },
        ControlMessage::Error {
            message: "not leader (term=3, hint=Some(2), leader_rpc=127.0.0.1:7002)".into(),
        },
    ];

    for (i, msg) in messages.iter().enumerate() {
        let corr = (i as u64) + 100;
        let encoded = msg.encode_frame(corr).unwrap();
        assert_eq!(&encoded[0..4], &CONTROL_FRAME_MAGIC);
        let (hdr, decoded) = ControlMessage::decode_frame(&encoded).unwrap();
        assert_eq!(hdr.correlation_id, corr);
        assert_eq!(decoded, *msg);

        // Stream read/write helper round-trip.
        let mut wire = Vec::new();
        write_control_frame(&mut wire, corr, msg).unwrap();
        let mut reader = IoCursor::new(wire);
        let (stream_hdr, stream_msg) = read_control_frame(&mut reader).unwrap();
        assert_eq!(stream_hdr, hdr);
        assert_eq!(stream_msg, *msg);
    }

    // Invalid magic.
    let mut bad_magic = ControlMessage::Ping.encode_frame(1).unwrap();
    bad_magic[0..4].copy_from_slice(&FRAME_MAGIC); // "RVSP" instead of "RVSC"
    assert!(matches!(
        ControlMessage::decode_frame(&bad_magic),
        Err(WireError::InvalidMagic(m)) if m == FRAME_MAGIC
    ));

    // Unsupported version (including old v1 and future v99).
    for bad_version in [1u16, 99u16] {
        let mut bad_ver = ControlMessage::Ping.encode_frame(1).unwrap();
        bad_ver[4..6].copy_from_slice(&bad_version.to_le_bytes());
        assert!(matches!(
            ControlMessage::decode_frame(&bad_ver),
            Err(WireError::UnsupportedVersion(v)) if v == bad_version
        ));
    }

    // Truncated header and truncated payload.
    let pong = ControlMessage::Pong {
        shard_id: 1,
        leader_term: LeaderTerm(2),
        log_index: 3,
    }
    .encode_frame(1)
    .unwrap();
    assert!(matches!(
        ControlMessage::decode_frame(&pong[..10]),
        Err(WireError::BufferTooShort { .. })
    ));
    assert!(matches!(
        ControlMessage::decode_frame(&pong[..pong.len() - 1]),
        Err(WireError::BufferTooShort { .. })
    ));
    assert!(matches!(
        read_control_frame(&mut IoCursor::new(&pong[..pong.len() - 2])),
        Err(RpcError::Io(_))
    ));

    // Trailing bytes inside payload.
    let mut trailing = ControlMessage::Ping.encode_frame(1).unwrap();
    trailing[8..12].copy_from_slice(&1u32.to_le_bytes());
    trailing.push(0x00);
    assert!(matches!(
        ControlMessage::decode_frame(&trailing),
        Err(WireError::TrailingBytes(1))
    ));

    // Oversized frame rejected before allocation in stream reader.
    let huge_hdr = ControlFrameHeader {
        version: rvisor_infra_log::rpc::CONTROL_PROTOCOL_VERSION,
        msg_type: 1,
        payload_len: MAX_CONTROL_FRAME_PAYLOAD + 1,
        correlation_id: 1,
    }
    .encode();
    assert!(matches!(
        read_control_frame(&mut IoCursor::new(huge_hdr)),
        Err(RpcError::FrameTooLarge { .. })
    ));
}

#[test]
fn rpc_multiplexes_rvsc_and_rvsp_on_same_ephemeral_tcp_listener() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let shared_log = SharedShardLog::new(ShardLog::in_memory(3, LeaderTerm(4)));
    let server_log = shared_log.clone();

    let server = thread::spawn(move || {
        let mut saw_control = false;
        let mut saw_worker = false;
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut magic = [0u8; 4];
            stream.read_exact(&mut magic).unwrap();
            if magic == CONTROL_FRAME_MAGIC {
                handle_control_stream(stream, true, &server_log).unwrap();
                saw_control = true;
            } else if magic == FRAME_MAGIC {
                let mut rest = [0u8; FrameHeader::WIRE_LEN - 4];
                stream.read_exact(&mut rest).unwrap();
                let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
                hdr_buf[0..4].copy_from_slice(&magic);
                hdr_buf[4..20].copy_from_slice(&rest);
                let hdr = FrameHeader::decode(&hdr_buf).unwrap();
                let mut payload = vec![0u8; hdr.payload_len as usize];
                stream.read_exact(&mut payload).unwrap();
                let msg =
                    WorkerMessage::decode_payload(hdr.version, hdr.msg_type, &payload).unwrap();
                assert!(matches!(msg, WorkerMessage::JoinRequest(_)));
                let ack = WorkerMessage::ExitAck {
                    job_id: JobId::new(3, 1),
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(1),
                };
                stream
                    .write_all(&ack.encode_frame(hdr.correlation_id).unwrap())
                    .unwrap();
                saw_worker = true;
            } else {
                panic!("unexpected magic: {magic:?}");
            }
        }
        assert!(saw_control && saw_worker);
    });

    // Client 1: RVSC control RPC handled directly via `handle_control_stream(..., true, ...)`.
    {
        let mut s = TcpStream::connect(addr).unwrap();
        write_control_frame(&mut s, 42, &ControlMessage::Ping).unwrap();
        let (hdr, reply) = read_control_frame(&mut s).unwrap();
        assert_eq!(hdr.correlation_id, 42);
        assert_eq!(
            reply,
            ControlMessage::Pong {
                shard_id: 3,
                leader_term: LeaderTerm(4),
                log_index: 0,
            }
        );
    }

    // Client 2: RVSP worker protocol on the same port.
    {
        let mut s = TcpStream::connect(addr).unwrap();
        let join = WorkerMessage::JoinRequest(JoinRequest {
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
            identity: "mux-worker".into(),
            listen_addr: "127.0.0.1:0".into(),
            tunnel_addr: String::new(),
            probe: HostProbe {
                arch: HostArch::X86_64,
                cpu_feature_fingerprint: [0; 32],
                total_memory_mib: 4096,
                total_cpu_millis: 2000,
                has_kvm: false,
                vivid: false,
                vivid_partial_restore: false,
                reclaimable: false,
                reclaim_notice_ms: 0,
                gpu_count: 0,
                kernel_major: 6,
                kernel_minor: 6,
                page_size_bytes: 4096,
                user_va_bits: 47,
                warden_build_digest: [0; 32],
                gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
                gpu_classes: Vec::new(),
                vivid_machine_view_digest: [0; 32],
                vivid_cpu_tags: Vec::new(),
            },
        });
        s.write_all(&join.encode_frame(7).unwrap()).unwrap();
        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
        s.read_exact(&mut hdr_buf).unwrap();
        let hdr = FrameHeader::decode(&hdr_buf).unwrap();
        let mut payload = vec![0u8; hdr.payload_len as usize];
        s.read_exact(&mut payload).unwrap();
        let resp = WorkerMessage::decode_payload(hdr.version, hdr.msg_type, &payload).unwrap();
        assert_eq!(
            resp,
            WorkerMessage::ExitAck {
                job_id: JobId::new(3, 1),
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
            }
        );
    }

    server.join().unwrap();
}

#[test]
fn leader_term_future_and_non_monotonic_advance_rejected() {
    let mut log = ShardLog::in_memory(0, LeaderTerm(5));

    // Advance to same or lower term rejected.
    assert!(matches!(
        log.advance_leader_term(LeaderTerm(5)).unwrap_err(),
        LogError::StaleLeaderTerm {
            current: LeaderTerm(5),
            got: LeaderTerm(5)
        }
    ));
    assert!(matches!(
        log.advance_leader_term(LeaderTerm(4)).unwrap_err(),
        LogError::StaleLeaderTerm {
            current: LeaderTerm(5),
            got: LeaderTerm(4)
        }
    ));

    // Appending with a future term (without advancing explicitly) is rejected.
    assert!(matches!(
        log.append_create(LeaderTerm(6), make_create([0x51; 16], 10_000), 1_000)
            .unwrap_err(),
        LogError::FutureLeaderTerm {
            current: LeaderTerm(5),
            got: LeaderTerm(6)
        }
    ));
    assert_eq!(log.job_count(), 0);
}

#[test]
fn snapshot_corruption_wrong_shard_and_buffered_drop_flush() {
    let tmp = tempdir("rvisor-n1-snap-err");
    let term = LeaderTerm(1);

    // Buffered mode flushes on drop so reopening recovers committed records.
    {
        let mut cfg = ShardLogConfig::persistent(tmp.path(), 3, term);
        cfg.sync_mode = SyncMode::Buffered;
        let mut log = ShardLog::open_with_config(cfg).unwrap();
        log.append_create(term, make_create([0x61; 16], 10_000), 1_000)
            .unwrap();
        // Drop without calling sync() explicitly.
    }

    // Wrong shard rejected on reopen.
    let wrong = ShardLog::open(tmp.path(), 4, term).err().unwrap();
    assert!(matches!(
        wrong,
        LogError::WrongShard {
            expected: 4,
            got: 3
        }
    ));

    // Correct shard recovers the dropped buffered record.
    let log = ShardLog::open(tmp.path(), 3, term).unwrap();
    assert_eq!(log.job_count(), 1);
    let snap = log.encode_snapshot().unwrap();
    drop(log);

    // Snapshot corruption checks: bad magic, bad version, bad CRC, truncated.
    let mut bad_magic = snap.clone();
    bad_magic[0] = b'X';
    assert!(matches!(
        ShardLog::from_snapshot(&bad_magic).err().unwrap(),
        LogError::Corruption(_)
    ));

    for other in [1u16, 2, 4, 9] {
        let mut bad_ver = snap.clone();
        bad_ver[4..6].copy_from_slice(&other.to_le_bytes());
        assert!(matches!(
            ShardLog::from_snapshot(&bad_ver).err().unwrap(),
            LogError::Corruption(ref m) if m.contains("unsupported snapshot format version")
        ));
    }

    let mut bad_crc = snap.clone();
    let last = bad_crc.len() - 1;
    bad_crc[last] ^= 0x01;
    assert!(matches!(
        ShardLog::from_snapshot(&bad_crc).err().unwrap(),
        LogError::Corruption(_)
    ));

    assert!(matches!(
        ShardLog::from_snapshot(&snap[..12]).err().unwrap(),
        LogError::Corruption(_)
    ));
}

#[test]
fn rpc_rejects_invalid_discriminants_and_utf8() {
    // Unknown msg_type.
    let bad_type = ControlFrameHeader {
        version: rvisor_infra_log::rpc::CONTROL_PROTOCOL_VERSION,
        msg_type: 999,
        payload_len: 0,
        correlation_id: 1,
    }
    .encode();
    assert!(matches!(
        ControlMessage::decode_frame(&bad_type),
        Err(WireError::InvalidDiscriminant {
            field: "control_frame_header.msg_type",
            value: 999
        })
    ));

    // Invalid AppendExitReply outcome_kind discriminant (msg_type = 9).
    assert!(matches!(
        ControlMessage::decode_payload(9, &[42]),
        Err(WireError::InvalidDiscriminant {
            field: "append_exit_reply.outcome_kind",
            value: 42
        })
    ));

    // Invalid UTF-8 in AppendCreateReply error string (msg_type = 5: outcome=0, error=1, len=2, 0xFF, 0xFE).
    let bad_utf8 = [0u8, 1, 2, 0, 0xFF, 0xFE];
    assert!(matches!(
        ControlMessage::decode_payload(5, &bad_utf8),
        Err(WireError::InvalidField("append_create_reply.error"))
    ));

    // Invalid bool discriminant uses "job" wire field name (QueryJobReply msg_type = 16).
    assert!(matches!(
        ControlMessage::decode_payload(16, &[9u8]),
        Err(WireError::InvalidDiscriminant {
            field: "query_job_reply.found",
            value: 9
        })
    ));

    // read_frame_after_magic rejects wrong magic immediately.
    let mut empty = IoCursor::new(Vec::<u8>::new());
    assert!(matches!(
        read_frame_after_magic(&mut empty, *b"RVSP"),
        Err(RpcError::Wire(WireError::InvalidMagic(m))) if m == *b"RVSP"
    ));
}

// ---------------------------------------------------------------------------
// Critic Regression Tests (#1 - #10)
// ---------------------------------------------------------------------------

fn test_crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn build_snapshot(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(24 + payload.len());
    out.extend_from_slice(b"RVSS");
    out.extend_from_slice(&3u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    out.extend_from_slice(&test_crc32(payload).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn build_wal(shard_id: u16, initial_term: u64, records: &[(u64, u8, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"RVWL");
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&shard_id.to_le_bytes());
    out.extend_from_slice(&initial_term.to_le_bytes());
    for (log_index, kind, payload) in records {
        let mut body = Vec::with_capacity(12 + payload.len());
        body.extend_from_slice(&log_index.to_le_bytes());
        body.push(*kind);
        body.extend_from_slice(&[0u8; 3]);
        body.extend_from_slice(payload);
        let crc = test_crc32(&body);
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&body);
    }
    out
}

#[test]
fn critic_1_resume_unknown_job_id_rejected_without_bricking_next_sequence() {
    let shard = 2;
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(shard, term);

    let huge_target = JobId::new(shard, u64::MAX - 1);
    let err = log
        .append_create(term, make_resume([0x11; 16], huge_target, 10_000), 1_000)
        .unwrap_err();
    assert!(matches!(err, LogError::JobNotFound(id) if id == huge_target));
    assert_eq!(log.next_sequence(), 1);
    assert_eq!(log.job_count(), 0);

    let missing_target = JobId::new(shard, 42);
    let err2 = log
        .append_create(term, make_resume([0x12; 16], missing_target, 10_000), 1_000)
        .unwrap_err();
    assert!(matches!(err2, LogError::JobNotFound(id) if id == missing_target));
    assert_eq!(log.next_sequence(), 1);

    // Subsequent creates continue allocating monotonically from 1.
    let c1 = log
        .append_create(term, make_create([0x13; 16], 10_000), 1_000)
        .unwrap();
    let c2 = log
        .append_create(term, make_create([0x14; 16], 10_000), 1_000)
        .unwrap();
    assert_eq!(c1.job_id, JobId::new(shard, 1));
    assert_eq!(c2.job_id, JobId::new(shard, 2));
    assert_eq!(log.next_sequence(), 3);
}

#[test]
fn critic_3_from_snapshot_rejects_payload_len_and_count_overflows() {
    // payload_len = u64::MAX and u64::MAX - 10 must return Corruption (never wrap or panic).
    for bad_len in [u64::MAX, u64::MAX - 10, u64::MAX - 24] {
        let mut hdr = [0u8; 24];
        hdr[0..4].copy_from_slice(b"RVSS");
        hdr[4..6].copy_from_slice(&3u16.to_le_bytes());
        hdr[8..16].copy_from_slice(&bad_len.to_le_bytes());
        let err = ShardLog::from_snapshot(&hdr).err().unwrap();
        assert!(
            matches!(err, LogError::Corruption(_)),
            "expected Corruption for payload_len={bad_len}, got: {err:?}"
        );
    }

    // Valid CRC with absurd dedup_count = u64::MAX.
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u16.to_le_bytes()); // shard_id
    payload.extend_from_slice(&0u16.to_le_bytes()); // reserved
    payload.extend_from_slice(&1u64.to_le_bytes()); // leader_term
    payload.extend_from_slice(&1u64.to_le_bytes()); // next_sequence
    payload.extend_from_slice(&0u64.to_le_bytes()); // log_index
    payload.extend_from_slice(&u64::MAX.to_le_bytes()); // dedup_count
    let snap = build_snapshot(&payload);
    assert!(matches!(
        ShardLog::from_snapshot(&snap).err().unwrap(),
        LogError::Corruption(_)
    ));

    // Valid CRC with absurd job_count = u64::MAX.
    let mut payload2 = Vec::new();
    payload2.extend_from_slice(&0u16.to_le_bytes()); // shard_id
    payload2.extend_from_slice(&0u16.to_le_bytes()); // reserved
    payload2.extend_from_slice(&1u64.to_le_bytes()); // leader_term
    payload2.extend_from_slice(&1u64.to_le_bytes()); // next_sequence
    payload2.extend_from_slice(&0u64.to_le_bytes()); // log_index
    payload2.extend_from_slice(&0u64.to_le_bytes()); // dedup_count = 0
    payload2.extend_from_slice(&u64::MAX.to_le_bytes()); // job_count = u64::MAX
    let snap2 = build_snapshot(&payload2);
    assert!(matches!(
        ShardLog::from_snapshot(&snap2).err().unwrap(),
        LogError::Corruption(_)
    ));
}

#[test]
fn critic_5_move_helpers_enforce_leader_term_and_wrong_shard_before_intent_checks() {
    let shard = 1;
    let term1 = LeaderTerm(1);
    let term2 = LeaderTerm(2);
    let term3 = LeaderTerm(3);
    let mut log = ShardLog::in_memory(shard, term1);

    let jid = log
        .append_create(term1, make_create([0x21; 16], 10_000), 1_000)
        .unwrap()
        .job_id;
    log.append_placement(
        term1,
        PlacementRecord::assigned(jid, 10, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
    )
    .unwrap();

    // Leader 1 opens a move intent at Term(1).
    log.begin_move(term1, jid, 20, Attempt(1), 1, 2).unwrap();

    // Leader 2 takes over at Term(2), auto-aborting the open move intent.
    let aborted = log.advance_leader_term(term2).unwrap();
    assert_eq!(aborted.len(), 1);
    assert_eq!(log.open_move_intent(jid), None);

    // Deposed leader 1 calling begin_move / commit_move / abort_move MUST receive
    // StaleLeaderTerm (never NoOpenMoveIntent!).
    assert!(matches!(
        log.begin_move(term1, jid, 30, Attempt(1), 1, 3)
            .unwrap_err(),
        LogError::StaleLeaderTerm {
            current: LeaderTerm(2),
            got: LeaderTerm(1)
        }
    ));
    assert!(matches!(
        log.commit_move(term1, jid).unwrap_err(),
        LogError::StaleLeaderTerm {
            current: LeaderTerm(2),
            got: LeaderTerm(1)
        }
    ));
    assert!(matches!(
        log.abort_move(term1, jid).unwrap_err(),
        LogError::StaleLeaderTerm {
            current: LeaderTerm(2),
            got: LeaderTerm(1)
        }
    ));

    // Future leader term also checked first.
    assert!(matches!(
        log.begin_move(term3, jid, 30, Attempt(1), 1, 3)
            .unwrap_err(),
        LogError::FutureLeaderTerm {
            current: LeaderTerm(2),
            got: LeaderTerm(3)
        }
    ));
    assert!(matches!(
        log.commit_move(term3, jid).unwrap_err(),
        LogError::FutureLeaderTerm {
            current: LeaderTerm(2),
            got: LeaderTerm(3)
        }
    ));
    assert!(matches!(
        log.abort_move(term3, jid).unwrap_err(),
        LogError::FutureLeaderTerm {
            current: LeaderTerm(2),
            got: LeaderTerm(3)
        }
    ));

    // Wrong shard checked before missing job / missing move intent.
    let wrong_jid = JobId::new(9, 1);
    assert!(matches!(
        log.begin_move(term2, wrong_jid, 30, Attempt(1), 1, 3)
            .unwrap_err(),
        LogError::WrongShard {
            expected: 1,
            got: 9
        }
    ));
    assert!(matches!(
        log.commit_move(term2, wrong_jid).unwrap_err(),
        LogError::WrongShard {
            expected: 1,
            got: 9
        }
    ));
    assert!(matches!(
        log.abort_move(term2, wrong_jid).unwrap_err(),
        LogError::WrongShard {
            expected: 1,
            got: 9
        }
    ));
}

#[test]
fn critic_6_wal_replay_rejects_zero_index_non_monotonic_wrong_shard_and_moved_exit() {
    let shard = 0;
    let term = LeaderTerm(1);

    // 1. WAL record with log_index == 0 rejected unconditionally.
    {
        let tmp = tempdir("rvisor-critic6-wal-zero");
        let wal = build_wal(shard, 1, &[(0, 4, 2u64.to_le_bytes().to_vec())]);
        fs::write(tmp.path().join("wal.log"), wal).unwrap();
        assert!(matches!(
            ShardLog::open(tmp.path(), shard, term).err().unwrap(),
            LogError::Corruption(_)
        ));
    }

    // 2. Non-monotonic skipped WAL records (<= snapshot_index) rejected.
    {
        let tmp = tempdir("rvisor-critic6-wal-nonmono-skip");
        let mut log = ShardLog::in_memory(shard, term);
        log.append_create(term, make_create([0x31; 16], 10_000), 1_000)
            .unwrap();
        log.append_create(term, make_create([0x32; 16], 10_000), 1_000)
            .unwrap();
        let snap = log.encode_snapshot().unwrap();
        fs::write(tmp.path().join("snapshot.bin"), snap).unwrap();

        // Two WAL records <= snapshot_index(2), but out of order: index 2 then index 1.
        let wal = build_wal(
            shard,
            1,
            &[
                (2, 4, 2u64.to_le_bytes().to_vec()),
                (1, 4, 3u64.to_le_bytes().to_vec()),
            ],
        );
        fs::write(tmp.path().join("wal.log"), wal).unwrap();
        assert!(matches!(
            ShardLog::open(tmp.path(), shard, term).err().unwrap(),
            LogError::Corruption(_)
        ));
    }

    // 3. WAL record <= snapshot_index AFTER a post-snapshot record rejected.
    {
        let tmp = tempdir("rvisor-critic6-wal-late-skip");
        let mut log = ShardLog::in_memory(shard, term);
        log.append_create(term, make_create([0x33; 16], 10_000), 1_000)
            .unwrap();
        log.append_create(term, make_create([0x34; 16], 10_000), 1_000)
            .unwrap();
        let snap = log.encode_snapshot().unwrap();
        fs::write(tmp.path().join("snapshot.bin"), snap).unwrap();

        let wal = build_wal(
            shard,
            1,
            &[
                (3, 4, 2u64.to_le_bytes().to_vec()),
                (2, 4, 3u64.to_le_bytes().to_vec()),
            ],
        );
        fs::write(tmp.path().join("wal.log"), wal).unwrap();
        assert!(matches!(
            ShardLog::open(tmp.path(), shard, term).err().unwrap(),
            LogError::Corruption(_)
        ));
    }

    // 4. WAL Placement record for wrong shard rejected.
    {
        let tmp = tempdir("rvisor-critic6-wal-place-shard");
        let mut create_payload = Vec::new();
        create_payload.extend_from_slice(&JobId::new(shard, 1).to_le_bytes());
        create_payload.extend_from_slice(&make_create([0x35; 16], 10_000).encode().unwrap());
        let bad_place = PlacementRecord::assigned(
            JobId::new(9, 1), // wrong shard!
            10,
            Attempt(1),
            PlacementEpoch(1),
            1,
            1,
            1_000,
        )
        .encode()
        .unwrap()
        .to_vec();
        let wal = build_wal(shard, 1, &[(1, 1, create_payload), (2, 2, bad_place)]);
        fs::write(tmp.path().join("wal.log"), wal).unwrap();
        assert!(matches!(
            ShardLog::open(tmp.path(), shard, term).err().unwrap(),
            LogError::Corruption(_)
        ));
    }

    // 5. WAL Exit record for wrong shard AND a stop (`Moved`) for a placement that is not current.
    for (label, exit_rec) in [
        (
            "wrong-shard",
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: JobId::new(7, 1),
                reason: ExitReason::Exited,
                worker_id: 10,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        ),
        (
            "moved-stale-placement",
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: JobId::new(shard, 1),
                reason: ExitReason::Moved,
                worker_id: 11,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        ),
    ] {
        let tmp = tempdir(&format!("rvisor-critic6-wal-exit-{label}"));
        let mut create_payload = Vec::new();
        create_payload.extend_from_slice(&JobId::new(shard, 1).to_le_bytes());
        create_payload.extend_from_slice(&make_create([0x36; 16], 10_000).encode().unwrap());
        let place = PlacementRecord::assigned(
            JobId::new(shard, 1),
            10,
            Attempt(1),
            PlacementEpoch(1),
            1,
            1,
            1_000,
        )
        .encode()
        .unwrap()
        .to_vec();
        let mut bad_exit = exit_rec.encode().unwrap().to_vec();
        bad_exit.push(0);
        let wal = build_wal(
            shard,
            1,
            &[(1, 1, create_payload), (2, 2, place), (3, 3, bad_exit)],
        );
        fs::write(tmp.path().join("wal.log"), wal).unwrap();
        match ShardLog::open(tmp.path(), shard, term).err().unwrap() {
            LogError::Corruption(msg) => assert!(
                !msg.contains("payload"),
                "WAL exit case {label} must fail in replay, not on its length: {msg}"
            ),
            other => panic!("expected Corruption for WAL exit case {label}, got {other:?}"),
        }
    }
}

#[test]
fn critic_6_from_snapshot_rejects_invariant_violations() {
    let shard = 2u16;
    let jid1 = JobId::new(shard, 1);
    let req1 = make_create([0x41; 16], 10_000);
    let assigned1 = PlacementRecord::assigned(jid1, 10, Attempt(1), PlacementEpoch(1), 1, 1, 1_000);
    let intent1 = PlacementRecord {
        kind: PlacementKind::MoveIntent,
        epoch: PlacementEpoch(2),
        worker_id: 20,
        ..assigned1
    };

    struct SnapJobSpec {
        jid: JobId,
        state: JobState,
        next_epoch: u64,
        exit_count: u64,
        incarnation: u64,
        req: JobCreateRequest,
        cur_p: Option<PlacementRecord>,
        open_m: Option<PlacementRecord>,
        last_e: Option<ExitRecord>,
    }

    fn make_snap_bytes(
        shard: u16,
        next_sequence: u64,
        dedup: &[([u8; 16], JobId, u64)],
        jobs: &[SnapJobSpec],
    ) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&shard.to_le_bytes());
        p.extend_from_slice(&0u16.to_le_bytes());
        p.extend_from_slice(&1u64.to_le_bytes()); // leader_term
        p.extend_from_slice(&next_sequence.to_le_bytes());
        p.extend_from_slice(&1u64.to_le_bytes()); // log_index
        p.extend_from_slice(&(dedup.len() as u64).to_le_bytes());
        for (req_id, jid, dl) in dedup {
            p.extend_from_slice(req_id);
            p.extend_from_slice(&jid.to_le_bytes());
            p.extend_from_slice(&dl.to_le_bytes());
        }
        p.extend_from_slice(&(jobs.len() as u64).to_le_bytes());
        for job in jobs {
            p.extend_from_slice(&job.jid.to_le_bytes());
            p.push(job.state as u8);
            let mut flags = 0u8;
            if job.cur_p.is_some() {
                flags |= 0x01;
            }
            if job.open_m.is_some() {
                flags |= 0x02;
            }
            if job.last_e.is_some() {
                flags |= 0x04;
            }
            p.push(flags);
            p.extend_from_slice(&job.next_epoch.to_le_bytes());
            p.extend_from_slice(&job.exit_count.to_le_bytes());
            p.extend_from_slice(&0u64.to_le_bytes()); // total_exits
            p.extend_from_slice(&job.incarnation.to_le_bytes());
            p.extend_from_slice(&1u64.to_le_bytes()); // created_log_index
            p.extend_from_slice(&1u64.to_le_bytes()); // updated_log_index
            p.extend_from_slice(&job.req.encode().unwrap());
            if let Some(cp) = &job.cur_p {
                p.extend_from_slice(&cp.encode().unwrap());
            }
            if let Some(om) = &job.open_m {
                p.extend_from_slice(&om.encode().unwrap());
            }
            if let Some(le) = &job.last_e {
                p.extend_from_slice(&le.encode().unwrap());
            }
        }
        build_snapshot(&p)
    }

    // 1. next_sequence == 0
    let s1 = make_snap_bytes(shard, 0, &[], &[]);
    assert!(matches!(
        ShardLog::from_snapshot(&s1).err().unwrap(),
        LogError::Corruption(_)
    ));

    // 2. Pending job with open_move_intent.is_some()
    let s2 = make_snap_bytes(
        shard,
        2,
        &[],
        &[SnapJobSpec {
            jid: jid1,
            state: JobState::Pending,
            next_epoch: 3,
            exit_count: 0,
            incarnation: 1,
            req: req1,
            cur_p: None,
            open_m: Some(intent1),
            last_e: None,
        }],
    );
    assert!(matches!(
        ShardLog::from_snapshot(&s2).err().unwrap(),
        LogError::Corruption(_)
    ));

    // 3. Duplicate job sequence
    let s3 = make_snap_bytes(
        shard,
        2,
        &[],
        &[
            SnapJobSpec {
                jid: jid1,
                state: JobState::Pending,
                next_epoch: 1,
                exit_count: 0,
                incarnation: 1,
                req: req1,
                cur_p: None,
                open_m: None,
                last_e: None,
            },
            SnapJobSpec {
                jid: jid1,
                state: JobState::Pending,
                next_epoch: 1,
                exit_count: 0,
                incarnation: 1,
                req: req1,
                cur_p: None,
                open_m: None,
                last_e: None,
            },
        ],
    );
    assert!(matches!(
        ShardLog::from_snapshot(&s3).err().unwrap(),
        LogError::Corruption(_)
    ));

    // 4. current_placement with wrong PlacementKind (MoveIntent instead of Assigned)
    let s4 = make_snap_bytes(
        shard,
        2,
        &[],
        &[SnapJobSpec {
            jid: jid1,
            state: JobState::Placed,
            next_epoch: 3,
            exit_count: 0,
            incarnation: 1,
            req: req1,
            cur_p: Some(intent1),
            open_m: None,
            last_e: None,
        }],
    );
    assert!(matches!(
        ShardLog::from_snapshot(&s4).err().unwrap(),
        LogError::Corruption(_)
    ));

    // 5. current_placement with mismatched job_id
    let wrong_job_place = PlacementRecord {
        job_id: JobId::new(shard, 99),
        ..assigned1
    };
    let s5 = make_snap_bytes(
        shard,
        2,
        &[],
        &[SnapJobSpec {
            jid: jid1,
            state: JobState::Placed,
            next_epoch: 2,
            exit_count: 0,
            incarnation: 1,
            req: req1,
            cur_p: Some(wrong_job_place),
            open_m: None,
            last_e: None,
        }],
    );
    assert!(matches!(
        ShardLog::from_snapshot(&s5).err().unwrap(),
        LogError::Corruption(_)
    ));

    // 6. open_move_intent with wrong PlacementKind (Assigned instead of MoveIntent)
    let s6 = make_snap_bytes(
        shard,
        2,
        &[],
        &[SnapJobSpec {
            jid: jid1,
            state: JobState::Placed,
            next_epoch: 3,
            exit_count: 0,
            incarnation: 1,
            req: req1,
            cur_p: Some(assigned1),
            open_m: Some(assigned1),
            last_e: None,
        }],
    );
    assert!(matches!(
        ShardLog::from_snapshot(&s6).err().unwrap(),
        LogError::Corruption(_)
    ));

    // 7. open_move_intent with mismatched job_id
    let wrong_intent = PlacementRecord {
        job_id: JobId::new(shard, 99),
        ..intent1
    };
    let s7 = make_snap_bytes(
        shard,
        2,
        &[],
        &[SnapJobSpec {
            jid: jid1,
            state: JobState::Placed,
            next_epoch: 3,
            exit_count: 0,
            incarnation: 1,
            req: req1,
            cur_p: Some(assigned1),
            open_m: Some(wrong_intent),
            last_e: None,
        }],
    );
    assert!(matches!(
        ShardLog::from_snapshot(&s7).err().unwrap(),
        LogError::Corruption(_)
    ));

    // 8. Dedup entry with wrong shard
    let s8 = make_snap_bytes(shard, 2, &[([0x91; 16], JobId::new(9, 1), 10_000)], &[]);
    assert!(matches!(
        ShardLog::from_snapshot(&s8).err().unwrap(),
        LogError::Corruption(_)
    ));

    // 9. Dedup entry with sequence == 0
    let s9 = make_snap_bytes(shard, 2, &[([0x92; 16], JobId::new(shard, 0), 10_000)], &[]);
    assert!(matches!(
        ShardLog::from_snapshot(&s9).err().unwrap(),
        LogError::Corruption(_)
    ));

    // 10. Dedup entry with sequence >= next_sequence
    let s10 = make_snap_bytes(shard, 2, &[([0x93; 16], JobId::new(shard, 2), 10_000)], &[]);
    assert!(matches!(
        ShardLog::from_snapshot(&s10).err().unwrap(),
        LogError::Corruption(_)
    ));
}

#[test]
fn critic_7_live_job_roots_tracks_pending_placed_zero_digests_exit_and_resume() {
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(0, term);
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);

    // Job 1 (Pending): both manifest and spec non-zero.
    let mut req1 = make_create([0x71; 16], 50_000);
    req1.manifest_digest = [0xA1; 32];
    req1.spec_digest = [0xB1; 32];
    let j1 = log.append_create(term, req1, 1_000).unwrap().job_id;

    // Job 2 (Placed): manifest zero, spec non-zero.
    let mut req2 = make_create([0x72; 16], 50_000);
    req2.manifest_digest = [0u8; 32];
    req2.spec_digest = [0xB2; 32];
    let j2 = log.append_create(term, req2, 1_000).unwrap().job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(j2, 10, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
    )
    .unwrap();

    // Job 3 (Placed): both digests zero (cold-boot empty tag).
    let mut req3 = make_create([0x73; 16], 50_000);
    req3.blob_tag = BlobTag(0);
    req3.manifest_digest = [0u8; 32];
    req3.spec_digest = [0u8; 32];
    let j3 = log.append_create(term, req3, 1_000).unwrap().job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(j3, 10, Attempt(1), PlacementEpoch(1), 1, 2, 1_000),
    )
    .unwrap();

    let mut roots = log.live_job_roots();
    roots.sort_by_key(|r| r.job_id);
    assert_eq!(
        roots,
        vec![
            LiveJobRoot {
                job_id: j1,
                manifest_blob: Some(BlobId::new(tag, [0xA1; 32])),
                spec_blob: Some(BlobId::new(tag, [0xB1; 32])),
                result_blob: None,
            },
            LiveJobRoot {
                job_id: j2,
                manifest_blob: None,
                spec_blob: Some(BlobId::new(tag, [0xB2; 32])),
                result_blob: None,
            },
            LiveJobRoot {
                job_id: j3,
                manifest_blob: None,
                spec_blob: None,
                result_blob: None,
            },
        ]
    );

    // Exited job is excluded from live_job_roots().
    log.append_exit(
        term,
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id: j2,
            reason: ExitReason::Moved,
            worker_id: 10,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 2_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
    )
    .unwrap();
    let mut after_exit = log.live_job_roots();
    after_exit.sort_by_key(|r| r.job_id);
    assert_eq!(after_exit.len(), 2);
    assert!(after_exit.iter().all(|r| r.job_id != j2));

    // Resuming job 2 with new digests re-adds it with the updated roots!
    let mut resume2 = make_resume([0x74; 16], j2, 50_000);
    resume2.manifest_digest = [0xC2; 32];
    resume2.spec_digest = [0xD2; 32];
    log.append_create(term, resume2, 3_000).unwrap();

    let mut after_resume = log.live_job_roots();
    after_resume.sort_by_key(|r| r.job_id);
    assert_eq!(after_resume.len(), 3);
    assert_eq!(
        after_resume[1],
        LiveJobRoot {
            job_id: j2,
            manifest_blob: Some(BlobId::new(tag, [0xC2; 32])),
            spec_blob: Some(BlobId::new(tag, [0xD2; 32])),
            result_blob: None,
        }
    );
}

#[test]
fn critic_8_move_aborted_validates_worker_attempt_and_epoch_against_open_intent() {
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(0, term);
    let jid = log
        .append_create(term, make_create([0x81; 16], 10_000), 1_000)
        .unwrap()
        .job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(jid, 10, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
    )
    .unwrap();
    let intent = log.begin_move(term, jid, 20, Attempt(2), 1, 2).unwrap();

    // Wrong worker_id -> MoveIntentMismatch.
    let bad_worker = PlacementRecord {
        kind: PlacementKind::MoveAborted,
        worker_id: 99,
        ..intent
    };
    assert!(matches!(
        log.append_placement(term, bad_worker).unwrap_err(),
        LogError::MoveIntentMismatch { .. }
    ));

    // Wrong attempt -> MoveIntentMismatch.
    let bad_attempt = PlacementRecord {
        kind: PlacementKind::MoveAborted,
        attempt: Attempt(9),
        ..intent
    };
    assert!(matches!(
        log.append_placement(term, bad_attempt).unwrap_err(),
        LogError::MoveIntentMismatch { .. }
    ));

    // Wrong epoch -> MoveIntentMismatch.
    let bad_epoch = PlacementRecord {
        kind: PlacementKind::MoveAborted,
        epoch: PlacementEpoch(99),
        ..intent
    };
    assert!(matches!(
        log.append_placement(term, bad_epoch).unwrap_err(),
        LogError::MoveIntentMismatch { .. }
    ));

    // Intent is still open after rejected aborts.
    assert_eq!(log.open_move_intent(jid), Some(intent));

    // Exact match succeeds.
    let exact_abort = PlacementRecord {
        kind: PlacementKind::MoveAborted,
        ..intent
    };
    log.append_placement(term, exact_abort).unwrap();
    assert_eq!(log.open_move_intent(jid), None);
}

#[test]
fn critic_9_rpc_enforces_max_control_frame_payload_on_encode_and_write() {
    // 300 workers * ~60 KiB string = ~18 MiB > MAX_CONTROL_FRAME_PAYLOAD (16 MiB).
    let big_str = "x".repeat(60_000);
    let workers: Vec<WorkerSummary> = (0..300u64)
        .map(|i| WorkerSummary {
            worker_id: i + 1,
            identity: big_str.clone(),
            spiffe_uri: String::new(),
            listen_addr: "127.0.0.1:40000".into(),
            tunnel_addr: String::new(),
            arch: HostArch::X86_64,
            lease_term: LeaseTerm(1),
            total_cpu_millis: 4000,
            free_cpu_millis: 4000,
            total_memory_mib: 8192,
            free_memory_mib: 8192,
            reclaimable: false,
            draining: false,
            active_jobs: 0,
        })
        .collect();
    let msg = ControlMessage::ListWorkersReply { workers };

    let err = msg.encode_frame(1).unwrap_err();
    assert!(matches!(
        err,
        WireError::FrameTooLarge { len, max } if len > max && max == MAX_CONTROL_FRAME_PAYLOAD
    ));

    let mut out = Vec::new();
    let rpc_err = write_control_frame(&mut out, 1, &msg).unwrap_err();
    assert!(matches!(
        rpc_err,
        RpcError::FrameTooLarge { len, max } if len > max && max == MAX_CONTROL_FRAME_PAYLOAD
    ));
    assert!(out.is_empty());
}

#[test]
fn critic_10_unsupported_record_versions_rejected_by_log_mutations() {
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(0, term);

    let mut bad_create = make_create([0x9A; 16], 10_000);
    bad_create.record_version = 99;
    assert!(matches!(
        log.append_create(term, bad_create, 1_000).unwrap_err(),
        LogError::Wire(WireError::UnsupportedVersion(99))
    ));

    let jid = log
        .append_create(term, make_create([0x9B; 16], 10_000), 1_000)
        .unwrap()
        .job_id;
    let mut bad_place =
        PlacementRecord::assigned(jid, 1, Attempt(1), PlacementEpoch(1), 1, 1, 1_000);
    bad_place.record_version = 0;
    assert!(matches!(
        log.append_placement(term, bad_place).unwrap_err(),
        LogError::Wire(WireError::UnsupportedVersion(0))
    ));

    log.append_placement(
        term,
        PlacementRecord::assigned(jid, 1, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
    )
    .unwrap();
    let mut bad_exit = ExitRecord {
        record_version: 42,
        job_id: jid,
        reason: ExitReason::Exited,
        worker_id: 1,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 2_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        log.append_exit(term, bad_exit).unwrap_err(),
        LogError::Wire(WireError::UnsupportedVersion(42))
    ));
    bad_exit.record_version = RECORD_VERSION;
    assert!(log.append_exit(term, bad_exit).is_ok());
}

#[test]
fn image_build_job_kind_create_and_cross_kind_resume_mismatch() {
    let mut log = ShardLog::in_memory(0, LeaderTerm(1));
    let term = LeaderTerm(1);

    let mut build_req = make_create([0xB1; 16], 10_000);
    build_req.kind = JobKind::ImageBuild;
    let out = log.append_create(term, build_req, 1_000).unwrap();
    assert!(!out.deduplicated);
    let jid = out.job_id;
    assert_eq!(
        log.job(jid).unwrap().create_request.kind,
        JobKind::ImageBuild
    );

    // Place and exit the image-build job so a subsequent Resume is eligible.
    log.append_placement(
        term,
        PlacementRecord::assigned(jid, 7, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
    )
    .unwrap();
    log.append_exit(
        term,
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id: jid,
            reason: ExitReason::Moved,
            worker_id: 7,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 2_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
    )
    .unwrap();

    // Resuming an ImageBuild job as JobKind::Sandbox must fail with JobKindMismatch.
    let mut wrong_resume = make_create([0xB2; 16], 20_000);
    wrong_resume.job_id = jid;
    wrong_resume.kind = JobKind::Sandbox;
    wrong_resume.flags = CreateFlags::new(
        CreateMode::Resume,
        JobTier::OnDemand,
        PreemptionOutcome::Terminate,
        false,
    );
    assert!(matches!(
        log.append_create(term, wrong_resume, 3_000).unwrap_err(),
        LogError::JobKindMismatch {
            job_id,
            expected: JobKind::ImageBuild,
            got: JobKind::Sandbox,
        } if job_id == jid
    ));

    // Resuming with matching JobKind::ImageBuild succeeds cleanly.
    let mut ok_resume = wrong_resume;
    ok_resume.request_id = [0xB3; 16];
    ok_resume.kind = JobKind::ImageBuild;
    let resumed = log.append_create(term, ok_resume, 3_100).unwrap();
    assert_eq!(resumed.job_id, jid);
    assert!(!resumed.deduplicated);
}

#[test]
fn stop_leaves_job_stopped_resumable_once_and_cancellable_across_wal_and_snapshot() {
    let tmp = tempdir("rvisor-log-stop-resume");
    let shard = 3u16;
    let term = LeaderTerm(1);
    let exit = |reason, epoch| ExitRecord {
        record_version: RECORD_VERSION,
        job_id: JobId::new(shard, 1),
        reason,
        worker_id: 10,
        epoch: PlacementEpoch(epoch),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 2_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    let place = |log: &mut ShardLog, epoch| {
        log.append_placement(
            term,
            PlacementRecord::assigned(
                JobId::new(shard, 1),
                10,
                Attempt(1),
                PlacementEpoch(epoch),
                1,
                1,
                1_000,
            ),
        )
        .unwrap();
    };

    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    let job = log
        .append_create(term, make_create([0x51; 16], 10_000), 1_000)
        .unwrap()
        .job_id;
    place(&mut log, 1);

    // A stop (no move intent) is recorded: the job leaves its worker and is resumable.
    assert!(matches!(
        log.append_exit(term, exit(ExitReason::Moved, 1)).unwrap(),
        ExitOutcome::Recorded { .. }
    ));
    let e = log.job(job).unwrap();
    assert_eq!(e.state, JobState::Exited);
    assert_eq!(e.last_exit.map(|x| x.reason), Some(ExitReason::Moved));
    assert_eq!(log.placement(job), None);
    assert!(matches!(
        log.append_exit(term, exit(ExitReason::Moved, 1)).unwrap(),
        ExitOutcome::Deduplicated { .. }
    ));

    // One resume wins; a second resume with another request id is refused while it is live,
    // and a retry of the winner deduplicates onto the same job.
    let r1 = log
        .append_create(term, make_resume([0x52; 16], job, 10_000), 1_100)
        .unwrap();
    assert_eq!((r1.job_id, r1.deduplicated), (job, false));
    assert!(matches!(
        log.append_create(term, make_resume([0x53; 16], job, 10_000), 1_100),
        Err(LogError::JobAlreadyLive(id)) if id == job
    ));
    let retry = log
        .append_create(term, make_resume([0x52; 16], job, 10_000), 1_200)
        .unwrap();
    assert_eq!((retry.job_id, retry.deduplicated), (job, true));

    // Stop again, then cancel: a terminal exit for the stopped placement replaces the `Moved`.
    place(&mut log, 2);
    log.append_exit(term, exit(ExitReason::Moved, 2)).unwrap();
    assert!(matches!(
        log.append_exit(term, exit(ExitReason::Killed, 1))
            .unwrap_err(),
        LogError::StaleExit { .. }
    ));
    assert!(matches!(
        log.append_exit(term, exit(ExitReason::Killed, 2)).unwrap(),
        ExitOutcome::Recorded { .. }
    ));
    for reason in [ExitReason::Killed, ExitReason::Moved] {
        assert!(matches!(
            log.append_exit(term, exit(reason, 2)).unwrap(),
            ExitOutcome::Deduplicated { record, .. } if record.reason == ExitReason::Killed
        ));
    }
    let e = log.job(job).unwrap();
    assert_eq!(
        (e.state, e.exit_count, e.total_exits),
        (JobState::Exited, 1, 2)
    );

    // A second job stays stopped through compaction.
    let job2 = log
        .append_create(term, make_create([0x54; 16], 10_000), 1_300)
        .unwrap()
        .job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(job2, 10, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
    )
    .unwrap();
    log.append_exit(
        term,
        ExitRecord {
            job_id: job2,
            ..exit(ExitReason::Moved, 1)
        },
    )
    .unwrap();
    log.sync().unwrap();
    drop(log);

    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    let e = log.job(job).unwrap();
    assert_eq!(e.last_exit.map(|x| x.reason), Some(ExitReason::Killed));
    assert_eq!((e.exit_count, e.total_exits), (1, 2));
    log.compact(1_400).unwrap();
    drop(log);

    let log = ShardLog::open(tmp.path(), shard, term).unwrap();
    let e2 = log.job(job2).unwrap();
    assert_eq!(e2.state, JobState::Exited);
    assert_eq!(e2.last_exit.map(|x| x.reason), Some(ExitReason::Moved));
}

#[test]
fn manifest_owner_is_the_snapshotted_jobs_tenant_across_wal_snapshot_and_rpc() {
    let tmp = tempdir("rvisor-log-manifest-owner");
    let shard = 3u16;
    let term = LeaderTerm(1);
    let (m1, m2) = ([0xA1; 32], [0xA2; 32]);

    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    let job_a = log
        .append_create(term, make_create([0x61; 16], 10_000), 1_000)
        .unwrap()
        .job_id;
    let job_b = log
        .append_create(
            term,
            JobCreateRequest {
                tenant_id: 7,
                ..make_create([0x62; 16], 10_000)
            },
            1_000,
        )
        .unwrap()
        .job_id;

    // The owner is the job's tenant; nothing is owned before a snapshot is recorded.
    assert!(!log.manifest_owned(99, &m1));
    let before = log.log_index();
    assert!(log.record_manifest_owner(term, job_a, m1, 1).unwrap());
    assert!(!log.record_manifest_owner(term, job_a, m1, 1).unwrap());
    assert_eq!(log.log_index(), before + 1);
    assert!(log.manifest_owned(99, &m1));
    assert!(!log.manifest_owned(7, &m1));
    assert!(!log.manifest_owned(99, &m2));

    // The same content snapshotted by another tenant's job is owned by both, separately.
    assert!(log.record_manifest_owner(term, job_b, m1, 1).unwrap());
    assert!(log.record_manifest_owner(term, job_b, m2, 1).unwrap());
    assert!(log.manifest_owned(7, &m1) && log.manifest_owned(7, &m2));
    assert!(!log.manifest_owned(99, &m2));

    assert!(matches!(
        log.record_manifest_owner(term, JobId::new(shard, 99), m1, 1),
        Err(LogError::JobNotFound(_))
    ));
    assert!(matches!(
        log.record_manifest_owner(term, JobId::new(shard + 1, 1), m1, 1),
        Err(LogError::WrongShard { .. })
    ));
    assert!(
        log.record_manifest_owner(term, job_a, [0u8; 32], 1)
            .is_err()
    );
    assert!(matches!(
        log.record_manifest_owner(LeaderTerm(0), job_a, m2, 1),
        Err(LogError::StaleLeaderTerm { .. })
    ));

    // WAL replay, then a compaction snapshot, keep exactly these owners.
    let owners = |log: &ShardLog| {
        [(99, m1), (99, m2), (7, m1), (7, m2), (1, m1)].map(|(t, m)| log.manifest_owned(t, &m))
    };
    let expected = [true, false, true, true, false];
    log.sync().unwrap();
    drop(log);
    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    assert_eq!(owners(&log), expected);
    log.compact(1_100).unwrap();
    drop(log);
    let log = ShardLog::open(tmp.path(), shard, term).unwrap();
    assert_eq!(owners(&log), expected);
    let snap = log.encode_snapshot().unwrap();
    assert_eq!(owners(&ShardLog::from_snapshot(&snap).unwrap()), expected);

    // A log with no owners/snapshots writes the snapshot format older binaries read.
    // Recording a manifest owner adds 40 bytes (32B digest + 8B incarnation) on the job plus
    // 8 + 40 bytes for the trailing `manifest_owners` section.
    let mut plain = ShardLog::in_memory(shard, term);
    plain
        .append_create(term, make_create([0x63; 16], 10_000), 1_000)
        .unwrap();
    let plain_snap = plain.encode_snapshot().unwrap();
    plain
        .record_manifest_owner(term, JobId::new(shard, 1), m1, 1)
        .unwrap();
    assert_eq!(
        plain.encode_snapshot().unwrap().len(),
        plain_snap.len() + 32 + 8 + 8 + 40
    );

    // Over the RPC surface the tenant still comes from the job, not from the caller.
    let shared = SharedShardLog::new(log);
    let reply = shared
        .handle_control_message(ControlMessage::RecordManifestOwner {
            job_id: job_b,
            manifest: [0xA3; 32],
            capture_incarnation: 1,
        })
        .unwrap();
    assert_eq!(
        reply,
        ControlMessage::RecordManifestOwnerReply { error: None }
    );
    let owned = |tenant_id| {
        shared
            .handle_control_message(ControlMessage::ManifestOwned {
                tenant_id,
                manifest: [0xA3; 32],
            })
            .unwrap()
    };
    assert_eq!(owned(7), ControlMessage::ManifestOwnedReply { owned: true });
    assert_eq!(
        owned(99),
        ControlMessage::ManifestOwnedReply { owned: false }
    );
    assert!(matches!(
        shared
            .handle_control_message(ControlMessage::RecordManifestOwner {
                job_id: JobId::new(shard, 99),
                manifest: m1,
                capture_incarnation: 1,
            })
            .unwrap(),
        ControlMessage::RecordManifestOwnerReply { error: Some(_) }
    ));
}

#[test]
fn a_create_that_claims_its_manifest_makes_it_the_tenants_in_the_same_record() {
    let tmp = tempdir("rvisor-log-claims-manifest");
    let (shard, term, m1) = (3u16, LeaderTerm(1), [0xB1; 32]);
    let claim = |request_id: u8, tenant_id| JobCreateRequest {
        tenant_id,
        manifest_digest: m1,
        flags: make_create([0; 16], 10_000)
            .flags
            .with_claims_manifest(true),
        ..make_create([request_id; 16], 10_000)
    };

    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    let other = log
        .append_create(term, make_create([0x60; 16], 10_000), 1_000)
        .unwrap()
        .job_id;
    let before = log.log_index();
    let child = log.append_create(term, claim(0x61, 99), 1_000).unwrap();
    // One record, the create. The manifest is the child's tenant's and no job's last snapshot.
    assert_eq!((child.deduplicated, log.log_index()), (false, before + 1));
    assert!(log.manifest_owned(99, &m1) && !log.manifest_owned(7, &m1));
    assert_eq!(log.job(other).unwrap().last_snapshot, None);
    assert_eq!(log.job(child.job_id).unwrap().last_snapshot, None);

    // The tenant deletes it. A retry of the create is deduplicated and gives it back to nobody.
    assert!(log.remove_manifest_owner(term, 99, m1).unwrap());
    let retry = log.append_create(term, claim(0x61, 99), 1_000).unwrap();
    assert_eq!((retry.job_id, retry.deduplicated), (child.job_id, true));
    assert!(!log.manifest_owned(99, &m1));

    // A job's record is replaced by each resume, and the log carries over what the create
    // settled, whatever the resume says of it: the bit, and the create's request id. A resume
    // claims nothing, so the deleted manifest stays deleted.
    let stop = |log: &mut ShardLog, job_id, epoch| {
        let epoch = PlacementEpoch(epoch);
        log.append_placement(
            term,
            PlacementRecord::assigned(job_id, 10, Attempt(1), epoch, 1, 1, 1_000),
        )
        .unwrap();
        let stopped = ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            reason: ExitReason::Moved,
            worker_id: 10,
            epoch,
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 1_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        log.append_exit(term, stopped).unwrap();
    };
    let resume = |request_id: u8, job_id, claims| JobCreateRequest {
        flags: make_resume([0; 16], job_id, 10_000)
            .flags
            .with_claims_manifest(claims),
        job_id,
        ..claim(request_id, 99)
    };
    // Mode, the bit, the record's own request, and the request of the create that made the job.
    let made = |log: &ShardLog, job_id| {
        let r = log.job(job_id).unwrap().create_request;
        let (own, creating) = (r.request_id[0], r.creating_request_id()[0]);
        (r.flags.mode(), r.flags.claims_manifest(), own, creating)
    };
    assert_eq!(
        made(&log, child.job_id),
        (CreateMode::Create, true, 0x61, 0x61)
    );
    stop(&mut log, other, 1);
    stop(&mut log, child.job_id, 1);
    // Each resume says the opposite of its job, and names the deleted manifest.
    log.append_create(term, resume(0x65, other, true), 1_000)
        .unwrap();
    log.append_create(term, resume(0x66, child.job_id, false), 1_000)
        .unwrap();
    assert_eq!(made(&log, other), (CreateMode::Resume, false, 0x65, 0x60));
    assert_eq!(
        made(&log, child.job_id),
        (CreateMode::Resume, true, 0x66, 0x61)
    );
    // A second resume carries the create's request again, not the first resume's.
    stop(&mut log, child.job_id, 2);
    log.append_create(term, resume(0x67, child.job_id, false), 1_000)
        .unwrap();
    let resumed_twice = (CreateMode::Resume, true, 0x67, 0x61);
    assert_eq!(made(&log, child.job_id), resumed_twice);
    assert!(!log.manifest_owned(99, &m1));
    let retry = log.append_create(term, claim(0x61, 99), 1_000).unwrap();
    assert_eq!((retry.job_id, retry.deduplicated), (child.job_id, true));

    // Another tenant's create claims the same content. WAL replay, then a compaction snapshot,
    // keep the deletion and the claim.
    log.append_create(term, claim(0x62, 7), 1_000).unwrap();
    let owners = |log: &ShardLog| [log.manifest_owned(99, &m1), log.manifest_owned(7, &m1)];
    assert_eq!(owners(&log), [false, true]);
    log.sync().unwrap();
    drop(log);
    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    assert_eq!(owners(&log), [false, true]);
    assert_eq!(made(&log, child.job_id), resumed_twice);
    log.compact(1_100).unwrap();
    drop(log);
    let log = ShardLog::open(tmp.path(), shard, term).unwrap();
    assert_eq!(owners(&log), [false, true]);
    assert_eq!(made(&log, child.job_id), resumed_twice);

    // Through the server's batched append, as the API reaches it.
    let shared = SharedShardLog::new(log);
    let made = shared.append_create(None, claim(0x63, 5), 1_000).unwrap();
    assert!(!made.deduplicated && shared.manifest_owned(5, &m1));
}

#[test]
fn shard_log_supports_stop_and_manifest_owner_at_current_version() {
    let shard = 5;
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(shard, term);
    assert_eq!(log.state_machine_version(), CURRENT_SHARD_SM_VERSION);
    assert_eq!(log.capabilities(), ShardCapabilities::CURRENT);

    let created = log
        .append_create(term, make_create([0x71; 16], 10_000), 1_000)
        .unwrap();
    let job_id = created.job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(job_id, 10, Attempt(1), PlacementEpoch(1), 1, 2, 1_000),
    )
    .unwrap();

    let moved = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        worker_id: 10,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        reason: ExitReason::Moved,
        exited_at_unix_ms: 2_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    let manifest = [0xC1; 32];
    assert!(
        log.record_manifest_owner(term, job_id, manifest, 1)
            .unwrap()
    );
    assert!(log.manifest_owned(99, &manifest));
    assert!(matches!(
        log.append_exit(term, moved).unwrap(),
        ExitOutcome::Recorded {
            record,
            exit_count: 1,
            ..
        } if record == moved
    ));
    assert_eq!(log.job(job_id).unwrap().state, JobState::Exited);
    assert_eq!(
        log.job(job_id).unwrap().last_exit.map(|e| e.reason),
        Some(ExitReason::Moved)
    );
}

#[test]
fn rvsc_shard_capabilities_tcp_roundtrip_and_disconnect_returns_none() {
    let log = ShardLog::in_memory(2, LeaderTerm(1));
    let shared = SharedShardLog::new(log);
    let mut server = LogServer::bind("127.0.0.1:0", shared).expect("bind log server");
    let addr = server.local_addr();

    let mut client = LogClient::connect(addr, Duration::from_secs(2)).expect("connect");
    let (sid, term, idx) = client.ping().expect("ping");
    assert_eq!((sid, term, idx), (2, LeaderTerm(1), 0));

    let caps = client
        .get_shard_capabilities()
        .expect("get_shard_capabilities");
    assert_eq!(caps, ShardCapabilities::CURRENT);
    assert_eq!(
        probe_shard_capabilities(addr, Duration::from_secs(2)),
        Some(ShardCapabilities::CURRENT)
    );
    server.shutdown();

    // Peer that closes the connection immediately causes probe_shard_capabilities to return None.
    let closing_listener = TcpListener::bind("127.0.0.1:0").expect("bind closing peer");
    let closing_addr = closing_listener.local_addr().expect("closing local_addr");
    let closing_handle = thread::spawn(move || {
        if let Ok((mut stream, _)) = closing_listener.accept() {
            let mut hdr = [0u8; ControlFrameHeader::WIRE_LEN];
            let _ = stream.read_exact(&mut hdr);
            drop(stream);
        }
    });

    assert_eq!(
        probe_shard_capabilities(closing_addr, Duration::from_secs(2)),
        None
    );
    closing_handle.join().expect("closing peer thread");
}

#[test]
fn record_manifest_owner_persists_last_snapshot_across_wal_and_snapshot() {
    let tmp = tempdir("rvisor-log-last-snapshot");
    let shard = 4u16;
    let term = LeaderTerm(1);
    let m1 = [0xD1; 32];
    let m2 = [0xD2; 32];

    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    let job1 = log
        .append_create(term, make_create([0x81; 16], 50_000), 1_000)
        .unwrap()
        .job_id;
    let job2 = log
        .append_create(term, make_create([0x82; 16], 50_000), 1_000)
        .unwrap()
        .job_id;

    assert_eq!(log.job(job1).unwrap().last_snapshot, None);
    assert_eq!(log.job(job2).unwrap().last_snapshot, None);

    // First record sets both manifest_owners and job1.last_snapshot.
    assert!(log.record_manifest_owner(term, job1, m1, 1).unwrap());
    assert_eq!(log.job(job1).unwrap().last_snapshot, Some(m1));
    assert!(log.manifest_owned(99, &m1));

    // Exact repeat is idempotent (returns false, does not advance log_index).
    let idx = log.log_index();
    assert!(!log.record_manifest_owner(term, job1, m1, 1).unwrap());
    assert_eq!(log.log_index(), idx);

    // Second job of the SAME tenant recording the ALREADY-OWNED manifest m1 still updates
    // job2.last_snapshot durably and returns Ok(true).
    assert!(log.record_manifest_owner(term, job2, m1, 1).unwrap());
    assert_eq!(log.log_index(), idx + 1);
    assert_eq!(log.job(job2).unwrap().last_snapshot, Some(m1));

    // Updating job1 to a newer snapshot m2 updates last_snapshot while keeping m1 owned.
    assert!(log.record_manifest_owner(term, job1, m2, 1).unwrap());
    assert_eq!(log.job(job1).unwrap().last_snapshot, Some(m2));
    assert!(log.manifest_owned(99, &m1));
    assert!(log.manifest_owned(99, &m2));

    // WAL replay preserves last_snapshot on both jobs.
    log.sync().unwrap();
    drop(log);
    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    assert_eq!(log.job(job1).unwrap().last_snapshot, Some(m2));
    assert_eq!(log.job(job2).unwrap().last_snapshot, Some(m1));

    // Compaction + snapshot recovery preserves last_snapshot on both jobs.
    log.compact(2_000).unwrap();
    drop(log);
    let log = ShardLog::open(tmp.path(), shard, term).unwrap();
    assert_eq!(log.job(job1).unwrap().last_snapshot, Some(m2));
    assert_eq!(log.job(job2).unwrap().last_snapshot, Some(m1));

    // SharedShardLog::query_job surfaces last_snapshot.
    let shared = SharedShardLog::new(log);
    assert_eq!(shared.query_job(job1).last_snapshot, Some(m2));
    assert_eq!(shared.query_job(job2).last_snapshot, Some(m1));
    assert_eq!(shared.query_job(JobId::new(shard, 999)).last_snapshot, None);
}

#[test]
fn query_job_reply_and_remove_manifest_owner_rpc_backward_compat() {
    // QueryJobReply always encodes last_snapshot (+ incarnation when present), incarnation, and result with strict length.
    let reply_none = ControlMessage::QueryJobReply {
        found: true,
        job_id: JobId::new(1, 5),
        state: JobState::Pending,
        create_request: Some(make_create([0x91; 16], 10_000)),
        placement: None,
        ready: false,
        control_endpoint: String::new(),
        failed_code: 0,
        failed_message: String::new(),
        exit: None,
        exit_count: 0,
        last_snapshot: None,
        last_snapshot_incarnation: 0,
        incarnation: 0,
        result: None,
    };
    let bytes_none = reply_none.encode_frame(1).unwrap();
    let (_, decoded_none) = ControlMessage::decode_frame(&bytes_none).unwrap();
    assert_eq!(decoded_none, reply_none);

    // Truncating or extending the payload is rejected.
    let payload_none = &bytes_none[ControlFrameHeader::WIRE_LEN..];
    assert!(matches!(
        ControlMessage::decode_payload(16, &payload_none[..payload_none.len() - 1]),
        Err(WireError::BufferTooShort { .. })
    ));
    let mut overlong_none = payload_none.to_vec();
    overlong_none.push(0);
    assert!(matches!(
        ControlMessage::decode_payload(16, &overlong_none),
        Err(WireError::TrailingBytes(1))
    ));

    let reply_some = ControlMessage::QueryJobReply {
        found: true,
        job_id: JobId::new(1, 5),
        state: JobState::Exited,
        create_request: Some(make_create([0x91; 16], 10_000)),
        placement: None,
        ready: false,
        control_endpoint: String::new(),
        failed_code: 0,
        failed_message: String::new(),
        exit: None,
        exit_count: 1,
        last_snapshot: Some([0xEE; 32]),
        last_snapshot_incarnation: 2,
        incarnation: 3,
        result: None,
    };
    let bytes_some = reply_some.encode_frame(2).unwrap();
    // Adding Some(digest) replaces the 1-byte None tag with 1 + 32 + 8 bytes (+40 bytes).
    assert_eq!(bytes_some.len(), bytes_none.len() + 40);
    let (_, decoded_some) = ControlMessage::decode_frame(&bytes_some).unwrap();
    assert_eq!(decoded_some, reply_some);

    // Truncating inside or after the last_snapshot_incarnation tag, or adding a trailing byte, is refused.
    let payload_some = &bytes_some[ControlFrameHeader::WIRE_LEN..];
    for cut in [1usize, 8, 9] {
        assert!(matches!(
            ControlMessage::decode_payload(16, &payload_some[..payload_some.len() - cut]),
            Err(WireError::BufferTooShort { .. })
        ));
    }
    let mut overlong_some = payload_some.to_vec();
    overlong_some.push(0);
    assert!(matches!(
        ControlMessage::decode_payload(16, &overlong_some),
        Err(WireError::TrailingBytes(1))
    ));

    // Encoding last_snapshot: None with a non-zero last_snapshot_incarnation is refused.
    let invalid_none = ControlMessage::QueryJobReply {
        found: true,
        job_id: JobId::new(1, 5),
        state: JobState::Pending,
        create_request: Some(make_create([0x91; 16], 10_000)),
        placement: None,
        ready: false,
        control_endpoint: String::new(),
        failed_code: 0,
        failed_message: String::new(),
        exit: None,
        exit_count: 0,
        last_snapshot: None,
        last_snapshot_incarnation: 1,
        incarnation: 0,
        result: None,
    };
    assert!(matches!(
        invalid_none.encode_frame(1),
        Err(WireError::InvalidField(
            "query_job_reply.last_snapshot_incarnation"
        ))
    ));

    // A digest tagged with incarnation 0, or with one above the job's own, is refused on both ends.
    let tag_at = payload_some.len() - 17;
    for bad in [0u64, 4] {
        let mut patched = payload_some.to_vec();
        patched[tag_at..tag_at + 8].copy_from_slice(&bad.to_le_bytes());
        assert!(matches!(
            ControlMessage::decode_payload(16, &patched),
            Err(WireError::InvalidField(
                "query_job_reply.last_snapshot_incarnation"
            ))
        ));
        let mut bad_reply = reply_some.clone();
        if let ControlMessage::QueryJobReply {
            last_snapshot_incarnation,
            ..
        } = &mut bad_reply
        {
            *last_snapshot_incarnation = bad;
        }
        assert!(matches!(
            bad_reply.encode_frame(1),
            Err(WireError::InvalidField(
                "query_job_reply.last_snapshot_incarnation"
            ))
        ));
    }

    let reply_with_result = ControlMessage::QueryJobReply {
        found: true,
        job_id: JobId::new(1, 5),
        state: JobState::Pending,
        create_request: Some(make_create([0x91; 16], 10_000)),
        placement: None,
        ready: false,
        control_endpoint: String::new(),
        failed_code: 0,
        failed_message: String::new(),
        exit: None,
        exit_count: 0,
        last_snapshot: None,
        last_snapshot_incarnation: 0,
        incarnation: 0,
        result: Some(BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            [0xDD; 32],
        )),
    };
    let bytes_result = reply_with_result.encode_frame(2).unwrap();
    assert_eq!(bytes_result.len(), bytes_none.len() + BlobId::WIRE_LEN);
    let (_, decoded_result) = ControlMessage::decode_frame(&bytes_result).unwrap();
    assert_eq!(decoded_result, reply_with_result);

    // Explicitly verify RemoveManifestOwner and RemoveManifestOwnerReply wire round-trip.
    let req = ControlMessage::RemoveManifestOwner {
        tenant_id: 77,
        manifest: [0x55; 32],
    };
    let (_, dec_req) = ControlMessage::decode_frame(&req.encode_frame(3).unwrap()).unwrap();
    assert_eq!(dec_req, req);

    for rep in [
        ControlMessage::RemoveManifestOwnerReply {
            removed: true,
            error: None,
        },
        ControlMessage::RemoveManifestOwnerReply {
            removed: false,
            error: None,
        },
        ControlMessage::RemoveManifestOwnerReply {
            removed: false,
            error: Some("stale term".into()),
        },
    ] {
        let (_, dec) = ControlMessage::decode_frame(&rep.encode_frame(4).unwrap()).unwrap();
        assert_eq!(dec, rep);
    }

    // Verify QueryJobLocation / QueryJobLocationReply wire round-trip and invariant rejections (#2247).
    let loc_job = JobId::new(3, 42);
    let loc_req = ControlMessage::QueryJobLocation { job_id: loc_job };
    let (_, dec_loc_req) = ControlMessage::decode_frame(&loc_req.encode_frame(5).unwrap()).unwrap();
    assert_eq!(dec_loc_req, loc_req);

    let loc_create = make_create([0xB2; 16], 10_000);
    let loc_placement = PlacementRecord::assigned(
        loc_job,
        77,
        Attempt(1),
        PlacementEpoch(3),
        loc_job.private_network_id().unwrap(),
        0,
        2_000,
    );
    let loc_worker = WorkerSummary {
        worker_id: 77,
        identity: "worker-77".into(),
        spiffe_uri: "spiffe://rvisor.test/region/us-east/worker/worker-77".into(),
        listen_addr: "10.0.0.7:9000".into(),
        tunnel_addr: "10.0.0.7:7000".into(),
        arch: HostArch::X86_64,
        lease_term: LeaseTerm(9),
        total_cpu_millis: 8_000,
        free_cpu_millis: 6_000,
        total_memory_mib: 16_384,
        free_memory_mib: 12_288,
        reclaimable: false,
        draining: false,
        active_jobs: 2,
    };

    for rep in [
        ControlMessage::QueryJobLocationReply {
            shard_id: 3,
            found: false,
            job_id: loc_job,
            incarnation: 0,
            create_request: None,
            placement: None,
            worker: None,
        },
        ControlMessage::QueryJobLocationReply {
            shard_id: 3,
            found: true,
            job_id: loc_job,
            incarnation: 1,
            create_request: Some(loc_create),
            placement: None,
            worker: None,
        },
        ControlMessage::QueryJobLocationReply {
            shard_id: 3,
            found: true,
            job_id: loc_job,
            incarnation: 2,
            create_request: Some(loc_create),
            placement: Some(loc_placement),
            worker: None,
        },
        ControlMessage::QueryJobLocationReply {
            shard_id: 3,
            found: true,
            job_id: loc_job,
            incarnation: 2,
            create_request: Some(loc_create),
            placement: Some(loc_placement),
            worker: Some(loc_worker.clone()),
        },
    ] {
        let (_, dec) = ControlMessage::decode_frame(&rep.encode_frame(6).unwrap()).unwrap();
        assert_eq!(dec, rep);
    }

    let mut mismatched_worker = loc_worker.clone();
    mismatched_worker.worker_id = 88;
    for (invalid, expected_field) in [
        (
            ControlMessage::QueryJobLocationReply {
                shard_id: 3,
                found: false,
                job_id: loc_job,
                incarnation: 0,
                create_request: Some(loc_create),
                placement: None,
                worker: None,
            },
            "query_job_location_reply.found",
        ),
        (
            ControlMessage::QueryJobLocationReply {
                shard_id: 3,
                found: false,
                job_id: loc_job,
                incarnation: 1,
                create_request: None,
                placement: None,
                worker: None,
            },
            "query_job_location_reply.found",
        ),
        (
            ControlMessage::QueryJobLocationReply {
                shard_id: 3,
                found: true,
                job_id: loc_job,
                incarnation: 1,
                create_request: None,
                placement: None,
                worker: None,
            },
            "query_job_location_reply.create_request",
        ),
        (
            ControlMessage::QueryJobLocationReply {
                shard_id: 3,
                found: true,
                job_id: loc_job,
                incarnation: 1,
                create_request: Some(loc_create),
                placement: None,
                worker: Some(loc_worker),
            },
            "query_job_location_reply.worker",
        ),
        (
            ControlMessage::QueryJobLocationReply {
                shard_id: 3,
                found: true,
                job_id: loc_job,
                incarnation: 1,
                create_request: Some(loc_create),
                placement: Some(loc_placement),
                worker: Some(mismatched_worker),
            },
            "query_job_location_reply.worker_id",
        ),
    ] {
        assert_eq!(
            invalid.encode_frame(7),
            Err(WireError::InvalidField(expected_field))
        );
    }
}

#[test]
fn live_job_roots_includes_stopped_jobs_and_owner_recorded_manifests() {
    let shard = 2u16;
    let term = LeaderTerm(1);
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let mut log = ShardLog::in_memory(shard, term);

    // 1. Live job with base manifest + spec.
    let mut live_req = make_create([0xA1; 16], 50_000);
    live_req.manifest_digest = [0x11; 32];
    live_req.spec_digest = [0x12; 32];
    let live_job = log.append_create(term, live_req, 1_000).unwrap().job_id;

    // 2. Stopped job (ExitReason::Moved) with last_snapshot = m_stop.
    let mut stopped_req = make_create([0xA2; 16], 50_000);
    stopped_req.manifest_digest = [0x21; 32];
    stopped_req.spec_digest = [0x00; 32];
    let stopped_job = log.append_create(term, stopped_req, 1_000).unwrap().job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(stopped_job, 10, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
    )
    .unwrap();
    let m_stop = [0x22; 32];
    assert!(
        log.record_manifest_owner(term, stopped_job, m_stop, 1)
            .unwrap()
    );
    log.append_exit(
        term,
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id: stopped_job,
            worker_id: 10,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            reason: ExitReason::Moved,
            exited_at_unix_ms: 2_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
    )
    .unwrap();

    // 3. Running job snapshotted as a fork template (m_fork), then exited normally (ExitReason::Exited).
    let mut fork_req = make_create([0xA3; 16], 50_000);
    fork_req.manifest_digest = [0x31; 32];
    fork_req.spec_digest = [0x00; 32];
    let fork_job = log.append_create(term, fork_req, 1_000).unwrap().job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(fork_job, 11, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
    )
    .unwrap();
    let m_fork = [0x33; 32];
    assert!(
        log.record_manifest_owner(term, fork_job, m_fork, 1)
            .unwrap()
    );
    // Also owned by a second tenant to verify deduplication in sentinel rows.
    let mut other_tenant_req = make_create([0xA4; 16], 50_000);
    other_tenant_req.tenant_id = 777;
    other_tenant_req.manifest_digest = [0x41; 32];
    other_tenant_req.spec_digest = [0x00; 32];
    let other_job = log
        .append_create(term, other_tenant_req, 1_000)
        .unwrap()
        .job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(other_job, 12, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
    )
    .unwrap();
    assert!(
        log.record_manifest_owner(term, other_job, m_fork, 1)
            .unwrap()
    );
    // Exit both fork_job and other_job normally (not stopped).
    for (jid, wid) in [(fork_job, 11), (other_job, 12)] {
        log.append_exit(
            term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: jid,
                worker_id: wid,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                reason: ExitReason::Exited,
                exited_at_unix_ms: 2_500,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap();
    }

    let roots = log.live_job_roots();
    assert_eq!(
        roots,
        vec![
            LiveJobRoot {
                job_id: live_job,
                manifest_blob: Some(BlobId::new(tag, [0x11; 32])),
                spec_blob: Some(BlobId::new(tag, [0x12; 32])),
                result_blob: None,
            },
            LiveJobRoot {
                job_id: stopped_job,
                manifest_blob: Some(BlobId::new(tag, m_stop)),
                spec_blob: None,
                result_blob: None,
            },
            LiveJobRoot {
                job_id: JobId::new(shard, 0),
                manifest_blob: Some(BlobId::new(tag, m_fork)),
                spec_blob: None,
                result_blob: None,
            },
        ]
    );
}

#[test]
fn remove_manifest_owner_clears_ownership_last_snapshot_and_roots_with_tenant_isolation() {
    let tmp = tempdir("rvisor-log-remove-manifest-owner");
    let shard = 6u16;
    let term = LeaderTerm(1);
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let m_a_only = [0xE1; 32];
    let m_shared = [0xE2; 32];

    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();

    // Validation errors: stale term and zero digest.
    assert!(matches!(
        log.remove_manifest_owner(LeaderTerm(0), 10, m_a_only),
        Err(LogError::StaleLeaderTerm { .. })
    ));
    assert!(log.remove_manifest_owner(term, 10, [0u8; 32]).is_err());

    // Create two jobs for tenant 10 and one job for tenant 20, place and stop all three.
    let mk_stopped = |log: &mut ShardLog, req_byte: u8, tenant_id: u64, snap: [u8; 32]| {
        let mut req = make_create([req_byte; 16], 50_000);
        req.tenant_id = tenant_id;
        req.manifest_digest = [0x01; 32];
        req.spec_digest = [0x00; 32];
        let jid = log.append_create(term, req, 1_000).unwrap().job_id;
        log.append_placement(
            term,
            PlacementRecord::assigned(jid, 1, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
        )
        .unwrap();
        assert!(log.record_manifest_owner(term, jid, snap, 1).unwrap());
        log.append_exit(
            term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: jid,
                worker_id: 1,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                reason: ExitReason::Moved,
                exited_at_unix_ms: 2_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap();
        jid
    };

    let job_a1 = mk_stopped(&mut log, 0xB1, 10, m_a_only);
    let job_a2 = mk_stopped(&mut log, 0xB2, 10, m_shared);
    let job_b1 = mk_stopped(&mut log, 0xB3, 20, m_shared);

    // Remove m_a_only for tenant 10: clears ownership, clears job_a1.last_snapshot, drops GC root.
    assert!(log.remove_manifest_owner(term, 10, m_a_only).unwrap());
    assert!(!log.manifest_owned(10, &m_a_only));
    assert_eq!(log.job(job_a1).unwrap().last_snapshot, None);
    let roots_after_a1: Vec<BlobId> = log
        .live_job_roots()
        .into_iter()
        .filter_map(|r| r.manifest_blob)
        .collect();
    assert!(!roots_after_a1.contains(&BlobId::new(tag, m_a_only)));
    assert!(roots_after_a1.contains(&BlobId::new(tag, m_shared)));

    // Repeat call is idempotent and does not advance log_index.
    let idx = log.log_index();
    assert!(!log.remove_manifest_owner(term, 10, m_a_only).unwrap());
    assert_eq!(log.log_index(), idx);

    // Tenant isolation: removing (tenant 10, m_shared) clears tenant 10's job_a2.last_snapshot
    // and ownership, without touching tenant 20's ownership or job_b1.last_snapshot.
    assert!(log.remove_manifest_owner(term, 10, m_shared).unwrap());
    assert!(!log.manifest_owned(10, &m_shared));
    assert_eq!(log.job(job_a2).unwrap().last_snapshot, None);
    assert!(log.manifest_owned(20, &m_shared));
    assert_eq!(log.job(job_b1).unwrap().last_snapshot, Some(m_shared));
    assert!(
        log.live_job_roots()
            .iter()
            .any(|r| r.manifest_blob == Some(BlobId::new(tag, m_shared)))
    );

    // WAL replay preserves the removals and tenant isolation.
    log.sync().unwrap();
    drop(log);
    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    assert!(!log.manifest_owned(10, &m_a_only));
    assert!(!log.manifest_owned(10, &m_shared));
    assert!(log.manifest_owned(20, &m_shared));
    assert_eq!(log.job(job_a1).unwrap().last_snapshot, None);
    assert_eq!(log.job(job_a2).unwrap().last_snapshot, None);
    assert_eq!(log.job(job_b1).unwrap().last_snapshot, Some(m_shared));

    // Removing tenant 20's ownership clears job_b1.last_snapshot and empties GC roots.
    assert!(log.remove_manifest_owner(term, 20, m_shared).unwrap());
    assert!(!log.manifest_owned(20, &m_shared));
    assert_eq!(log.job(job_b1).unwrap().last_snapshot, None);
    assert!(log.live_job_roots().is_empty());

    // Compaction + snapshot recovery preserves the fully cleared state.
    log.compact(3_000).unwrap();
    drop(log);
    let log = ShardLog::open(tmp.path(), shard, term).unwrap();
    assert!(!log.manifest_owned(20, &m_shared));
    assert_eq!(log.job(job_b1).unwrap().last_snapshot, None);
    assert!(log.live_job_roots().is_empty());
}

fn make_image_build_create(req_id: RequestId, deadline_unix_ms: u64) -> JobCreateRequest {
    let mut req = make_create(req_id, deadline_unix_ms);
    req.kind = JobKind::ImageBuild;
    req
}

#[test]
fn append_exit_with_result_validation_stale_duplicate_and_non_terminal_moved() {
    let shard = 5u16;
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(shard, term);
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let r_stale = BlobId::new(tag, [0x40; 32]);
    let r1 = BlobId::new(tag, [0x41; 32]);
    let r2 = BlobId::new(tag, [0x42; 32]);
    let bad_alg = BlobId::new(BlobTag(9), [0x43; 32]);

    let job_id = log
        .append_create(term, make_image_build_create([0xC1; 16], 50_000), 1_000)
        .unwrap()
        .job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(job_id, 10, Attempt(1), PlacementEpoch(1), 1, 100, 1_000),
    )
    .unwrap();

    let exit_e1 = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        worker_id: 10,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        reason: ExitReason::Exited,
        exited_at_unix_ms: 1_500,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };

    // Zero or unknown-algorithm result is refused and writes nothing.
    let idx_before = log.log_index();
    assert!(matches!(
        log.append_exit_with_result(term, exit_e1, Some(BlobId::ZERO)),
        Err(LogError::Wire(WireError::InvalidField(
            "exit.result must be non-zero"
        )))
    ));
    assert!(matches!(
        log.append_exit_with_result(term, exit_e1, Some(bad_alg)),
        Err(LogError::Wire(WireError::InvalidDiscriminant {
            field: "blob_tag.algorithm",
            value: 9,
        }))
    ));
    assert_eq!(log.log_index(), idx_before);
    assert_eq!(log.job(job_id).unwrap().state, JobState::Placed);
    assert_eq!(log.job(job_id).unwrap().result, None);

    // NonTerminalMoved (with open move intent) does not store a result.
    log.append_placement(
        term,
        PlacementRecord {
            kind: PlacementKind::MoveIntent,
            ..PlacementRecord::assigned(job_id, 20, Attempt(2), PlacementEpoch(2), 2, 200, 1_000)
        },
    )
    .unwrap();
    let moved_e1 = ExitRecord {
        reason: ExitReason::Moved,
        ..exit_e1
    };
    let idx_before_move = log.log_index();
    assert_eq!(
        log.append_exit_with_result(term, moved_e1, Some(r_stale))
            .unwrap(),
        ExitOutcome::NonTerminalMoved { record: moved_e1 }
    );
    assert_eq!(log.log_index(), idx_before_move);
    assert_eq!(log.job(job_id).unwrap().result, None);

    // Commit move to worker 20 (attempt 2, epoch 2).
    log.append_placement(
        term,
        PlacementRecord::assigned(job_id, 20, Attempt(2), PlacementEpoch(2), 2, 200, 1_000),
    )
    .unwrap();

    // Stale exit from epoch 1 carrying a result is rejected and leaves no result.
    let idx_before_stale = log.log_index();
    assert!(matches!(
        log.append_exit_with_result(term, exit_e1, Some(r_stale)),
        Err(LogError::StaleExit { .. })
    ));
    assert_eq!(log.log_index(), idx_before_stale);
    assert_eq!(log.job(job_id).unwrap().state, JobState::Placed);
    assert_eq!(log.job(job_id).unwrap().result, None);

    // Current placement's exit with a different result is recorded with that result.
    let exit_e2 = ExitRecord {
        worker_id: 20,
        epoch: PlacementEpoch(2),
        attempt: Attempt(2),
        exited_at_unix_ms: 2_000,
        ..exit_e1
    };
    assert!(matches!(
        log.append_exit_with_result(term, exit_e2, Some(r1))
            .unwrap(),
        ExitOutcome::Recorded { .. }
    ));
    assert_eq!(log.job(job_id).unwrap().state, JobState::Exited);
    assert_eq!(log.job(job_id).unwrap().result, Some(r1));

    // Duplicate exit keeps the first result regardless of what caller passes.
    let idx_after_exit = log.log_index();
    assert!(matches!(
        log.append_exit_with_result(term, exit_e2, Some(r2))
            .unwrap(),
        ExitOutcome::Deduplicated { .. }
    ));
    assert!(matches!(
        log.append_exit_with_result(term, exit_e2, None).unwrap(),
        ExitOutcome::Deduplicated { .. }
    ));
    assert_eq!(log.log_index(), idx_after_exit);
    assert_eq!(log.job(job_id).unwrap().result, Some(r1));

    // Duplicate exit on a job recorded with None keeps None even when retry passes Some.
    let job_none = log
        .append_create(term, make_image_build_create([0xC2; 16], 50_000), 2_100)
        .unwrap()
        .job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(job_none, 20, Attempt(1), PlacementEpoch(1), 2, 200, 1_000),
    )
    .unwrap();
    let exit_none = ExitRecord {
        job_id: job_none,
        worker_id: 20,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        ..exit_e1
    };
    assert!(matches!(
        log.append_exit_with_result(term, exit_none, None).unwrap(),
        ExitOutcome::Recorded { .. }
    ));
    assert!(matches!(
        log.append_exit_with_result(term, exit_none, Some(r2))
            .unwrap(),
        ExitOutcome::Deduplicated { .. }
    ));
    assert_eq!(log.job(job_none).unwrap().result, None);
}

#[test]
fn terminal_exit_that_cancels_a_stop_replaces_its_result() {
    let shard = 5u16;
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(shard, term);
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let r1 = BlobId::new(tag, [0x51; 32]);
    let r2 = BlobId::new(tag, [0x52; 32]);

    for (seed, cancel_reason, cancel_result) in [
        (0xD1u8, ExitReason::Killed, None),
        (0xD2u8, ExitReason::Exited, Some(r2)),
    ] {
        let job_id = log
            .append_create(term, make_image_build_create([seed; 16], 50_000), 1_000)
            .unwrap()
            .job_id;
        log.append_placement(
            term,
            PlacementRecord::assigned(job_id, 10, Attempt(1), PlacementEpoch(1), 1, 100, 1_000),
        )
        .unwrap();
        let stop = ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            worker_id: 10,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            reason: ExitReason::Moved,
            exited_at_unix_ms: 1_500,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        assert!(matches!(
            log.append_exit_with_result(term, stop, Some(r1)).unwrap(),
            ExitOutcome::Recorded { .. }
        ));
        assert_eq!(log.job(job_id).unwrap().result, Some(r1));

        let cancel = ExitRecord {
            reason: cancel_reason,
            exited_at_unix_ms: 1_600,
            ..stop
        };
        assert!(matches!(
            log.append_exit_with_result(term, cancel, cancel_result)
                .unwrap(),
            ExitOutcome::Recorded { .. }
        ));
        let entry = log.job(job_id).unwrap();
        assert_eq!(entry.last_exit.map(|e| e.reason), Some(cancel_reason));
        assert_eq!(entry.result, cancel_result);
    }
}

#[test]
fn from_snapshot_rejects_a_result_on_a_job_that_has_not_exited() {
    let shard = 2u16;
    let jid = JobId::new(shard, 1);
    let result = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0x61; 32],
    );
    let placed = PlacementRecord::assigned(jid, 10, Attempt(1), PlacementEpoch(1), 1, 1, 1_000);

    for (state, placement) in [(JobState::Pending, None), (JobState::Placed, Some(placed))] {
        let mut p = Vec::new();
        p.extend_from_slice(&shard.to_le_bytes());
        p.extend_from_slice(&0u16.to_le_bytes());
        p.extend_from_slice(&1u64.to_le_bytes()); // leader_term
        p.extend_from_slice(&2u64.to_le_bytes()); // next_sequence
        p.extend_from_slice(&1u64.to_le_bytes()); // log_index
        p.extend_from_slice(&0u64.to_le_bytes()); // dedup entries
        p.extend_from_slice(&1u64.to_le_bytes()); // jobs
        p.extend_from_slice(&jid.to_le_bytes());
        p.push(state as u8);
        p.push(0x10 | u8::from(placement.is_some()));
        p.extend_from_slice(&2u64.to_le_bytes()); // next_epoch
        p.extend_from_slice(&0u64.to_le_bytes()); // exit_count
        p.extend_from_slice(&0u64.to_le_bytes()); // total_exits
        p.extend_from_slice(&1u64.to_le_bytes()); // incarnation
        p.extend_from_slice(&1u64.to_le_bytes()); // created_log_index
        p.extend_from_slice(&1u64.to_le_bytes()); // updated_log_index
        p.extend_from_slice(&make_create([0x62; 16], 10_000).encode().unwrap());
        if let Some(cp) = &placement {
            p.extend_from_slice(&cp.encode().unwrap());
        }
        p.extend_from_slice(&result.to_bytes());

        match ShardLog::from_snapshot(&build_snapshot(&p)).err().unwrap() {
            LogError::Corruption(msg) => {
                assert!(msg.contains("result"), "{state:?}: {msg}");
            }
            other => panic!("expected Corruption for {state:?}, got {other:?}"),
        }
    }
}

#[test]
fn append_exit_with_result_survives_wal_replay_snapshot_resume_and_live_job_roots() {
    let tmp = tempdir("rvisor-log-job-result");
    let shard = 6u16;
    let term = LeaderTerm(1);
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let r1 = BlobId::new(tag, [0x51; 32]);
    let r2 = BlobId::new(tag, [0x52; 32]);
    let r_stop = BlobId::new(tag, [0x53; 32]);
    let m_stop = [0x61; 32];

    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();

    // Job 1: exits normally with result r1, then resumes and exits with r2.
    let mut req1 = make_image_build_create([0xD1; 16], 50_000);
    req1.manifest_digest = [0x11; 32];
    req1.spec_digest = [0x12; 32];
    let job1 = log.append_create(term, req1, 1_000).unwrap().job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(job1, 10, Attempt(1), PlacementEpoch(1), 1, 100, 1_000),
    )
    .unwrap();

    log.append_exit_with_result(
        term,
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id: job1,
            worker_id: 10,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            reason: ExitReason::Moved,
            exited_at_unix_ms: 2_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
        Some(r1),
    )
    .unwrap();
    assert_eq!(
        log.live_job_roots(),
        vec![LiveJobRoot {
            job_id: job1,
            manifest_blob: None,
            spec_blob: None,
            result_blob: Some(r1),
        }]
    );

    // Job 2: stopped job (ExitReason::Moved + last_snapshot) with a result gets both
    // manifest_blob and result_blob on its single LiveJobRoot entry.
    let mut req2 = make_image_build_create([0xD2; 16], 50_000);
    req2.manifest_digest = [0x21; 32];
    req2.spec_digest = [0x00; 32];
    let job2 = log.append_create(term, req2, 2_100).unwrap().job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(job2, 10, Attempt(1), PlacementEpoch(1), 1, 100, 1_000),
    )
    .unwrap();
    assert!(log.record_manifest_owner(term, job2, m_stop, 1).unwrap());
    log.append_exit_with_result(
        term,
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id: job2,
            worker_id: 10,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            reason: ExitReason::Moved,
            exited_at_unix_ms: 2_200,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
        Some(r_stop),
    )
    .unwrap();

    let mut roots = log.live_job_roots();
    roots.sort_by_key(|r| r.job_id);
    assert_eq!(
        roots,
        vec![
            LiveJobRoot {
                job_id: job1,
                manifest_blob: None,
                spec_blob: None,
                result_blob: Some(r1),
            },
            LiveJobRoot {
                job_id: job2,
                manifest_blob: Some(BlobId::new(tag, m_stop)),
                spec_blob: None,
                result_blob: Some(r_stop),
            },
        ]
    );

    // Survives WAL replay (reopen persistent log without compaction).
    log.sync().unwrap();
    drop(log);
    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    assert_eq!(log.job(job1).unwrap().result, Some(r1));
    assert_eq!(log.job(job2).unwrap().result, Some(r_stop));

    // Survives in-memory snapshot encode/decode.
    let snap = log.encode_snapshot().unwrap();
    let restored = ShardLog::from_snapshot(&snap).unwrap();
    assert_eq!(restored.job(job1).unwrap().result, Some(r1));
    assert_eq!(restored.job(job2).unwrap().result, Some(r_stop));

    // Survives compaction + persistent reopen.
    log.compact(3_000).unwrap();
    drop(log);
    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    assert_eq!(log.job(job1).unwrap().result, Some(r1));
    assert_eq!(log.job(job2).unwrap().result, Some(r_stop));

    // Resume starts a new incarnation and clears result; next exit stores the new result.
    let mut resume1 = make_resume([0xD3; 16], job1, 50_000);
    resume1.kind = JobKind::ImageBuild;
    resume1.manifest_digest = [0x31; 32];
    resume1.spec_digest = [0x00; 32];
    log.append_create(term, resume1, 4_000).unwrap();
    assert_eq!(log.job(job1).unwrap().result, None);
    log.append_placement(
        term,
        PlacementRecord::assigned(job1, 10, Attempt(2), PlacementEpoch(2), 1, 100, 1_000),
    )
    .unwrap();
    log.append_exit_with_result(
        term,
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id: job1,
            worker_id: 10,
            epoch: PlacementEpoch(2),
            attempt: Attempt(2),
            exit_code: 0,
            reason: ExitReason::Exited,
            exited_at_unix_ms: 4_500,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
        Some(r2),
    )
    .unwrap();
    assert_eq!(log.job(job1).unwrap().result, Some(r2));

    // WAL replay preserves the cleared-then-replaced result across resume.
    log.sync().unwrap();
    drop(log);
    let log = ShardLog::open(tmp.path(), shard, term).unwrap();
    assert_eq!(log.job(job1).unwrap().result, Some(r2));
}

#[test]
fn append_exit_with_result_rpc_round_trip_encoding_bounds_and_query_job_over_tcp() {
    let shard = 7u16;
    let term = LeaderTerm(1);
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let r_stale = BlobId::new(tag, [0x72; 32]);
    let result_blob = BlobId::new(tag, [0x73; 32]);
    let dup_blob = BlobId::new(tag, [0x74; 32]);

    // Strict AppendExit RPC payload bounds (msg_type = 8).
    let sample_exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: JobId::new(shard, 1),
        worker_id: 1,
        epoch: PlacementEpoch(2),
        attempt: Attempt(2),
        exit_code: 0,
        reason: ExitReason::Exited,
        exited_at_unix_ms: 2_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    let none_frame = ControlMessage::AppendExit {
        leader_term: term,
        record: sample_exit,
        result: None,
    }
    .encode_frame(1)
    .unwrap();
    let none_payload = &none_frame[ControlFrameHeader::WIRE_LEN..];
    assert_eq!(none_payload.len(), 8 + ExitRecord::WIRE_LEN + 1);
    assert!(matches!(
        ControlMessage::decode_payload(8, &none_payload[..none_payload.len() - 1]),
        Err(WireError::BufferTooShort { .. })
    ));
    let mut overlong_none = none_payload.to_vec();
    overlong_none.push(0);
    assert!(matches!(
        ControlMessage::decode_payload(8, &overlong_none),
        Err(WireError::TrailingBytes(1))
    ));
    let mut bad_disc = none_payload.to_vec();
    *bad_disc.last_mut().unwrap() = 2;
    assert!(matches!(
        ControlMessage::decode_payload(8, &bad_disc),
        Err(WireError::InvalidDiscriminant {
            field: "append_exit.result_present",
            value: 2,
        })
    ));

    let some_frame = ControlMessage::AppendExit {
        leader_term: term,
        record: sample_exit,
        result: Some(result_blob),
    }
    .encode_frame(2)
    .unwrap();
    let some_payload = &some_frame[ControlFrameHeader::WIRE_LEN..];
    assert_eq!(
        some_payload.len(),
        8 + ExitRecord::WIRE_LEN + 1 + BlobId::WIRE_LEN
    );
    assert!(matches!(
        ControlMessage::decode_payload(8, &some_payload[..8 + ExitRecord::WIRE_LEN + 1]),
        Err(WireError::BufferTooShort { .. })
    ));
    assert!(matches!(
        ControlMessage::decode_payload(8, &some_payload[..some_payload.len() - 1]),
        Err(WireError::BufferTooShort { .. })
    ));
    let mut overlong_some = some_payload.to_vec();
    overlong_some.push(0);
    assert!(matches!(
        ControlMessage::decode_payload(8, &overlong_some),
        Err(WireError::TrailingBytes(1))
    ));

    // Over TCP RPC: zero result refused, stale exit with result rejected without poisoning,
    // current exit recorded and exposed via query_job and live_job_roots.
    let shared = SharedShardLog::new(ShardLog::in_memory(shard, term));
    let mut server = LogServer::bind("127.0.0.1:0", shared).unwrap();
    let addr = server.local_addr();
    let timeout = Duration::from_secs(5);
    let mut client = LogClient::connect(addr, timeout).unwrap();

    let mut req = make_image_build_create([0xE1; 16], 50_000);
    req.manifest_digest = [0x01; 32];
    req.spec_digest = [0x00; 32];
    let job_id = client
        .append_create(Some(term), req, 1_000)
        .unwrap()
        .unwrap()
        .job_id;
    client
        .append_placement(
            term,
            PlacementRecord::assigned(job_id, 1, Attempt(2), PlacementEpoch(2), 1, 100, 1_000),
        )
        .unwrap()
        .unwrap();

    let cur_exit = ExitRecord {
        job_id,
        ..sample_exit
    };
    let stale_exit = ExitRecord {
        job_id,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        ..sample_exit
    };

    assert!(
        client
            .append_exit_with_result(term, cur_exit, Some(BlobId::ZERO))
            .unwrap()
            .is_err()
    );
    assert!(
        client
            .append_exit_with_result(term, stale_exit, Some(r_stale))
            .unwrap()
            .is_err()
    );
    let before = client.query_job(job_id).unwrap();
    assert_eq!(before.state, JobState::Placed);
    assert_eq!(before.result, None);

    assert!(matches!(
        client
            .append_exit_with_result(term, cur_exit, Some(result_blob))
            .unwrap()
            .unwrap(),
        ExitOutcome::Recorded { .. }
    ));
    assert!(matches!(
        client
            .append_exit_with_result(term, cur_exit, Some(dup_blob))
            .unwrap()
            .unwrap(),
        ExitOutcome::Deduplicated { .. }
    ));

    let status = client.query_job(job_id).unwrap();
    assert_eq!(status.state, JobState::Exited);
    assert_eq!(status.result, Some(result_blob));
    assert_eq!(
        client.live_job_roots().unwrap(),
        vec![LiveJobRoot {
            job_id,
            manifest_blob: None,
            spec_blob: None,
            result_blob: Some(result_blob),
        }]
    );

    drop(client);
    server.shutdown();
}

fn place_and_stop(log: &mut ShardLog, job_id: JobId, manifest: Option<BlobId>) {
    let term = log.leader_term();
    let placement =
        PlacementRecord::assigned(job_id, 10, Attempt(1), PlacementEpoch(1), 1, 1, 1_000);
    log.append_placement(term, placement).unwrap();
    let exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        worker_id: placement.worker_id,
        epoch: placement.epoch,
        attempt: placement.attempt,
        reason: ExitReason::Moved,
        exit_code: 0,
        exited_at_unix_ms: 2_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        log.append_exit_with_result(term, exit, manifest).unwrap(),
        ExitOutcome::Recorded { .. }
    ));
}

#[test]
fn a_late_owner_record_that_changes_nothing_is_not_written() {
    let tmp = tempdir("rvisor-log-repeat-delayed-owner");
    let term = LeaderTerm(1);
    let mut log = ShardLog::open(tmp.path(), 3, term).unwrap();
    let create = make_create([1; 16], 50_000);
    let tenant = create.tenant_id;
    let stop = BlobId::new(create.blob_tag, [0xA1; 32]);
    let job = log.append_create(term, create, 1_000).unwrap().job_id;
    place_and_stop(&mut log, job, Some(stop));
    let mut resume = make_resume([2; 16], job, 50_000);
    resume.manifest_digest = stop.digest;
    log.append_create(term, resume, 2_500).unwrap();

    let wal_len = || fs::metadata(tmp.path().join("wal.log")).unwrap().len();
    let pointer = |log: &ShardLog| {
        let entry = log.job(job).unwrap();
        (
            entry.incarnation,
            entry.last_snapshot,
            entry.last_snapshot_incarnation,
        )
    };
    let index = log.log_index();
    let length = wal_len();
    for _ in 0..2 {
        assert!(
            !log.record_manifest_owner(term, job, stop.digest, 1)
                .unwrap()
        );
        assert_eq!(log.log_index(), index);
        assert_eq!(wal_len(), length);
        assert!(log.manifest_owned(tenant, &stop.digest));
        assert_eq!(pointer(&log), (2, Some(stop.digest), 1));
    }

    let late = [0xA2; 32];
    assert!(log.record_manifest_owner(term, job, late, 1).unwrap());
    assert!(log.manifest_owned(tenant, &late));
    assert_eq!(pointer(&log), (2, Some(stop.digest), 1));
    assert_eq!(log.log_index(), index + 1);
    let length = wal_len();
    assert!(!log.record_manifest_owner(term, job, late, 1).unwrap());
    assert_eq!(log.log_index(), index + 1);
    assert_eq!(wal_len(), length);
}

#[test]
fn a_zero_or_future_capture_incarnation_never_moves_the_pointer() {
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(3, term);
    let create = make_create([1; 16], 50_000);
    let tenant = create.tenant_id;
    let job = log.append_create(term, create, 1_000).unwrap().job_id;
    for (capture, digest) in [(0, [0xA0; 32]), (2, [0xA2; 32])] {
        assert!(
            log.record_manifest_owner(term, job, digest, capture)
                .unwrap()
        );
        assert!(log.manifest_owned(tenant, &digest));
        let entry = log.job(job).unwrap();
        assert_eq!(entry.last_snapshot, None, "capture incarnation {capture}");
        assert_eq!(entry.last_snapshot_incarnation, 0);
    }
    place_and_stop(&mut log, job, None);
    log.append_create(term, make_resume([2; 16], job, 50_000), 2_500)
        .unwrap();
    let entry = log.job(job).unwrap();
    assert_eq!(entry.incarnation, 2);
    assert_eq!(entry.last_snapshot, None);
    assert_eq!(entry.last_snapshot_incarnation, 0);
}

#[test]
fn last_snapshot_incarnation_tracks_across_resume_wal_snapshot_and_rejects_malformed() {
    let tmp = tempdir("rvisor-log-last-snap-incarnation");
    let shard = 3u16;
    let term = LeaderTerm(1);
    let m1 = [0xA1; 32];
    let m2 = [0xA2; 32];

    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    let job_id = log
        .append_create(term, make_create([0x11; 16], 50_000), 1_000)
        .unwrap()
        .job_id;
    let snap_state = |l: &ShardLog| {
        let e = l.job(job_id).unwrap();
        (e.incarnation, e.last_snapshot, e.last_snapshot_incarnation)
    };
    assert_eq!(snap_state(&log), (1, None, 0));

    // Incarnation 1: place, snapshot m1, stop.
    log.append_placement(
        term,
        PlacementRecord::assigned(job_id, 10, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
    )
    .unwrap();
    assert!(log.record_manifest_owner(term, job_id, m1, 1).unwrap());
    assert_eq!(snap_state(&log), (1, Some(m1), 1));

    log.append_exit(
        term,
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            worker_id: 10,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            reason: ExitReason::Moved,
            exited_at_unix_ms: 2_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
    )
    .unwrap();

    // Resume into incarnation 2: digest stays m1, tag stays 1 (< incarnation 2).
    let mut resume1 = make_create([0x12; 16], 50_000);
    resume1.flags = CreateFlags::new(
        CreateMode::Resume,
        JobTier::OnDemand,
        PreemptionOutcome::Move,
        false,
    );
    resume1.job_id = job_id;
    resume1.manifest_digest = m1;
    log.append_create(term, resume1, 2_500).unwrap();
    assert_eq!(snap_state(&log), (2, Some(m1), 1));

    let late = [0xCF; 32];
    assert!(log.record_manifest_owner(term, job_id, late, 1).unwrap());
    assert_eq!(snap_state(&log), (2, Some(m1), 1));
    assert!(log.manifest_owned(99, &late));

    // WAL replay right after resume preserves (incarnation=2, last_snapshot=m1, tag=1).
    log.sync().unwrap();
    drop(log);
    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    assert_eq!(snap_state(&log), (2, Some(m1), 1));

    assert!(log.manifest_owned(99, &late));

    // Shard snapshot/restore right after resume preserves tag < incarnation.
    let snap_after_resume = log.encode_snapshot().unwrap();
    let restored_after_resume = ShardLog::from_snapshot(&snap_after_resume).unwrap();
    assert_eq!(snap_state(&restored_after_resume), (2, Some(m1), 1));

    // Incarnation 2: place, snapshot m2 -> tag updates to 2.
    log.append_placement(
        term,
        PlacementRecord::assigned(job_id, 10, Attempt(1), PlacementEpoch(2), 1, 1, 1_000),
    )
    .unwrap();
    assert!(log.record_manifest_owner(term, job_id, m2, 2).unwrap());
    assert_eq!(snap_state(&log), (2, Some(m2), 2));

    // WAL replay of "create, snapshot, stop, resume, snapshot" matches live path.
    log.sync().unwrap();
    drop(log);
    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    assert_eq!(snap_state(&log), (2, Some(m2), 2));

    // Stop, resume to incarnation 3, and record the SAME digest m2 -> tag advances to 3.
    log.append_exit(
        term,
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            worker_id: 10,
            epoch: PlacementEpoch(2),
            attempt: Attempt(1),
            exit_code: 0,
            reason: ExitReason::Moved,
            exited_at_unix_ms: 3_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
    )
    .unwrap();
    let mut resume2 = make_create([0x13; 16], 50_000);
    resume2.flags = CreateFlags::new(
        CreateMode::Resume,
        JobTier::OnDemand,
        PreemptionOutcome::Move,
        false,
    );
    resume2.job_id = job_id;
    resume2.manifest_digest = m2;
    log.append_create(term, resume2, 3_500).unwrap();
    assert!(log.record_manifest_owner(term, job_id, m2, 3).unwrap());
    assert_eq!(snap_state(&log), (3, Some(m2), 3));

    // Reopen via WAL, then compact and reopen via snapshot.
    log.sync().unwrap();
    drop(log);
    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    assert_eq!(snap_state(&log), (3, Some(m2), 3));
    log.compact(4_000).unwrap();
    drop(log);
    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    assert_eq!(snap_state(&log), (3, Some(m2), 3));

    // remove_manifest_owner clears both last_snapshot and last_snapshot_incarnation.
    assert!(log.remove_manifest_owner(term, 99, m2).unwrap());
    assert_eq!(snap_state(&log), (3, None, 0));

    // Hand-built shard snapshot bytes with flag 0x08: strict layout and bounds.
    let build_job_snap = |incarnation: u64, snap_tail: &[u8]| {
        let mut p = Vec::new();
        p.extend_from_slice(&shard.to_le_bytes());
        p.extend_from_slice(&0u16.to_le_bytes());
        p.extend_from_slice(&1u64.to_le_bytes()); // leader_term
        p.extend_from_slice(&2u64.to_le_bytes()); // next_sequence
        p.extend_from_slice(&1u64.to_le_bytes()); // log_index
        p.extend_from_slice(&0u64.to_le_bytes()); // dedup entries
        p.extend_from_slice(&1u64.to_le_bytes()); // jobs
        p.extend_from_slice(&job_id.to_le_bytes());
        p.push(JobState::Pending as u8);
        p.push(0x08); // last_snapshot flag only
        p.extend_from_slice(&1u64.to_le_bytes()); // next_epoch
        p.extend_from_slice(&0u64.to_le_bytes()); // exit_count
        p.extend_from_slice(&0u64.to_le_bytes()); // total_exits
        p.extend_from_slice(&incarnation.to_le_bytes());
        p.extend_from_slice(&1u64.to_le_bytes()); // created_log_index
        p.extend_from_slice(&1u64.to_le_bytes()); // updated_log_index
        p.extend_from_slice(&make_create([0x14; 16], 10_000).encode().unwrap());
        p.extend_from_slice(snap_tail);
        build_snapshot(&p)
    };

    // Valid: 32-byte digest + 8-byte incarnation <= job.incarnation.
    let mut valid_tail = m1.to_vec();
    valid_tail.extend_from_slice(&1u64.to_le_bytes());
    let ok = ShardLog::from_snapshot(&build_job_snap(2, &valid_tail)).unwrap();
    assert_eq!(snap_state(&ok), (2, Some(m1), 1));

    // Truncated (digest only, missing 8B tag; or 7B of tag) is refused.
    assert!(matches!(
        ShardLog::from_snapshot(&build_job_snap(2, &m1)),
        Err(LogError::Corruption(_))
    ));
    assert!(matches!(
        ShardLog::from_snapshot(&build_job_snap(2, &valid_tail[..39])),
        Err(LogError::Corruption(_))
    ));
    // Over-long (+1 trailing byte) is refused.
    let mut overlong_tail = valid_tail.clone();
    overlong_tail.push(0);
    assert!(matches!(
        ShardLog::from_snapshot(&build_job_snap(2, &overlong_tail)),
        Err(LogError::Corruption(_))
    ));
    // Tag == 0 or tag > incarnation is refused.
    let mut zero_tag = m1.to_vec();
    zero_tag.extend_from_slice(&0u64.to_le_bytes());
    assert!(matches!(
        ShardLog::from_snapshot(&build_job_snap(2, &zero_tag)),
        Err(LogError::Corruption(_))
    ));
    let mut future_tag = m1.to_vec();
    future_tag.extend_from_slice(&3u64.to_le_bytes());
    assert!(matches!(
        ShardLog::from_snapshot(&build_job_snap(2, &future_tag)),
        Err(LogError::Corruption(_))
    ));
}

#[test]
fn v2_records_survive_wal_and_snapshot_reopen_byte_for_byte() {
    use rvisor_protocol::MESH_ID_BIT;

    let tmp = tempdir("rvisor-log-v2-roundtrip");
    let shard = 3;
    let term = LeaderTerm(1);

    let mut req = make_create([0x7A; 16], 1_900_000_000_000);
    req.environment_id = 0x0012_3456;
    req.mesh_ids = [
        MESH_ID_BIT | 0x101,
        MESH_ID_BIT | 0x202,
        MESH_ID_BIT | 0x303,
        MESH_ID_BIT | 0x404,
    ];
    req.attribution_id = [
        0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xAB, 0xAC, 0xAD, 0xAE,
        0xAF,
    ];
    let expected_create_wire = req.encode().unwrap();

    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    let job_id = log.append_create(term, req, 1_000).unwrap().job_id;
    let placement = PlacementRecord::assigned(
        job_id,
        42,
        Attempt(1),
        PlacementEpoch(1),
        0x1111,
        0x2222,
        1_850_000_000_123,
    );
    let expected_placement_wire = placement.encode().unwrap();
    log.append_placement(term, placement).unwrap();

    let exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        reason: ExitReason::Exited,
        worker_id: 42,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 1_850_000_005_678,
        cpu_usec_total: 987_654,
        mem_byte_ms_total: 123_456_789,
    };
    let expected_exit_wire = exit.encode().unwrap();
    log.append_exit(term, exit).unwrap();
    log.sync().unwrap();
    drop(log);

    // Reopen from WAL only and verify every encoded byte matches.
    let mut from_wal = ShardLog::open(tmp.path(), shard, term).unwrap();
    let entry_wal = from_wal.job(job_id).unwrap();
    assert_eq!(entry_wal.create_request, req);
    assert_eq!(
        entry_wal.create_request.encode().unwrap(),
        expected_create_wire
    );
    assert_eq!(entry_wal.last_exit.unwrap(), exit);
    assert_eq!(
        entry_wal.last_exit.unwrap().encode().unwrap(),
        expected_exit_wire
    );

    // Also add a live placed job so PlacementRecord survives snapshot compaction too.
    let live_id = from_wal
        .append_create(term, make_create([0x7B; 16], 1_900_000_000_000), 1_000)
        .unwrap()
        .job_id;
    let live_place = PlacementRecord::assigned(
        live_id,
        99,
        Attempt(2),
        PlacementEpoch(1),
        0x3333,
        0x4444,
        1_850_000_009_999,
    );
    let expected_live_place_wire = live_place.encode().unwrap();
    from_wal.append_placement(term, live_place).unwrap();

    // Compact to snapshot.bin, reopen from snapshot, verify every byte matches.
    from_wal.compact(2_000).unwrap();
    drop(from_wal);

    let from_snap = ShardLog::open(tmp.path(), shard, term).unwrap();
    let entry_snap = from_snap.job(job_id).unwrap();
    assert_eq!(entry_snap.create_request, req);
    assert_eq!(
        entry_snap.create_request.encode().unwrap(),
        expected_create_wire
    );
    assert_eq!(entry_snap.last_exit.unwrap(), exit);
    assert_eq!(
        entry_snap.last_exit.unwrap().encode().unwrap(),
        expected_exit_wire
    );
    let live_entry = from_snap.job(live_id).unwrap();
    assert_eq!(live_entry.current_placement.unwrap(), live_place);
    assert_eq!(
        live_entry.current_placement.unwrap().encode().unwrap(),
        expected_live_place_wire
    );
    let _ = expected_placement_wire;
}

#[test]
fn old_wal_v1_and_old_snapshot_v1_v2_are_refused_at_open() {
    // 1. Old WAL format version 1 refused at ShardLog::open with explicit error message.
    let tmp_wal = tempdir("rvisor-log-old-wal-v1");
    let mut old_wal = Vec::new();
    old_wal.extend_from_slice(b"RVWL");
    old_wal.extend_from_slice(&1u16.to_le_bytes()); // old WAL format version 1
    old_wal.extend_from_slice(&0u16.to_le_bytes()); // shard_id
    old_wal.extend_from_slice(&1u64.to_le_bytes()); // initial_leader_term
    fs::write(tmp_wal.path().join("wal.log"), &old_wal).unwrap();

    let err = ShardLog::open(tmp_wal.path(), 0, LeaderTerm(1))
        .err()
        .expect("v1 WAL must be refused");
    match err {
        LogError::Corruption(msg) => {
            assert!(
                msg.contains("unsupported WAL format version: 1"),
                "unexpected WAL error message: {msg}"
            );
        }
        other => panic!("expected Corruption for v1 WAL, got {other:?}"),
    }

    // 2. Old snapshot format versions 1 and 2 refused at ShardLog::open with explicit error message.
    for old_ver in [1u16, 2u16] {
        let tmp_snap = tempdir(&format!("rvisor-log-old-snap-v{old_ver}"));
        let mut old_snap = vec![0u8; 24];
        old_snap[0..4].copy_from_slice(b"RVSS");
        old_snap[4..6].copy_from_slice(&old_ver.to_le_bytes());
        fs::write(tmp_snap.path().join("snapshot.bin"), &old_snap).unwrap();

        let err = ShardLog::open(tmp_snap.path(), 0, LeaderTerm(1))
            .err()
            .expect("old snapshot must be refused");
        match err {
            LogError::Corruption(msg) => {
                assert!(
                    msg.contains(&format!("unsupported snapshot format version: {old_ver}")),
                    "unexpected snapshot error message: {msg}"
                );
            }
            other => panic!("expected Corruption for v{old_ver} snapshot, got {other:?}"),
        }
    }
}

#[test]
fn sandbox_moved_exit_with_manifest_sets_owner_last_snapshot_and_exit_atomically() {
    let tmp = tempdir("rvisor-log-sandbox-stop-manifest");
    let shard = 9u16;
    let term = LeaderTerm(1);
    let idx_tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let data_tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data);
    let m1 = [0x11; 32];
    let m2 = BlobId::new(idx_tag, [0x22; 32]);
    let m3 = BlobId::new(idx_tag, [0x33; 32]);
    let bad_class = BlobId::new(data_tag, [0x44; 32]);
    let bad_alg = BlobId::new(BlobTag(9), [0x45; 32]);
    let zero_digest = BlobId::new(idx_tag, [0u8; 32]);

    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    let req = make_create([0xE1; 16], 50_000);
    let tenant_id = req.tenant_id;
    let job_id = log.append_create(term, req, 1_000).unwrap().job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(job_id, 10, Attempt(1), PlacementEpoch(1), 1, 100, 1_000),
    )
    .unwrap();
    // Earlier live snapshot M1.
    assert!(log.record_manifest_owner(term, job_id, m1, 1).unwrap());

    let base_exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        worker_id: 10,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        reason: ExitReason::Moved,
        exited_at_unix_ms: 2_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };

    // Refusals: non-sha256-index tag, invalid algorithm, zero digest, zero BlobId.
    let idx_before = log.log_index();
    assert!(matches!(
        log.append_exit_with_result(term, base_exit, Some(BlobId::ZERO)),
        Err(LogError::Wire(WireError::InvalidField(
            "exit.result must be non-zero"
        )))
    ));
    assert!(matches!(
        log.append_exit_with_result(term, base_exit, Some(bad_alg)),
        Err(LogError::Wire(WireError::InvalidDiscriminant {
            field: "blob_tag.algorithm",
            value: 9,
        }))
    ));
    assert!(matches!(
        log.append_exit_with_result(term, base_exit, Some(bad_class)),
        Err(LogError::Wire(WireError::InvalidField(
            "exit.result must be a sha256 index blob"
        )))
    ));
    assert!(matches!(
        log.append_exit_with_result(term, base_exit, Some(zero_digest)),
        Err(LogError::Wire(WireError::InvalidField(
            "exit.result digest must be non-zero"
        )))
    ));

    // Refusal by name: non-zero result on a sandbox job with any non-Moved exit reason.
    for reason in [
        ExitReason::Exited,
        ExitReason::Killed,
        ExitReason::Failed,
        ExitReason::Signaled,
    ] {
        let non_moved = ExitRecord {
            reason,
            ..base_exit
        };
        assert!(matches!(
            log.append_exit_with_result(term, non_moved, Some(m2)),
            Err(LogError::UnexpectedExitResult {
                job_id: err_job,
                kind: JobKind::Sandbox,
                reason: err_reason,
            }) if err_job == job_id && err_reason == reason
        ));
    }
    assert_eq!(log.log_index(), idx_before);
    assert_eq!(log.job(job_id).unwrap().state, JobState::Placed);
    assert_eq!(log.job(job_id).unwrap().last_snapshot, Some(m1));
    assert!(!log.manifest_owned(tenant_id, &m2.digest));

    // Open MoveIntent -> NonTerminalMoved leaves job live and does NOT record M2.
    let mut move_log = ShardLog::in_memory(shard, term);
    let move_job = move_log
        .append_create(term, make_create([0xE2; 16], 50_000), 1_000)
        .unwrap()
        .job_id;
    move_log
        .append_placement(
            term,
            PlacementRecord::assigned(move_job, 10, Attempt(1), PlacementEpoch(1), 1, 100, 1_000),
        )
        .unwrap();
    move_log
        .append_placement(
            term,
            PlacementRecord {
                kind: PlacementKind::MoveIntent,
                ..PlacementRecord::assigned(
                    move_job,
                    20,
                    Attempt(2),
                    PlacementEpoch(2),
                    2,
                    200,
                    1_000,
                )
            },
        )
        .unwrap();
    let move_exit = ExitRecord {
        job_id: move_job,
        ..base_exit
    };
    let move_idx = move_log.log_index();
    assert_eq!(
        move_log
            .append_exit_with_result(term, move_exit, Some(m2))
            .unwrap(),
        ExitOutcome::NonTerminalMoved { record: move_exit }
    );
    assert_eq!(move_log.log_index(), move_idx);
    assert_eq!(move_log.job(move_job).unwrap().state, JobState::Placed);
    assert_eq!(move_log.job(move_job).unwrap().last_snapshot, None);
    assert!(!move_log.manifest_owned(tenant_id, &m2.digest));

    // Atomic stop exit with M2: sets owner, last_snapshot, last_snapshot_incarnation, and exit
    // in a single applied WAL record.
    let outcome = log
        .append_exit_with_result(term, base_exit, Some(m2))
        .unwrap();
    assert!(matches!(outcome, ExitOutcome::Recorded { .. }));
    assert_eq!(log.log_index(), idx_before + 1);
    let entry = log.job(job_id).unwrap();
    assert_eq!(entry.state, JobState::Exited);
    assert_eq!(entry.last_exit, Some(base_exit));
    assert_eq!(entry.last_snapshot, Some(m2.digest));
    assert_eq!(entry.last_snapshot_incarnation, 1);
    assert_eq!(entry.result, None);
    assert!(log.manifest_owned(tenant_id, &m1));
    assert!(log.manifest_owned(tenant_id, &m2.digest));

    // Repeat with the same result is a duplicate (writes nothing).
    let idx_after = log.log_index();
    assert!(matches!(
        log.append_exit_with_result(term, base_exit, Some(m2))
            .unwrap(),
        ExitOutcome::Deduplicated { .. }
    ));
    // API's follow-up append_exit (result = None) is also a duplicate and keeps M2.
    assert!(matches!(
        log.append_exit_with_result(term, base_exit, None).unwrap(),
        ExitOutcome::Deduplicated { .. }
    ));
    assert_eq!(log.log_index(), idx_after);

    // Repeat with a different result is deduplicated and leaves state untouched.
    assert!(matches!(
        log.append_exit_with_result(term, base_exit, Some(m3))
            .unwrap(),
        ExitOutcome::Deduplicated { .. }
    ));
    assert_eq!(log.log_index(), idx_after);
    assert_eq!(log.job(job_id).unwrap().last_snapshot, Some(m2.digest));
    assert_eq!(log.job(job_id).unwrap().last_snapshot_incarnation, 1);
    assert!(!log.manifest_owned(tenant_id, &m3.digest));
    assert!(
        log.live_job_roots()
            .iter()
            .any(|r| r.job_id == job_id && r.manifest_blob == Some(m2) && r.result_blob.is_none())
    );
    assert!(
        !log.live_job_roots()
            .iter()
            .any(|r| r.manifest_blob == Some(m3) || r.result_blob == Some(m3))
    );

    // Survives single-node reopen (WAL replay without compaction).
    log.sync().unwrap();
    drop(log);
    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    let entry = log.job(job_id).unwrap();
    assert_eq!(entry.state, JobState::Exited);
    assert_eq!(entry.last_exit, Some(base_exit));
    assert_eq!(entry.last_snapshot, Some(m2.digest));
    assert_eq!(entry.last_snapshot_incarnation, 1);
    assert_eq!(entry.result, None);
    assert!(log.manifest_owned(tenant_id, &m2.digest));

    // Survives compaction + reopen.
    log.compact(3_000).unwrap();
    drop(log);
    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    let entry = log.job(job_id).unwrap();
    assert_eq!(entry.state, JobState::Exited);
    assert_eq!(entry.last_snapshot, Some(m2.digest));
    assert_eq!(entry.last_snapshot_incarnation, 1);
    assert_eq!(entry.result, None);
    assert!(log.manifest_owned(tenant_id, &m2.digest));

    // Deleting the stop manifest via remove_manifest_owner unpins it cleanly (no leftover result pin).
    assert!(
        log.remove_manifest_owner(term, tenant_id, m2.digest)
            .unwrap()
    );
    assert!(!log.manifest_owned(tenant_id, &m2.digest));
    assert_eq!(log.job(job_id).unwrap().last_snapshot, None);
    assert!(
        !log.live_job_roots()
            .iter()
            .any(|r| r.manifest_blob == Some(m2) || r.result_blob == Some(m2))
    );

    // A delayed repeat of the Moved exit carrying the deleted manifest M2 is deduplicated
    // and does NOT resurrect M2 as owned, as last_snapshot, or as a GC root.
    let idx_after_delete = log.log_index();
    assert!(matches!(
        log.append_exit_with_result(term, base_exit, Some(m2))
            .unwrap(),
        ExitOutcome::Deduplicated { .. }
    ));
    assert_eq!(log.log_index(), idx_after_delete);
    assert!(!log.manifest_owned(tenant_id, &m2.digest));
    assert_eq!(log.job(job_id).unwrap().last_snapshot, None);
    assert!(
        !log.live_job_roots()
            .iter()
            .any(|r| r.manifest_blob == Some(m2) || r.result_blob == Some(m2))
    );
}

#[test]
fn from_snapshot_and_open_reject_stored_result_with_wrong_tag() {
    let shard = 2u16;
    let term = LeaderTerm(1);
    let jid = JobId::new(shard, 1);
    let exit_rec = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: jid,
        worker_id: 10,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        reason: ExitReason::Exited,
        exited_at_unix_ms: 2_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };

    let build_exited_snap = |result: BlobId| -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&shard.to_le_bytes());
        p.extend_from_slice(&0u16.to_le_bytes());
        p.extend_from_slice(&1u64.to_le_bytes()); // leader_term
        p.extend_from_slice(&2u64.to_le_bytes()); // next_sequence
        p.extend_from_slice(&3u64.to_le_bytes()); // log_index
        p.extend_from_slice(&0u64.to_le_bytes()); // dedup entries
        p.extend_from_slice(&1u64.to_le_bytes()); // jobs
        p.extend_from_slice(&jid.to_le_bytes());
        p.push(JobState::Exited as u8);
        p.push(0x04 | 0x10); // last_exit + result
        p.extend_from_slice(&2u64.to_le_bytes()); // next_epoch
        p.extend_from_slice(&1u64.to_le_bytes()); // exit_count
        p.extend_from_slice(&1u64.to_le_bytes()); // total_exits
        p.extend_from_slice(&1u64.to_le_bytes()); // incarnation
        p.extend_from_slice(&1u64.to_le_bytes()); // created_log_index
        p.extend_from_slice(&3u64.to_le_bytes()); // updated_log_index
        p.extend_from_slice(
            &make_image_build_create([0x63; 16], 10_000)
                .encode()
                .unwrap(),
        );
        p.extend_from_slice(&exit_rec.encode().unwrap());
        p.extend_from_slice(&result.to_bytes());
        build_snapshot(&p)
    };

    let wrong_class = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
        [0x61; 32],
    );
    let snap_wrong_class = build_exited_snap(wrong_class);
    match ShardLog::from_snapshot(&snap_wrong_class).err().unwrap() {
        LogError::Corruption(msg) => {
            assert!(
                msg.contains("invalid result blob in snapshot")
                    && msg.contains("sha256 index blob"),
                "unexpected message: {msg}"
            );
        }
        other => panic!("expected Corruption, got {other:?}"),
    }

    let tmp = tempdir("rvisor-log-snap-bad-result-tag");
    std::fs::write(tmp.path().join("snapshot.bin"), &snap_wrong_class).unwrap();
    match ShardLog::open(tmp.path(), shard, term).err().unwrap() {
        LogError::Corruption(msg) => {
            assert!(
                msg.contains("invalid result blob in snapshot")
                    && msg.contains("sha256 index blob"),
                "unexpected open message: {msg}"
            );
        }
        other => panic!("expected Corruption at open, got {other:?}"),
    }

    let zero_digest = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0u8; 32],
    );
    match ShardLog::from_snapshot(&build_exited_snap(zero_digest))
        .err()
        .unwrap()
    {
        LogError::Corruption(msg) => {
            assert!(
                msg.contains("invalid result blob in snapshot")
                    && msg.contains("digest must be non-zero"),
                "unexpected zero-digest message: {msg}"
            );
        }
        other => panic!("expected Corruption for zero digest, got {other:?}"),
    }
}

#[test]
fn stale_sandbox_moved_exit_with_manifest_rejected_without_recording_manifest() {
    let shard = 9u16;
    let term = LeaderTerm(1);
    let idx_tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let m_stale_epoch = BlobId::new(idx_tag, [0x71; 32]);
    let m_stale_attempt = BlobId::new(idx_tag, [0x72; 32]);
    let m_after_exit = BlobId::new(idx_tag, [0x73; 32]);
    let m_live = BlobId::new(idx_tag, [0x74; 32]);

    let mut log = ShardLog::in_memory(shard, term);
    let req = make_create([0xE3; 16], 50_000);
    let tenant_id = req.tenant_id;
    let job_id = log.append_create(term, req, 1_000).unwrap().job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(job_id, 10, Attempt(1), PlacementEpoch(1), 1, 100, 1_000),
    )
    .unwrap();
    log.append_placement(
        term,
        PlacementRecord::assigned(job_id, 10, Attempt(2), PlacementEpoch(2), 1, 100, 1_000),
    )
    .unwrap();

    let idx_before = log.log_index();
    let stale_epoch_exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        worker_id: 10,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        reason: ExitReason::Moved,
        exited_at_unix_ms: 2_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        log.append_exit_with_result(term, stale_epoch_exit, Some(m_stale_epoch)),
        Err(LogError::StaleExit { job_id: j, .. }) if j == job_id
    ));
    let stale_attempt_exit = ExitRecord {
        epoch: PlacementEpoch(2),
        attempt: Attempt(1),
        ..stale_epoch_exit
    };
    assert!(matches!(
        log.append_exit_with_result(term, stale_attempt_exit, Some(m_stale_attempt)),
        Err(LogError::StaleExit { job_id: j, .. }) if j == job_id
    ));
    assert_eq!(log.log_index(), idx_before);
    assert_eq!(log.job(job_id).unwrap().state, JobState::Placed);
    assert_eq!(log.job(job_id).unwrap().last_snapshot, None);
    assert!(!log.manifest_owned(tenant_id, &m_stale_epoch.digest));
    assert!(!log.manifest_owned(tenant_id, &m_stale_attempt.digest));

    // Record the real stop exit at epoch 2, then verify a stale epoch-1 Moved exit is still
    // answered StaleExit and leaves state untouched.
    let real_exit = ExitRecord {
        epoch: PlacementEpoch(2),
        attempt: Attempt(2),
        ..stale_epoch_exit
    };
    assert!(matches!(
        log.append_exit_with_result(term, real_exit, Some(m_live))
            .unwrap(),
        ExitOutcome::Recorded { .. }
    ));
    let idx_after = log.log_index();
    assert!(matches!(
        log.append_exit_with_result(term, stale_epoch_exit, Some(m_after_exit)),
        Err(LogError::StaleExit { job_id: j, .. }) if j == job_id
    ));
    assert_eq!(log.log_index(), idx_after);
    assert_eq!(log.job(job_id).unwrap().last_snapshot, Some(m_live.digest));
    assert!(!log.manifest_owned(tenant_id, &m_after_exit.digest));
}

#[test]
fn record_manifest_owner_after_exit_records_ownership_without_moving_last_snapshot() {
    let tmp = tempdir("rvisor-log-late-owner-after-exit");
    let shard = 9u16;
    let term = LeaderTerm(1);
    let idx_tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let m1 = [0x81; 32];
    let m2 = BlobId::new(idx_tag, [0x82; 32]);

    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    let req = make_create([0xE4; 16], 50_000);
    let tenant_id = req.tenant_id;
    let job_id = log.append_create(term, req, 1_000).unwrap().job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(job_id, 10, Attempt(1), PlacementEpoch(1), 1, 100, 1_000),
    )
    .unwrap();

    // Stop exit lands with M2 while an earlier live snapshot M1's owner record is still delayed.
    let stop_exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        worker_id: 10,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        reason: ExitReason::Moved,
        exited_at_unix_ms: 2_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        log.append_exit_with_result(term, stop_exit, Some(m2))
            .unwrap(),
        ExitOutcome::Recorded { .. }
    ));

    // Worker-first order's follow-up record_manifest_owner(M2) is a no-op.
    let idx_after_exit = log.log_index();
    assert!(
        !log.record_manifest_owner(term, job_id, m2.digest, 1)
            .unwrap()
    );
    assert_eq!(log.log_index(), idx_after_exit);

    // Delayed record_manifest_owner(M1) records ownership of M1 without moving last_snapshot.
    assert!(log.record_manifest_owner(term, job_id, m1, 1).unwrap());
    assert_eq!(log.log_index(), idx_after_exit + 1);
    assert!(log.manifest_owned(tenant_id, &m1));
    assert!(log.manifest_owned(tenant_id, &m2.digest));
    let entry = log.job(job_id).unwrap();
    assert_eq!(entry.last_snapshot, Some(m2.digest));
    assert_eq!(entry.last_snapshot_incarnation, 1);

    // Repeating delayed record_manifest_owner(M1) is a no-op.
    assert!(!log.record_manifest_owner(term, job_id, m1, 1).unwrap());
    assert_eq!(log.log_index(), idx_after_exit + 1);

    // WAL replay agrees (does not move last_snapshot to M1).
    log.sync().unwrap();
    drop(log);
    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();
    assert!(log.manifest_owned(tenant_id, &m1));
    assert!(log.manifest_owned(tenant_id, &m2.digest));
    let entry = log.job(job_id).unwrap();
    assert_eq!(entry.last_snapshot, Some(m2.digest));
    assert_eq!(entry.last_snapshot_incarnation, 1);

    // Compaction + reopen agrees.
    log.compact(3_000).unwrap();
    drop(log);
    let log = ShardLog::open(tmp.path(), shard, term).unwrap();
    assert!(log.manifest_owned(tenant_id, &m1));
    assert!(log.manifest_owned(tenant_id, &m2.digest));
    let entry = log.job(job_id).unwrap();
    assert_eq!(entry.last_snapshot, Some(m2.digest));
    assert_eq!(entry.last_snapshot_incarnation, 1);
}

#[test]
fn repeat_exit_with_unusable_result_deduplicates_without_wal_write() {
    let tmp = tempdir("rvisor-log-repeat-unusable-result");
    let shard = 6u16;
    let term = LeaderTerm(1);
    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();

    let job_id = log
        .append_create(term, make_image_build_create([0xE1; 16], 50_000), 1_000)
        .unwrap()
        .job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(job_id, 10, Attempt(1), PlacementEpoch(1), 1, 100, 1_000),
    )
    .unwrap();

    let killed = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        worker_id: 10,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: -9,
        reason: ExitReason::Killed,
        exited_at_unix_ms: 1_500,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        log.append_exit_with_result(term, killed, None).unwrap(),
        ExitOutcome::Recorded { .. }
    ));
    log.sync().unwrap();

    let idx_after_killed = log.log_index();
    let wal_len_after_killed = std::fs::metadata(tmp.path().join("wal.log")).unwrap().len();

    let wrong_class = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
        [0xE2; 32],
    );
    let zero_digest = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0u8; 32],
    );

    for (label, bad_result) in [("wrong class", wrong_class), ("zero digest", zero_digest)] {
        let repeat = ExitRecord {
            reason: ExitReason::Exited,
            exit_code: 0,
            exited_at_unix_ms: 1_600,
            ..killed
        };
        assert_eq!(
            log.append_exit_with_result(term, repeat, Some(bad_result))
                .unwrap_or_else(|e| panic!("repeat with {label} must deduplicate, got {e:?}")),
            ExitOutcome::Deduplicated {
                record: killed,
                exit_count: 1,
            },
            "repeat with {label}"
        );
    }

    log.sync().unwrap();
    assert_eq!(log.log_index(), idx_after_killed);
    assert_eq!(
        std::fs::metadata(tmp.path().join("wal.log")).unwrap().len(),
        wal_len_after_killed,
        "deduplicated repeats must not append to the WAL"
    );
    let entry = log.job(job_id).unwrap();
    assert_eq!(entry.state, JobState::Exited);
    assert_eq!(entry.last_exit, Some(killed));
    assert_eq!(entry.result, None);

    drop(log);
    let reopened = ShardLog::open(tmp.path(), shard, term).unwrap();
    assert_eq!(reopened.log_index(), idx_after_killed);
    let entry = reopened.job(job_id).unwrap();
    assert_eq!(entry.state, JobState::Exited);
    assert_eq!(entry.last_exit, Some(killed));
    assert_eq!(entry.result, None);
}

#[test]
fn terminal_exit_cancelling_stop_refuses_unusable_result_without_wal_write() {
    let tmp = tempdir("rvisor-log-stop-cancel-bad-result");
    let shard = 6u16;
    let term = LeaderTerm(1);
    let mut log = ShardLog::open(tmp.path(), shard, term).unwrap();

    let idx_tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let m2 = BlobId::new(idx_tag, [0xE3; 32]);
    let r1 = BlobId::new(idx_tag, [0xE4; 32]);
    let wrong_class = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
        [0xE5; 32],
    );
    let zero_digest = BlobId::new(idx_tag, [0u8; 32]);

    // 1. Sandbox stopped with Moved + M2; cancelling Killed exit with a result must be refused.
    let sb = log
        .append_create(term, make_create([0xE6; 16], 50_000), 1_000)
        .unwrap()
        .job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(sb, 10, Attempt(1), PlacementEpoch(1), 1, 100, 1_000),
    )
    .unwrap();
    let sb_stop = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: sb,
        worker_id: 10,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        reason: ExitReason::Moved,
        exited_at_unix_ms: 1_500,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    log.append_exit_with_result(term, sb_stop, Some(m2))
        .unwrap();
    log.sync().unwrap();
    let idx_sb = log.log_index();
    let wal_len_sb = std::fs::metadata(tmp.path().join("wal.log")).unwrap().len();

    let sb_cancel = ExitRecord {
        reason: ExitReason::Killed,
        exit_code: -9,
        exited_at_unix_ms: 1_600,
        ..sb_stop
    };
    assert!(matches!(
        log.append_exit_with_result(term, sb_cancel, Some(m2)),
        Err(LogError::UnexpectedExitResult {
            job_id,
            kind: JobKind::Sandbox,
            reason: ExitReason::Killed,
        }) if job_id == sb
    ));
    assert!(matches!(
        log.append_exit_with_result(term, sb_cancel, Some(wrong_class)),
        Err(LogError::Wire(WireError::InvalidField(_)))
    ));
    log.sync().unwrap();
    assert_eq!(log.log_index(), idx_sb);
    assert_eq!(
        std::fs::metadata(tmp.path().join("wal.log")).unwrap().len(),
        wal_len_sb
    );
    let sb_entry = log.job(sb).unwrap();
    assert_eq!(sb_entry.last_exit, Some(sb_stop));
    assert_eq!(sb_entry.last_snapshot, Some(m2.digest));

    // 2. ImageBuild stopped with Moved + R1; cancelling Exited exit with bad blob must be refused.
    let ib = log
        .append_create(term, make_image_build_create([0xE7; 16], 50_000), 1_700)
        .unwrap()
        .job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(ib, 10, Attempt(1), PlacementEpoch(1), 1, 100, 1_000),
    )
    .unwrap();
    let ib_stop = ExitRecord {
        job_id: ib,
        ..sb_stop
    };
    log.append_exit_with_result(term, ib_stop, Some(r1))
        .unwrap();
    log.sync().unwrap();
    let idx_ib = log.log_index();
    let wal_len_ib = std::fs::metadata(tmp.path().join("wal.log")).unwrap().len();

    let ib_cancel = ExitRecord {
        reason: ExitReason::Exited,
        exit_code: 0,
        exited_at_unix_ms: 1_800,
        ..ib_stop
    };
    assert!(matches!(
        log.append_exit_with_result(term, ib_cancel, Some(wrong_class)),
        Err(LogError::Wire(WireError::InvalidField(_)))
    ));
    assert!(matches!(
        log.append_exit_with_result(term, ib_cancel, Some(zero_digest)),
        Err(LogError::Wire(WireError::InvalidField(_)))
    ));
    log.sync().unwrap();
    assert_eq!(log.log_index(), idx_ib);
    assert_eq!(
        std::fs::metadata(tmp.path().join("wal.log")).unwrap().len(),
        wal_len_ib
    );
    let ib_entry = log.job(ib).unwrap();
    assert_eq!(ib_entry.last_exit, Some(ib_stop));
    assert_eq!(ib_entry.result, Some(r1));
}

#[test]
fn from_snapshot_rejects_unexpected_result_on_exited_sandbox() {
    let shard = 2u16;
    let term = LeaderTerm(1);
    let jid = JobId::new(shard, 1);
    let valid_blob = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0x65; 32],
    );

    let build_exited_snap = |req: JobCreateRequest, reason: ExitReason| -> Vec<u8> {
        let exit_rec = ExitRecord {
            record_version: RECORD_VERSION,
            job_id: jid,
            worker_id: 10,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: if reason == ExitReason::Killed { -9 } else { 0 },
            reason,
            exited_at_unix_ms: 2_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        let mut p = Vec::new();
        p.extend_from_slice(&shard.to_le_bytes());
        p.extend_from_slice(&0u16.to_le_bytes());
        p.extend_from_slice(&1u64.to_le_bytes()); // leader_term
        p.extend_from_slice(&2u64.to_le_bytes()); // next_sequence
        p.extend_from_slice(&3u64.to_le_bytes()); // log_index
        p.extend_from_slice(&0u64.to_le_bytes()); // dedup entries
        p.extend_from_slice(&1u64.to_le_bytes()); // jobs
        p.extend_from_slice(&jid.to_le_bytes());
        p.push(JobState::Exited as u8);
        p.push(0x04 | 0x10); // last_exit + result
        p.extend_from_slice(&2u64.to_le_bytes()); // next_epoch
        p.extend_from_slice(&1u64.to_le_bytes()); // exit_count
        p.extend_from_slice(&1u64.to_le_bytes()); // total_exits
        p.extend_from_slice(&1u64.to_le_bytes()); // incarnation
        p.extend_from_slice(&1u64.to_le_bytes()); // created_log_index
        p.extend_from_slice(&3u64.to_le_bytes()); // updated_log_index
        p.extend_from_slice(&req.encode().unwrap());
        p.extend_from_slice(&exit_rec.encode().unwrap());
        p.extend_from_slice(&valid_blob.to_bytes());
        build_snapshot(&p)
    };

    for reason in [ExitReason::Exited, ExitReason::Killed] {
        let snap = build_exited_snap(make_create([0x66; 16], 10_000), reason);
        match ShardLog::from_snapshot(&snap) {
            Err(LogError::Corruption(msg)) => {
                assert!(
                    msg.contains("invalid result blob in snapshot")
                        && msg.contains("unexpected exit result"),
                    "{reason:?}: unexpected corruption message: {msg}"
                );
            }
            Err(other) => {
                panic!("expected Corruption for sandbox {reason:?} with result, got Err({other:?})")
            }
            Ok(_) => panic!("expected Corruption for sandbox {reason:?} with result, got Ok"),
        }

        let tmp = tempdir("rvisor-log-snap-unexpected-sandbox-result");
        std::fs::write(tmp.path().join("snapshot.bin"), &snap).unwrap();
        assert!(
            matches!(
                ShardLog::open(tmp.path(), shard, term),
                Err(LogError::Corruption(_))
            ),
            "{reason:?}: ShardLog::open must reject corrupt snapshot"
        );
    }

    // Control: the same syntactically valid blob is still accepted on an exited ImageBuild.
    let valid_ib_snap = build_exited_snap(
        make_image_build_create([0x67; 16], 10_000),
        ExitReason::Exited,
    );
    let loaded = ShardLog::from_snapshot(&valid_ib_snap).expect("valid image-build snapshot");
    assert_eq!(loaded.job(jid).unwrap().result, Some(valid_blob));
}

#[test]
fn gpu_class_and_worker_networks_rpc_roundtrip_and_queries() {
    let gc = rvisor_protocol::GpuClass {
        pci_vendor_id: 0x10de,
        pci_device_id: 0x2330,
        memory_mib: 81_920,
        driver_version: "580.105.08".to_owned(),
        mig_profile: "1g.10gb".to_owned(),
    };
    let manifest = [0xAB; 32];
    let job_id = JobId::new(1, 7);

    // Wire round-trip for all new ControlMessage variants (#1778 and #2352).
    for msg in [
        ControlMessage::RecordJobGpuClass {
            job_id,
            gpu_class: gc.clone(),
        },
        ControlMessage::RecordSnapshotGpuClass {
            manifest,
            gpu_class: gc.clone(),
        },
        ControlMessage::QuerySnapshotGpuClass { manifest },
        ControlMessage::QuerySnapshotGpuClassReply {
            gpu_class: Some(gc.clone()),
        },
        ControlMessage::QuerySnapshotGpuClassReply { gpu_class: None },
        ControlMessage::QueryWorkerNetworks {
            worker_identity: "worker-alpha".to_owned(),
        },
        ControlMessage::QueryWorkerNetworksReply {
            network_ids: vec![1, 42],
            mesh_ids: vec![1u64 << 63 | 9],
        },
    ] {
        let frame = msg.encode_frame(99).expect("encode frame");
        let (hdr, decoded) = ControlMessage::decode_frame(&frame).expect("decode frame");
        assert_eq!(hdr.correlation_id, 99);
        assert_eq!(decoded, msg);
    }

    // End-to-end SharedShardLog + LogServer + LogClient verification.
    let shared = SharedShardLog::new(ShardLog::in_memory(1, LeaderTerm(1)));
    let mut server = LogServer::bind("127.0.0.1:0", shared).expect("start log server");
    let mut client =
        LogClient::connect(server.local_addr(), Duration::from_secs(5)).expect("connect");

    let mut req = make_create([0xCC; 16], 50_000);
    req.mesh_ids = [1u64 << 63 | 5, 0, 0, 0];
    let created = client
        .append_create(Some(LeaderTerm(1)), req, 1_000)
        .expect("append_create rpc")
        .expect("append_create committed");
    let placement = PlacementRecord {
        record_version: RECORD_VERSION,
        job_id: created.job_id,
        worker_id: 77,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        placed_at_unix_ms: 1_000,
        network_id: created.job_id.private_network_id().unwrap(),
        kind: PlacementKind::Assigned,
        egress_block: 0,
    };
    client
        .append_placement(LeaderTerm(1), placement)
        .expect("append_placement rpc")
        .expect("append_placement committed");
    client
        .register_worker(WorkerSummary {
            worker_id: 77,
            identity: "worker-alpha".to_owned(),
            listen_addr: "10.0.0.77:9100".to_owned(),
            tunnel_addr: "10.0.0.77:9200".to_owned(),
            spiffe_uri: String::new(),
            arch: HostArch::X86_64,
            lease_term: LeaseTerm(1),
            total_cpu_millis: 8_000,
            free_cpu_millis: 6_000,
            total_memory_mib: 16_384,
            free_memory_mib: 12_288,
            reclaimable: false,
            draining: false,
            active_jobs: 1,
        })
        .expect("register_worker");

    // Record job GpuClass -> record_manifest_owner automatically populates snapshot GpuClass.
    client
        .record_job_gpu_class(created.job_id, gc.clone())
        .expect("record_job_gpu_class");
    client
        .record_manifest_owner(created.job_id, manifest, 0)
        .expect("record_manifest_owner rpc")
        .expect("record_manifest_owner committed");
    assert_eq!(
        client
            .query_snapshot_gpu_class(manifest)
            .expect("query_snapshot_gpu_class"),
        Some(gc)
    );

    // Query worker networks returns the live placement's home network and mesh IDs.
    let nets = client
        .query_worker_networks("worker-alpha")
        .expect("query_worker_networks");
    assert_eq!(nets.network_ids, vec![placement.network_id]);
    assert_eq!(nets.mesh_ids, vec![1u64 << 63 | 5]);
    assert_eq!(
        client
            .query_worker_networks("unknown-worker")
            .expect("query_worker_networks unknown"),
        rvisor_infra_log::WorkerNetworks::default()
    );

    server.shutdown();
}
