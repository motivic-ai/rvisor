use super::*;

#[test]
fn an_explicit_sync_does_not_report_a_write_that_arrived_during_its_walk() {
    let (log, server, mut first, a) = setup(ObjectKind::Counter);
    *log.next_action.lock().unwrap() = Action::HoldReceipt;
    let add_a = thread::spawn(move || first.counter_add(a, 1, true));
    wait_for(&log.entered);
    let svc = server.service().clone();
    let sync = thread::spawn(move || svc.sync_from_log());
    // The walk is asleep on the first counter.
    thread::sleep(Duration::from_millis(200));
    let mut c = client(&server);
    let b = c
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "test",
            "later",
        ))
        .unwrap()
        .object_id;
    *log.next_action.lock().unwrap() = Action::HoldSecondReceipt;
    let mut c1 = client(&server);
    let add_b1 = thread::spawn(move || c1.counter_add(b, 1, true));
    wait_for(&log.second_entered);
    let first_b = log.last_index();
    // The second add to the new counter publishes its index and waits behind the first.
    let add_b2 = thread::spawn(move || c.counter_add(b, 1, true));
    let until = Instant::now() + Duration::from_secs(8);
    while !log.subsequent_submit.load(Ordering::Acquire) {
        assert!(Instant::now() < until, "the second add was never submitted");
        thread::sleep(Duration::from_millis(1));
    }
    thread::sleep(Duration::from_millis(50));
    log.release.store(true, Ordering::Release);
    let index = join(sync).unwrap();
    let mut out = BinWriter::new();
    server
        .service()
        .dispatch_frame(
            Opcode::CounterGet,
            FLAG_STALE_OK,
            1,
            b.to_le_bytes().to_vec(),
            &mut out,
        )
        .0
        .unwrap();
    let value = BinReader::new(out.as_slice()).read_i64().unwrap();
    log.release_second.store(true, Ordering::Release);
    join(add_a).unwrap();
    join(add_b1).unwrap();
    join(add_b2).unwrap();
    server.shutdown();
    assert_eq!(value, 0, "the new counter's adds are still waiting");
    assert!(
        index < first_b,
        "sync reported {index}, at or past an add at {first_b} that no object has applied"
    );
}

#[test]
fn an_open_is_not_handed_the_id_of_a_creation_that_did_not_commit() {
    let (log, server, mut c, oid) = setup_server(ObjectKind::Dict, true, false);
    log.hold_serial.store(true, Ordering::Release);
    let mut first = client(&server);
    let req = CreateOrOpenReq::named(ObjectKind::Dict, "test", "provisional");
    let copy = req.clone();
    let creating = thread::spawn(move || first.create_or_open(&copy));
    wait_for(&log.entered);
    let mut opener = client(&server);
    let waits = server.service().durable_timing().gate_waits;
    let opening = thread::spawn(move || opener.create_or_open(&req));
    let until = Instant::now() + Duration::from_secs(2);
    while server.service().durable_timing().gate_waits == waits && Instant::now() < until {
        thread::sleep(Duration::from_millis(1));
    }
    let reached_gate =
        server.service().durable_timing().gate_waits == waits + 1 && !opening.is_finished();
    log.hold_receipt_unresolved.store(true, Ordering::Release);
    let mut reader = client(&server);
    let reading = thread::spawn(move || reader.open_object("test", "provisional", None));
    let mut lister = client(&server);
    let listing = thread::spawn(move || lister.list_objects("test", None));
    let until = Instant::now() + Duration::from_millis(300);
    while (!reading.is_finished() || !listing.is_finished()) && Instant::now() < until {
        thread::sleep(Duration::from_millis(1));
    }
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    let listed = join(listing);
    let created = join(creating);
    let opened = join(opening);
    let read = join(reading);
    assert!(matches!(created, Err(DataError::NotLeader { .. })));
    assert!(
        matches!(read, Err(DataError::Timeout(ref msg)) if msg == "an object's creation is still being logged"),
        "{read:?}"
    );
    assert!(
        matches!(&listed, Err(DataError::Timeout(msg)) if msg == "an object's creation is still being logged"),
        "{listed:?}"
    );
    assert!(
        c.list_objects("test", None)
            .unwrap()
            .iter()
            .all(|o| o.name != "provisional")
    );
    let replacement = c
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "test",
            "unrelated",
        ))
        .unwrap();
    assert_eq!(replacement.object_id, oid + 1);
    let put = opened
        .as_ref()
        .ok()
        .map(|handle| c.dict_put(handle.object_id, &[("key", "value")], true));
    let len = c.dict_len(replacement.object_id, false).unwrap();
    server.shutdown();
    assert_eq!(len, 0, "put through the provisional handle: {put:?}");
    assert!(
        matches!(opened, Err(DataError::NotLeader { .. })),
        "{opened:?}"
    );
    assert!(
        reached_gate,
        "opener returned before reaching the creation gate"
    );
}

#[test]
fn a_pending_name_does_not_require_another_scan_page() {
    let (log, server, mut c, oid) = setup_server(ObjectKind::Dict, true, false);
    let mut first = client(&server);
    log.hold_serial.store(true, Ordering::Release);
    let creating = thread::spawn(move || {
        first.create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "test", "zz"))
    });
    wait_for(&log.entered);
    log.hold_receipt_unresolved.store(true, Ordering::Release);
    let pending = c.object_scan("test", None, "", None, 1);
    log.release.store(true, Ordering::Release);
    let published = join(creating).unwrap();
    let page = c.object_scan("test", None, "", None, 1).unwrap();
    let last = c
        .object_scan("test", None, "", Some(&page.cursor), 1)
        .unwrap();
    server.shutdown();
    assert!(
        matches!(&pending, Err(DataError::Timeout(msg)) if msg == "an object's creation is still being logged"),
        "{pending:?}"
    );
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].object_id, oid);
    assert_eq!(page.cursor, "obj");
    assert!(!page.done);
    assert_eq!(last.entries.len(), 1);
    assert_eq!(last.entries[0].object_id, published.object_id);
    assert_eq!(last.cursor, "zz");
    assert!(last.done);
}

#[test]
fn a_replicated_log_without_an_actor_round_refuses_the_parked_head_barrier() {
    let (log, _server, mut client, id) = setup_server(ObjectKind::Counter, false, false);
    log.hold_receipt_unresolved.store(true, Ordering::Release);
    *log.next_action.lock().unwrap() = Action::HoldCommit;
    assert!(matches!(
        client.counter_add(id, 1, true),
        Err(DataError::Timeout(_))
    ));
    assert!(log.linearize_barrier().is_ok());
    assert!(matches!(
        client.counter_get(id, false),
        Err(DataError::Timeout(_))
    ));
}

#[test]
fn an_ack_retry_times_out_until_the_prior_removal_releases_its_pin() {
    let (log, _s, mut c, q) = setup_server(ObjectKind::Queue, false, false);
    c.queue_put_batch(q, &["only"], true).unwrap();
    let did = c.queue_get(q, "worker", 1, 0, 60_000, false).unwrap()[0].delivery_id;
    let before = log.last_index();
    log.hold_receipt_unresolved.store(true, Ordering::Release);
    *log.next_action.lock().unwrap() = Action::HoldCommit;
    assert!(matches!(
        c.queue_ack(q, &[did], true),
        Err(DataError::Timeout(_))
    ));
    let first_retry = c.queue_ack(q, &[did], true);
    assert_eq!(log.last_index(), before);
    // The retry's own `Timeout` is not confirmed by a barrier; the actor's next round refuses
    // the parked removal.
    log.refuse_on_barrier.store(true, Ordering::Release);
    log.linearize_barrier().unwrap();
    assert!(log.ack_refused.load(Ordering::Acquire));
    let second_retry = c.queue_ack(q, &[did], true);
    assert!(
        matches!(first_retry, Err(DataError::Timeout(_))),
        "{first_retry:?}"
    );
    assert_eq!(second_retry.unwrap(), 1);
}

#[test]
fn a_stale_tick_cannot_unlink_a_current_term_put() {
    let (log, server, mut c, _) = setup_server(ObjectKind::Dict, true, false);
    let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Dict, "test", 0);
    req.ttl_ms = 10;
    let oid = c.create_or_open(&req).unwrap().object_id;
    let base = log.last_index();
    log.clock_ms.store(100, Ordering::Release);
    let svc = server.service().clone();
    let old = thread::Builder::new()
        .name("old-standalone-tick".into())
        .spawn(move || svc.tick_reaper())
        .unwrap();
    wait_for(&log.snapshot_taken);
    log.term.store(2, Ordering::Release);
    assert_eq!(recover(&server), base);
    let put = prepared_dict_put(&server, oid);
    wait_for(&log.entered);
    log.release_snapshot.store(true, Ordering::Release);
    join(old);
    let after_tick = log.last_index();
    log.release.store(true, Ordering::Release);
    let result = join(put);
    let after_put = log.last_index();
    let live = c.dict_len(oid, false);
    recover(&server);
    let replay = c.dict_len(oid, false);
    server.shutdown();
    result.unwrap();
    assert_eq!((after_tick, after_put), (base, base + 1));
    assert_eq!((live.unwrap(), replay.unwrap()), (1, 1));
}

#[test]
fn a_commit_discarded_during_submission_keeps_its_unknown_status() {
    let (log, server, client, id) = setup_server(ObjectKind::Counter, false, false);
    drop(client);
    let before = log.last_index();
    *log.next_action.lock().unwrap() = Action::HoldAfterCommit;
    let service = server.service().clone();
    let write = thread::Builder::new()
        .name("discard-during-submit".into())
        .spawn(move || {
            let mut req = BinWriter::new();
            req.write_u64(id);
            req.write_i64(1);
            service
                .dispatch_frame(
                    Opcode::CounterAdd,
                    0,
                    1,
                    req.into_vec(),
                    &mut BinWriter::new(),
                )
                .0
        })
        .unwrap();
    wait_for(&log.entered);
    assert_eq!(log.last_index(), before + 1);
    server.shutdown();
    log.release.store(true, Ordering::Release);
    let err = join(write).unwrap_err();
    assert_eq!(err.status_code(), rvisor_infra_data::StatusCode::Timeout);
}

/// The other direction: a refusal the log gave before appending stays that refusal, though the
/// barrier behind the request fails.
#[test]
fn a_definite_enqueue_refusal_is_not_replaced_by_the_barriers_error() {
    let (log, server, mut client, id) = setup_server(ObjectKind::Counter, true, false);
    let before = log.last_index();
    *log.next_action.lock().unwrap() = Action::RefuseBeforeAppend;
    let err = client.counter_add(id, 1, true).unwrap_err();
    log.stop_barrier.store(false, Ordering::Release);
    assert_eq!(
        err.status_code(),
        rvisor_infra_data::StatusCode::InvalidArgument
    );
    assert_eq!(log.last_index(), before);
    assert_eq!(client.counter_get(id, false).unwrap(), 0);
    server.shutdown();
}

#[test]
fn tokenless_enqueue_timeout_preserves_the_unknown_outcome() {
    let (log, server, mut client, id) = setup_server(ObjectKind::Counter, true, false);
    *log.next_action.lock().unwrap() = Action::TimeoutAfterAppend;
    let err = client.counter_add(id, 1, true).unwrap_err();
    log.stop_barrier.store(false, Ordering::Release);
    recover(&server);
    assert_eq!(client.counter_get(id, false).unwrap(), 1);
    assert_eq!(err.status_code(), rvisor_infra_data::StatusCode::Timeout);
}

#[test]
fn a_direct_kind_mismatch_is_confirmed_before_it_is_returned() {
    let (log, server, mut c, oid) = setup_server(ObjectKind::Counter, false, false);
    let svc = server.service().clone();
    let open = thread::Builder::new()
        .name("prepared-read".into())
        .spawn(move || {
            svc.create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Dict, "test", "obj"))
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    while !log.entered.load(Ordering::Acquire) && !open.is_finished() {
        assert!(Instant::now() < deadline, "open did not reach its barrier");
        thread::sleep(Duration::from_millis(1));
    }
    assert!(c.delete_object(oid).unwrap());
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    let answer = join(open);
    assert!(
        matches!(answer, Err(DataError::NotLeader { .. })),
        "{answer:?}"
    );
}

#[test]
fn a_direct_open_after_dispatch_unwinds_requires_its_own_barrier() {
    let (log, server, _, _) = setup_server(ObjectKind::Counter, false, false);
    let svc = server.service().clone();
    log.panic_before_append.store(true, Ordering::Release);
    log.fail_barrier.store(true, Ordering::Release);
    log.release.store(true, Ordering::Release);
    let open = thread::Builder::new()
        .name("prepared-read".into())
        .spawn(move || {
            let mut body = BinWriter::new();
            CreateOrOpenReq::named(ObjectKind::Counter, "test", "new").encode(&mut body);
            let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                svc.dispatch_frame(
                    Opcode::CreateOrOpenObject,
                    0,
                    1,
                    body.into_vec(),
                    &mut BinWriter::new(),
                )
            }))
            .unwrap_err();
            assert_eq!(panic.downcast_ref::<&str>(), Some(&"pre-append panic"));
            svc.create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "test", "obj"))
        })
        .unwrap();
    let answer = join(open);
    assert!(
        matches!(answer, Err(DataError::NotLeader { .. })),
        "{answer:?}"
    );
    assert!(log.entered.load(Ordering::Acquire));
}

#[test]
fn a_seek_across_terms_reports_whether_it_stored_a_cursor() {
    for reader in ["", "r"] {
        let (log, _server, mut c, ring) = setup_server(ObjectKind::Ring, false, false);
        log.advance_at_barrier.store(true, Ordering::Release);
        let answer = c.ring_seek(ring, reader, 1);
        if reader.is_empty() {
            assert!(
                matches!(answer, Err(DataError::NotLeader { .. })),
                "{answer:?}"
            );
        } else {
            assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
            assert_eq!(
                c.ring_fetch(ring, reader, u64::MAX, 1, 1024, 0)
                    .unwrap()
                    .next_seq,
                1
            );
        }
    }
}

#[test]
fn a_named_fetch_that_lagged_before_storing_a_cursor_is_refused() {
    let (log, _server, mut c, _) = setup_server(ObjectKind::Ring, false, false);
    let mut req = CreateOrOpenReq::named(ObjectKind::Ring, "test", "short");
    req.capacity = 1;
    let ring = c.create_or_open(&req).unwrap().object_id;
    c.ring_append_batch(ring, &["a", "b"], true).unwrap();
    assert!(matches!(
        c.ring_fetch(ring, "r", 0, 1, 1024, 0),
        Err(DataError::RingLagged { .. })
    ));
    log.advance_at_barrier.store(true, Ordering::Release);
    let answer = c.ring_fetch(ring, "r", 0, 1, 1024, 0);
    assert!(
        matches!(answer, Err(DataError::NotLeader { .. })),
        "{answer:?}"
    );
    c.ring_stats(ring).unwrap(); // Sync the new term before the next admission.
    log.advance_at_barrier.store(true, Ordering::Release);
    let seek = c.ring_seek(ring, "r", 0);
    assert!(matches!(seek, Err(DataError::NotLeader { .. })), "{seek:?}");
}

#[test]
fn an_empty_fetch_only_stores_a_missing_named_cursor() {
    let (log, _server, mut c, ring) = setup_server(ObjectKind::Ring, false, false);
    log.advance_at_barrier.store(true, Ordering::Release);
    let first = c.ring_fetch(ring, "r", 7, 1, 1024, 0);
    assert!(matches!(first, Err(DataError::Timeout(_))), "{first:?}");
    assert_eq!(
        c.ring_fetch(ring, "r", u64::MAX, 1, 1024, 0)
            .unwrap()
            .next_seq,
        7
    );
    log.advance_at_barrier.store(true, Ordering::Release);
    let existing = c.ring_fetch(ring, "r", 8, 1, 1024, 0);
    assert!(
        matches!(existing, Err(DataError::NotLeader { .. })),
        "{existing:?}"
    );
}

fn stop_get_waiting_for_uncommitted_put(cancel: bool) {
    // A parked head is polled. A writer still waiting on its receipt needs an explicit wake.
    for parked in [true, false] {
        let (log, server, mut control, _) = setup_server(ObjectKind::Queue, false, false);
        let (sid, _) = control.open_session(60_000, "reader").unwrap();
        let id = control
            .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Queue, "poll", sid))
            .unwrap()
            .object_id;
        let mut writer = client(&server);
        log.hold_receipt_unresolved.store(parked, Ordering::Release);
        *log.next_action.lock().unwrap() = Action::HoldCommit;
        let put = thread::spawn(move || writer.queue_put_batch(id, &["pending"], true));
        let until = Instant::now() + Duration::from_secs(3);
        while !(put.is_finished() || log.entered.load(Ordering::Acquire)) && Instant::now() < until
        {
            thread::sleep(Duration::from_millis(1));
        }
        let svc = server.service().clone();
        let get = thread::Builder::new()
            .name("deadline-predecessor-wait".into())
            .spawn(move || {
                let mut request = BinWriter::new();
                request.write_u64(id);
                request.write_str("reader");
                request.write_u32(1);
                request.write_u32(20);
                request.write_u64(60_000);
                request.write_u8(1);
                let mut out = BinWriter::new();
                let answer = svc
                    .dispatch_frame(
                        Opcode::QueueGet,
                        rvisor_infra_data::FLAG_DURABLE,
                        95,
                        request.into_vec(),
                        &mut out,
                    )
                    .0;
                (answer, out.into_vec())
            })
            .unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        while !log.second_entered.load(Ordering::Acquire) && Instant::now() < until {
            thread::sleep(Duration::from_millis(1));
        }
        let until = Instant::now() + Duration::from_millis(500);
        let stopped = if cancel {
            Ok(server.service().cancel_stream(95))
        } else {
            control.close_session(sid).map(|removed| removed == 1)
        };
        while !get.is_finished() && Instant::now() < until {
            thread::sleep(Duration::from_millis(1));
        }
        let prompt = get.is_finished() && Instant::now() < until;
        let pending = log.uncommitted.lock().unwrap().is_some();
        log.release.store(true, Ordering::Release);
        let put = join(put);
        let (answer, body) = join(get);
        assert!(
            log.second_entered.load(Ordering::Acquire),
            "get missed its deadline wait"
        );
        assert!(
            stopped.unwrap() && prompt && pending,
            "parked={parked}, prompt={prompt}, pending={pending}"
        );
        if parked {
            assert!(matches!(put, Err(DataError::Timeout(_))), "{put:?}");
        } else {
            put.unwrap();
        }
        if cancel {
            assert!(matches!(answer, Err(DataError::Cancelled(_))), "{answer:?}");
        } else {
            answer.unwrap();
            assert_eq!(body, 0u32.to_le_bytes());
        }
    }
}

#[test]
fn cancellation_wakes_the_get_waiting_for_an_uncommitted_put() {
    stop_get_waiting_for_uncommitted_put(true);
}

#[test]
fn close_wakes_the_get_waiting_for_an_uncommitted_put() {
    stop_get_waiting_for_uncommitted_put(false);
}
