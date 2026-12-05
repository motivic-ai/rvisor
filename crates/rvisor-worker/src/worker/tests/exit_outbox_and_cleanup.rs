use super::*;

fn make_outbox_record(
    job_id: JobId,
    attempt: u32,
    epoch: u64,
    reason: ExitReason,
    result: BlobId,
) -> (ExitOutboxKey, ExitOutboxRecord) {
    let key = (job_id, Attempt(attempt), PlacementEpoch(epoch));
    let rec = ExitOutboxRecord {
        record: ExitRecord {
            record_version: rvisor_protocol::RECORD_VERSION,
            job_id,
            reason,
            worker_id: 1,
            epoch: PlacementEpoch(epoch),
            attempt: Attempt(attempt),
            exit_code: 0,
            exited_at_unix_ms: 1_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
        result,
    };
    (key, rec)
}

#[test]
fn exit_outbox_scheduler_sends_new_entries_once_without_resending_unacked() {
    let mut sched =
        ExitOutboxScheduler::new(EXIT_OUTBOX_RETRY_INTERVAL, EXIT_OUTBOX_MAX_RETRY_INTERVAL);
    let mut outbox = HashMap::new();
    let t0 = Instant::now();
    let mut total_sent = 0usize;

    for i in 1..=10u64 {
        let (k, r) = make_outbox_record(JobId::new(1, i), 1, 1, ExitReason::Exited, BlobId::ZERO);
        outbox.insert(k, r);
        let now = t0 + Duration::from_millis(i * 10);
        let (due, next_wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, now);
        assert_eq!(
            due.len(),
            1,
            "adding exit #{i} must send only the new exit, not re-send unacked exits"
        );
        assert_eq!(due[0].record.job_id, JobId::new(1, i));
        assert_eq!(
            next_wakeup,
            Some(t0 + Duration::from_millis(10) + EXIT_OUTBOX_RETRY_INTERVAL),
            "earliest wakeup must remain the oldest unacked entry's deadline"
        );
        total_sent += due.len();
    }
    assert_eq!(total_sent, 10);

    // Multiple simultaneously due entries must be returned in deterministic key order.
    let mut sched_order =
        ExitOutboxScheduler::new(EXIT_OUTBOX_RETRY_INTERVAL, EXIT_OUTBOX_MAX_RETRY_INTERVAL);
    let mut unordered = HashMap::new();
    for &(id, attempt, epoch) in &[
        (JobId::new(1, 3), 1, 1),
        (JobId::new(1, 1), 2, 1),
        (JobId::new(1, 1), 1, 2),
        (JobId::new(1, 1), 1, 1),
        (JobId::new(1, 2), 1, 1),
    ] {
        let (k, r) = make_outbox_record(id, attempt, epoch, ExitReason::Exited, BlobId::ZERO);
        unordered.insert(k, r);
    }
    let (due, _) = sched_order.poll_due(&unordered, LeaseTerm(1), 0, t0);
    let keys: Vec<_> = due
        .iter()
        .map(|r| (r.record.job_id, r.record.attempt.0, r.record.epoch.0))
        .collect();
    assert_eq!(
        keys,
        vec![
            (JobId::new(1, 1), 1, 1),
            (JobId::new(1, 1), 1, 2),
            (JobId::new(1, 1), 2, 1),
            (JobId::new(1, 2), 1, 1),
            (JobId::new(1, 3), 1, 1),
        ]
    );
}

#[test]
fn exit_outbox_scheduler_exponential_backoff_and_cap() {
    let mut sched =
        ExitOutboxScheduler::new(EXIT_OUTBOX_RETRY_INTERVAL, EXIT_OUTBOX_MAX_RETRY_INTERVAL);
    let mut outbox = HashMap::new();
    let t0 = Instant::now();

    let (k1, r1) = make_outbox_record(JobId::new(1, 1), 1, 1, ExitReason::Exited, BlobId::ZERO);
    outbox.insert(k1, r1);
    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0);
    assert_eq!(due, vec![r1]);
    assert_eq!(wakeup, Some(t0 + Duration::from_millis(250)));

    // Insert a second exit 100ms later; only exit 2 is due.
    let (k2, r2) = make_outbox_record(JobId::new(1, 2), 1, 1, ExitReason::Exited, BlobId::ZERO);
    outbox.insert(k2, r2);
    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(100));
    assert_eq!(due, vec![r2]);
    assert_eq!(wakeup, Some(t0 + Duration::from_millis(250)));

    // 1ms before exit 1's first retry: nothing due.
    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(249));
    assert!(due.is_empty());
    assert_eq!(wakeup, Some(t0 + Duration::from_millis(250)));

    // At +250ms: only exit 1 is due, and next wakeup is exit 2 at +350ms.
    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(250));
    assert_eq!(due, vec![r1]);
    assert_eq!(wakeup, Some(t0 + Duration::from_millis(350)));

    // Remove exit 2 so we can trace exit 1's exact backoff sequence:
    // 250ms (already fired) -> +500ms (750) -> +1s (1750) -> +2s (3750) -> +4s (7750) -> +4s (11750).
    outbox.remove(&k2);
    let expected_fire_ms = [750u64, 1_750, 3_750, 7_750, 11_750];
    let expected_next_ms = [1_750u64, 3_750, 7_750, 11_750, 15_750];
    for (&fire_ms, &next_ms) in expected_fire_ms.iter().zip(expected_next_ms.iter()) {
        let (due_before, wakeup_before) = sched.poll_due(
            &outbox,
            LeaseTerm(1),
            0,
            t0 + Duration::from_millis(fire_ms - 1),
        );
        assert!(
            due_before.is_empty(),
            "must not fire early at {fire_ms}-1ms"
        );
        assert_eq!(wakeup_before, Some(t0 + Duration::from_millis(fire_ms)));

        let (due_at, wakeup_at) = sched.poll_due(
            &outbox,
            LeaseTerm(1),
            0,
            t0 + Duration::from_millis(fire_ms),
        );
        assert_eq!(due_at, vec![r1], "must fire at {fire_ms}ms");
        assert_eq!(wakeup_at, Some(t0 + Duration::from_millis(next_ms)));
    }
}

#[test]
fn exit_outbox_scheduler_rewrite_in_place_sends_immediately_and_resets_backoff() {
    let mut sched =
        ExitOutboxScheduler::new(EXIT_OUTBOX_RETRY_INTERVAL, EXIT_OUTBOX_MAX_RETRY_INTERVAL);
    let mut outbox = HashMap::new();
    let t0 = Instant::now();

    let manifest = BlobId::new(BlobTag(1), [0xAB; 32]);
    let (k1, r1_moved) = make_outbox_record(JobId::new(1, 1), 1, 1, ExitReason::Moved, manifest);
    let (k2, r2) = make_outbox_record(JobId::new(1, 2), 1, 1, ExitReason::Exited, BlobId::ZERO);
    outbox.insert(k1, r1_moved);
    outbox.insert(k2, r2);

    let (due, _) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0);
    assert_eq!(due, vec![r1_moved, r2]);

    // Advance both entries through 2 retries so next retry is 1s away (at +1750ms).
    let (due, _) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(250));
    assert_eq!(due, vec![r1_moved, r2]);
    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(750));
    assert_eq!(due, vec![r1_moved, r2]);
    assert_eq!(wakeup, Some(t0 + Duration::from_millis(1_750)));

    // Rewrite k1 in place from Moved -> Killed at +800ms.
    let (_, r1_killed) =
        make_outbox_record(JobId::new(1, 1), 1, 1, ExitReason::Killed, BlobId::ZERO);
    outbox.insert(k1, r1_killed);

    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(800));
    assert_eq!(
        due,
        vec![r1_killed],
        "rewritten entry must be sent immediately without re-sending unrelated entry"
    );
    assert_eq!(
        wakeup,
        Some(t0 + Duration::from_millis(1_050)),
        "rewritten entry must reset backoff to initial 250ms"
    );

    // Confirm k1 retries at +1050ms while k2 is still waiting until +1750ms.
    let (due, _) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(1_049));
    assert!(due.is_empty());
    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(1_050));
    assert_eq!(due, vec![r1_killed]);
    assert_eq!(wakeup, Some(t0 + Duration::from_millis(1_550)));
}

#[test]
fn exit_outbox_scheduler_lease_term_and_flush_gen_reset_schedule() {
    let mut sched =
        ExitOutboxScheduler::new(EXIT_OUTBOX_RETRY_INTERVAL, EXIT_OUTBOX_MAX_RETRY_INTERVAL);
    let mut outbox = HashMap::new();
    let t0 = Instant::now();

    let (k1, r1) = make_outbox_record(JobId::new(1, 1), 1, 1, ExitReason::Exited, BlobId::ZERO);
    let (k2, r2) = make_outbox_record(JobId::new(1, 2), 1, 1, ExitReason::Exited, BlobId::ZERO);
    outbox.insert(k1, r1);
    outbox.insert(k2, r2);

    let (due, _) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0);
    assert_eq!(due, vec![r1, r2]);

    // Same lease term & flush_gen shortly after: nothing due.
    let (due, _) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(10));
    assert!(due.is_empty());

    // Lease term advances -> all pending entries immediately due with fresh backoff.
    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(2), 0, t0 + Duration::from_millis(20));
    assert_eq!(due, vec![r1, r2]);
    assert_eq!(wakeup, Some(t0 + Duration::from_millis(270)));

    // Explicit flush_gen bump (drain / reclaim) -> all pending entries immediately due.
    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(2), 1, t0 + Duration::from_millis(30));
    assert_eq!(due, vec![r1, r2]);
    assert_eq!(wakeup, Some(t0 + Duration::from_millis(280)));
}

#[test]
fn exit_outbox_scheduler_prunes_acked_entries() {
    let mut sched =
        ExitOutboxScheduler::new(EXIT_OUTBOX_RETRY_INTERVAL, EXIT_OUTBOX_MAX_RETRY_INTERVAL);
    let mut outbox = HashMap::new();
    let t0 = Instant::now();

    let (k1, r1) = make_outbox_record(JobId::new(1, 1), 1, 1, ExitReason::Exited, BlobId::ZERO);
    let (k2, r2) = make_outbox_record(JobId::new(1, 2), 1, 1, ExitReason::Exited, BlobId::ZERO);
    outbox.insert(k1, r1);
    let _ = sched.poll_due(&outbox, LeaseTerm(1), 0, t0);
    outbox.insert(k2, r2);
    let _ = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(100));
    assert_eq!(sched.tracked_len(), 2);

    // Ack k1: pruned from scheduler, next wakeup becomes k2's deadline (+350ms).
    outbox.remove(&k1);
    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(120));
    assert!(due.is_empty());
    assert_eq!(sched.tracked_len(), 1);
    assert_eq!(wakeup, Some(t0 + Duration::from_millis(350)));

    // Ack k2: scheduler becomes completely empty and next_wakeup is None.
    outbox.remove(&k2);
    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(130));
    assert!(due.is_empty());
    assert_eq!(sched.tracked_len(), 0);
    assert_eq!(wakeup, None);
}

#[test]
fn exit_outbox_flusher_live_no_resend_on_new_exit_and_resends_on_lease_term_and_reconnect() {
    let tmp = TestTempDir::new("rvisor-unit-outbox-flusher");
    let shared = make_test_shared(
        &tmp,
        test_worker_state(30_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let client1 = TcpStream::connect(addr).unwrap();
    let (mut server1, _) = listener.accept().unwrap();
    server1
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let writer1 = Arc::new(FrameWriter::with_protocol_version(
        client1,
        PROTOCOL_VERSION,
    ));

    let flusher1 = thread::spawn({
        let shared = Arc::clone(&shared);
        let writer = Arc::clone(&writer1);
        move || run_exit_outbox_flusher(shared, writer)
    });

    let (k1, r1) = make_outbox_record(JobId::new(1, 1), 1, 1, ExitReason::Exited, BlobId::ZERO);
    let (k2, r2) = make_outbox_record(JobId::new(1, 2), 1, 1, ExitReason::Exited, BlobId::ZERO);

    // 1. Enqueue exit 1 (unacked) -> receive exactly exit 1.
    {
        let mut state = shared.state.lock().unwrap();
        state.exit_outbox.insert(k1, r1);
    }
    shared.outbox_cv.notify_all();
    let (_, msg1) = read_worker_frame(&mut server1).unwrap().unwrap();
    match msg1 {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.lease_term, LeaseTerm(1));
            assert_eq!(rep.record.job_id, JobId::new(1, 1));
        }
        other => panic!("expected ExitReport for job 1, got {other:?}"),
    }

    // 2. Enqueue exit 2 immediately while exit 1 is still unacked ->
    //    must receive ONLY exit 2, NOT a duplicate exit 1.
    {
        let mut state = shared.state.lock().unwrap();
        state.exit_outbox.insert(k2, r2);
    }
    shared.outbox_cv.notify_all();
    let (_, msg2) = read_worker_frame(&mut server1).unwrap().unwrap();
    match msg2 {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.lease_term, LeaseTerm(1));
            assert_eq!(rep.record.job_id, JobId::new(1, 2));
        }
        other => panic!("expected ExitReport for job 2, got {other:?}"),
    }

    // Verify no extra frame arrived within 80ms (well under the 250ms retry interval).
    server1
        .set_read_timeout(Some(Duration::from_millis(80)))
        .unwrap();
    let extra = read_worker_frame(&mut server1);
    assert!(
        matches!(
            extra,
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::TimedOut
        ),
        "must not re-send exit 1 when exit 2 arrives, got {extra:?}"
    );

    // 3. Advance lease_term -> flusher must immediately re-send BOTH exits under LeaseTerm(2).
    server1
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    {
        let mut state = shared.state.lock().unwrap();
        state.lease_term = LeaseTerm(2);
    }
    shared.outbox_cv.notify_all();
    let mut resent = Vec::new();
    for _ in 0..2 {
        let (_, msg) = read_worker_frame(&mut server1).unwrap().unwrap();
        match msg {
            WorkerMessage::ExitReport(rep) => {
                assert_eq!(rep.lease_term, LeaseTerm(2));
                resent.push(rep.record.job_id);
            }
            other => panic!("expected ExitReport after lease term bump, got {other:?}"),
        }
    }
    assert_eq!(resent, vec![JobId::new(1, 1), JobId::new(1, 2)]);

    // 4. Simulate reconnect: close connection 1 so flusher 1 exits on next send/shutdown,
    //    then spawn a new flusher on connection 2 -> must immediately send BOTH unacked exits.
    writer1.shutdown();
    drop(server1);
    {
        let mut state = shared.state.lock().unwrap();
        state.outbox_flush_gen = state.outbox_flush_gen.wrapping_add(1);
    }
    shared.outbox_cv.notify_all();
    flusher1.join().unwrap();

    let client2 = TcpStream::connect(addr).unwrap();
    let (mut server2, _) = listener.accept().unwrap();
    server2
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let writer2 = Arc::new(FrameWriter::with_protocol_version(
        client2,
        PROTOCOL_VERSION,
    ));
    let flusher2 = thread::spawn({
        let shared = Arc::clone(&shared);
        let writer = Arc::clone(&writer2);
        move || run_exit_outbox_flusher(shared, writer)
    });

    let mut reconnected = Vec::new();
    for _ in 0..2 {
        let (_, msg) = read_worker_frame(&mut server2).unwrap().unwrap();
        match msg {
            WorkerMessage::ExitReport(rep) => {
                assert_eq!(rep.lease_term, LeaseTerm(2));
                reconnected.push(rep.record.job_id);
            }
            other => panic!("expected ExitReport after reconnect, got {other:?}"),
        }
    }
    assert_eq!(reconnected, vec![JobId::new(1, 1), JobId::new(1, 2)]);

    // Clean shutdown.
    shared.shutdown.store(true, Ordering::Release);
    {
        let mut state = shared.state.lock().unwrap();
        state.shutdown = true;
    }
    shared.outbox_cv.notify_all();
    writer2.shutdown();
    flusher2.join().unwrap();
}

#[test]
fn inbound_peer_authorized_enforces_mtls_spiffe_role_matrix() {
    let tmp = TestTempDir::new("rvisor-worker-mtls-authz");
    let shared = make_test_shared(
        &tmp,
        test_worker_state(30_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    );

    let term_req = TerminateRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id: JobId::new(0, 1),
        epoch: PlacementEpoch(1),
        grace_ms: 100,
    };
    let term = WorkerMessage::TerminateRequest(term_req);
    let auth_term = WorkerMessage::AuthenticatedTerminateRequest(
        rvisor_protocol::AuthenticatedTerminateRequest {
            req: term_req,
            auth: [0u8; 32],
        },
    );
    let snap_req = SnapshotRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id: JobId::new(0, 1),
        epoch: PlacementEpoch(1),
        mode: rvisor_protocol::SnapshotMode::Fork,
        parts: rvisor_protocol::SnapshotParts::FILESYSTEM,
    };
    let snap = WorkerMessage::SnapshotRequest(snap_req);
    let auth_snap = WorkerMessage::AuthenticatedSnapshotRequest(
        rvisor_protocol::AuthenticatedSnapshotRequest {
            req: snap_req,
            auth: [0u8; 32],
        },
    );
    let exec = WorkerMessage::ExecRequest(rvisor_protocol::WorkerExecRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id: JobId::new(0, 1),
        epoch: PlacementEpoch(1),
        request_id: [0; 16],
        issued_unix_ms: 1,
        exec: rvisor_protocol::RuntimeExec {
            argv: vec!["/bin/true".into()],
            env: Vec::new(),
            workdir: None,
            timeout_ms: 1000,
        },
        auth: [0u8; 32],
    });
    let exec_handle = WorkerMessage::ExecHandleRequest(rvisor_protocol::WorkerExecHandleRequest {
        job_id: JobId::new(0, 1),
        epoch: PlacementEpoch(1),
        op: rvisor_protocol::WorkerExecHandleOp::Poll { exec_id: 1 },
        auth: [0u8; 32],
    });
    let console_attach = WorkerMessage::ConsoleAttachRequest(ConsoleAttachRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id: JobId::new(0, 1),
        epoch: PlacementEpoch(1),
        offset: 0,
        auth: [0u8; 32],
    });
    let console_read = WorkerMessage::ConsoleReadRequest(ConsoleReadRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id: JobId::new(0, 1),
        epoch: PlacementEpoch(1),
        offset: 0,
        max_len: 64,
        auth: [0u8; 32],
    });

    let control_msgs = [&term, &auth_term, &snap, &auth_snap, &exec, &exec_handle];
    let console_msgs = [&console_attach, &console_read];

    for role in [SvidRoleKind::Api, SvidRoleKind::Scheduler] {
        for msg in control_msgs.iter().chain(console_msgs.iter()) {
            assert!(
                shared.inbound_peer_authorized(Peer::Mtls(role), None, msg),
                "{role:?} must be authorized for {msg:?}"
            );
        }
    }
    for msg in &console_msgs {
        assert!(
            shared.inbound_peer_authorized(Peer::Mtls(SvidRoleKind::Edge), None, msg),
            "Edge must be authorized for {msg:?}"
        );
    }
    for msg in &control_msgs {
        assert!(
            !shared.inbound_peer_authorized(Peer::Mtls(SvidRoleKind::Edge), None, msg),
            "Edge must be denied {msg:?}"
        );
    }
    for role in [
        SvidRoleKind::Worker,
        SvidRoleKind::Log,
        SvidRoleKind::Autoscaler,
    ] {
        for msg in control_msgs.iter().chain(console_msgs.iter()) {
            assert!(
                !shared.inbound_peer_authorized(Peer::Mtls(role), None, msg),
                "{role:?} must be denied {msg:?}"
            );
        }
    }
}

#[test]
fn remove_job_dir_removes_nested_tree_and_never_follows_dir_symlinks() {
    let tmp = TestTempDir::new("rvisor-2552-nested-symlink");
    let outside = tmp.0.join("outside");
    let job_dir = tmp.0.join("s-1-1-1.d");
    fs::create_dir_all(&outside).unwrap();
    let sentinel = outside.join("keep.txt");
    fs::write(&sentinel, b"must survive").unwrap();

    fs::create_dir_all(job_dir.join("a/b/c")).unwrap();
    fs::write(job_dir.join("top.txt"), b"top").unwrap();
    fs::write(job_dir.join("a/b/c/deep.txt"), b"deep").unwrap();
    std::os::unix::fs::symlink(&outside, job_dir.join("a/link-out")).unwrap();

    remove_job_dir(&job_dir);
    assert!(!job_dir.exists(), "job_dir should be fully removed");
    assert_eq!(
        fs::read(&sentinel).unwrap(),
        b"must survive",
        "symlink target outside job_dir must remain untouched"
    );
}

#[test]
fn remove_job_dir_skips_mount_on_root_and_nested_mount_and_logs() {
    let tmp = TestTempDir::new("rvisor-2552-mount-boundary");

    // 1. Mount directly on `job_dir`: must not descend or delete any file inside it.
    let root_mnt = tmp.0.join("s-1-2-1.d");
    fs::create_dir_all(root_mnt.join("sub")).unwrap();
    fs::write(root_mnt.join("keep.txt"), b"root-mount-data").unwrap();
    fs::write(root_mnt.join("sub/nested.txt"), b"nested-data").unwrap();
    let mut log = Vec::new();
    let left =
        remove_dir_same_mount_with(&root_mnt, &mut log, &|p| p == root_mnt.as_path()).unwrap();
    assert!(left, "root mount must report left_any=true");
    assert_eq!(
        fs::read(root_mnt.join("keep.txt")).unwrap(),
        b"root-mount-data"
    );
    assert_eq!(
        fs::read(root_mnt.join("sub/nested.txt")).unwrap(),
        b"nested-data"
    );
    let log_str = String::from_utf8(log).unwrap();
    assert!(
        log_str.contains(&root_mnt.display().to_string()),
        "expected log to name skipped root mount, got: {log_str}"
    );

    // 2. Nested mount at `job_dir/mnt`: siblings are cleaned, mounted subtree stays intact.
    let job_dir = tmp.0.join("s-1-3-1.d");
    let nested_mnt = job_dir.join("mnt");
    fs::create_dir_all(job_dir.join("clean-sub")).unwrap();
    fs::write(job_dir.join("sibling.txt"), b"delete-me").unwrap();
    fs::write(job_dir.join("clean-sub/file.txt"), b"delete-me").unwrap();
    fs::create_dir_all(nested_mnt.join("inner")).unwrap();
    fs::write(nested_mnt.join("protected.txt"), b"mount-data").unwrap();
    fs::write(nested_mnt.join("inner/deep.txt"), b"deep-mount-data").unwrap();

    let mut log2 = Vec::new();
    let left2 =
        remove_dir_same_mount_with(&job_dir, &mut log2, &|p| p == nested_mnt.as_path()).unwrap();
    assert!(left2, "nested mount must report left_any=true");
    assert!(!job_dir.join("sibling.txt").exists());
    assert!(!job_dir.join("clean-sub").exists());
    assert_eq!(
        fs::read(nested_mnt.join("protected.txt")).unwrap(),
        b"mount-data"
    );
    assert_eq!(
        fs::read(nested_mnt.join("inner/deep.txt")).unwrap(),
        b"deep-mount-data"
    );
    let log2_str = String::from_utf8(log2).unwrap();
    assert!(
        log2_str.contains(&nested_mnt.display().to_string()),
        "expected log to name skipped nested mount, got: {log2_str}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn remove_job_dir_bind_mount_helper_2552() {
    let Ok(target) = std::env::var("RVISOR_TEST_2552_REMOVE_TARGET") else {
        return;
    };
    remove_job_dir(Path::new(&target));
}

#[cfg(target_os = "linux")]
#[test]
fn remove_job_dir_respects_real_linux_bind_mount() {
    let probe = std::process::Command::new("unshare")
        .args(["-r", "-m", "true"])
        .status();
    if !matches!(probe, Ok(s) if s.success()) {
        eprintln!("skipping real bind-mount test: unprivileged user+mount namespace unavailable");
        return;
    }

    let tmp = TestTempDir::new("rvisor-2552-real-bind");
    let backing = tmp.0.join("backing");
    fs::create_dir_all(&backing).unwrap();
    fs::write(backing.join("precious.txt"), b"never-delete").unwrap();

    let exe = std::env::current_exe().expect("current_exe");

    // 1. Bind mount directly ON job_dir (same filesystem, different mnt_id via statx).
    let root_job = tmp.0.join("s-1-a-1.d");
    fs::create_dir_all(&root_job).unwrap();
    let status = std::process::Command::new("unshare")
        .args([
            "-r",
            "-m",
            "sh",
            "-c",
            r#"set -eu; mount --bind "$1" "$2"; RVISOR_TEST_2552_REMOVE_TARGET="$2" "$3" --exact worker::tests::exit_outbox_and_cleanup::remove_job_dir_bind_mount_helper_2552 --nocapture"#,
            "sh",
        ])
        .arg(&backing)
        .arg(&root_job)
        .arg(&exe)
        .status()
        .expect("run unshare root bind mount test");
    assert!(
        status.success(),
        "root bind mount helper failed: {status:?}"
    );
    assert_eq!(
        fs::read(backing.join("precious.txt")).unwrap(),
        b"never-delete",
        "remove_job_dir emptied a bind mount placed on job_dir itself"
    );

    // 2. Bind mount INSIDE job_dir/mnt: sibling removed, bind-mounted backing untouched.
    let nested_job = tmp.0.join("s-1-b-1.d");
    let nested_mnt = nested_job.join("mnt");
    fs::create_dir_all(&nested_mnt).unwrap();
    fs::write(nested_job.join("sibling.txt"), b"remove-me").unwrap();
    let status2 = std::process::Command::new("unshare")
        .args([
            "-r",
            "-m",
            "sh",
            "-c",
            r#"set -eu; mount --bind "$1" "$2"; RVISOR_TEST_2552_REMOVE_TARGET="$3" "$4" --exact worker::tests::exit_outbox_and_cleanup::remove_job_dir_bind_mount_helper_2552 --nocapture"#,
            "sh",
        ])
        .arg(&backing)
        .arg(&nested_mnt)
        .arg(&nested_job)
        .arg(&exe)
        .status()
        .expect("run unshare nested bind mount test");
    assert!(
        status2.success(),
        "nested bind mount helper failed: {status2:?}"
    );
    assert!(
        !nested_job.join("sibling.txt").exists(),
        "sibling outside bind mount should be removed"
    );
    assert_eq!(
        fs::read(backing.join("precious.txt")).unwrap(),
        b"never-delete",
        "remove_job_dir emptied a bind mount nested inside job_dir"
    );
}
