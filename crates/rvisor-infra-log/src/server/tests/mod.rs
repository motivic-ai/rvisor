use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, ExitReason, ExitRecord,
    HashAlgorithm, JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, LeaderTerm,
    PlacementEpoch, PlacementRecord, PreemptionOutcome, RECORD_VERSION,
};

use std::io;
use std::sync::Mutex;
use std::thread;

use rvisor_protocol::{BlobId, PlacementKind, WireError};

use super::shared::{
    ApplyHookPoint, BatchApplyHook, format_slow_wal_batch_line, format_slow_wal_op_line,
};
use super::*;
use crate::ShardLog;
use crate::error::LogError;
use crate::log::ExitOutcome;
use group_commit_diagnostics::placed_exit;

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempWalDir(PathBuf);

impl TempWalDir {
    fn new(label: &str) -> Self {
        let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rvisor-log-gc-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp wal dir");
        Self(path)
    }
}

impl Drop for TempWalDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_durable_shard_log(dir: &TempWalDir) -> ShardLog {
    ShardLog::open(&dir.0, 0, LeaderTerm(1)).expect("open durable shard log")
}

fn make_create(req_byte: u8) -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 1,
        request_id: [req_byte; 16],
        manifest_digest: [0x11; 32],
        spec_digest: [0x22; 32],
        cpu_millis: 500,
        memory_mib: 256,
        deadline_unix_ms: 100_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Stop,
            false,
        ),
        policy_id: 0,
        affinity_hint: AffinityHint {
            worker_id: 0,
            az_id: 0,
            region_id: 0,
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

#[test]
fn readers_do_not_block_on_wal_sync_and_see_no_uncommitted_write() {
    let dir = TempWalDir::new("readers");
    let shared = SharedShardLog::new(open_durable_shard_log(&dir));

    let enter = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let enter_hook = Arc::clone(&enter);
    let release_hook = Arc::clone(&release);
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_hook = Arc::clone(&calls);

    shared.set_wal_sync_hook(Some(Arc::new(move || {
        if calls_hook.fetch_add(1, Ordering::SeqCst) == 0 {
            enter_hook.wait();
            release_hook.wait();
        }
        Ok(())
    })));

    let writer_log = shared.clone();
    let writer = std::thread::spawn(move || {
        writer_log
            .append_create(Some(LeaderTerm(1)), make_create(1), 100)
            .expect("append_create")
    });

    // Wait until the writer is deterministically inside WAL fdatasync.
    enter.wait();

    // Reads must complete without blocking on the in-flight WAL sync and must not
    // observe the uncommitted job.
    let (shard_id, term, committed_index) = shared.ping();
    assert_eq!(shard_id, 0);
    assert_eq!(term, LeaderTerm(1));
    assert_eq!(committed_index, 0);
    assert!(shared.list_jobs().is_empty());
    assert!(shared.list_workers().is_empty());
    assert!(shared.query_job(JobId::new(0, 1)).create_request.is_none());

    // Let the WAL sync finish; the job becomes visible only after commit.
    release.wait();
    let outcome = writer.join().expect("writer thread");
    assert!(!outcome.deduplicated);
    assert!(shared.query_job(outcome.job_id).create_request.is_some());
    assert_eq!(shared.list_jobs().len(), 1);
}

#[test]
fn concurrent_writes_coalesce_into_single_wal_sync() {
    let dir = TempWalDir::new("coalesce");
    let shared = SharedShardLog::new(open_durable_shard_log(&dir));

    // Pre-create three jobs so concurrent placements and an exit can share the batch.
    let seed_a = shared
        .append_create(Some(LeaderTerm(1)), make_create(1), 100)
        .expect("seed_a")
        .job_id;
    let seed_b = shared
        .append_create(Some(LeaderTerm(1)), make_create(2), 100)
        .expect("seed_b")
        .job_id;
    let seed_c = shared
        .append_create(Some(LeaderTerm(1)), make_create(3), 100)
        .expect("seed_c")
        .job_id;
    shared
        .append_placement(
            LeaderTerm(1),
            PlacementRecord::assigned(seed_c, 3, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
        )
        .expect("seed_c placement");

    let enter = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let enter_hook = Arc::clone(&enter);
    let release_hook = Arc::clone(&release);
    let sync_calls = Arc::new(AtomicUsize::new(0));
    let sync_calls_hook = Arc::clone(&sync_calls);

    shared.set_wal_sync_hook(Some(Arc::new(move || {
        let n = sync_calls_hook.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            enter_hook.wait();
            release_hook.wait();
        }
        Ok(())
    })));

    // Start leader write #1 and hold it inside fdatasync.
    let leader_log = shared.clone();
    let leader = std::thread::spawn(move || {
        leader_log
            .append_create(Some(LeaderTerm(1)), make_create(10), 200)
            .expect("leader create")
    });
    enter.wait();

    // Enqueue 5 concurrent writers while leader #1 is syncing:
    // - 2 distinct creates + 1 duplicate request_id create (same-batch dedup)
    // - 1 batched append_placements covering seed_a and seed_b
    // - 1 append_exit_with_result for seed_c
    let mut create_handles = Vec::new();
    for req_byte in [11u8, 12u8, 12u8] {
        let log = shared.clone();
        create_handles.push(std::thread::spawn(move || {
            log.append_create(Some(LeaderTerm(1)), make_create(req_byte), 201)
                .expect("follower create")
        }));
    }
    let place_log = shared.clone();
    let place_handle = std::thread::spawn(move || {
        place_log.append_placements(vec![
            (
                LeaderTerm(1),
                PlacementRecord::assigned(seed_a, 1, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
            ),
            (
                LeaderTerm(1),
                PlacementRecord::assigned(seed_b, 2, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
            ),
        ])
    });
    let exit_log = shared.clone();
    let exit_handle = std::thread::spawn(move || {
        exit_log
            .append_exit_with_result(
                LeaderTerm(1),
                ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: seed_c,
                    reason: ExitReason::Exited,
                    worker_id: 3,
                    epoch: PlacementEpoch(1),
                    attempt: Attempt(1),
                    exit_code: 0,
                    exited_at_unix_ms: 250,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                None,
            )
            .expect("follower exit")
    });

    // Deterministically wait until all 5 concurrent writers are queued behind leader #1.
    shared.wait_for_queued_writes(5);
    release.wait();

    let _ = leader.join().expect("leader join");
    let create_outs: Vec<_> = create_handles
        .into_iter()
        .map(|h| h.join().expect("create join"))
        .collect();
    let place_outs = place_handle.join().expect("place join");
    let exit_out = exit_handle.join().expect("exit join");

    // All 5 concurrent writers must have coalesced into ONE WAL sync (total = 2).
    assert_eq!(sync_calls.load(Ordering::SeqCst), 2);
    assert_eq!(create_outs[1].job_id, create_outs[2].job_id);
    assert!(create_outs[1].deduplicated ^ create_outs[2].deduplicated);
    assert_eq!(place_outs.len(), 2);
    assert!(place_outs.iter().all(|r| r.is_ok()));
    assert!(matches!(exit_out, ExitOutcome::Recorded { .. }));

    // Reopen WAL from disk and verify every record replayed cleanly.
    drop(shared);
    let reopened = SharedShardLog::new(open_durable_shard_log(&dir));
    assert_eq!(reopened.list_jobs().len(), 6);
    assert!(reopened.query_job(seed_a).placement.is_some());
    assert!(reopened.query_job(seed_b).placement.is_some());
    assert!(reopened.query_job(seed_c).exit.is_some());
}

#[test]
fn wal_sync_failure_rolls_back_entire_group_commit_batch() {
    let dir = TempWalDir::new("rollback");
    let shared = SharedShardLog::new(open_durable_shard_log(&dir));

    let enter = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let enter_hook = Arc::clone(&enter);
    let release_hook = Arc::clone(&release);
    let sync_calls = Arc::new(AtomicUsize::new(0));
    let sync_calls_hook = Arc::clone(&sync_calls);

    shared.set_wal_sync_hook(Some(Arc::new(move || {
        match sync_calls_hook.fetch_add(1, Ordering::SeqCst) {
            0 => {
                enter_hook.wait();
                release_hook.wait();
                Ok(())
            }
            1 => Err(std::io::Error::other("injected sync failure")),
            _ => Ok(()),
        }
    })));

    let leader_log = shared.clone();
    let leader = std::thread::spawn(move || {
        leader_log
            .append_create(Some(LeaderTerm(1)), make_create(1), 100)
            .expect("leader create must succeed")
    });
    enter.wait();

    let mut followers = Vec::new();
    for req_byte in [2u8, 3u8, 3u8] {
        let log = shared.clone();
        followers.push(std::thread::spawn(move || {
            log.append_create(Some(LeaderTerm(1)), make_create(req_byte), 101)
        }));
    }
    shared.wait_for_queued_writes(3);
    release.wait();

    let leader_out = leader.join().expect("leader join");
    for handle in followers {
        let res = handle.join().expect("follower join");
        assert!(
            matches!(res, Err(LogError::Io(_))),
            "expected Io error on failed batch, got {res:?}"
        );
    }

    // Only leader's job is committed in memory; failed batch did not leak.
    let jobs = shared.list_jobs();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].job_id, leader_out.job_id);

    // Subsequent writes succeed cleanly after WAL rollback, and reopening matches.
    let after = shared
        .append_create(Some(LeaderTerm(1)), make_create(2), 102)
        .expect("retry after failed batch");
    assert!(!after.deduplicated);
    assert_ne!(after.job_id, leader_out.job_id);

    drop(shared);
    let reopened = SharedShardLog::new(open_durable_shard_log(&dir));
    assert_eq!(reopened.list_jobs().len(), 2);
}

#[test]
fn failed_group_write_converts_errors_derived_from_rolled_back_staged_state_to_io_error() {
    let dir = TempWalDir::new("failed-staged-err");
    let shared = SharedShardLog::new(open_durable_shard_log(&dir));
    let _ = shared
        .advance_leader_term(LeaderTerm(2))
        .expect("advance to term 2");

    let job_id = shared
        .append_create(Some(LeaderTerm(2)), make_create(1), 100)
        .expect("seed job")
        .job_id;
    shared
        .append_placement(
            LeaderTerm(2),
            PlacementRecord {
                record_version: RECORD_VERSION,
                kind: PlacementKind::Assigned,
                job_id,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                worker_id: 1,
                placed_at_unix_ms: 101,
                network_id: 0,
                egress_block: 0,
            },
        )
        .expect("seed epoch-1 placement");

    let enter = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let enter_hook = Arc::clone(&enter);
    let release_hook = Arc::clone(&release);
    let sync_calls = Arc::new(AtomicUsize::new(0));
    let sync_calls_hook = Arc::clone(&sync_calls);

    shared.set_wal_sync_hook(Some(Arc::new(move || {
        match sync_calls_hook.fetch_add(1, Ordering::SeqCst) {
            0 => {
                enter_hook.wait();
                release_hook.wait();
                Ok(())
            }
            1 => Err(std::io::Error::other("injected sync failure")),
            _ => Ok(()),
        }
    })));

    // Sync 0 holds the group-commit leader while we enqueue the failing group in strict order.
    let leader_log = shared.clone();
    let leader = std::thread::spawn(move || {
        leader_log
            .append_create(Some(LeaderTerm(2)), make_create(2), 102)
            .expect("leader create succeeds")
    });
    enter.wait();

    // 1. Pre-staged validation error (no WAL record staged yet): must stay StaleLeaderTerm.
    let stale_term_log = shared.clone();
    let stale_term_op = std::thread::spawn(move || {
        stale_term_log.append_exit(
            LeaderTerm(1),
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Exited,
                worker_id: 1,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 103,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
    });
    shared.wait_for_queued_writes(1);

    // 2. Epoch-2 placement (stages a WAL record, later rolled back on sync failure).
    let placement_log = shared.clone();
    let placement_op = std::thread::spawn(move || {
        placement_log.append_placement(
            LeaderTerm(2),
            PlacementRecord {
                record_version: RECORD_VERSION,
                kind: PlacementKind::Assigned,
                job_id,
                attempt: Attempt(2),
                epoch: PlacementEpoch(2),
                worker_id: 2,
                placed_at_unix_ms: 104,
                network_id: 0,
                egress_block: 0,
            },
        )
    });
    shared.wait_for_queued_writes(2);

    // 3. Valid epoch-1 exit staged AFTER the epoch-2 placement: Phase 1 saw StaleExit
    // against staged epoch 2, so on rollback it MUST become Io, not StaleExit.
    let exit_record = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        reason: ExitReason::Exited,
        worker_id: 1,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 105,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    let exit_log = shared.clone();
    let exit_op = std::thread::spawn(move || exit_log.append_exit(LeaderTerm(2), exit_record));
    shared.wait_for_queued_writes(3);

    // 4. PlacementBatch whose item fails against earlier staged state also becomes Io.
    let batch_log = shared.clone();
    let batch_op = std::thread::spawn(move || {
        batch_log.append_placements(vec![(
            LeaderTerm(2),
            PlacementRecord {
                record_version: RECORD_VERSION,
                kind: PlacementKind::Assigned,
                job_id,
                attempt: Attempt(2),
                epoch: PlacementEpoch(1),
                worker_id: 1,
                placed_at_unix_ms: 106,
                network_id: 0,
                egress_block: 0,
            },
        )])
    });
    shared.wait_for_queued_writes(4);

    release.wait();
    let _ = leader.join().expect("leader join");

    let stale_term_res = stale_term_op.join().expect("stale_term join");
    assert!(
        matches!(stale_term_res, Err(LogError::StaleLeaderTerm { .. })),
        "pre-staged validation error must remain StaleLeaderTerm, got {stale_term_res:?}"
    );
    let placement_res = placement_op.join().expect("placement join");
    assert!(
        matches!(placement_res, Err(LogError::Io(_))),
        "staged placement must return Io on sync failure, got {placement_res:?}"
    );
    let exit_res = exit_op.join().expect("exit join");
    assert!(
        matches!(exit_res, Err(LogError::Io(_))),
        "exit evaluated against rolled-back epoch-2 placement must return Io (not StaleExit), got {exit_res:?}"
    );
    let batch_res = batch_op.join().expect("batch join");
    assert_eq!(batch_res.len(), 1);
    assert!(
        matches!(batch_res[0], Err(LogError::Io(_))),
        "batch item evaluated against rolled-back staged state must return Io, got {:?}",
        batch_res[0]
    );

    // Committed placement is still epoch 1, so retrying the epoch-1 exit succeeds cleanly.
    assert_eq!(
        shared.placement(job_id).map(|p| p.epoch),
        Some(PlacementEpoch(1))
    );
    shared
        .append_exit(LeaderTerm(2), exit_record)
        .expect("retry of valid epoch-1 exit must succeed after rollback");
}

#[test]
fn leader_panic_answers_follower_placement_batch_with_per_item_errors_and_recovers() {
    let dir = TempWalDir::new("leader-panic");
    let shared = SharedShardLog::new(open_durable_shard_log(&dir));

    let mut group_a = Vec::new();
    let mut group_b = Vec::new();
    for i in 1u8..=3 {
        group_a.push(
            shared
                .append_create(Some(LeaderTerm(1)), make_create(i), 100)
                .expect("seed group_a")
                .job_id,
        );
        group_b.push(
            shared
                .append_create(Some(LeaderTerm(1)), make_create(i + 10), 100)
                .expect("seed group_b")
                .job_id,
        );
    }

    let enter = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let enter_hook = Arc::clone(&enter);
    let release_hook = Arc::clone(&release);
    let sync_calls = Arc::new(AtomicUsize::new(0));
    let sync_calls_hook = Arc::clone(&sync_calls);

    shared.set_wal_sync_hook(Some(Arc::new(move || {
        if sync_calls_hook.fetch_add(1, Ordering::SeqCst) == 0 {
            enter_hook.wait();
            release_hook.wait();
        }
        Ok(())
    })));

    let exec_calls = Arc::new(AtomicUsize::new(0));
    let exec_calls_hook = Arc::clone(&exec_calls);
    shared.set_batch_exec_hook(Some(Arc::new(move || {
        if exec_calls_hook.fetch_add(1, Ordering::SeqCst) == 1 {
            panic!("injected batch leader panic");
        }
    })));

    let leader_log = shared.clone();
    let leader = std::thread::spawn(move || {
        leader_log
            .append_create(Some(LeaderTerm(1)), make_create(50), 200)
            .expect("leader create")
    });
    enter.wait();

    let make_batch = |jobs: &[JobId], worker_id: u64| {
        jobs.iter()
            .map(|&job_id| {
                (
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
            })
            .collect::<Vec<_>>()
    };

    let log_a = shared.clone();
    let items_a = make_batch(&group_a, 1);
    let handle_a = std::thread::spawn(move || log_a.append_placements(items_a));

    let log_b = shared.clone();
    let items_b = make_batch(&group_b, 2);
    let handle_b = std::thread::spawn(move || log_b.append_placements(items_b));

    shared.wait_for_queued_writes(2);
    release.wait();

    let _ = leader.join().expect("leader join");
    let res_a = handle_a.join();
    let res_b = handle_b.join();

    let follower_results = match (res_a, res_b) {
        (Err(_), Ok(follower)) | (Ok(follower), Err(_)) => follower,
        (Ok(_), Ok(_)) => panic!("expected one batch leader thread to panic"),
        (Err(_), Err(_)) => panic!("expected follower thread not to panic"),
    };

    assert_eq!(follower_results.len(), 3);
    for res in &follower_results {
        assert!(
            matches!(res, Err(LogError::Io(_))),
            "expected Io error per item on leader panic, got {res:?}"
        );
    }
    assert_eq!(
        shared.completed_len(),
        0,
        "panicking leader must not leave an unreachable completed entry for its own id"
    );

    for &job_id in group_a.iter().chain(group_b.iter()) {
        assert!(shared.query_job(job_id).placement.is_none());
    }

    // Next batch works cleanly after the panic.
    let mut retry_items = make_batch(&group_a, 1);
    retry_items.extend(make_batch(&group_b, 2));
    let retry_res = shared.append_placements(retry_items);
    assert_eq!(retry_res.len(), 6);
    assert!(retry_res.iter().all(|r| r.is_ok()));

    drop(shared);
    let reopened = SharedShardLog::new(open_durable_shard_log(&dir));
    assert_eq!(reopened.list_jobs().len(), 7);
    for &job_id in group_a.iter().chain(group_b.iter()) {
        assert!(reopened.query_job(job_id).placement.is_some());
    }
}

#[test]
fn submitted_exits_share_a_sync_and_match_serial_appends() {
    let dir = TempWalDir::new("submitted");
    let log = SharedShardLog::new(open_durable_shard_log(&dir));
    let serial = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let [a, b, abandoned, unclaimed] = [1, 2, 3, 4].map(|n| {
        let rec = placed_exit(&log, n);
        assert_eq!(placed_exit(&serial, n), rec);
        rec
    });
    let mut stale = b;
    stale.epoch = PlacementEpoch(2);
    let records = [a, stale, b, a];
    let before = log.wal_sync_count();
    let pending = records.map(|r| log.submit_exit(LeaderTerm(1), r, None));
    drop(log.submit_exit(LeaderTerm(1), abandoned, None));
    let unclaimed_answer = log.submit_exit(LeaderTerm(1), unclaimed, None);
    for (handle, r) in pending.into_iter().zip(records) {
        let expected = serial.append_exit(LeaderTerm(1), r);
        assert_eq!(format!("{:?}", handle.wait()), format!("{expected:?}"));
    }
    assert_eq!(log.wal_sync_count() - before, 1);
    drop(unclaimed_answer);
    assert_eq!(log.completed_len(), 0);
    drop(log);
    let reopened = SharedShardLog::new(open_durable_shard_log(&dir));
    for rec in [a, b, abandoned, unclaimed] {
        assert_eq!(reopened.query_job(rec.job_id).exit, Some(rec));
    }
}

#[test]
fn same_batch_conflicting_placements_reject_second_with_stale_epoch() {
    let dir = TempWalDir::new("overlay-conflict-place");
    let shared = SharedShardLog::new(open_durable_shard_log(&dir));

    let job_id = shared
        .append_create(Some(LeaderTerm(1)), make_create(1), 100)
        .expect("seed job")
        .job_id;

    let enter = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let enter_hook = Arc::clone(&enter);
    let release_hook = Arc::clone(&release);
    let sync_calls = Arc::new(AtomicUsize::new(0));
    let sync_calls_hook = Arc::clone(&sync_calls);

    shared.set_wal_sync_hook(Some(Arc::new(move || {
        if sync_calls_hook.fetch_add(1, Ordering::SeqCst) == 0 {
            enter_hook.wait();
            release_hook.wait();
        }
        Ok(())
    })));

    let leader_log = shared.clone();
    let leader = std::thread::spawn(move || {
        leader_log
            .append_create(Some(LeaderTerm(1)), make_create(10), 200)
            .expect("leader create")
    });
    enter.wait();

    let p1 = PlacementRecord::assigned(job_id, 1, Attempt(1), PlacementEpoch(1), 1, 1, 1_000);
    let p2 = PlacementRecord::assigned(job_id, 2, Attempt(1), PlacementEpoch(1), 1, 1, 1_000);

    let log1 = shared.clone();
    let h1 = std::thread::spawn(move || log1.append_placement(LeaderTerm(1), p1));
    shared.wait_for_queued_writes(1);

    let log2 = shared.clone();
    let h2 = std::thread::spawn(move || log2.append_placement(LeaderTerm(1), p2));
    shared.wait_for_queued_writes(2);

    release.wait();

    let _ = leader.join().expect("leader join");
    let out1 = h1.join().expect("first placement join");
    let out2 = h2.join().expect("second placement join");

    assert_eq!(sync_calls.load(Ordering::SeqCst), 2);
    let committed = out1.expect("first placement must commit");
    assert_eq!(committed.record.worker_id, 1);
    assert_eq!(committed.next_epoch, PlacementEpoch(2));
    assert!(
        matches!(
            out2,
            Err(LogError::StalePlacementEpoch {
                job_id: got_job,
                expected_min: PlacementEpoch(2),
                got: PlacementEpoch(1),
            }) if got_job == job_id
        ),
        "second conflicting placement must fail with StalePlacementEpoch, got {out2:?}"
    );

    let status = shared.query_job(job_id);
    assert_eq!(status.placement, Some(p1));

    drop(shared);
    let reopened = SharedShardLog::new(open_durable_shard_log(&dir));
    assert_eq!(reopened.query_job(job_id).placement, Some(p1));
}

#[test]
fn same_batch_placement_and_exit_match_separate_batches() {
    let dir_batched = TempWalDir::new("overlay-place-exit-batched");
    let batched = SharedShardLog::new(open_durable_shard_log(&dir_batched));
    let dir_sep = TempWalDir::new("overlay-place-exit-separate");
    let separate = SharedShardLog::new(open_durable_shard_log(&dir_sep));

    let job_batched = batched
        .append_create(Some(LeaderTerm(1)), make_create(1), 100)
        .expect("seed batched")
        .job_id;
    let job_sep = separate
        .append_create(Some(LeaderTerm(1)), make_create(1), 100)
        .expect("seed separate")
        .job_id;
    assert_eq!(job_batched, job_sep);

    let placement =
        PlacementRecord::assigned(job_batched, 7, Attempt(1), PlacementEpoch(1), 1, 1, 1_000);
    let exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: job_batched,
        reason: ExitReason::Exited,
        worker_id: 7,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 300,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };

    let enter = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let enter_hook = Arc::clone(&enter);
    let release_hook = Arc::clone(&release);
    let sync_calls = Arc::new(AtomicUsize::new(0));
    let sync_calls_hook = Arc::clone(&sync_calls);

    batched.set_wal_sync_hook(Some(Arc::new(move || {
        if sync_calls_hook.fetch_add(1, Ordering::SeqCst) == 0 {
            enter_hook.wait();
            release_hook.wait();
        }
        Ok(())
    })));

    let leader_log = batched.clone();
    let leader = std::thread::spawn(move || {
        leader_log
            .append_create(Some(LeaderTerm(1)), make_create(10), 200)
            .expect("leader create")
    });
    enter.wait();

    let place_log = batched.clone();
    let h_place = std::thread::spawn(move || place_log.append_placement(LeaderTerm(1), placement));
    batched.wait_for_queued_writes(1);

    let exit_log = batched.clone();
    let h_exit =
        std::thread::spawn(move || exit_log.append_exit_with_result(LeaderTerm(1), exit, None));
    batched.wait_for_queued_writes(2);

    release.wait();

    let _ = leader.join().expect("leader join");
    let place_out = h_place.join().expect("place join").expect("place commits");
    let exit_out = h_exit.join().expect("exit join").expect("exit commits");

    assert_eq!(sync_calls.load(Ordering::SeqCst), 2);
    assert_eq!(place_out.record, placement);
    assert!(matches!(
        exit_out,
        ExitOutcome::Recorded { exit_count: 1, .. }
    ));

    // Run the identical sequence in separate batches on the reference log.
    separate
        .append_create(Some(LeaderTerm(1)), make_create(10), 200)
        .expect("separate leader create");
    separate
        .append_placement(LeaderTerm(1), placement)
        .expect("separate placement");
    separate
        .append_exit_with_result(LeaderTerm(1), exit, None)
        .expect("separate exit");

    assert_eq!(batched.ping(), separate.ping());
    assert_eq!(batched.query_job(job_batched), separate.query_job(job_sep));
    assert_eq!(batched.list_jobs(), separate.list_jobs());

    drop(batched);
    let reopened = SharedShardLog::new(open_durable_shard_log(&dir_batched));
    assert_eq!(reopened.query_job(job_batched), separate.query_job(job_sep));
}

mod group_commit_batch;
mod group_commit_diagnostics;
mod replicated_service;
