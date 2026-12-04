use super::*;

#[test]
fn refused_get_preserves_fifo() {
    let (log, server, mut first, q) = setup(ObjectKind::Queue);
    first
        .queue_put_batch(q, &["first", "second"], true)
        .unwrap();
    let mut later = client(&server);
    *log.next_action.lock().unwrap() = Action::RefuseAndHoldReceipt;
    let a = thread::spawn(move || first.queue_get(q, "a", 1, 0, 60000, true));
    wait_for(&log.entered);
    let b = thread::spawn(move || later.queue_get(q, "b", 1, 0, 60000, true));
    wait_for(&log.subsequent_submit);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(a), Err(DataError::NotLeader { .. })));
    let second = join(b);
    assert!(
        matches!(second, Err(DataError::NotLeader { .. })),
        "dependent get: {second:?}"
    );
    let mut c = client(&server);
    let item = c.queue_get(q, "c", 1, 0, 60000, true).unwrap().remove(0);
    let next = c.queue_get(q, "c", 1, 0, 60000, true).unwrap().remove(0);
    server.shutdown();
    assert_eq!(
        (item.seq, next.seq),
        (0, 1),
        "FIFO after a definite refusal"
    );
}

#[test]
fn a_refusal_stops_at_the_writes_in_flight() {
    let (log, server, mut first, q) = setup(ObjectKind::Queue);
    first
        .queue_put_batch(q, &["first", "second"], true)
        .unwrap();
    let mut second = client(&server);
    let mut third = client(&server);
    log.hold_dependent.store(true, Ordering::Release);
    *log.next_action.lock().unwrap() = Action::RefuseAndHoldReceipt;
    let a = thread::spawn(move || first.queue_get(q, "a", 1, 0, 60000, true));
    wait_for(&log.entered);
    let b = thread::spawn(move || second.queue_get(q, "b", 1, 0, 60000, true));
    wait_for(&log.dependent_entered);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(a), Err(DataError::NotLeader { .. })));
    // The dependent get is still in the queue when this one arrives.
    let c = thread::spawn(move || third.queue_get(q, "c", 1, 0, 60000, true));
    thread::sleep(Duration::from_millis(200));
    log.release_dependent.store(true, Ordering::Release);
    assert!(matches!(join(b), Err(DataError::NotLeader { .. })));
    let item = join(c).expect("a get that arrived after the refusal");
    server.shutdown();
    assert_eq!(item[0].seq, 0, "FIFO after the refused gets drained");
}

#[test]
fn takeover_applies_committed_add_once() {
    let (log, server, mut writer, oid) = setup(ObjectKind::Counter);
    let mut reader = client(&server);
    *log.next_action.lock().unwrap() = Action::HoldReceipt;
    let a = thread::spawn(move || writer.counter_add(oid, 1, true));
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    // A stale-allowed read on a leader still synchronizes its term.
    let timer = release_soon(&log);
    assert_eq!(reader.counter_get(oid, true).unwrap(), 1);
    join(timer);
    let reply = join(a).unwrap();
    let value = reader.counter_get(oid, false).unwrap();
    server.shutdown();
    assert_eq!((reply, value), (1, 1), "one committed add across takeover");
}

#[test]
fn scan_counts_committed_put() {
    let (log, server, mut writer, q) = setup(ObjectKind::Queue);
    let mut reader = client(&server);
    let before = log.last_index();
    *log.next_action.lock().unwrap() = Action::HoldReceipt;
    let a = thread::spawn(move || writer.queue_put_batch(q, &["first"], true));
    wait_for(&log.entered);
    assert_eq!(log.replay_from(before + 1).unwrap().len(), 1);
    let timer = release_soon(&log);
    let count = reader
        .object_scan("test", None, "", None, 10)
        .unwrap()
        .entries[0]
        .count;
    join(timer);
    join(a).unwrap();
    server.shutdown();
    assert_eq!(count, 1, "count after a ReadIndex covering the put");
}

#[test]
fn read_sees_commit_before_submit_returns() {
    let (log, server, mut writer, oid) = setup(ObjectKind::Counter);
    let mut reader = client(&server);
    let before = log.last_index();
    *log.next_action.lock().unwrap() = Action::HoldAfterCommit;
    let a = thread::spawn(move || writer.counter_add(oid, 1, true));
    wait_for(&log.entered);
    assert_eq!(log.replay_from(before + 1).unwrap().len(), 1);
    let timer = release_soon(&log);
    let value = reader.counter_get(oid, false).unwrap();
    join(timer);
    join(a).unwrap();
    server.shutdown();
    assert_eq!(
        value, 1,
        "leader read after commit but before submit returned"
    );
}

#[test]
fn delayed_follower_read_preserves_leader_catalog() {
    let log = Arc::new(ScheduledLog::default());
    log.term.store(1, Ordering::Release);
    log.snapshot.store(true, Ordering::Release);
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            log.clone(),
            Arc::new(MemoryStore::new()),
            Arc::new(ManualClock::new(1000)),
        )
        .unwrap(),
    );
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "test", "c"))
        .unwrap()
        .object_id;
    fn get(svc: &DataService, oid: u64, flags: u16) -> i64 {
        let mut out = BinWriter::new();
        svc.dispatch_frame(
            Opcode::CounterGet,
            flags,
            1,
            oid.to_le_bytes().to_vec(),
            &mut out,
        )
        .0
        .unwrap();
        BinReader::new(out.as_slice()).read_i64().unwrap()
    }
    log.term.store(2, Ordering::Release);
    let replica = svc.clone();
    let follower = thread::Builder::new()
        .name("delayed-follower".into())
        .spawn(move || get(&replica, oid, FLAG_STALE_OK))
        .unwrap();
    wait_for(&log.follower_path);
    log.term.store(3, Ordering::Release);
    assert_eq!(get(&svc, oid, 0), 0);
    *log.next_action.lock().unwrap() = Action::HoldBeforeAppend;
    let replica = svc.clone();
    let writer = thread::spawn(move || {
        let mut payload = BinWriter::new();
        payload.write_u64(oid);
        payload.write_i64(1);
        let mut out = BinWriter::new();
        replica
            .dispatch_frame(Opcode::CounterAdd, 0, 2, payload.into_vec(), &mut out)
            .0
            .unwrap();
        BinReader::new(out.as_slice()).read_i64().unwrap()
    });
    wait_for(&log.entered);
    log.resume_follower.store(true, Ordering::Release);
    let timer = release_soon(&log);
    assert_eq!(join(follower), 0);
    assert_eq!(get(&svc, oid, FLAG_STALE_OK), 0);
    log.release.store(true, Ordering::Release);
    let ack = join(writer);
    join(timer);
    let seen = get(&svc, oid, 0);
    assert_eq!(
        (ack, seen),
        (1, 1),
        "later linearizable read on the same term-3 leader"
    );
}

#[test]
fn refused_ack_preserves_entire_dependent_batch() {
    let (log, server, mut first, q) = setup(ObjectKind::Queue);
    first
        .queue_put_batch(q, &["first", "second"], true)
        .unwrap();
    let items = first.queue_get(q, "consumer", 2, 0, 60000, false).unwrap();
    let ids = [items[0].delivery_id, items[1].delivery_id];
    let mut later = client(&server);
    *log.next_action.lock().unwrap() = Action::RefuseAndHoldReceipt;
    let a = thread::spawn(move || first.queue_ack(q, &ids[..1], true));
    wait_for(&log.entered);
    let b = thread::spawn(move || later.queue_ack(q, &ids, true));
    wait_for(&log.subsequent_submit);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(a), Err(DataError::NotLeader { .. })));
    let second = join(b);
    assert!(
        matches!(second, Err(DataError::NotLeader { .. })),
        "dependent ack: {second:?}"
    );
    assert_eq!(client(&server).queue_ack(q, &ids, true).unwrap(), 2);
    server.shutdown();
}

#[test]
fn prepared_queue_put_cannot_enter_a_new_term() {
    let (log, server, mut writer, q) = setup(ObjectKind::Queue);
    let before = log.last_index();
    *log.next_action.lock().unwrap() = Action::HoldBeforeAppend;
    let put = thread::spawn(move || writer.queue_put_batch(q, &["old"], true));
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(put), Err(DataError::NotLeader { .. })));
    assert_eq!(log.last_index(), before);
    client(&server).queue_put_batch(q, &["new"], true).unwrap();
}

#[test]
fn counter_delta_follows_pending_add() {
    let (log, server, mut writer, oid) = setup(ObjectKind::Counter);
    *log.next_action.lock().unwrap() = Action::HoldReceipt;
    let add = thread::spawn(move || writer.counter_add(oid, 1, true));
    wait_for(&log.entered);
    let before = log.last_index();
    let slots = [rvisor_infra_data::CounterDeltaSlot {
        region_id: 2,
        pos: 7,
        neg: 0,
    }];
    // While the preceding add is still pending, logged SyncCounterDelta refuses immediately
    // with TxConflict instead of blocking; once the add settles, retry merges after it.
    assert!(matches!(
        client(&server).sync_counter_delta("test", "obj", 2, &slots),
        Err(DataError::TxConflict(_))
    ));
    assert_eq!(log.last_index(), before);
    log.release.store(true, Ordering::Release);
    assert_eq!(join(add).unwrap(), 1);
    let merged = client(&server)
        .sync_counter_delta("test", "obj", 2, &slots)
        .unwrap();
    assert_eq!(merged, 8);
    assert_eq!(log.last_index(), before + 1);
}

#[test]
fn dict_delta_follows_pending_put() {
    let (log, server, mut writer, oid) = setup(ObjectKind::Dict);
    *log.next_action.lock().unwrap() = Action::HoldReceipt;
    let put = thread::spawn(move || writer.dict_put(oid, &[("key", "local")], true));
    wait_for(&log.entered);
    let deltas = [rvisor_infra_data::DictDeltaEntry {
        key: b"key".to_vec(),
        deleted: false,
        hlc_ms: 1,
        logical: 0,
        region_id: 2,
        value: b"remote".to_vec(),
    }];
    // While the preceding put is still pending, logged SyncDictDelta refuses immediately with
    // TxConflict; once the put settles, retry sees it and the older remote version loses.
    assert!(matches!(
        client(&server).sync_dict_delta("test", "obj", 2, &deltas),
        Err(DataError::TxConflict(_))
    ));
    log.release.store(true, Ordering::Release);
    join(put).unwrap();
    let merged = client(&server)
        .sync_dict_delta("test", "obj", 2, &deltas)
        .unwrap();
    assert_eq!(merged, 0);
}

#[test]
fn takeover_sees_index_when_apply_slot_disappears() {
    let (log, server, mut writer, oid) = setup(ObjectKind::Counter);
    *log.next_action.lock().unwrap() = Action::HoldIndexUpdate;
    let add = thread::spawn(move || writer.counter_add(oid, 1, true));
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    let timer = release_soon(&log);
    let value = client(&server).counter_get(oid, true).unwrap();
    assert_eq!(join(add).unwrap(), 1);
    join(timer);
    assert_eq!(
        value, 1,
        "takeover replayed a record already owned by a waiter"
    );
}

#[test]
fn deleted_entry_refuses_a_prepared_write() {
    let (log, server, mut c, oid) = setup(ObjectKind::Dict);
    let put = prepared_dict_put(&server, oid);
    wait_for(&log.entered);
    assert!(c.delete_object(oid).unwrap());
    let end = log.last_index();
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(put), Err(DataError::NotFound(_))));
    assert_eq!(log.last_index(), end);
}

#[test]
fn same_term_resync_refuses_a_prepared_write() {
    let (log, server, _, oid) = setup_catalog(ObjectKind::Dict, true);
    let put = prepared_dict_put(&server, oid);
    wait_for(&log.entered);
    let end = recover(&server);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(put),Err(DataError::NotLeader{msg,..}) if msg.contains("resync")));
    assert_eq!(log.last_index(), end);
}

#[test]
fn recovering_catalog_fences_creation_after_its_walk() {
    let (log, server, _, _) = setup_catalog(ObjectKind::Dict, true);
    let svc = server.service().clone();
    let create = thread::Builder::new()
        .name("prepared-create".into())
        .spawn(move || {
            svc.create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Dict, "test", "new"))
        })
        .unwrap();
    wait_for(&log.entered);
    log.hold_snapshot.store(true, Ordering::Release);
    let svc = server.service().clone();
    let recovery = thread::spawn(move || svc.recover_leadership());
    wait_for(&log.snapshot_taken);
    log.release.store(true, Ordering::Release);
    let timer_log = log.clone();
    let timer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        timer_log.release_snapshot.store(true, Ordering::Release);
    });
    assert!(matches!(join(create), Err(DataError::NotLeader { .. })));
    join(timer);
    join(recovery).unwrap();
}

#[test]
fn serial_set_cannot_enter_a_new_term() {
    let (log, server, mut writer, oid) = setup(ObjectKind::Counter);
    log.hold_serial.store(true, Ordering::Release);
    let before = log.last_index();
    let set = thread::spawn(move || writer.counter_set(oid, 7, true));
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(set), Err(DataError::NotLeader { .. })));
    assert_eq!(log.last_index(), before);
    assert_eq!(client(&server).counter_get(oid, false).unwrap(), 0);
}

#[test]
fn forced_snapshot_includes_pending_same_term_commit() {
    let (log, server, mut writer, oid) = setup_catalog(ObjectKind::Counter, true);
    let before = log.last_index();
    *log.next_action.lock().unwrap() = Action::HoldCommit;
    let add = thread::spawn(move || writer.counter_add(oid, 1, true));
    wait_for(&log.entered);
    assert_eq!(log.last_index(), before);
    let timer = release_soon(&log);
    let restored = recover(&server);
    assert_eq!(join(add).unwrap(), 1);
    join(timer);
    assert_eq!(client(&server).counter_get(oid, false).unwrap(), 1);
    assert_eq!(restored, before + 1);
}

#[test]
fn parked_write_pre_submit_unwind_releases_the_reservation() {
    let (log, server, mut client, id) = setup(ObjectKind::Counter);
    *log.next_action.lock().unwrap() = Action::PanicBeforeAppend;
    let mut request = BinWriter::new();
    request.write_u64(id);
    request.write_i64(1);
    let mut out = BinWriter::new();
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        server
            .service()
            .dispatch_frame(Opcode::CounterAdd, 0, 1, request.into_vec(), &mut out)
    }));
    assert!(panic.is_err());
    assert_eq!(client.counter_set(id, 7, true).unwrap(), (0, 7));
}

#[test]
fn a_write_without_a_predecessor_is_not_refused_for_another_objects_refusal() {
    let (log, server, mut y, counter_y) = setup(ObjectKind::Counter);
    let mut x = client(&server);
    let counter_x = x
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "test",
            "other",
        ))
        .unwrap()
        .object_id;
    // Y has read the refusal count and is about to submit.
    *log.next_action.lock().unwrap() = Action::HoldBeforeAppend;
    let add_y = thread::spawn(move || y.counter_add(counter_y, 1, true));
    wait_for(&log.entered);
    // X is refused meanwhile.
    let refused_before = log.refusal_generation();
    *log.next_action.lock().unwrap() = Action::RefuseAndHoldReceipt;
    let add_x = thread::spawn(move || x.counter_add(counter_x, 1, true));
    let until = Instant::now() + Duration::from_secs(8);
    while log.refusal_generation() == refused_before {
        assert!(Instant::now() < until, "the refusal never reached the log");
        thread::sleep(Duration::from_millis(1));
    }
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(add_x), Err(DataError::NotLeader { .. })));
    assert_eq!(join(add_y).expect("a write with nothing ahead of it"), 1);
    server.shutdown();
}

#[test]
fn a_tick_admitted_in_one_term_closes_no_session_in_the_next() {
    // No reaper thread: the only tick is the one this test parks.
    let (log, server, mut c, _) = setup_server(ObjectKind::Counter, false, false);
    let (session, _) = c.open_session(10, "s").unwrap();
    log.clock_ms.store(100, Ordering::Release);
    let end = log.last_index();
    let svc = server.service().clone();
    let tick = thread::Builder::new()
        .name("prepared-tick".into())
        .spawn(move || svc.tick_reaper())
        .unwrap();
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    join(tick);
    assert_eq!(
        log.last_index(),
        end,
        "a close was logged in a term the tick did not see"
    );
    // Back before the expiry, so that the heartbeat is refused only if the session is gone.
    log.clock_ms.store(0, Ordering::Release);
    c.heartbeat_session(session, 60_000)
        .expect("the session is still open");
    server.shutdown();
}

#[test]
fn a_failed_create_takes_no_acknowledged_write_with_it() {
    let (log, server, _, _) = setup(ObjectKind::Dict);
    log.hold_serial.store(true, Ordering::Release);
    let mut creator = client(&server);
    let create = thread::spawn(move || {
        creator.create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "test", "new"))
    });
    wait_for(&log.entered);
    // The entry is in the catalog and its CREATE is in flight. A second create-or-open finds
    // it and queues at its gate.
    let mut writer = client(&server);
    let waits = server.service().durable_timing().gate_waits;
    let opening = thread::spawn(move || {
        writer.create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "test", "new"))
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.service().durable_timing().gate_waits == waits
        && !opening.is_finished()
        && Instant::now() < deadline
    {
        thread::yield_now();
    }
    let waiting = server.service().durable_timing().gate_waits > waits && !opening.is_finished();
    log.fail_serial.store(true, Ordering::Release);
    log.release.store(true, Ordering::Release);
    let created = join(create);
    let opened = join(opening);
    assert!(waiting);
    assert!(matches!(created, Err(DataError::NotLeader { .. })));
    assert!(
        matches!(&opened, Err(DataError::NotLeader { msg, .. }) if msg == "the object's creation is not confirmed"),
        "{opened:?}"
    );
    assert_eq!(log.last_index(), 1);
    server.shutdown();
}

#[test]
fn a_get_that_selected_past_a_refused_one_is_refused_though_it_drained_first() {
    let (log, server, mut first, q) = setup(ObjectKind::Queue);
    first
        .queue_put_batch(q, &["first", "second"], true)
        .unwrap();
    *log.next_action.lock().unwrap() = Action::RefuseAndHoldReceipt;
    let a = thread::spawn(move || first.queue_get(q, "a", 1, 0, 60000, true));
    wait_for(&log.entered);
    let svc = server.service().clone();
    let b = thread::Builder::new()
        .name("after-selection".into())
        .spawn(move || {
            let mut req = BinWriter::new();
            req.write_u64(q);
            req.write_str("b");
            req.write_u32(1);
            req.write_u32(0);
            req.write_u64(60000);
            req.write_u8(1);
            svc.dispatch_frame(
                Opcode::QueueGet,
                rvisor_infra_data::FLAG_DURABLE,
                1,
                req.into_vec(),
                &mut BinWriter::new(),
            )
            .0
        })
        .unwrap();
    // B has selected the second message and has no slot yet. The refused get drains.
    wait_for(&log.snapshot_taken);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(a), Err(DataError::NotLeader { .. })));
    log.release_snapshot.store(true, Ordering::Release);
    let second = join(b);
    server.shutdown();
    assert!(
        matches!(second, Err(DataError::NotLeader { .. })),
        "second get: {second:?}"
    );
}

#[test]
fn a_put_prepared_before_a_takeover_does_not_enter_the_new_term() {
    let (log, server, _, oid) = setup(ObjectKind::Dict);
    let pending = prepared_dict_put(&server, oid);
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    let end = recover(&server);
    log.release.store(true, Ordering::Release);
    let result = join(pending);
    server.shutdown();
    assert!(
        matches!(result, Err(DataError::NotLeader { .. })),
        "{result:?}"
    );
    assert_eq!(log.last_index(), end);
}

#[test]
fn a_create_called_without_dispatch_is_pinned_to_its_term() {
    let (log, server, _, _) = setup_catalog(ObjectKind::Dict, true);
    let svc = server.service().clone();
    let end = log.last_index();
    log.hold_serial.store(true, Ordering::Release);
    let create = thread::spawn(move || {
        svc.create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Dict, "test", "term-one"))
    });
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    let result = join(create);
    server.shutdown();
    assert!(
        matches!(result, Err(DataError::NotLeader { .. })),
        "{result:?}"
    );
    assert_eq!(log.last_index(), end);
}

#[test]
fn an_empty_counter_delta_returns_a_value_not_behind_a_committed_add() {
    let (log, server, mut c, oid) = setup_catalog(ObjectKind::Counter, true);
    *log.next_action.lock().unwrap() = Action::HoldReceipt;
    let add = thread::spawn(move || c.counter_add(oid, 1, true));
    wait_for(&log.entered);
    // While the committed add is still pending apply, an empty replicated SyncCounterDelta
    // refuses immediately with TxConflict rather than returning a stale value or blocking.
    assert!(matches!(
        client(&server).sync_counter_delta("test", "obj", 2, &[]),
        Err(DataError::TxConflict(_))
    ));
    log.release.store(true, Ordering::Release);
    join(add).unwrap();
    let value = client(&server)
        .sync_counter_delta("test", "obj", 2, &[])
        .unwrap();
    server.shutdown();
    assert_eq!(value, 1);
}

#[test]
fn an_explicit_sync_on_a_leader_returns_an_index_its_objects_have_reached() {
    let (log, server, mut first, oid) = setup(ObjectKind::Counter);
    let mut second = client(&server);
    *log.next_action.lock().unwrap() = Action::HoldReceipt;
    let a = thread::spawn(move || first.counter_add(oid, 1, true));
    wait_for(&log.entered);
    // The second add's receipt publishes its index while its apply waits behind the first.
    let b = thread::spawn(move || second.counter_add(oid, 1, true));
    let until = Instant::now() + Duration::from_secs(8);
    while !log.subsequent_submit.load(Ordering::Acquire) {
        assert!(Instant::now() < until, "the second add was never submitted");
        thread::sleep(Duration::from_millis(1));
    }
    let timer = release_soon(&log);
    let svc = server.service().clone();
    let index = svc.sync_from_log().unwrap();
    let mut out = BinWriter::new();
    svc.dispatch_frame(
        Opcode::CounterGet,
        FLAG_STALE_OK,
        1,
        oid.to_le_bytes().to_vec(),
        &mut out,
    )
    .0
    .unwrap();
    let value = BinReader::new(out.as_slice()).read_i64().unwrap();
    join(timer);
    join(a).unwrap();
    join(b).unwrap();
    server.shutdown();
    assert_eq!((index, value), (log.last_index(), 2));
}
