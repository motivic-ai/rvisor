#![forbid(unsafe_code)]

//! Thorough integration tests for WAL crash-recovery, compaction, two-phase moves,
//! shard routing, and internal control-plane RPC framing (`RVSC` + `RVSP` multiplexing).

use std::fs::{self, OpenOptions};
use std::io::{Cursor as IoCursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use rvisor_infra_log::rpc::{
    CONTROL_FRAME_MAGIC, ControlFrameHeader, ControlMessage, MAX_CONTROL_FRAME_PAYLOAD, RpcError,
    SandboxSummary, TerminateRpcStatus, WorkerSummary, read_control_frame, read_frame_after_magic,
    write_control_frame,
};
use rvisor_infra_log::{
    ExitOutcome, LogError, SandboxState, ShardLog, ShardLogConfig, SyncMode, route_shard,
};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, ExitReason, ExitRecord,
    FRAME_MAGIC, FrameHeader, HashAlgorithm, HostArch, HostProbe, JobTier, JoinRequest, LeaderTerm,
    LeaseTerm, PlacementEpoch, PlacementKind, PlacementRecord, PreemptionOutcome, RECORD_VERSION,
    RequestId, SandboxCreateRequest, SandboxId, WireError, WorkerMessage,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_create(req_id: RequestId, deadline_unix_ms: u64) -> SandboxCreateRequest {
    SandboxCreateRequest {
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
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
        sandbox_id: SandboxId::ZERO,
    }
}

fn make_resume(req_id: RequestId, sid: SandboxId, deadline_unix_ms: u64) -> SandboxCreateRequest {
    SandboxCreateRequest {
        flags: CreateFlags::new(
            CreateMode::Resume,
            JobTier::General,
            PreemptionOutcome::Stop,
            false,
        ),
        sandbox_id: sid,
        ..make_create(req_id, deadline_unix_ms)
    }
}

#[test]
fn sequence_counter_is_independent_of_log_index() {
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(7, term);

    let c1 = log
        .append_create(term, make_create([1; 16], 10_000), 1_000)
        .unwrap();
    assert_eq!(c1.sandbox_id, SandboxId::new(7, 1));
    assert_eq!(c1.log_index, 1);

    // Interleave placement, move intent, move abort, exit, and leader term advance.
    let p1 = log
        .append_placement(
            term,
            PlacementRecord::assigned(c1.sandbox_id, 10, Attempt(1), PlacementEpoch(1), 1, 2),
        )
        .unwrap();
    assert_eq!(p1.log_index, 2);

    log.begin_move(term, c1.sandbox_id, 20, Attempt(1), 1, 3)
        .unwrap();
    log.abort_move(term, c1.sandbox_id).unwrap();

    log.append_exit(
        term,
        ExitRecord {
            record_version: RECORD_VERSION,
            sandbox_id: c1.sandbox_id,
            reason: ExitReason::Exited,
            worker_id: 10,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 2_000,
        },
    )
    .unwrap();
    log.advance_leader_term(LeaderTerm(2)).unwrap();

    // Next create gets sequence 2 even though log_index is 7.
    let c2 = log
        .append_create(LeaderTerm(2), make_create([2; 16], 10_000), 2_500)
        .unwrap();
    assert_eq!(c2.sandbox_id, SandboxId::new(7, 2));
    assert_eq!(c2.log_index, 7);
}

#[test]
fn move_intent_commit_abort_and_leader_takeover_fencing() {
    let term1 = LeaderTerm(1);
    let mut log = ShardLog::in_memory(0, term1);

    let s1 = log
        .append_create(term1, make_create([0xA1; 16], 50_000), 1_000)
        .unwrap()
        .sandbox_id;
    let s2 = log
        .append_create(term1, make_create([0xA2; 16], 50_000), 1_000)
        .unwrap()
        .sandbox_id;
    let s3 = log
        .append_create(term1, make_create([0xA3; 16], 50_000), 1_000)
        .unwrap()
        .sandbox_id;

    let src1 = PlacementRecord::assigned(s1, 10, Attempt(1), PlacementEpoch(1), 100, 1);
    let src2 = PlacementRecord::assigned(s2, 10, Attempt(1), PlacementEpoch(1), 100, 2);
    let src3 = PlacementRecord::assigned(s3, 10, Attempt(1), PlacementEpoch(1), 100, 3);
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
            PlacementRecord::assigned(s1, 20, Attempt(1), PlacementEpoch(2), 100, 11),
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
        sandbox_id: s1,
        reason: ExitReason::Exited,
        worker_id: 10,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 2_000,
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
        sandbox_id: s2,
        reason: ExitReason::Moved,
        worker_id: 10,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 2_100,
    };
    assert!(matches!(
        log.append_exit(term1, moved_exit).unwrap(),
        ExitOutcome::NonTerminalMoved { .. }
    ));
    assert_eq!(log.sandbox(s2).unwrap().state, SandboxState::Placed);
    assert_eq!(log.sandbox(s2).unwrap().exit_count, 0);

    // Mismatched Assigned while MoveIntent is open must fail.
    assert!(matches!(
        log.append_placement(
            term1,
            PlacementRecord::assigned(s2, 99, Attempt(1), PlacementEpoch(2), 100, 22),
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
                sandbox_id: s2,
                reason: ExitReason::Exited,
                worker_id: 10,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2_200,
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
    assert_eq!(aborted[0].sandbox_id, s3);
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
            PlacementRecord::assigned(s3, 30, Attempt(1), PlacementEpoch(2), 100, 33),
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
        sandbox_id: s3,
        reason: ExitReason::Signaled,
        worker_id: 10,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 15,
        exited_at_unix_ms: 3_000,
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
        .sandbox_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(sid, 1, Attempt(1), PlacementEpoch(1), 1, 1),
    )
    .unwrap();
    log.begin_move(term, sid, 2, Attempt(1), 1, 2).unwrap();

    // Source exits before freeze/commit.
    let exit = ExitRecord {
        record_version: RECORD_VERSION,
        sandbox_id: sid,
        reason: ExitReason::Exited,
        worker_id: 1,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 1_500,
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
    let wrong_shard = make_resume([0xC1; 16], SandboxId::new(9, 1), 10_000);
    assert!(matches!(
        log.append_create(term, wrong_shard, 1_000).unwrap_err(),
        LogError::WrongShard {
            expected: 4,
            got: 9
        }
    ));

    // Sequence 0 rejected.
    let zero_seq = make_resume([0xC2; 16], SandboxId::new(4, 0), 10_000);
    assert!(matches!(
        log.append_create(term, zero_seq, 1_000).unwrap_err(),
        LogError::InvalidSandboxId(_)
    ));

    // Create, place, exit, resume, and retry the exact same resume RequestId while live.
    let sid = log
        .append_create(term, make_create([0xC3; 16], 10_000), 1_000)
        .unwrap()
        .sandbox_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(sid, 1, Attempt(1), PlacementEpoch(1), 1, 1),
    )
    .unwrap();
    log.append_exit(
        term,
        ExitRecord {
            record_version: RECORD_VERSION,
            sandbox_id: sid,
            reason: ExitReason::Exited,
            worker_id: 1,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 2_000,
        },
    )
    .unwrap();

    let resume_req = make_resume([0xC4; 16], sid, 10_000);
    let r1 = log.append_create(term, resume_req, 3_000).unwrap();
    assert!(!r1.deduplicated);
    assert_eq!(r1.sandbox_id, sid);

    // Retrying the exact same resume RequestId returns deduplicated hit (not SandboxAlreadyLive).
    let r2 = log.append_create(term, resume_req, 3_500).unwrap();
    assert!(r2.deduplicated);
    assert_eq!(r2.sandbox_id, sid);

    // Stale exit from incarnation 1 must be rejected while incarnation 2 is live.
    let stale_inc1_exit = ExitRecord {
        record_version: RECORD_VERSION,
        sandbox_id: sid,
        reason: ExitReason::Exited,
        worker_id: 1,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 2_000,
    };
    assert!(matches!(
        log.append_exit(term, stale_inc1_exit).unwrap_err(),
        LogError::StaleExit { .. }
    ));

    // Place incarnation 2 and exit cleanly.
    log.append_placement(
        term,
        PlacementRecord::assigned(sid, 2, Attempt(1), PlacementEpoch(2), 1, 2),
    )
    .unwrap();
    let inc2_exit = ExitRecord {
        record_version: RECORD_VERSION,
        sandbox_id: sid,
        reason: ExitReason::Killed,
        worker_id: 2,
        epoch: PlacementEpoch(2),
        attempt: Attempt(1),
        exit_code: 9,
        exited_at_unix_ms: 4_000,
    };
    assert!(matches!(
        log.append_exit(term, inc2_exit).unwrap(),
        ExitOutcome::Recorded { exit_count: 1, .. }
    ));
    let entry = log.sandbox(sid).unwrap();
    assert_eq!(entry.incarnation, 2);
    assert_eq!(entry.exit_count, 1);
    assert_eq!(entry.total_exits, 2);
}

#[test]
fn wal_crash_recovery_reopen_and_compaction_dedup_retention() {
    let tmp = TempDir::new("rvisor-n1-wal");
    let shard = 2;
    let term1 = LeaderTerm(1);

    let req_short = make_create([0xD1; 16], 5_000);
    let req_exact = make_create([0xD2; 16], 6_000);
    let req_long = make_create([0xD3; 16], 20_000);

    let (s1, s2, s3) = {
        let mut log = ShardLog::open(&tmp.0, shard, term1).unwrap();
        let s1 = log
            .append_create(term1, req_short, 1_000)
            .unwrap()
            .sandbox_id;
        let s2 = log
            .append_create(term1, req_exact, 1_000)
            .unwrap()
            .sandbox_id;
        let s3 = log
            .append_create(term1, req_long, 1_000)
            .unwrap()
            .sandbox_id;

        log.append_placement(
            term1,
            PlacementRecord::assigned(s1, 10, Attempt(1), PlacementEpoch(1), 11, 22),
        )
        .unwrap();
        log.append_placement(
            term1,
            PlacementRecord::assigned(s2, 20, Attempt(1), PlacementEpoch(1), 33, 44),
        )
        .unwrap();
        // Open a move intent on s2 before crash!
        log.begin_move(term1, s2, 30, Attempt(1), 33, 55).unwrap();

        log.append_exit(
            term1,
            ExitRecord {
                record_version: RECORD_VERSION,
                sandbox_id: s1,
                reason: ExitReason::Exited,
                worker_id: 10,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2_000,
            },
        )
        .unwrap();
        (s1, s2, s3)
    };

    // Simulate crash & reopen from WAL alone (no snapshot yet).
    {
        let mut log = ShardLog::open(&tmp.0, shard, LeaderTerm(99)).unwrap();
        // Persisted leader term wins over initial_leader_term on recovery.
        assert_eq!(log.leader_term(), term1);
        assert_eq!(log.next_sequence(), 4);
        assert_eq!(log.sandbox(s1).unwrap().state, SandboxState::Exited);
        assert_eq!(log.sandbox(s1).unwrap().exit_count, 1);
        assert_eq!(log.placement(s1), None);
        assert_eq!(log.placement(s2).unwrap().worker_id, 20);
        assert_eq!(log.open_move_intent(s2).unwrap().worker_id, 30);
        assert_eq!(log.next_placement_epoch(s2), Some(PlacementEpoch(3)));
        assert_eq!(log.sandbox(s3).unwrap().state, SandboxState::Pending);

        // Compact at t = 6_000:
        // - req_short (deadline 5_000 < 6_000) -> pruned
        // - req_exact (deadline 6_000 == 6_000) -> retained
        // - req_long (deadline 20_000 > 6_000) -> retained
        let stats = log.compact(6_000).unwrap();
        assert_eq!(stats.pruned_dedup_entries, 1);
        assert_eq!(stats.retained_dedup_entries, 2);
        assert_eq!(stats.sandbox_count, 3);
        assert_eq!(log.dedup_len(), 2);

        // Append more mutations AFTER compaction so reopen must replay snapshot + WAL tail.
        let term2 = LeaderTerm(2);
        let aborted = log.advance_leader_term(term2).unwrap();
        assert_eq!(aborted.len(), 1);
        assert_eq!(aborted[0].sandbox_id, s2);

        let s4 = log
            .append_create(term2, make_create([0xD4; 16], 30_000), 6_000)
            .unwrap()
            .sandbox_id;
        assert_eq!(s4, SandboxId::new(shard, 4));
    }

    // Reopen after snapshot + post-compaction WAL tail.
    {
        let mut log = ShardLog::open(&tmp.0, shard, LeaderTerm(1)).unwrap();
        assert_eq!(log.leader_term(), LeaderTerm(2));
        assert_eq!(log.sandbox_count(), 4);
        assert_eq!(log.open_move_intent(s2), None);
        assert_eq!(log.placement(s2).unwrap().worker_id, 20);
        assert_eq!(log.next_placement_epoch(s2), Some(PlacementEpoch(3)));

        // Unexpired dedup entry req_long survived compaction + reopen -> exact original SandboxId.
        let retry_long = log.append_create(LeaderTerm(2), req_long, 15_000).unwrap();
        assert!(retry_long.deduplicated);
        assert_eq!(retry_long.sandbox_id, s3);

        // Exact-boundary entry req_exact survived compaction at t=6_000 -> works at 6_000, refused at 6_001.
        let retry_exact = log.append_create(LeaderTerm(2), req_exact, 6_000).unwrap();
        assert!(retry_exact.deduplicated);
        assert_eq!(retry_exact.sandbox_id, s2);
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
        assert_eq!(log.sandbox_count(), 4);
    }
}

#[test]
fn wal_recovers_from_torn_tail_and_detects_crc_corruption() {
    let tmp = TempDir::new("rvisor-n1-torn");
    let term = LeaderTerm(1);

    {
        let mut cfg = ShardLogConfig::persistent(&tmp.0, 0, term);
        cfg.sync_mode = SyncMode::Buffered;
        let mut log = ShardLog::open_with_config(cfg).unwrap();
        log.append_create(term, make_create([0xE1; 16], 10_000), 1_000)
            .unwrap();
        log.append_create(term, make_create([0xE2; 16], 10_000), 1_000)
            .unwrap();
        log.sync().unwrap();
    }

    // Append a torn partial WAL frame (valid length prefix but truncated body).
    let wal_path = tmp.0.join("wal.log");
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
        let mut log = ShardLog::open(&tmp.0, 0, term).unwrap();
        assert_eq!(log.sandbox_count(), 2);
        assert_eq!(fs::metadata(&wal_path).unwrap().len(), valid_len);
        // Subsequent appends continue seamlessly.
        let c3 = log
            .append_create(term, make_create([0xE3; 16], 10_000), 2_000)
            .unwrap();
        assert_eq!(c3.sandbox_id, SandboxId::new(0, 3));
    }

    // Flip a byte inside a complete WAL record -> CRC mismatch detected as Corruption.
    {
        let mut data = fs::read(&wal_path).unwrap();
        let mid = data.len() - 20;
        data[mid] ^= 0xFF;
        fs::write(&wal_path, &data).unwrap();
    }
    let err = ShardLog::open(&tmp.0, 0, term).err().unwrap();
    assert!(
        matches!(err, LogError::Corruption(_)),
        "expected Corruption, got: {err:?}"
    );
}

#[test]
fn wal_reopen_skips_entries_already_in_snapshot_if_wal_not_rotated() {
    let tmp = TempDir::new("rvisor-n1-crash-window");
    let term = LeaderTerm(1);

    let mut log = ShardLog::open(&tmp.0, 0, term).unwrap();
    log.append_create(term, make_create([0xF1; 16], 10_000), 1_000)
        .unwrap();
    log.append_create(term, make_create([0xF2; 16], 10_000), 1_000)
        .unwrap();

    // Manually simulate crash right after snapshot.bin rename and BEFORE wal.log rotation:
    // keep the unrotated wal.log with entries 1..=2 alongside snapshot.bin at log_index=2.
    let snap_bytes = log.encode_snapshot().unwrap();
    drop(log);
    fs::write(tmp.0.join("snapshot.bin"), &snap_bytes).unwrap();

    let recovered = ShardLog::open(&tmp.0, 0, term).unwrap();
    assert_eq!(recovered.log_index(), 2);
    assert_eq!(recovered.sandbox_count(), 2);
    assert_eq!(recovered.next_sequence(), 3);
}

#[test]
fn route_shard_is_deterministic_and_pins_resumes() {
    let req = make_create([0x77; 16], 10_000);
    let s_a = route_shard(&req, 16);
    let s_b = route_shard(&req, 16);
    assert_eq!(s_a, s_b);
    assert!(s_a < 16);

    let resume = make_resume([0x88; 16], SandboxId::new(11, 42), 10_000);
    assert_eq!(route_shard(&resume, 16), 11);
}

#[test]
fn rpc_round_trips_all_control_messages_and_rejects_malformed_frames() {
    let placement = PlacementRecord::assigned(
        SandboxId::new(2, 9),
        100,
        Attempt(3),
        PlacementEpoch(4),
        0x100,
        0x200,
    );
    let exit = ExitRecord {
        record_version: RECORD_VERSION,
        sandbox_id: SandboxId::new(2, 9),
        reason: ExitReason::Signaled,
        worker_id: 100,
        epoch: PlacementEpoch(4),
        attempt: Attempt(3),
        exit_code: 15,
        exited_at_unix_ms: 99_999,
    };

    let messages = vec![
        ControlMessage::Ping,
        ControlMessage::Pong {
            shard_id: 2,
            leader_term: LeaderTerm(7),
        },
        ControlMessage::SubmitCreate {
            request: make_create([0x55; 16], 123_456),
            image_digest: [0x99; 32],
            wait_ready_ms: 5_000,
        },
        ControlMessage::SubmitCreateReply {
            sandbox_id: SandboxId::new(2, 9),
            deduplicated: true,
            state: SandboxState::Running,
            worker_id: 100,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            control_endpoint: "127.0.0.1:41234".into(),
            error: None,
        },
        ControlMessage::SubmitCreateReply {
            sandbox_id: SandboxId::ZERO,
            deduplicated: false,
            state: SandboxState::Pending,
            worker_id: 0,
            attempt: Attempt(0),
            epoch: PlacementEpoch(0),
            control_endpoint: String::new(),
            error: Some("no eligible workers".into()),
        },
        ControlMessage::TerminateSandbox {
            sandbox_id: SandboxId::new(2, 9),
            grace_ms: 2_500,
        },
        ControlMessage::TerminateSandboxReply {
            status: TerminateRpcStatus::Delivered,
        },
        ControlMessage::TerminateSandboxReply {
            status: TerminateRpcStatus::AlreadyExited,
        },
        ControlMessage::TerminateSandboxReply {
            status: TerminateRpcStatus::NotFound,
        },
        ControlMessage::TerminateSandboxReply {
            status: TerminateRpcStatus::Error("worker unreachable".into()),
        },
        ControlMessage::QuerySandbox {
            sandbox_id: SandboxId::new(2, 9),
        },
        ControlMessage::QuerySandboxReply {
            found: true,
            sandbox_id: SandboxId::new(2, 9),
            state: SandboxState::Exited,
            placement: Some(placement),
            control_endpoint: "/run/warden-9.sock".into(),
            exit: Some(exit),
            exit_count: 1,
        },
        ControlMessage::QuerySandboxReply {
            found: false,
            sandbox_id: SandboxId::new(2, 404),
            state: SandboxState::Pending,
            placement: None,
            control_endpoint: String::new(),
            exit: None,
            exit_count: 0,
        },
        ControlMessage::ListSandboxes,
        ControlMessage::ListSandboxesReply {
            sandboxes: vec![
                SandboxSummary {
                    sandbox_id: SandboxId::new(2, 9),
                    tenant_id: 99,
                    state: SandboxState::Exited,
                    worker_id: 100,
                    attempt: Attempt(3),
                    epoch: PlacementEpoch(4),
                    control_endpoint: "unix:///tmp/none".into(),
                    exit_code: Some(0),
                    exit_reason: Some(ExitReason::Exited),
                },
                SandboxSummary {
                    sandbox_id: SandboxId::new(2, 10),
                    tenant_id: 100,
                    state: SandboxState::Running,
                    worker_id: 101,
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(1),
                    control_endpoint: "127.0.0.1:50000".into(),
                    exit_code: None,
                    exit_reason: None,
                },
            ],
        },
        ControlMessage::ListWorkers,
        ControlMessage::ListWorkersReply {
            workers: vec![WorkerSummary {
                worker_id: 100,
                identity: "worker-a".into(),
                listen_addr: "127.0.0.1:40000".into(),
                arch: HostArch::Arm64,
                lease_term: LeaseTerm(5),
                total_cpu_millis: 8_000,
                free_cpu_millis: 6_000,
                total_memory_mib: 16_384,
                free_memory_mib: 12_288,
                reclaimable: false,
                draining: false,
                active_sandboxes: 4,
            }],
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

    // Unsupported version.
    let mut bad_ver = ControlMessage::Ping.encode_frame(1).unwrap();
    bad_ver[4..6].copy_from_slice(&99u16.to_le_bytes());
    assert!(matches!(
        ControlMessage::decode_frame(&bad_ver),
        Err(WireError::UnsupportedVersion(99))
    ));

    // Truncated header and truncated payload.
    let pong = ControlMessage::Pong {
        shard_id: 1,
        leader_term: LeaderTerm(2),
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
        version: 1,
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

    let server = thread::spawn(move || {
        let mut saw_control = false;
        let mut saw_worker = false;
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut magic = [0u8; 4];
            stream.read_exact(&mut magic).unwrap();
            if magic == CONTROL_FRAME_MAGIC {
                let (hdr, msg) = read_frame_after_magic(&mut stream, magic).unwrap();
                assert_eq!(msg, ControlMessage::Ping);
                write_control_frame(
                    &mut stream,
                    hdr.correlation_id,
                    &ControlMessage::Pong {
                        shard_id: 3,
                        leader_term: LeaderTerm(4),
                    },
                )
                .unwrap();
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
                let msg = WorkerMessage::decode_payload(hdr.msg_type, &payload).unwrap();
                assert!(matches!(msg, WorkerMessage::JoinRequest(_)));
                let ack = WorkerMessage::ExitAck {
                    sandbox_id: SandboxId::new(3, 1),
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

    // Client 1: RVSC control RPC.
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
            }
        );
    }

    // Client 2: RVSP worker protocol on the same port.
    {
        let mut s = TcpStream::connect(addr).unwrap();
        let join = WorkerMessage::JoinRequest(JoinRequest {
            identity: "mux-worker".into(),
            listen_addr: "127.0.0.1:0".into(),
            probe: HostProbe {
                arch: HostArch::X86_64,
                cpu_feature_fingerprint: [0; 32],
                total_memory_mib: 4096,
                total_cpu_millis: 2000,
                has_kvm: false,
                reclaimable: false,
                reclaim_notice_ms: 0,
                gpu_count: 0,
                kernel_major: 6,
                kernel_minor: 6,
                warden_build_digest: [0; 32],
            },
        });
        s.write_all(&join.encode_frame(7).unwrap()).unwrap();
        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
        s.read_exact(&mut hdr_buf).unwrap();
        let hdr = FrameHeader::decode(&hdr_buf).unwrap();
        let mut payload = vec![0u8; hdr.payload_len as usize];
        s.read_exact(&mut payload).unwrap();
        let resp = WorkerMessage::decode_payload(hdr.msg_type, &payload).unwrap();
        assert_eq!(
            resp,
            WorkerMessage::ExitAck {
                sandbox_id: SandboxId::new(3, 1),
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
    assert_eq!(log.sandbox_count(), 0);
}

#[test]
fn snapshot_corruption_wrong_shard_and_buffered_drop_flush() {
    let tmp = TempDir::new("rvisor-n1-snap-err");
    let term = LeaderTerm(1);

    // Buffered mode flushes on drop so reopening recovers committed records.
    {
        let mut cfg = ShardLogConfig::persistent(&tmp.0, 3, term);
        cfg.sync_mode = SyncMode::Buffered;
        let mut log = ShardLog::open_with_config(cfg).unwrap();
        log.append_create(term, make_create([0x61; 16], 10_000), 1_000)
            .unwrap();
        // Drop without calling sync() explicitly.
    }

    // Wrong shard rejected on reopen.
    let wrong = ShardLog::open(&tmp.0, 4, term).err().unwrap();
    assert!(matches!(
        wrong,
        LogError::WrongShard {
            expected: 4,
            got: 3
        }
    ));

    // Correct shard recovers the dropped buffered record.
    let log = ShardLog::open(&tmp.0, 3, term).unwrap();
    assert_eq!(log.sandbox_count(), 1);
    let snap = log.encode_snapshot().unwrap();
    drop(log);

    // Snapshot corruption checks: bad magic, bad version, bad CRC, truncated.
    let mut bad_magic = snap.clone();
    bad_magic[0] = b'X';
    assert!(matches!(
        ShardLog::from_snapshot(&bad_magic).err().unwrap(),
        LogError::Corruption(_)
    ));

    let mut bad_ver = snap.clone();
    bad_ver[4..6].copy_from_slice(&9u16.to_le_bytes());
    assert!(matches!(
        ShardLog::from_snapshot(&bad_ver).err().unwrap(),
        LogError::Corruption(_)
    ));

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
        version: 1,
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

    // Invalid TerminateRpcStatus discriminant.
    assert!(matches!(
        ControlMessage::decode_payload(6, &[42]),
        Err(WireError::InvalidDiscriminant {
            field: "terminate_reply.status",
            value: 42
        })
    ));

    // Invalid UTF-8 in TerminateRpcStatus::Error.
    let bad_utf8 = [3u8, 2, 0, 0xFF, 0xFE];
    assert!(matches!(
        ControlMessage::decode_payload(6, &bad_utf8),
        Err(WireError::InvalidField("terminate_reply.error"))
    ));

    // read_frame_after_magic rejects wrong magic immediately.
    let mut empty = IoCursor::new(Vec::<u8>::new());
    assert!(matches!(
        read_frame_after_magic(&mut empty, *b"RVSP"),
        Err(RpcError::Wire(WireError::InvalidMagic(m))) if m == *b"RVSP"
    ));
}
