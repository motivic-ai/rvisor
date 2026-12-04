use super::*;

#[test]
fn session_close_retires_ephemeral_entry_for_prepared_write() {
    // Part of #2184:
    // (a) Request-path CloseSession retires the session's ephemeral entries so a writer holding
    //     an Arc<ObjectEntry> before close is refused NotFound and appends nothing after CLOSE.
    // (b) WAL replay of WAL_CMD_SESSION_CLOSE (remove_session_objects without request-path close)
    //     also retires the ephemeral entry atomically via retire_deleted().
    // (c) A refused CloseSession (NotLeader before append) leaves the session & object retryable.
    // (d) A timed-out CloseSession marks affected entries DeleteUnconfirmed (blocking a held
    //     writer with Timeout and appending nothing) while keeping CloseSession retryable.
    let (log, server, mut c, _) = setup(ObjectKind::Dict);

    // (a) Request-path close_session.
    let (sid_a, _) = c.open_session(60_000, "close-req").unwrap();
    let oid_a = c
        .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Dict, "test", sid_a))
        .unwrap()
        .object_id;
    let put_a = prepared_dict_put(&server, oid_a);
    wait_for(&log.entered);
    assert_eq!(c.close_session(sid_a).unwrap(), 1);
    let end_a = log.last_index();
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(put_a), Err(DataError::NotFound(_))));
    assert_eq!(
        log.last_index(),
        end_a,
        "no write may be appended after request-path SESSION_CLOSE"
    );

    // (b) Replay-path WAL_CMD_SESSION_CLOSE (snapshot=false so settle_catalog does not resync).
    log.entered.store(false, Ordering::Release);
    log.release.store(false, Ordering::Release);
    let (sid_b, _) = c.open_session(60_000, "close-replay").unwrap();
    let oid_b = c
        .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Dict, "test", sid_b))
        .unwrap()
        .object_id;
    let put_b = prepared_dict_put(&server, oid_b);
    wait_for(&log.entered);
    let mut close_wal = BinWriter::with_capacity(16);
    close_wal.write_u8(23); // WAL_CMD_SESSION_CLOSE
    close_wal.write_u64(sid_b);
    let close_idx_b = log.append(close_wal.as_slice()).unwrap();
    assert_eq!(recover(&server), close_idx_b);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(put_b), Err(DataError::NotFound(_))));
    assert_eq!(
        log.last_index(),
        close_idx_b,
        "no write may be appended after replayed SESSION_CLOSE"
    );

    // (c) Refused CloseSession (NotLeader before append) leaves session & object live/retryable.
    let (sid_c, _) = c.open_session(60_000, "close-refused").unwrap();
    let oid_c = c
        .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Dict, "test", sid_c))
        .unwrap()
        .object_id;
    log.fail_serial.store(true, Ordering::Release);
    assert!(matches!(
        c.close_session(sid_c),
        Err(DataError::NotLeader { .. })
    ));
    // Object is still writable and session is still closeable.
    c.dict_put(oid_c, &[("k", "v")], true).unwrap();
    assert_eq!(c.close_session(sid_c).unwrap(), 1);

    // (d) Timed-out CloseSession marks entries DeleteUnconfirmed, blocking a held writer while
    //     allowing CloseSession to be retried cleanly.
    log.entered.store(false, Ordering::Release);
    log.release.store(false, Ordering::Release);
    let (sid_d, _) = c.open_session(60_000, "close-timeout").unwrap();
    let oid_d = c
        .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Dict, "test", sid_d))
        .unwrap()
        .object_id;
    let put_d = prepared_dict_put(&server, oid_d);
    wait_for(&log.entered);
    log.timeout_serial.store(true, Ordering::Release);
    assert!(matches!(c.close_session(sid_d), Err(DataError::Timeout(_))));
    let end_d = log.last_index();
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(put_d), Err(DataError::Timeout(_))));
    assert_eq!(
        log.last_index(),
        end_d,
        "no write may be appended after timed-out SESSION_CLOSE"
    );
    // Because `timeout_serial` appended WAL_CMD_SESSION_CLOSE before timing out, retrying
    // CloseSession resyncs from the log (applying the committed close and unlinking oid_d) and
    // returns 0 idempotently without appending a duplicate record.
    assert_eq!(c.close_session(sid_d).unwrap(), 0);
    assert_eq!(log.last_index(), end_d);
    assert!(matches!(
        c.dict_put(oid_d, &[("k", "v")], true),
        Err(DataError::NotFound(_))
    ));
}

#[test]
fn session_expiry_and_supersession_retire_ephemeral_entries() {
    // Part of #2184: both session expiry (tick_reaper) and fenced-session supersession
    // (request path and WAL replay path) retire unlinked ephemeral entries so a held
    // Arc<ObjectEntry> cannot write through them.
    let (log, server, mut c, _) = setup(ObjectKind::Dict);

    // (a) Session expiry via tick_reaper.
    let (sid_exp, _) = c.open_session(5_000, "expiring").unwrap();
    let oid_exp = c
        .create_or_open(&CreateOrOpenReq::ephemeral(
            ObjectKind::Dict,
            "test",
            sid_exp,
        ))
        .unwrap()
        .object_id;
    let put_exp = prepared_dict_put(&server, oid_exp);
    wait_for(&log.entered);
    log.clock_ms.fetch_add(10_000, Ordering::AcqRel);
    server.service().tick_reaper();
    let end_exp = log.last_index();
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(put_exp), Err(DataError::NotFound(_))));
    assert_eq!(
        log.last_index(),
        end_exp,
        "no write may be appended after session expiry"
    );

    // (b) Request-path fenced-session supersession.
    log.entered.store(false, Ordering::Release);
    log.release.store(false, Ordering::Release);
    let job_a = JobId::new(1, 41);
    let (sid_f1, _) = c.session_open_fenced(60_000, job_a, 1, 1).unwrap();
    let oid_f1 = c
        .create_or_open(&CreateOrOpenReq::ephemeral(
            ObjectKind::Dict,
            "test",
            sid_f1,
        ))
        .unwrap()
        .object_id;
    let put_f1 = prepared_dict_put(&server, oid_f1);
    wait_for(&log.entered);
    let (_sid_f2, _) = c.session_open_fenced(60_000, job_a, 1, 2).unwrap();
    let end_f1 = log.last_index();
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(put_f1), Err(DataError::NotFound(_))));
    assert_eq!(
        log.last_index(),
        end_f1,
        "no write may be appended after fenced-session supersession"
    );

    // (c) Replay-path fenced-session supersession (apply_session_open_fenced on WAL replay).
    log.entered.store(false, Ordering::Release);
    log.release.store(false, Ordering::Release);
    let job_b = JobId::new(1, 42);
    let (sid_r1, _) = c.session_open_fenced(60_000, job_b, 1, 1).unwrap();
    let oid_r1 = c
        .create_or_open(&CreateOrOpenReq::ephemeral(
            ObjectKind::Dict,
            "test",
            sid_r1,
        ))
        .unwrap()
        .object_id;
    let put_r1 = prepared_dict_put(&server, oid_r1);
    wait_for(&log.entered);
    let mut open_fenced_wal = BinWriter::with_capacity(64);
    open_fenced_wal.write_u8(24); // WAL_CMD_SESSION_OPEN_FENCED
    open_fenced_wal.write_u64(sid_r1 + 100);
    open_fenced_wal.write_u64(60_000);
    open_fenced_wal.write_u64(100_000);
    open_fenced_wal.write_u16(job_b.shard);
    open_fenced_wal.write_u64(job_b.sequence);
    open_fenced_wal.write_u64(1); // incarnation
    open_fenced_wal.write_u64(2); // epoch
    open_fenced_wal.write_u64(11_000);
    let superseded_idx = log.append(open_fenced_wal.as_slice()).unwrap();
    assert_eq!(recover(&server), superseded_idx);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(put_r1), Err(DataError::NotFound(_))));
    assert_eq!(
        log.last_index(),
        superseded_idx,
        "no write may be appended after replayed fenced-session supersession"
    );
}

#[test]
fn session_bound_create_racing_close_cannot_resurrect_object() {
    // Part of #2184:
    // (a) Request-side: session-bound CREATE paused right before its WAL_CMD_CREATE_OBJECT append
    //     is serialized with CloseSession so CLOSE commits after CREATE and removes the object
    //     both live and after forced snapshot recovery.
    // (b) Replay-side: WAL_CMD_CREATE_OBJECT for an already-closed session is rejected during
    //     replicated WAL replay and never resurrects the object on forced recovery.
    let (log, server, mut c, _) = setup_catalog(ObjectKind::Counter, true);

    // (a) Request-side race: pause CREATE at append_for_term while CloseSession arrives.
    let (sid_a, _) = c.open_session(60_000, "create-race").unwrap();
    log.hold_serial.store(true, Ordering::Release);
    let mut creator = client(&server);
    let create = thread::spawn(move || {
        creator.create_or_open(&CreateOrOpenReq::ephemeral(
            ObjectKind::Counter,
            "test",
            sid_a,
        ))
    });
    wait_for(&log.entered);

    let mut closer = client(&server);
    let close = thread::spawn(move || closer.close_session(sid_a));
    // CloseSession must wait for the in-flight session-bound CREATE rather than closing out from
    // under it and leaving a stray CREATE behind CLOSE.
    thread::sleep(Duration::from_millis(50));
    assert!(
        !close.is_finished(),
        "CloseSession must serialize behind an in-flight session-bound CREATE"
    );

    log.release.store(true, Ordering::Release);
    let oid_a = join(create).unwrap().object_id;
    assert_eq!(join(close).unwrap(), 1);
    assert!(matches!(
        c.counter_get(oid_a, false),
        Err(DataError::NotFound(_))
    ));
    // Forced snapshot/log recovery must NOT resurrect oid_a.
    recover(&server);
    assert!(matches!(
        c.counter_get(oid_a, false),
        Err(DataError::NotFound(_))
    ));

    // (b) Replay-side: WAL_CMD_CREATE_OBJECT after WAL_CMD_SESSION_CLOSE is rejected.
    log.allow_rejected_apply.store(true, Ordering::Release);
    let (sid_b, _) = c.open_session(60_000, "create-replay-orphan").unwrap();
    assert_eq!(c.close_session(sid_b).unwrap(), 0);
    let orphan_oid = 9_999u64;
    let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "test", sid_b);
    req.durable_default = true;
    req.home_region = DataServiceConfig::default().region_name;
    let mut create_wal = BinWriter::with_capacity(128);
    create_wal.write_u8(1); // WAL_CMD_CREATE_OBJECT
    create_wal.write_u64(orphan_oid);
    req.encode(&mut create_wal);
    create_wal.write_u128(0);
    create_wal.write_u128(0);
    log.append(create_wal.as_slice()).unwrap();

    recover(&server);
    assert!(
        matches!(
            c.counter_get(orphan_oid, false),
            Err(DataError::NotFound(_))
        ),
        "replayed WAL_CMD_CREATE_OBJECT for a closed session must not resurrect the object"
    );
}

#[test]
fn session_bound_lock_acquire_racing_close_cannot_grant_orphaned_lock() {
    // Part of #2184:
    // (a) Request-side: session-bound LockAcquire paused right before WAL_CMD_LOCK_GRANT append
    //     is serialized with CloseSession so CLOSE runs after GRANT and releases the lock both
    //     live and after forced snapshot recovery.
    // (b) Replay-side: WAL_CMD_LOCK_GRANT for an already-closed session is rejected during
    //     replicated WAL replay and never leaves an orphaned lock held live or after recovery.
    let (log, server, mut c, lock_oid) = setup_catalog(ObjectKind::Lock, true);

    // (a) Request-side race: pause LockAcquire at append_for_term while CloseSession arrives.
    let (sid_a, _) = c.open_session(60_000, "lock-race").unwrap();
    let holder_a = format!("session:{sid_a}:worker");
    log.hold_serial.store(true, Ordering::Release);
    let mut acquirer = client(&server);
    let holder_a_clone = holder_a.clone();
    let acquire = thread::spawn(move || {
        acquirer.lock_acquire(lock_oid, &holder_a_clone, LockMode::Exclusive, 60_000, 0)
    });
    wait_for(&log.entered);

    let mut closer = client(&server);
    let close = thread::spawn(move || closer.close_session(sid_a));
    thread::sleep(Duration::from_millis(50));
    assert!(
        !close.is_finished(),
        "CloseSession must serialize behind an in-flight session-bound LockAcquire"
    );

    log.release.store(true, Ordering::Release);
    let granted = join(acquire).unwrap();
    join(close).unwrap();
    assert!(
        c.lock_check(lock_oid, &holder_a, granted.fencing_token)
            .is_err(),
        "lock must be released live after serialized CloseSession"
    );
    recover(&server);
    assert!(
        c.lock_check(lock_oid, &holder_a, granted.fencing_token)
            .is_err(),
        "lock must remain released after forced snapshot recovery"
    );

    // (b) Replay-side: WAL_CMD_LOCK_GRANT after WAL_CMD_SESSION_CLOSE is rejected.
    log.allow_rejected_apply.store(true, Ordering::Release);
    let (sid_b, _) = c.open_session(60_000, "lock-replay-orphan").unwrap();
    assert_eq!(c.close_session(sid_b).unwrap(), 0);
    let holder_b = format!("session:{sid_b}:orphan");
    let mut grant_wal = BinWriter::with_capacity(64 + holder_b.len());
    grant_wal.write_u8(14); // WAL_CMD_LOCK_GRANT
    grant_wal.write_u64(lock_oid);
    grant_wal.write_str(&holder_b);
    grant_wal.write_u8(LockMode::Exclusive as u8);
    grant_wal.write_u64(60_000);
    grant_wal.write_u64(1_000);
    log.append(grant_wal.as_slice()).unwrap();

    recover(&server);
    // Expected next token if the orphaned grant had applied would be granted.fencing_token + 1.
    assert!(
        c.lock_check(lock_oid, &holder_b, granted.fencing_token + 1)
            .is_err(),
        "replayed WAL_CMD_LOCK_GRANT for a closed session must be rejected"
    );
    // Another holder can acquire the lock immediately with no contention.
    let fresh = c
        .lock_acquire(lock_oid, "fresh-holder", LockMode::Exclusive, 60_000, 0)
        .unwrap();
    assert!(
        c.lock_check(lock_oid, "fresh-holder", fresh.fencing_token)
            .is_ok()
    );
}

fn run_zero_wait_actor_refusal_schedule(with_sweep: bool) -> Result<(), DataError> {
    let (log, server, mut client, q) = setup_server(ObjectKind::Queue, false, false);
    if with_sweep {
        client
            .queue_put_batch_with_max_wait(q, &["ttl"], 10, true)
            .unwrap();
    }
    log.hold_receipt_unresolved.store(true, Ordering::Release);
    *log.next_action.lock().unwrap() = Action::HoldCommit;
    assert!(matches!(
        client.queue_put_batch(q, &["held"], true),
        Err(DataError::Timeout(_))
    ));
    let before = log.last_index();
    if with_sweep {
        log.clock_ms.store(20, Ordering::Release);
    }
    log.refuse_actor_read.store(true, Ordering::Release);
    let svc = server.service().clone();
    let answer = join(
        thread::Builder::new()
            .name("swept-zero-wait-actor".into())
            .spawn(move || {
                let mut req = BinWriter::new();
                req.write_u64(q);
                req.write_str("r");
                req.write_u32(1);
                req.write_u32(0);
                req.write_u64(60_000);
                req.write_u8(1);
                svc.dispatch_frame(
                    Opcode::QueueGet,
                    0,
                    1,
                    req.into_vec(),
                    &mut BinWriter::new(),
                )
                .0
            })
            .unwrap(),
    );
    log.clock_ms.store(0, Ordering::Release);
    let mut stats = BinWriter::new();
    server
        .service()
        .dispatch_frame(
            Opcode::QueueStats,
            FLAG_STALE_OK,
            2,
            q.to_le_bytes().to_vec(),
            &mut stats,
        )
        .0
        .unwrap();
    let bytes = stats.as_slice();
    let expired = u64::from_le_bytes(bytes[bytes.len() - 8..].try_into().unwrap());
    assert_eq!(expired, u64::from(with_sweep));
    assert_eq!(log.last_index(), before);
    answer
}

fn run_deadline_get_after_predecessor_schedule(
    with_sweep: bool,
    delete: bool,
) -> Result<(), DataError> {
    let (log, server, mut client, id) = setup_server(ObjectKind::Queue, false, false);
    if with_sweep {
        client
            .queue_put_batch_with_max_wait(id, &["expires"], 10, true)
            .unwrap();
    }
    *log.next_action.lock().unwrap() = Action::HoldReceipt;
    let put = thread::spawn(move || client.queue_put_batch(id, &["later"], true));
    wait_for(&log.entered);
    if with_sweep {
        log.clock_ms.store(20, Ordering::Release);
    }
    let svc = server.service().clone();
    let get = thread::Builder::new()
        .name("deadline-predecessor-wait".into())
        .spawn(move || {
            let mut req = BinWriter::new();
            req.write_u64(id);
            req.write_str("r");
            req.write_u32(1);
            req.write_u32(20);
            req.write_u64(60_000);
            req.write_u8(1);
            svc.dispatch_frame(
                Opcode::QueueGet,
                rvisor_infra_data::FLAG_DURABLE,
                95,
                req.into_vec(),
                &mut BinWriter::new(),
            )
            .0
        })
        .unwrap();
    wait_for(&log.second_entered);
    log.clock_ms.store(0, Ordering::Release);
    let mut stats = BinWriter::new();
    server
        .service()
        .dispatch_frame(
            Opcode::QueueStats,
            FLAG_STALE_OK,
            2,
            id.to_le_bytes().to_vec(),
            &mut stats,
        )
        .0
        .unwrap();
    let bytes = stats.as_slice();
    assert_eq!(u64::from_le_bytes(bytes[..8].try_into().unwrap()), 0);
    assert_eq!(
        u64::from_le_bytes(bytes[bytes.len() - 8..].try_into().unwrap()),
        u64::from(with_sweep)
    );
    let before = log.last_index();
    if delete {
        let svc = server.service().clone();
        let del = thread::Builder::new()
            .name("swept-get-delete".into())
            .spawn(move || {
                let mut out = BinWriter::new();
                svc.dispatch_frame(
                    Opcode::DeleteObject,
                    0,
                    2,
                    id.to_le_bytes().to_vec(),
                    &mut out,
                )
                .0
                .unwrap();
                assert_eq!(out.as_slice(), [1]);
            })
            .unwrap();
        wait_for(&log.dependent_entered);
        let gates = server.service().durable_timing().gate_waits;
        log.release.store(true, Ordering::Release);
        wait_for(&log.snapshot_taken);
        let until = Instant::now() + Duration::from_secs(5);
        while server.service().durable_timing().gate_waits == gates {
            assert!(Instant::now() < until);
            thread::yield_now();
        }
        log.release_snapshot.store(true, Ordering::Release);
        join(del);
    } else {
        *log.next_action.lock().unwrap() = Action::RefuseAndHoldReceipt;
        log.release.store(true, Ordering::Release);
    }
    join(put).unwrap();
    let answer = join(get);
    let added = log.last_index() - before;
    assert_eq!(added, u64::from(delete));
    if !delete {
        assert_eq!(log.leader_term().0, 1);
    }
    answer
}

#[test]
fn swept_zero_wait_get_reports_timeout_when_actor_read_refused() {
    let answer = run_zero_wait_actor_refusal_schedule(true);
    assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
}

#[test]
fn swept_deadline_get_reports_timeout_when_deleted_before_reselect() {
    let answer = run_deadline_get_after_predecessor_schedule(true, true);
    assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
}

#[test]
fn swept_deadline_get_reports_timeout_when_reselect_ack_refused() {
    let answer = run_deadline_get_after_predecessor_schedule(true, false);
    assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
}

#[test]
fn uneventful_get_preserves_refusal_when_no_message_was_swept() {
    let zero_wait = run_zero_wait_actor_refusal_schedule(false);
    assert!(
        matches!(zero_wait, Err(DataError::NotLeader { .. })),
        "zero-wait uneventful get should preserve NotLeader: {zero_wait:?}"
    );
    let deleted = run_deadline_get_after_predecessor_schedule(false, true);
    assert!(
        matches!(deleted, Err(DataError::NotFound(_))),
        "deadline uneventful get on deleted queue should preserve NotFound: {deleted:?}"
    );
    let ack_refused = run_deadline_get_after_predecessor_schedule(false, false);
    assert!(
        matches!(ack_refused, Err(DataError::NotLeader { .. })),
        "deadline uneventful get with refused ack should preserve NotLeader: {ack_refused:?}"
    );
}
