use super::group_commit_batch::{assert_poisoned_io, count_wal_exit_records};
use super::*;

#[test]
fn same_batch_refused_exit_result_fails_without_wal_record_beside_valid_create() {
    let dir = TempWalDir::new("refused-exit-beside-create");
    let shared = SharedShardLog::new(open_durable_shard_log(&dir));

    let job_id = shared
        .append_create(Some(LeaderTerm(1)), make_create(1), 100)
        .expect("seed create")
        .job_id;
    let placement =
        PlacementRecord::assigned(job_id, 7, Attempt(1), PlacementEpoch(1), 1, 1, 1_000);
    shared
        .append_placement(LeaderTerm(1), placement)
        .expect("seed placement");

    // Reference un-batched ShardLog with identical state to compare refusal errors.
    let mut unbatched = ShardLog::in_memory(0, LeaderTerm(1));
    let u_job = unbatched
        .append_create(LeaderTerm(1), make_create(1), 100)
        .expect("unbatched create")
        .job_id;
    assert_eq!(u_job, job_id);
    unbatched
        .append_placement(LeaderTerm(1), placement)
        .expect("unbatched placement");

    let valid_manifest = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0x55; 32],
    );
    let wrong_class_blob = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
        [0x66; 32],
    );
    let killed_with_manifest = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        reason: ExitReason::Killed,
        worker_id: 7,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 137,
        exited_at_unix_ms: 210,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    let moved_with_data_class = ExitRecord {
        reason: ExitReason::Moved,
        exit_code: 0,
        exited_at_unix_ms: 211,
        ..killed_with_manifest
    };

    let expected_killed_err = unbatched
        .append_exit_with_result(LeaderTerm(1), killed_with_manifest, Some(valid_manifest))
        .expect_err("unbatched Killed+manifest must fail");
    let expected_data_err = unbatched
        .append_exit_with_result(LeaderTerm(1), moved_with_data_class, Some(wrong_class_blob))
        .expect_err("unbatched Moved+DataClass must fail");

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

    let killed_log = shared.clone();
    let killed_handle = std::thread::spawn(move || {
        killed_log.append_exit_with_result(
            LeaderTerm(1),
            killed_with_manifest,
            Some(valid_manifest),
        )
    });
    shared.wait_for_queued_writes(1);

    let data_log = shared.clone();
    let data_handle = std::thread::spawn(move || {
        data_log.append_exit_with_result(
            LeaderTerm(1),
            moved_with_data_class,
            Some(wrong_class_blob),
        )
    });
    shared.wait_for_queued_writes(2);

    let create_log = shared.clone();
    let create_handle = std::thread::spawn(move || {
        create_log.append_create(Some(LeaderTerm(1)), make_create(20), 212)
    });
    shared.wait_for_queued_writes(3);

    release.wait();

    let _ = leader.join().expect("leader join");
    let killed_res = killed_handle.join().expect("killed join");
    let data_res = data_handle.join().expect("data join");
    let create_res = create_handle.join().expect("create join");

    assert_eq!(sync_calls.load(Ordering::SeqCst), 2);
    let killed_err = killed_res.expect_err("batched Killed+manifest must fail");
    assert_eq!(killed_err.to_string(), expected_killed_err.to_string());
    assert!(matches!(
        killed_err,
        LogError::UnexpectedExitResult {
            job_id: j,
            kind: JobKind::Sandbox,
            reason: ExitReason::Killed,
        } if j == job_id
    ));

    let data_err = data_res.expect_err("batched Moved+DataClass must fail");
    assert_eq!(data_err.to_string(), expected_data_err.to_string());
    assert!(matches!(
        data_err,
        LogError::Wire(WireError::InvalidField(
            "exit.result must be a sha256 index blob"
        ))
    ));

    let created = create_res.expect("valid create in same batch must succeed");
    assert!(!created.deduplicated);
    assert_eq!(created.log_index, 4);
    assert_eq!(shared.ping(), (0, LeaderTerm(1), 4));

    let q = shared.query_job(job_id);
    assert_eq!(q.state, JobState::Placed);
    assert_eq!(q.placement, Some(placement));
    assert!(q.exit.is_none());
    assert!(q.last_snapshot.is_none());
    assert!(!shared.manifest_owned(1, &valid_manifest.digest));
    assert!(!shared.manifest_owned(1, &wrong_class_blob.digest));

    drop(shared);
    assert_eq!(
        count_wal_exit_records(&dir),
        0,
        "refused exits must not write any exit record to the WAL"
    );
    let reopened = SharedShardLog::new(open_durable_shard_log(&dir));
    assert_eq!(reopened.ping(), (0, LeaderTerm(1), 4));
    assert_eq!(reopened.query_job(job_id).state, JobState::Placed);
    assert!(reopened.query_job(job_id).exit.is_none());
    assert!(reopened.query_job(job_id).last_snapshot.is_none());
    assert!(!reopened.manifest_owned(1, &valid_manifest.digest));
    assert!(!reopened.manifest_owned(1, &wrong_class_blob.digest));
    assert!(reopened.query_job(created.job_id).found);
}

fn run_stop_manifest_post_wal_panic_case(
    label: &str,
    panic_between_write_and_sync: bool,
    apply_hook: Option<BatchApplyHook>,
) {
    let dir = TempWalDir::new(label);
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

    let m2_digest = [0x77; 32];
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
                panic!("injected panic between WAL write and sync on stop exit");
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

    let exit_log = shared.clone();
    let exit_handle = std::thread::spawn(move || {
        exit_log.append_exit_with_result(LeaderTerm(1), moved_exit, Some(m2))
    });
    shared.wait_for_queued_writes(1);

    let create_log = shared.clone();
    let create_handle = std::thread::spawn(move || {
        create_log.append_create(Some(LeaderTerm(1)), make_create(21), 211)
    });
    shared.wait_for_queued_writes(2);
    let pending = shared.submit_exit(LeaderTerm(1), moved_exit, Some(m2));
    drop(shared.submit_exit(LeaderTerm(1), moved_exit, Some(m2)));

    release.wait();

    let _ = leader.join().expect("leader join");
    let res_exit = exit_handle.join();
    let res_create = create_handle.join();
    match (res_exit, res_create) {
        (Err(_), Ok(follower)) => {
            assert!(
                matches!(follower, Err(LogError::Io(_))),
                "follower create must receive Io error, got {follower:?}"
            );
        }
        (Ok(follower), Err(_)) => {
            assert!(
                matches!(follower, Err(LogError::Io(_))),
                "follower exit must receive Io error, got {follower:?}"
            );
        }
        (Ok(a), Ok(b)) => panic!("expected batch #2 leader to panic, got {a:?} and {b:?}"),
        (Err(_), Err(_)) => panic!("expected follower not to panic"),
    }
    assert!(matches!(pending.wait(), Err(LogError::Io(_))));
    assert_eq!(shared.completed_len(), 0);
    assert!(shared.lock_coord().abandoned.is_empty());

    // WAL must be poisoned for subsequent group-commit and solo writes.
    let post_create = shared.append_create(Some(LeaderTerm(1)), make_create(99), 300);
    let post_exit = shared.append_exit_with_result(LeaderTerm(1), moved_exit, Some(m2));
    let post_owner = shared.record_manifest_owner(job_id, [0x88; 32], 1);
    assert_poisoned_io(&post_create, "append_create after stop-exit panic");
    assert_poisoned_io(&post_exit, "append_exit after stop-exit panic");
    assert_poisoned_io(&post_owner, "record_manifest_owner after stop-exit panic");

    drop(shared);
    let reopened = SharedShardLog::new(
        ShardLog::open(&dir.0, 0, LeaderTerm(1))
            .expect("reopen after poisoned stop-exit panic must succeed"),
    );

    let q = reopened.query_job(job_id);
    let owned = reopened.manifest_owned(1, &m2_digest);
    let has_exit = q.state == JobState::Exited && q.exit == Some(moved_exit);
    let has_snap = q.last_snapshot == Some(m2_digest) && q.last_snapshot_incarnation == 1;
    assert!(
        (has_exit && has_snap && owned) || (!has_exit && !has_snap && !owned),
        "reopen must show owner, last_snapshot, and exit all together or none: \
         has_exit={has_exit}, has_snap={has_snap}, owned={owned}, q={q:?}"
    );
    // Because the panic happened after wal.append_batch wrote the complete CRC-valid
    // batch, reopen recovers the exit, last_snapshot, and ownership atomically together.
    assert!(has_exit && has_snap && owned);
    assert_eq!(q.result, None);
    assert!(reopened.query_job(JobId::new(0, 3)).found);
    assert!(!reopened.manifest_owned(1, &[0x88; 32]));
    assert!(!reopened.query_job(JobId::new(0, 4)).found);
}

#[test]
fn leader_panic_after_wal_write_with_stop_manifest_exit_poisons_and_reopens_atomically() {
    run_stop_manifest_post_wal_panic_case("panic-stop-write-sync", true, None);

    let before_apply_calls = Arc::new(AtomicUsize::new(0));
    let hook: BatchApplyHook = Arc::new(move |point| {
        if point == ApplyHookPoint::BeforeApply
            && before_apply_calls.fetch_add(1, Ordering::SeqCst) == 1
        {
            panic!("injected panic between WAL sync and Phase 3 apply on stop exit");
        }
    });
    run_stop_manifest_post_wal_panic_case("panic-stop-sync-apply", false, Some(hook));
}

pub(super) fn placed_exit(shared: &SharedShardLog, n: u8) -> ExitRecord {
    let mut req = make_create(n);
    req.kind = JobKind::ImageBuild;
    req.manifest_digest = [0u8; 32];
    req.spec_digest = [0x42; 32];
    let job_id = shared
        .append_create(Some(LeaderTerm(1)), req, 100)
        .expect("seed image build")
        .job_id;
    shared
        .append_placement(
            LeaderTerm(1),
            PlacementRecord::assigned(job_id, 7, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
        )
        .expect("seed placement");

    ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        reason: ExitReason::Killed,
        worker_id: 7,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: -9,
        exited_at_unix_ms: 210,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    }
}

#[test]
fn deduplicated_exit_in_a_failed_wal_group_returns_io() {
    let dir = TempWalDir::new("dedup-failed-wal");
    let log = SharedShardLog::new(open_durable_shard_log(&dir));
    let rec = placed_exit(&log, 1);
    let first = log.submit_exit(LeaderTerm(1), rec, None);
    let repeat = log.submit_exit(LeaderTerm(1), rec, None);
    log.set_wal_sync_hook(Some(Arc::new(|| {
        Err(io::Error::other("injected sync failure"))
    })));
    assert!(matches!(first.wait(), Err(LogError::Io(_))));
    assert!(matches!(repeat.wait(), Err(LogError::Io(_))));
    assert!(log.query_job(rec.job_id).exit.is_none());
}

#[test]
fn same_batch_repeat_exit_with_unusable_result_deduplicates_without_wal_write() {
    let dir = TempWalDir::new("repeat-exit-unusable-result");
    let shared = SharedShardLog::new(open_durable_shard_log(&dir));

    let killed = placed_exit(&shared, 1);
    let job_id = killed.job_id;
    assert!(matches!(
        shared
            .append_exit_with_result(LeaderTerm(1), killed, None)
            .expect("record killed"),
        ExitOutcome::Recorded {
            exit_count: 1,
            log_index: 3,
            ..
        }
    ));

    let wrong_class = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
        [0x33; 32],
    );
    let zero_digest = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0u8; 32],
    );
    let repeat_1 = ExitRecord {
        reason: ExitReason::Exited,
        exit_code: 0,
        exited_at_unix_ms: 211,
        ..killed
    };
    let repeat_2 = ExitRecord {
        exited_at_unix_ms: 212,
        ..repeat_1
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

    let r1_log = shared.clone();
    let r1_handle = std::thread::spawn(move || {
        r1_log
            .append_exit_with_result(LeaderTerm(1), repeat_1, Some(wrong_class))
            .expect("staged wrong-class repeat must deduplicate")
    });
    shared.wait_for_queued_writes(1);

    let r2_log = shared.clone();
    let r2_handle = std::thread::spawn(move || {
        r2_log
            .append_exit_with_result(LeaderTerm(1), repeat_2, Some(zero_digest))
            .expect("staged zero-digest repeat must deduplicate")
    });
    shared.wait_for_queued_writes(2);

    let c_log = shared.clone();
    let c_handle = std::thread::spawn(move || {
        c_log
            .append_create(Some(LeaderTerm(1)), make_create(11), 220)
            .expect("batched create")
    });
    shared.wait_for_queued_writes(3);

    release.wait();

    let _ = leader.join().expect("leader join");
    let out_1 = r1_handle.join().expect("r1 join");
    let out_2 = r2_handle.join().expect("r2 join");
    let c_out = c_handle.join().expect("c join");

    assert_eq!(sync_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        out_1,
        ExitOutcome::Deduplicated {
            record: killed,
            exit_count: 1,
        }
    );
    assert_eq!(
        out_2,
        ExitOutcome::Deduplicated {
            record: killed,
            exit_count: 1,
        }
    );
    // Only leader create (4) and batched create (5) advanced log_index.
    assert_eq!(c_out.log_index, 5);
    assert_eq!(shared.ping(), (0, LeaderTerm(1), 5));

    let q = shared.query_job(job_id);
    assert_eq!(q.state, JobState::Exited);
    assert_eq!(q.exit, Some(killed));
    assert_eq!(q.result, None);

    drop(shared);
    assert_eq!(
        count_wal_exit_records(&dir),
        1,
        "staged repeats with unusable results must not write new exit records to the WAL"
    );
    let reopened = SharedShardLog::new(open_durable_shard_log(&dir));
    assert_eq!(reopened.ping(), (0, LeaderTerm(1), 5));
    assert_eq!(reopened.query_job(job_id), q);
}

#[test]
fn format_slow_wal_lines_include_all_fields_and_suppressed() {
    assert_eq!(
        format_slow_wal_batch_line(3, Duration::from_millis(142), 16, 4, 9, 0),
        "rvisor-infra-log: shard 3 slow wal batch: 142 ms (records=16 ops=4 waiting=9)"
    );
    assert_eq!(
        format_slow_wal_batch_line(3, Duration::from_millis(215), 8, 2, 5, 7),
        "rvisor-infra-log: shard 3 slow wal batch: 215 ms (records=8 ops=2 waiting=5 suppressed=7)"
    );
    assert_eq!(
        format_slow_wal_op_line(1, "compact", Duration::from_millis(180), 2, 0),
        "rvisor-infra-log: shard 1 slow wal compact: 180 ms (waiting=2)"
    );
    assert_eq!(
        format_slow_wal_op_line(1, "sync", Duration::from_millis(120), 0, 3),
        "rvisor-infra-log: shard 1 slow wal sync: 120 ms (waiting=0 suppressed=3)"
    );
}

#[test]
fn slow_write_batch_emits_once_with_record_op_and_waiting_counts() {
    let dir = TempWalDir::new("slow-batch");
    let shared = SharedShardLog::new(open_durable_shard_log(&dir));
    shared.set_slow_write_bound(Duration::from_secs(60));

    let mut seeded = Vec::new();
    for req_byte in [1u8, 2, 3] {
        seeded.push(
            shared
                .append_create(Some(LeaderTerm(1)), make_create(req_byte), 100)
                .expect("seed create")
                .job_id,
        );
    }

    let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let lines_hook = Arc::clone(&lines);
    shared.set_slow_write_bound(Duration::from_millis(5));
    shared.set_slow_write_hook(Some(Arc::new(move |line| {
        lines_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(line);
    })));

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
            thread::sleep(Duration::from_millis(15));
        }
        Ok(())
    })));

    let leader_log = shared.clone();
    let placements: Vec<(LeaderTerm, PlacementRecord)> = seeded
        .into_iter()
        .enumerate()
        .map(|(i, job_id)| {
            (
                LeaderTerm(1),
                PlacementRecord::assigned(
                    job_id,
                    (i + 1) as u64,
                    Attempt(1),
                    PlacementEpoch(1),
                    1,
                    1,
                    0,
                ),
            )
        })
        .collect();
    let leader = thread::spawn(move || leader_log.append_placements(placements));

    enter.wait();

    let mut followers = Vec::new();
    for req_byte in [10u8, 11] {
        let log = shared.clone();
        followers.push(thread::spawn(move || {
            log.append_create(Some(LeaderTerm(1)), make_create(req_byte), 200)
                .expect("follower create")
        }));
    }
    shared.wait_for_queued_writes(2);

    release.wait();

    let placement_results = leader.join().expect("leader join");
    assert_eq!(placement_results.len(), 3);
    for res in placement_results {
        assert!(res.is_ok());
    }
    for h in followers {
        let _ = h.join().expect("follower join");
    }

    let captured = lines.lock().unwrap_or_else(|p| p.into_inner());
    assert_eq!(captured.len(), 1, "expected exactly one line: {captured:?}");
    let line = &captured[0];
    let rest = line
        .strip_prefix("rvisor-infra-log: shard 0 slow wal batch: ")
        .unwrap_or_else(|| panic!("unexpected line prefix: {line}"));
    let ms_str = rest
        .strip_suffix(" ms (records=3 ops=1 waiting=2)")
        .unwrap_or_else(|| panic!("unexpected line suffix: {line}"));
    let ms: u64 = ms_str
        .parse()
        .unwrap_or_else(|_| panic!("expected integer ms in: {line}"));
    assert!(ms >= 15, "expected ms >= 15, got {ms} in {line}");
}

#[test]
fn slow_solo_write_emits_once_naming_operation() {
    let dir = TempWalDir::new("slow-solo");
    let shared = SharedShardLog::new(open_durable_shard_log(&dir));

    let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let lines_hook = Arc::clone(&lines);
    shared.set_slow_write_bound(Duration::from_millis(5));
    shared.set_slow_write_hook(Some(Arc::new(move |line| {
        lines_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(line);
    })));
    shared.set_wal_sync_hook(Some(Arc::new(|| {
        thread::sleep(Duration::from_millis(15));
        Ok(())
    })));

    shared
        .advance_leader_term(LeaderTerm(2))
        .expect("advance_leader_term");
    shared.sync().expect("sync");

    let captured = lines.lock().unwrap_or_else(|p| p.into_inner());
    assert_eq!(
        captured.len(),
        1,
        "expected one rate-limited line: {captured:?}"
    );
    let line = &captured[0];
    let rest = line
        .strip_prefix("rvisor-infra-log: shard 0 slow wal advance_leader_term: ")
        .unwrap_or_else(|| panic!("unexpected line prefix: {line}"));
    let ms_str = rest
        .strip_suffix(" ms (waiting=0)")
        .unwrap_or_else(|| panic!("unexpected line suffix: {line}"));
    let ms: u64 = ms_str
        .parse()
        .unwrap_or_else(|_| panic!("expected integer ms in: {line}"));
    assert!(ms >= 15, "expected ms >= 15, got {ms} in {line}");
}

/// Each of the five writes that take the log alone is timed under its own name. With a
/// bound of one nanosecond and no rate limit, every one that reaches the WAL prints.
#[test]
fn every_solo_write_is_timed_under_its_name() {
    let dir = TempWalDir::new("slow-solo-each");
    let shared = SharedShardLog::new(open_durable_shard_log(&dir));
    let job_id = shared
        .append_create(None, make_create(1), 1)
        .expect("create")
        .job_id;

    let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let lines_hook = Arc::clone(&lines);
    shared.set_slow_write_bound(Duration::from_nanos(1));
    shared.set_slow_write_interval(Duration::ZERO);
    shared.set_slow_write_hook(Some(Arc::new(move |line| {
        lines_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(line);
    })));

    shared
        .advance_leader_term(LeaderTerm(2))
        .expect("advance_leader_term");
    shared
        .record_manifest_owner(job_id, [0x77; 32], 1)
        .expect("record_manifest_owner");
    assert!(
        shared
            .remove_manifest_owner(1, [0x77; 32])
            .expect("remove_manifest_owner")
    );
    shared.sync().expect("sync");
    shared.compact(1).expect("compact");

    let captured = lines.lock().unwrap_or_else(|p| p.into_inner());
    for op in [
        "advance_leader_term",
        "record_manifest_owner",
        "remove_manifest_owner",
        "sync",
        "compact",
    ] {
        let prefix = format!("rvisor-infra-log: shard 0 slow wal {op}: ");
        assert!(
            captured.iter().any(|line| line.starts_with(&prefix)),
            "no line for {op}: {captured:?}"
        );
    }
}

#[test]
fn diagnostic_sink_receives_slow_wal_writes_and_wal_poison_notices() {
    let dir = TempWalDir::new("diagnostic-sink-2348");
    let shared = SharedShardLog::new(open_durable_shard_log(&dir));
    assert!(!shared.has_diagnostic_sink());

    let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let lines_sink = Arc::clone(&lines);
    shared.set_diagnostic_sink(Some(Arc::new(move |line: &str| {
        lines_sink
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(line.to_owned());
    })));
    assert!(shared.has_diagnostic_sink());

    shared.set_slow_write_bound(Duration::from_nanos(1));
    shared.set_slow_write_interval(Duration::ZERO);

    shared
        .append_create(None, make_create(1), 1)
        .expect("group-commit create");
    shared
        .advance_leader_term(LeaderTerm(2))
        .expect("solo term advance");

    // Trigger a WAL poison via a writer panic inside WAL sync.
    shared.set_wal_sync_hook(Some(Arc::new(|| {
        panic!("injected sync panic for diagnostic sink test");
    })));
    let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = shared.append_create(Some(LeaderTerm(2)), make_create(2), 2);
    }));
    assert!(panic_res.is_err(), "expected injected sync panic");

    let captured = lines.lock().unwrap_or_else(|p| p.into_inner());
    assert!(
        captured
            .iter()
            .any(|l| l.starts_with("rvisor-infra-log: shard 0 slow wal batch: ")),
        "expected slow wal batch line in diagnostic sink: {captured:?}"
    );
    assert!(
        captured
            .iter()
            .any(|l| l.starts_with("rvisor-infra-log: shard 0 slow wal advance_leader_term: ")),
        "expected slow wal solo line in diagnostic sink: {captured:?}"
    );
    assert!(
        captured
            .iter()
            .any(|l| l.starts_with("rvisor-infra-log: shard 0 WAL poisoned (")),
        "expected WAL poison notice in diagnostic sink: {captured:?}"
    );

    shared.set_diagnostic_sink(None);
    assert!(!shared.has_diagnostic_sink());
}
