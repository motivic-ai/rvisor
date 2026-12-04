use std::sync::atomic::AtomicBool;

use super::*;
use crate::wal::{WalPayload, WalStorage};

#[test]
fn same_batch_resume_conflict_and_placement_use_job_overlay() {
    // Fresh `CreateMode::Create` + placement cannot occur through the public API because
    // `JobId` is assigned by `ShardLog` during staging and returned only after Phase 3 commits.
    // `CreateMode::Resume`, however, targets an already-known stopped `JobId`, so a resume, a
    // conflicting second resume, and a placement for the resumed job can all share one batch.
    let dir_batched = temp_wal_dir("overlay-resume-batched");
    let batched = SharedShardLog::new(open_durable_shard_log(&dir_batched));
    let dir_sep = temp_wal_dir("overlay-resume-separate");
    let separate = SharedShardLog::new(open_durable_shard_log(&dir_sep));

    let seed = |log: &SharedShardLog| {
        let job_id = log
            .append_create(Some(LeaderTerm(1)), make_create(1), 100)
            .expect("create")
            .job_id;
        log.append_placement(
            LeaderTerm(1),
            PlacementRecord::assigned(job_id, 1, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
        )
        .expect("initial placement");
        log.append_exit(
            LeaderTerm(1),
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Moved,
                worker_id: 1,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 150,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .expect("initial exit");
        job_id
    };

    let job_id = seed(&batched);
    assert_eq!(seed(&separate), job_id);

    let make_resume = |req_byte: u8| JobCreateRequest {
        request_id: [req_byte; 16],
        flags: CreateFlags::new(
            CreateMode::Resume,
            JobTier::OnDemand,
            PreemptionOutcome::Stop,
            false,
        ),
        job_id,
        ..make_create(req_byte)
    };
    let resume_1 = make_resume(20);
    let resume_2 = make_resume(21);
    let placement_2 =
        PlacementRecord::assigned(job_id, 2, Attempt(2), PlacementEpoch(2), 1, 1, 1_000);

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

    let log_r1 = batched.clone();
    let h_r1 = std::thread::spawn(move || log_r1.append_create(Some(LeaderTerm(1)), resume_1, 201));
    batched.wait_for_queued_writes(1);

    let log_r2 = batched.clone();
    let h_r2 = std::thread::spawn(move || log_r2.append_create(Some(LeaderTerm(1)), resume_2, 202));
    batched.wait_for_queued_writes(2);

    let log_p2 = batched.clone();
    let h_p2 = std::thread::spawn(move || log_p2.append_placement(LeaderTerm(1), placement_2));
    batched.wait_for_queued_writes(3);

    release.wait();

    let _ = leader.join().expect("leader join");
    let out_r1 = h_r1.join().expect("resume 1 join");
    let out_r2 = h_r2.join().expect("resume 2 join");
    let out_p2 = h_p2.join().expect("placement 2 join");

    assert_eq!(sync_calls.load(Ordering::SeqCst), 2);
    let r1 = out_r1.expect("first resume must commit");
    assert_eq!(r1.job_id, job_id);
    assert!(!r1.deduplicated);
    assert!(
        matches!(out_r2, Err(LogError::JobAlreadyLive(got)) if got == job_id),
        "second resume in same batch must fail with JobAlreadyLive, got {out_r2:?}"
    );
    let p2 = out_p2.expect("placement of resumed job in same batch must commit");
    assert_eq!(p2.record, placement_2);
    assert_eq!(p2.next_epoch, PlacementEpoch(3));

    // Compare against running the same accepted operations in separate batches.
    separate
        .append_create(Some(LeaderTerm(1)), make_create(10), 200)
        .expect("separate leader create");
    separate
        .append_create(Some(LeaderTerm(1)), resume_1, 201)
        .expect("separate resume");
    separate
        .append_placement(LeaderTerm(1), placement_2)
        .expect("separate placement");

    assert_eq!(batched.ping(), separate.ping());
    assert_eq!(batched.query_job(job_id), separate.query_job(job_id));
    assert_eq!(batched.query_job(job_id).incarnation, 2);

    drop(batched);
    let reopened = SharedShardLog::new(open_durable_shard_log(&dir_batched));
    assert_eq!(reopened.query_job(job_id), separate.query_job(job_id));
}

pub(super) fn assert_poisoned_io<T: std::fmt::Debug>(res: &Result<T, LogError>, label: &str) {
    match res {
        Err(LogError::Io(err)) => {
            assert!(
                err.to_string().contains("poisoned"),
                "{label}: expected poisoned Io error, got: {err}"
            );
        }
        other => panic!("{label}: expected poisoned Io error, got: {other:?}"),
    }
}

fn run_post_wal_panic_case(
    label: &str,
    panic_between_write_and_sync: bool,
    apply_hook: Option<BatchApplyHook>,
    expect_first_applied_in_mem: bool,
) {
    let dir = temp_wal_dir(label);
    let shared = SharedShardLog::new(open_durable_shard_log(&dir));

    let seed_job = shared
        .append_create(Some(LeaderTerm(1)), make_create(1), 100)
        .expect("seed job")
        .job_id;
    assert_eq!(seed_job, JobId::new(0, 1));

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
            1 if panic_between_write_and_sync => {
                panic!("injected panic between WAL write and sync");
            }
            _ => Ok(()),
        }
    })));
    shared.set_batch_apply_hook(apply_hook);

    let leader_log = shared.clone();
    let leader = std::thread::spawn(move || {
        leader_log
            .append_create(Some(LeaderTerm(1)), make_create(10), 200)
            .expect("leader create")
    });
    enter.wait();

    // Queue two creates in deterministic order so batch #2 always has two records:
    // record 0 -> JobId(0, 3) (request_id [20; 16]), record 1 -> JobId(0, 4) ([21; 16]).
    let log_a = shared.clone();
    let handle_a =
        std::thread::spawn(move || log_a.append_create(Some(LeaderTerm(1)), make_create(20), 201));
    shared.wait_for_queued_writes(1);

    let log_b = shared.clone();
    let handle_b =
        std::thread::spawn(move || log_b.append_create(Some(LeaderTerm(1)), make_create(21), 202));
    shared.wait_for_queued_writes(2);

    release.wait();

    let leader_job = leader.join().expect("leader join").job_id;
    assert_eq!(leader_job, JobId::new(0, 2));

    let res_a = handle_a.join();
    let res_b = handle_b.join();
    let follower_res = match (res_a, res_b) {
        (Err(_), Ok(follower)) | (Ok(follower), Err(_)) => follower,
        (Ok(a), Ok(b)) => panic!("expected batch #2 leader to panic, got {a:?} and {b:?}"),
        (Err(_), Err(_)) => panic!("expected follower not to panic"),
    };
    assert!(
        matches!(follower_res, Err(LogError::Io(_))),
        "follower of panicked batch must get Io error, got {follower_res:?}"
    );
    assert_eq!(
        shared.completed_len(),
        0,
        "panicking leader must not leave an unreachable completed entry for its own id"
    );

    let job_3 = JobId::new(0, 3);
    let job_4 = JobId::new(0, 4);

    // Reads keep working after the panic (including when `state` was held during apply).
    assert!(shared.query_job(seed_job).found);
    assert!(shared.query_job(leader_job).found);
    assert_eq!(shared.query_job(job_3).found, expect_first_applied_in_mem);
    if expect_first_applied_in_mem {
        assert_eq!(
            shared
                .query_job(job_3)
                .create_request
                .expect("job_3 request")
                .request_id,
            [20; 16]
        );
    }
    assert!(!shared.query_job(job_4).found);

    // Subsequent writes must be refused with the poisoned Io error — including
    // no-record writes that Phase 1 staging would otherwise deduplicate or reject.
    let next_create = shared.append_create(Some(LeaderTerm(1)), make_create(99), 300);
    let dedup_create = shared.append_create(Some(LeaderTerm(1)), make_create(1), 300);
    let next_place = shared.append_placements(vec![(
        LeaderTerm(1),
        PlacementRecord::assigned(seed_job, 1, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
    )]);
    let future_term_place = shared.append_placement(
        LeaderTerm(99),
        PlacementRecord::assigned(seed_job, 1, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
    );
    let unplaced_exit = shared.append_exit(
        LeaderTerm(1),
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id: JobId::new(0, 999),
            worker_id: 1,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            reason: ExitReason::Exited,
            exited_at_unix_ms: 300,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
    );
    let seed_after = shared.query_job(seed_job);

    drop(shared);
    let reopen_res = ShardLog::open(dir.path(), 0, LeaderTerm(1));

    assert_poisoned_io(
        &next_create,
        &format!(
            "append_create after panic (reopen err={:?})",
            reopen_res.as_ref().err()
        ),
    );
    assert_poisoned_io(&dedup_create, "deduplicated append_create after panic");
    assert_eq!(next_place.len(), 1);
    assert_poisoned_io(&next_place[0], "append_placements after panic");
    assert_poisoned_io(
        &future_term_place,
        "future-term append_placement after panic",
    );
    assert_poisoned_io(&unplaced_exit, "non-live append_exit after panic");
    assert!(seed_after.found);
    assert!(seed_after.placement.is_none());

    // Reopen succeeds cleanly and replays the committed prefix plus both complete
    // CRC-valid records from batch #2, with neither refused post-panic write present.
    let reopened = SharedShardLog::new(
        reopen_res.expect("reopen after poisoned WAL must succeed without corruption"),
    );
    assert_eq!(reopened.ping(), (0, LeaderTerm(1), 4));
    assert_eq!(reopened.list_jobs().len(), 4);
    assert!(reopened.query_job(seed_job).placement.is_none());
    assert_eq!(
        reopened
            .query_job(job_3)
            .create_request
            .expect("job_3 replayed")
            .request_id,
        [20; 16]
    );
    assert_eq!(
        reopened
            .query_job(job_4)
            .create_request
            .expect("job_4 replayed")
            .request_id,
        [21; 16]
    );
    assert!(!reopened.query_job(JobId::new(0, 5)).found);
}

#[test]
fn leader_panic_between_write_and_sync_poisons_wal_until_reopen() {
    run_post_wal_panic_case("panic-write-sync", true, None, false);
}

#[test]
fn leader_panic_between_sync_and_apply_poisons_wal_until_reopen() {
    let before_apply_calls = Arc::new(AtomicUsize::new(0));
    let hook: BatchApplyHook = Arc::new(move |point| {
        if point == ApplyHookPoint::BeforeApply
            && before_apply_calls.fetch_add(1, Ordering::SeqCst) == 1
        {
            panic!("injected panic between WAL sync and Phase 3 apply");
        }
    });
    run_post_wal_panic_case("panic-sync-apply", false, Some(hook), false);
}

#[test]
fn leader_panic_during_apply_poisons_wal_until_reopen() {
    let batches_started = Arc::new(AtomicUsize::new(0));
    let records_applied = Arc::new(AtomicUsize::new(0));
    let hook: BatchApplyHook = Arc::new(move |point| match point {
        ApplyHookPoint::BeforeApply => {
            batches_started.fetch_add(1, Ordering::SeqCst);
            records_applied.store(0, Ordering::SeqCst);
        }
        ApplyHookPoint::AfterRecord
            if batches_started.load(Ordering::SeqCst) == 2
                && records_applied.fetch_add(1, Ordering::SeqCst) == 0 =>
        {
            panic!("injected panic during Phase 3 apply after first record");
        }
        ApplyHookPoint::AfterRecord => {}
    });
    run_post_wal_panic_case("panic-during-apply", false, Some(hook), true);
}

#[test]
fn solo_leader_panic_between_write_and_sync_poisons_wal_until_reopen() {
    let dir = temp_wal_dir("solo-panic-write-sync");
    let shared = SharedShardLog::new(open_durable_shard_log(&dir));

    let seed_job = shared
        .append_create(Some(LeaderTerm(1)), make_create(1), 100)
        .expect("seed job")
        .job_id;

    let sync_calls = Arc::new(AtomicUsize::new(0));
    shared.set_wal_sync_hook(Some(Arc::new(move || {
        if sync_calls.fetch_add(1, Ordering::SeqCst) == 0 {
            panic!("injected solo panic between WAL write and sync");
        }
        Ok(())
    })));

    let solo_log = shared.clone();
    let solo_handle = std::thread::spawn(move || solo_log.advance_leader_term(LeaderTerm(2)));
    assert!(solo_handle.join().is_err(), "solo leader must panic");

    // Reads still answer with the pre-panic in-memory state.
    assert_eq!(shared.ping(), (0, LeaderTerm(1), 1));
    assert!(shared.query_job(seed_job).found);

    // Subsequent writes (both group-commit and solo) are refused with poisoned Io error.
    let next_create = shared.append_create(Some(LeaderTerm(1)), make_create(2), 200);
    let next_term = shared.advance_leader_term(LeaderTerm(3));

    drop(shared);
    let reopen_res = ShardLog::open(dir.path(), 0, LeaderTerm(1));

    assert_poisoned_io(
        &next_create,
        &format!(
            "append_create after solo panic (reopen err={:?})",
            reopen_res.as_ref().err()
        ),
    );
    assert_poisoned_io(&next_term, "advance_leader_term after solo panic");

    // Reopen succeeds and replays seed_job (log_index 1) plus the complete CRC-valid
    // TermAdvance(2) frame (log_index 2).
    let reopened =
        SharedShardLog::new(reopen_res.expect("reopen after poisoned solo panic must succeed"));
    assert_eq!(reopened.ping(), (0, LeaderTerm(2), 2));
    assert_eq!(reopened.list_jobs().len(), 1);
}

#[test]
fn compact_rotate_failure_after_wal_rename_poisons_wal_until_reopen() {
    let dir = temp_wal_dir("compact-post-wal-rename");
    let shared = SharedShardLog::new(open_durable_shard_log(&dir));

    let job1 = shared
        .append_create(Some(LeaderTerm(1)), make_create(1), 100)
        .expect("create job1")
        .job_id;
    let job2 = shared
        .append_create(Some(LeaderTerm(1)), make_create(2), 100)
        .expect("create job2")
        .job_id;
    let p1 = PlacementRecord::assigned(job1, 10, Attempt(1), PlacementEpoch(1), 1, 1, 1_000);
    shared
        .append_placement(LeaderTerm(1), p1)
        .expect("place job1");
    assert_eq!(shared.ping(), (0, LeaderTerm(1), 3));

    // Fail once right after `fs::rename(&wal_tmp, &wal_path)` has unlinked the old `wal.log`.
    let fired = Arc::new(AtomicBool::new(false));
    let fired_hook = Arc::clone(&fired);
    shared.set_wal_post_rename_hook(Some(Arc::new(move || {
        if !fired_hook.swap(true, Ordering::SeqCst) {
            return Err(io::Error::other("injected post-WAL-rename failure"));
        }
        Ok(())
    })));

    let compact_err = shared
        .compact(500)
        .expect_err("compact must return rotate error");
    assert!(
        matches!(compact_err, LogError::Io(_)),
        "expected Io error from failed rotate, got {compact_err:?}"
    );
    assert!(fired.load(Ordering::SeqCst));

    // Subsequent writes, sync, and compact must all return the poisoned Io error.
    let next_create = shared.append_create(Some(LeaderTerm(1)), make_create(99), 600);
    let next_place = shared.append_placements(vec![(
        LeaderTerm(1),
        PlacementRecord::assigned(job2, 20, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
    )]);
    let next_sync = shared.sync();
    // Inspect disk state before `next_compact` so an unpoisoned second compact
    // cannot mask writes silently lost to the unlinked WAL inode.
    let present_before_second_compact = ShardLog::open(dir.path(), 0, LeaderTerm(1))
        .expect("reopen after post-rotate writes")
        .job(JobId::new(0, 3))
        .is_some();
    let next_compact = shared.compact(600);

    // Reads continue to answer with the pre-compaction state.
    let ping_after = shared.ping();
    let job1_after = shared.query_job(job1);
    let job2_after = shared.query_job(job2);

    drop(shared);
    let reopened = SharedShardLog::new(
        ShardLog::open(dir.path(), 0, LeaderTerm(1))
            .expect("reopen after failed rotate must succeed"),
    );

    assert_poisoned_io(
        &next_create,
        &format!(
            "append_create after failed rotate (present_after_reopen={present_before_second_compact})"
        ),
    );
    assert_eq!(next_place.len(), 1);
    assert_poisoned_io(&next_place[0], "append_placements after failed rotate");
    assert_poisoned_io(&next_sync, "sync after failed rotate");
    assert_poisoned_io(&next_compact, "compact after failed rotate");

    assert_eq!(ping_after, (0, LeaderTerm(1), 3));
    assert!(job1_after.found);
    assert_eq!(job1_after.placement, Some(p1));
    assert!(job2_after.found);
    assert!(job2_after.placement.is_none());

    // Reopen shows exactly the state at compaction: every record committed before it, nothing after.
    assert_eq!(reopened.ping(), (0, LeaderTerm(1), 3));
    assert_eq!(reopened.list_jobs().len(), 2);
    assert_eq!(reopened.query_job(job1).placement, Some(p1));
    assert!(reopened.query_job(job2).found);
    assert!(reopened.query_job(job2).placement.is_none());
    assert!(!reopened.query_job(JobId::new(0, 3)).found);
}

#[test]
fn compact_failure_before_wal_rename_keeps_storage_usable_and_replays_new_writes() {
    let dir = temp_wal_dir("compact-pre-wal-rename");
    let shared = SharedShardLog::new(open_durable_shard_log(&dir));

    let job1 = shared
        .append_create(Some(LeaderTerm(1)), make_create(1), 100)
        .expect("create job1")
        .job_id;
    let job2 = shared
        .append_create(Some(LeaderTerm(1)), make_create(2), 100)
        .expect("create job2")
        .job_id;

    // Block creation of `wal.log.tmp` so `snapshot.bin` is written and atomically renamed,
    // then rotation fails before `fs::rename(&wal_tmp, &wal_path)`.
    let wal_tmp = dir.path().join(crate::wal::WAL_TMP_NAME);
    std::fs::create_dir(&wal_tmp).expect("create wal.log.tmp dir blocker");

    let compact_err = shared
        .compact(500)
        .expect_err("compact must fail before WAL rename");
    assert!(
        matches!(compact_err, LogError::Io(_)),
        "expected Io error, got {compact_err:?}"
    );
    assert!(
        dir.path().join(crate::wal::SNAPSHOT_FILE_NAME).is_file(),
        "snapshot.bin must have been renamed before the failure"
    );
    std::fs::remove_dir(&wal_tmp).expect("remove wal.log.tmp dir blocker");

    // Storage stays usable: later writes append to the live unrotated `wal.log`.
    let job3 = shared
        .append_create(Some(LeaderTerm(1)), make_create(3), 600)
        .expect("create job3 after pre-WAL-rename failure")
        .job_id;
    let p3 = PlacementRecord::assigned(job3, 30, Attempt(1), PlacementEpoch(1), 1, 1, 1_000);
    shared
        .append_placement(LeaderTerm(1), p3)
        .expect("place job3 after pre-WAL-rename failure");

    drop(shared);

    // Reopen loads `snapshot.bin` (at log_index 2), skips unrotated WAL records 1..=2,
    // and replays post-failure records 3..=4.
    let reopened = SharedShardLog::new(
        ShardLog::open(dir.path(), 0, LeaderTerm(1))
            .expect("reopen with snapshot + unrotated WAL + post-failure tail must succeed"),
    );
    assert_eq!(reopened.ping(), (0, LeaderTerm(1), 4));
    assert_eq!(reopened.list_jobs().len(), 3);
    assert!(reopened.query_job(job1).found);
    assert!(reopened.query_job(job2).found);
    assert_eq!(reopened.query_job(job3).placement, Some(p3));
}

pub(super) fn count_wal_exit_records(dir: &tempfile::TempDir) -> usize {
    let loaded = WalStorage::open_and_load(
        dir.path().to_path_buf(),
        0,
        LeaderTerm(1),
        crate::SyncMode::Always,
        64 * 1024,
    )
    .expect("load wal records");
    loaded
        .wal_records
        .iter()
        .filter(|r| matches!(r.payload, WalPayload::Exit { .. }))
        .count()
}

#[test]
fn same_batch_api_and_worker_stop_exits_deduplicate_and_record_manifest_once() {
    let dir = temp_wal_dir("stop-manifest-dedup");
    let shared = SharedShardLog::new(open_durable_shard_log(&dir));

    let job_id = shared
        .append_create(Some(LeaderTerm(1)), make_create(1), 100)
        .expect("seed create")
        .job_id;
    shared
        .append_placement(
            LeaderTerm(1),
            PlacementRecord::assigned(job_id, 7, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
        )
        .expect("seed placement");

    let m2_digest = [0x22; 32];
    let m2 = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        m2_digest,
    );
    let api_exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        reason: ExitReason::Moved,
        worker_id: 7,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 210,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    let worker_exit = ExitRecord {
        exited_at_unix_ms: 211,
        ..api_exit
    };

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

    let api_log = shared.clone();
    let api_handle = std::thread::spawn(move || {
        api_log
            .append_exit_with_result(LeaderTerm(1), api_exit, Some(m2))
            .expect("api stop exit")
    });
    shared.wait_for_queued_writes(1);

    let worker_log = shared.clone();
    let worker_handle = std::thread::spawn(move || {
        worker_log
            .append_exit_with_result(LeaderTerm(1), worker_exit, Some(m2))
            .expect("worker stop exit")
    });
    shared.wait_for_queued_writes(2);

    release.wait();

    let _ = leader.join().expect("leader join");
    let out_api = api_handle.join().expect("api join");
    let out_worker = worker_handle.join().expect("worker join");

    // Both stop exits coalesced into one group-commit sync after the leader create.
    assert_eq!(sync_calls.load(Ordering::SeqCst), 2);
    assert!(
        matches!(
            (&out_api, &out_worker),
            (
                ExitOutcome::Recorded {
                    exit_count: 1,
                    log_index: 4,
                    ..
                },
                ExitOutcome::Deduplicated { exit_count: 1, .. }
            ) | (
                ExitOutcome::Deduplicated { exit_count: 1, .. },
                ExitOutcome::Recorded {
                    exit_count: 1,
                    log_index: 4,
                    ..
                }
            )
        ),
        "expected one Recorded and one Deduplicated, got api={out_api:?}, worker={out_worker:?}"
    );

    let q = shared.query_job(job_id);
    assert_eq!(q.state, JobState::Exited);
    assert_eq!(q.exit.map(|e| e.reason), Some(ExitReason::Moved));
    assert_eq!(q.exit_count, 1);
    assert_eq!(q.incarnation, 1);
    assert_eq!(q.last_snapshot, Some(m2_digest));
    assert_eq!(q.last_snapshot_incarnation, q.incarnation);
    assert_eq!(q.result, None);
    assert!(shared.manifest_owned(1, &m2_digest));
    assert_eq!(shared.ping(), (0, LeaderTerm(1), 4));

    drop(shared);
    assert_eq!(
        count_wal_exit_records(&dir),
        1,
        "deduplicated stop exit must produce one exit record in the WAL, not two"
    );
    let reopened = SharedShardLog::new(open_durable_shard_log(&dir));
    assert_eq!(reopened.ping(), (0, LeaderTerm(1), 4));
    assert_eq!(reopened.query_job(job_id), q);
    assert!(reopened.manifest_owned(1, &m2_digest));
}

#[test]
fn same_batch_stop_exit_then_killed_exit_matches_separate_batches() {
    let dir_batched = temp_wal_dir("stop-then-killed-batched");
    let batched = SharedShardLog::new(open_durable_shard_log(&dir_batched));
    let dir_sep = temp_wal_dir("stop-then-killed-separate");
    let separate = SharedShardLog::new(open_durable_shard_log(&dir_sep));

    let seed = |log: &SharedShardLog| {
        let job_id = log
            .append_create(Some(LeaderTerm(1)), make_create(1), 100)
            .expect("seed create")
            .job_id;
        log.append_placement(
            LeaderTerm(1),
            PlacementRecord::assigned(job_id, 7, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
        )
        .expect("seed placement");
        job_id
    };
    let job_id = seed(&batched);
    assert_eq!(seed(&separate), job_id);

    let m2_digest = [0x44; 32];
    let m2 = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        m2_digest,
    );
    let moved_exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        reason: ExitReason::Moved,
        worker_id: 7,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 210,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    let killed_exit = ExitRecord {
        reason: ExitReason::Killed,
        exit_code: 137,
        exited_at_unix_ms: 215,
        ..moved_exit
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

    let moved_log = batched.clone();
    let moved_handle = std::thread::spawn(move || {
        moved_log
            .append_exit_with_result(LeaderTerm(1), moved_exit, Some(m2))
            .expect("batched moved exit")
    });
    batched.wait_for_queued_writes(1);

    let killed_log = batched.clone();
    let killed_handle = std::thread::spawn(move || {
        killed_log
            .append_exit_with_result(LeaderTerm(1), killed_exit, None)
            .expect("batched killed exit")
    });
    batched.wait_for_queued_writes(2);

    release.wait();

    let _ = leader.join().expect("leader join");
    let out_moved_batched = moved_handle.join().expect("moved join");
    let out_killed_batched = killed_handle.join().expect("killed join");
    assert_eq!(sync_calls.load(Ordering::SeqCst), 2);

    // Run the same sequence in separate batches on `separate`.
    separate
        .append_create(Some(LeaderTerm(1)), make_create(10), 200)
        .expect("separate leader create");
    let out_moved_sep = separate
        .append_exit_with_result(LeaderTerm(1), moved_exit, Some(m2))
        .expect("separate moved exit");
    let out_killed_sep = separate
        .append_exit_with_result(LeaderTerm(1), killed_exit, None)
        .expect("separate killed exit");

    assert_eq!(out_moved_batched, out_moved_sep);
    assert_eq!(out_killed_batched, out_killed_sep);
    assert_eq!(batched.ping(), separate.ping());
    assert_eq!(batched.query_job(job_id), separate.query_job(job_id));
    assert_eq!(
        batched.manifest_owned(1, &m2_digest),
        separate.manifest_owned(1, &m2_digest)
    );
    assert!(batched.manifest_owned(1, &m2_digest));
    assert_eq!(batched.live_job_roots(), separate.live_job_roots());

    let q = batched.query_job(job_id);
    assert_eq!(q.state, JobState::Exited);
    assert_eq!(q.exit, Some(killed_exit));
    assert_eq!(q.last_snapshot, Some(m2_digest));
    assert_eq!(q.last_snapshot_incarnation, 1);
    assert_eq!(q.result, None);

    drop(batched);
    let reopened = SharedShardLog::new(open_durable_shard_log(&dir_batched));
    assert_eq!(reopened.ping(), separate.ping());
    assert_eq!(reopened.query_job(job_id), separate.query_job(job_id));
    assert!(reopened.manifest_owned(1, &m2_digest));
    assert_eq!(reopened.live_job_roots(), separate.live_job_roots());
}
