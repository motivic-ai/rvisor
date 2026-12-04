use super::*;

#[test]
fn a_read_whose_barrier_lands_in_a_later_term_is_refused() {
    let (log, server, _, oid) = setup(ObjectKind::Counter);
    let svc = server.service().clone();
    let read = thread::Builder::new()
        .name("prepared-read".into())
        .spawn(move || {
            let mut out = BinWriter::new();
            svc.dispatch_frame(
                Opcode::CounterGet,
                0,
                1,
                oid.to_le_bytes().to_vec(),
                &mut out,
            )
            .0
        })
        .unwrap();
    // The read took the catalog as synchronized in term 1 and is at its barrier.
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(read), Err(DataError::NotLeader { .. })));
    server.shutdown();
}

/// The same read of an object the term-1 catalog does not have: "not found" would be an answer
/// from the old catalog just as a value is.
#[test]
fn a_read_whose_barrier_lands_in_a_later_term_does_not_report_an_object_missing() {
    let (log, server, _, oid) = setup(ObjectKind::Counter);
    let svc = server.service().clone();
    let read = thread::Builder::new()
        .name("prepared-read".into())
        .spawn(move || {
            let mut out = BinWriter::new();
            svc.dispatch_frame(
                Opcode::CounterGet,
                0,
                1,
                (oid + 1).to_le_bytes().to_vec(),
                &mut out,
            )
            .0
        })
        .unwrap();
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(read), Err(DataError::NotLeader { .. })));
    server.shutdown();
}

/// A mutation answered without a proposal is an answer from the catalog too: a compare-and-set
/// that found another value must not report it from the term-1 catalog once the barrier
/// succeeded in term 2.
#[test]
fn a_cas_mismatch_whose_barrier_lands_in_a_later_term_is_refused() {
    let (log, server, _, oid) = setup(ObjectKind::Counter);
    let svc = server.service().clone();
    let cas = thread::Builder::new()
        .name("prepared-read".into())
        .spawn(move || {
            let mut req = BinWriter::new();
            req.write_u64(oid);
            req.write_i64(9);
            req.write_i64(50);
            svc.dispatch_frame(
                Opcode::CounterCas,
                0,
                1,
                req.into_vec(),
                &mut BinWriter::new(),
            )
            .0
        })
        .unwrap();
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(cas), Err(DataError::NotLeader { .. })));
    server.shutdown();
}

fn leased_get(
    svc: Arc<DataService>,
    q: u64,
    thread_name: &str,
) -> thread::JoinHandle<Result<(), DataError>> {
    thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || {
            let mut req = BinWriter::new();
            req.write_u64(q);
            req.write_str("a");
            req.write_u32(1);
            req.write_u32(0);
            req.write_u64(60000);
            req.write_u8(0);
            svc.dispatch_frame(
                Opcode::QueueGet,
                0,
                1,
                req.into_vec(),
                &mut BinWriter::new(),
            )
            .0
        })
        .unwrap()
}

#[test]
fn a_refused_delivery_is_given_back_when_its_ack_is_refused() {
    let (log, server, mut c, q) = setup_server(ObjectKind::Queue, false, false);
    c.queue_put_batch(q, &["seed", "give back"], true).unwrap();
    let seed = c.queue_get(q, "seed", 1, 0, 60000, false).unwrap()[0].delivery_id;
    assert_eq!(c.queue_ack(q, &[seed], true).unwrap(), 1);
    let get = leased_get(server.service().clone(), q, "unconfirmed-get");
    wait_for(&log.second_entered);
    *log.next_action.lock().unwrap() = Action::RefuseAndHoldReceipt;
    let mut other = client(&server);
    let ack = thread::spawn(move || other.queue_ack(q, &[seed + 1], true));
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release_second.store(true, Ordering::Release);
    let delivery = join(get);
    log.release.store(true, Ordering::Release);
    let acknowledgement = join(ack);
    assert!(
        matches!(delivery, Err(DataError::NotLeader { .. })),
        "{delivery:?}"
    );
    assert!(
        matches!(acknowledgement, Err(DataError::NotLeader { .. })),
        "{acknowledgement:?}"
    );
    let stats = c.queue_stats(q).unwrap();
    assert_eq!((stats.queued, stats.in_flight), (1, 0));
    let items = c.queue_get(q, "retry", 1, 0, 60000, false).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].payload, b"give back");
}

#[test]
fn refusing_an_ack_after_the_delivery_expires_does_not_redeliver_it() {
    let (log, server, mut writer, q) = setup_server(ObjectKind::Queue, false, false);
    writer
        .queue_put_batch_with_max_wait(q, &["only"], 15, true)
        .unwrap();
    let get = leased_get(server.service().clone(), q, "unconfirmed-get");
    wait_for(&log.second_entered);
    *log.next_action.lock().unwrap() = Action::RefuseAndHoldReceipt;
    let mut other = client(&server);
    thread::scope(|scope| {
        let ack = scope.spawn(move || other.queue_ack(q, &[1], true));
        wait_for(&log.entered);
        log.term.store(2, Ordering::Release);
        log.release_second.store(true, Ordering::Release);
        assert!(matches!(join(get), Err(DataError::NotLeader { .. })));
        log.clock_ms.store(50, Ordering::Release);
        log.release.store(true, Ordering::Release);
        assert!(matches!(
            ack.join().unwrap(),
            Err(DataError::NotLeader { .. })
        ));
    });
    let stats = writer.queue_stats(q).unwrap();
    assert_eq!(
        (
            stats.queued,
            stats.in_flight,
            stats.total_expired,
            stats.total_redelivered
        ),
        (0, 0, 1, 0)
    );
}

/// A delivery confirmed in a later term is refused and the message is given back at once, not
/// hidden until its visibility timeout.
#[test]
fn a_delivery_whose_barrier_lands_in_a_later_term_is_refused_and_given_back() {
    let (log, server, mut c, q) = setup(ObjectKind::Queue);
    c.queue_put_batch(q, &["first"], true).unwrap();
    let get = leased_get(server.service().clone(), q, "prepared-read");
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(get), Err(DataError::NotLeader { .. })));
    let again = c.queue_get(q, "b", 1, 0, 60000, false).unwrap();
    server.shutdown();
    assert_eq!(
        again.len(),
        1,
        "the refused delivery kept the message hidden"
    );
}

/// The same for a caller outside dispatch, which has no final barrier behind it: an open of
/// an existing name is confirmed in the term it was looked up in.
#[test]
fn an_open_of_an_existing_name_outside_dispatch_is_confirmed_in_its_term() {
    let (log, server, _, oid) = setup(ObjectKind::Counter);
    let svc = server.service().clone();
    let open = thread::Builder::new()
        .name("prepared-read".into())
        .spawn(move || {
            svc.create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "test", "obj"))
                .map(|resp| resp.object_id)
        })
        .unwrap();
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    let opened = join(open);
    server.shutdown();
    assert!(
        matches!(opened, Err(DataError::NotLeader { .. })),
        "object {oid}: {opened:?}"
    );
}

#[test]
fn different_kind_opener_refuses_a_pending_name_before_checking_its_kind() {
    let (log, server, mut client, _) = setup_server(ObjectKind::Counter, true, false);
    let before = log.last_index();
    let svc = server.service().clone();
    let publisher = thread::Builder::new()
        .name("publishing-wire-create".into())
        .spawn(move || {
            let mut body = BinWriter::new();
            CreateOrOpenReq::named(ObjectKind::Dict, "test", "pending").encode(&mut body);
            svc.dispatch_frame(
                Opcode::CreateOrOpenObject,
                0,
                1,
                body.into_vec(),
                &mut BinWriter::new(),
            )
            .0
        })
        .unwrap();
    wait_for(&log.entered);
    log.advance_after_append.store(true, Ordering::Release);
    let opener = client.create_or_open(&CreateOrOpenReq::named(
        ObjectKind::Counter,
        "test",
        "pending",
    ));
    let pending_index = log.last_index();
    let hidden = client.open_object("test", "pending", None);
    log.release.store(true, Ordering::Release);
    let created = join(publisher);
    assert_eq!(pending_index, before);
    assert!(matches!(hidden, Err(DataError::NotFound(_))));
    assert!(
        matches!(&opener, Err(DataError::NotLeader { msg, .. }) if msg == "the object's creation is not confirmed"),
        "{opener:?}"
    );
    created.unwrap();
    assert_eq!(log.last_index(), before + 1);
    assert!(matches!(
        client.create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "test",
            "pending"
        )),
        Err(DataError::KindMismatch(_))
    ));
}

#[test]
fn an_empty_get_that_reaped_a_message_reports_unknown_across_terms() {
    for (auto_ack, during_wait) in [(false, false), (true, false), (false, true), (true, true)] {
        let (log, server, mut client, q) = setup_server(ObjectKind::Queue, true, false);
        client
            .queue_put_batch_with_max_wait(q, &["ttl"], 10, true)
            .unwrap();
        if during_wait {
            // Only the expired visibility lease can wake this empty queue.
            assert_eq!(
                client.queue_get(q, "first", 1, 0, 10, false).unwrap().len(),
                1
            );
        } else {
            log.clock_ms.store(20, Ordering::Release);
        }
        let mut body = BinWriter::new();
        body.write_u64(q);
        body.write_str("reader");
        body.write_u32(1);
        body.write_u32(if during_wait { 200 } else { 0 });
        body.write_u64(60_000);
        body.write_u8(u8::from(auto_ack));
        let get = prepared_frame(server.service().clone(), Opcode::QueueGet, body.into_vec());
        if during_wait {
            let until = Instant::now() + Duration::from_secs(5);
            while !server.service().queue_has_waiters(q) {
                assert!(Instant::now() < until, "get did not reach its wait");
                thread::sleep(Duration::from_millis(1));
            }
            log.clock_ms.store(20, Ordering::Release);
        }
        wait_for(&log.entered);
        log.clock_ms.store(0, Ordering::Release);
        let stats = client.queue_stats(q).unwrap();
        assert_eq!(
            (stats.queued, stats.in_flight, stats.total_expired),
            (0, 0, 1)
        );
        log.term.store(2, Ordering::Release);
        log.release.store(true, Ordering::Release);
        let answer = join(get);
        assert!(
            matches!(answer, Err(DataError::Timeout(_))),
            "auto_ack={auto_ack}, during_wait={during_wait}: {answer:?}"
        );
    }
}

#[test]
fn a_lease_that_reaped_an_earlier_delivery_reports_unknown_across_terms() {
    let (log, server, mut c, q) = setup_server(ObjectKind::Queue, true, false);
    c.queue_put_batch(q, &["only"], true).unwrap();
    assert_eq!(c.queue_get(q, "first", 1, 0, 10, false).unwrap().len(), 1);
    log.clock_ms.store(20, Ordering::Release);
    let get = leased_get(server.service().clone(), q, "prepared-read");
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    let answer = join(get);
    assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
}

#[test]
fn a_get_at_its_deadline_times_out_while_its_predecessor_remains_unresolved() {
    let (log, _server, mut c, q) = setup_server(ObjectKind::Queue, false, false);
    log.hold_receipt_unresolved.store(true, Ordering::Release);
    *log.next_action.lock().unwrap() = Action::HoldCommit;
    assert!(matches!(
        c.queue_put_batch(q, &["held"], true),
        Err(DataError::Timeout(_))
    ));
    for _ in 0..2 {
        let answer = c.queue_get(q, "reader", 1, 10, 60_000, true);
        assert!(
            matches!(&answer, Err(DataError::Timeout(msg)) if msg == "waiting for a preceding durable write"),
            "{answer:?}"
        );
    }
}

#[test]
fn a_timed_out_lease_and_refused_ack_expire_at_pin_release() {
    let (log, s, mut c, q) = setup_server(ObjectKind::Queue, true, false);
    c.queue_put_batch(q, &["seed"], true).unwrap();
    let seed = c.queue_get(q, "a", 1, 0, 60000, false).unwrap()[0].delivery_id;
    assert_eq!(c.queue_ack(q, &[seed], true).unwrap(), 1);
    c.queue_put_batch_with_max_wait(q, &["short"], 10, true)
        .unwrap();
    let get = leased_get(s.service().clone(), q, "timed-out-lease");
    wait_for(&log.second_entered);
    *log.next_action.lock().unwrap() = Action::RefuseAndHoldReceipt;
    let mut b = client(&s);
    let ack = thread::spawn(move || b.queue_ack(q, &[seed + 1], true));
    wait_for(&log.entered);
    log.release_second.store(true, Ordering::Release);
    assert!(matches!(join(get), Err(DataError::Timeout(_))));
    log.clock_ms.store(20, Ordering::Release);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(ack), Err(DataError::NotLeader { .. })));
    let st = c.queue_stats(q).unwrap();
    assert_eq!(
        (
            st.queued,
            st.in_flight,
            st.total_expired,
            st.total_redelivered
        ),
        (0, 0, 1, 0)
    );
}

#[test]
fn dispatch_clears_the_confirmation_left_by_a_direct_create() {
    let (log, server, _, _) = setup_server(ObjectKind::Counter, true, false);
    let svc = server.service();
    let created = svc
        .create_or_open_internal(CreateOrOpenReq::named(
            ObjectKind::Counter,
            "test",
            "direct",
        ))
        .unwrap();
    log.advance_at_barrier.store(true, Ordering::Release);
    let answer = svc
        .dispatch_frame(
            Opcode::DeleteObject,
            0,
            1,
            (created.object_id + 1).to_le_bytes().to_vec(),
            &mut BinWriter::new(),
        )
        .0;
    assert!(
        matches!(answer, Err(DataError::NotLeader { .. })),
        "{answer:?}"
    );
}

#[test]
fn missing_counter_is_refused_during_same_term_recovery() {
    let (log, server, _, oid) = setup_server(ObjectKind::Counter, true, false);
    let mut add = BinWriter::new();
    add.write_u64(oid + 1);
    add.write_i64(1);
    let frame = prepared_frame(server.service().clone(), Opcode::CounterAdd, add.into_vec());
    wait_for(&log.entered);
    log.hold_snapshot.store(true, Ordering::Release);
    let svc = server.service().clone();
    let sync = thread::spawn(move || svc.recover_leadership());
    wait_for(&log.snapshot_taken);
    log.release.store(true, Ordering::Release);
    let answer = join(frame);
    log.release_snapshot.store(true, Ordering::Release);
    join(sync).unwrap();
    assert!(
        matches!(answer, Err(DataError::NotLeader { .. })),
        "{answer:?}"
    );
}
