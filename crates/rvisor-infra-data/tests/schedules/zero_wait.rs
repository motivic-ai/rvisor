// Included in the service unit tests to schedule a put precisely between the empty
// peek and the retry decision. The closure runs once, only on this test's thread.
use super::*;

thread_local! {
    pub(super) static AFTER_EMPTY_PEEK: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

#[test]
fn zero_wait_get_retries_if_the_put_applies_after_its_empty_peek() {
    let svc = DataService::in_memory();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Queue, "test", "queue"))
        .unwrap()
        .object_id;
    let entry = svc.lookup_object_unchecked(oid).unwrap();
    let PrimitiveBody::Queue(queue) = &entry.body else {
        unreachable!()
    };
    let (seq, expiry) = queue.reserve_put(1, 0, 0);
    let writer_entry = entry.clone();
    let clock = svc.clock().clone();
    let key = entry
        .pending_applies
        .enqueue(
            1,
            0,
            Box::new(move || {
                let PrimitiveBody::Queue(queue) = &writer_entry.body else {
                    unreachable!()
                };
                queue.commit_put_batch(
                    seq,
                    expiry,
                    vec![StoredValue::from_slice(b"ready")],
                    clock.as_ref(),
                );
            }),
        )
        .unwrap();
    AFTER_EMPTY_PEEK.set(Some(Box::new(move || {
        entry.pending_applies.finish_and_drain(key, true)
    })));

    let mut request = BinWriter::new();
    request.write_u64(oid);
    request.write_str("consumer");
    request.write_u32(1);
    request.write_u32(0);
    request.write_u64(60000);
    request.write_u8(1);
    let mut out = BinWriter::new();
    svc.dispatch_frame(
        Opcode::QueueGet,
        FLAG_DURABLE,
        1,
        request.into_vec(),
        &mut out,
    )
    .0
    .unwrap();
    assert_eq!(BinReader::new(out.as_slice()).read_u32().unwrap(), 1);
}

#[test]
fn shutdown_wakes_a_durable_get_before_its_deadline_with_a_put_pending() {
    let svc = Arc::new(DataService::in_memory());
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Queue, "test", "queue"))
        .unwrap()
        .object_id;
    let entry = svc.lookup_object_unchecked(oid).unwrap();
    let key = entry
        .pending_applies
        .enqueue(1, 0, Box::new(|| ()))
        .unwrap();
    let shutting_down = svc.clone();
    AFTER_EMPTY_PEEK.set(Some(Box::new(move || shutting_down.signal_shutdown())));

    let mut request = BinWriter::new();
    request.write_u64(oid);
    request.write_str("consumer");
    request.write_u32(1);
    request.write_u32(30_000);
    request.write_u64(60_000);
    request.write_u8(1);
    let mut out = BinWriter::new();
    let reply = svc
        .dispatch_frame(
            Opcode::QueueGet,
            FLAG_DURABLE,
            1,
            request.into_vec(),
            &mut out,
        )
        .0;
    entry.pending_applies.finish_and_drain(key, false);
    reply.unwrap();
    assert_eq!(BinReader::new(out.as_slice()).read_u32().unwrap(), 0);
}

#[test]
fn deadline_retry_observes_cancellation_close_and_shutdown_before_auto_ack() {
    for stop in ["cancel", "close", "shutdown"] {
        let svc = DataService::in_memory();
        let oid = svc
            .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Queue, "test", "queue"))
            .unwrap()
            .object_id;
        let entry = svc.lookup_object_unchecked(oid).unwrap();
        let PrimitiveBody::Queue(queue) = &entry.body else {
            unreachable!()
        };
        let (seq, expiry) = queue.reserve_put(1, 0, 0);
        let writer = entry.clone();
        let clock = svc.clock().clone();
        let key = entry
            .pending_applies
            .enqueue(
                1,
                0,
                Box::new(move || {
                    let PrimitiveBody::Queue(q) = &writer.body else {
                        unreachable!()
                    };
                    q.commit_put_batch(
                        seq,
                        expiry,
                        vec![StoredValue::from_slice(b"still here")],
                        clock.as_ref(),
                    );
                }),
            )
            .unwrap();
        std::thread::scope(|scope| {
            let reader = &svc;
            let get = scope.spawn(move || {
                let mut request = BinWriter::new();
                request.write_u64(oid);
                request.write_str("reader");
                request.write_u32(1);
                request.write_u32(10);
                request.write_u64(60_000);
                request.write_u8(1);
                let mut out = BinWriter::new();
                let answer = reader
                    .dispatch_frame(
                        Opcode::QueueGet,
                        FLAG_DURABLE,
                        1,
                        request.into_vec(),
                        &mut out,
                    )
                    .0;
                (answer, out.into_vec())
            });
            let until = Instant::now() + Duration::from_secs(3);
            while entry.pending_applies.inner.lock().unwrap().waiters == 0 {
                assert!(
                    Instant::now() < until,
                    "get did not reach its predecessor wait"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            match stop {
                "cancel" => assert!(svc.cancel_stream(1)),
                "close" => queue.close_and_wake(),
                // Stop at the first step of signal_shutdown, before it closes the queue.
                _ => svc.shutdown.store(true, Ordering::SeqCst),
            }
            entry.pending_applies.finish_and_drain(key, true);
            let (answer, body) = get.join().unwrap();
            if stop == "cancel" {
                assert!(matches!(answer, Err(DataError::Cancelled(_))), "{answer:?}");
            } else {
                answer.unwrap();
                assert_eq!(body, 0u32.to_le_bytes(), "{stop}");
            }
            assert_eq!(queue.stats(svc.clock().now_unix_ms()).queued, 1, "{stop}");
        });
    }
}

#[test]
fn cancellation_while_reacquiring_the_gate_keeps_the_settled_put() {
    interrupt_gate_retry(false);
}

#[test]
fn close_while_reacquiring_the_gate_keeps_the_settled_put() {
    interrupt_gate_retry(true);
}

fn interrupt_gate_retry(close: bool) {
    let mut svc = DataService::in_memory();
    svc.cfg.time_durable_writes = true;
    let id = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Queue, "test", "retry"))
        .unwrap()
        .object_id;
    let entry = svc.lookup_object_unchecked(id).unwrap();
    let PrimitiveBody::Queue(q) = &entry.body else {
        unreachable!()
    };
    let (seq, expiry) = q.reserve_put(1, 0, 0);
    let writer = entry.clone();
    let clock = svc.clock.clone();
    let key = entry
        .pending_applies
        .enqueue(
            1,
            0,
            Box::new(move || {
                let PrimitiveBody::Queue(q) = &writer.body else {
                    unreachable!()
                };
                q.commit_put_batch(
                    seq,
                    expiry,
                    vec![StoredValue::from_slice(b"ready")],
                    clock.as_ref(),
                );
            }),
        )
        .unwrap();
    let until = |ready: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !ready() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        ready()
    };
    std::thread::scope(|scope| {
        let get = scope.spawn(|| {
            let mut request = BinWriter::new();
            request.write_u64(id);
            request.write_str("reader");
            request.write_u32(1);
            request.write_u32(10);
            request.write_u64(60_000);
            request.write_u8(1);
            let mut out = BinWriter::new();
            svc.dispatch_frame(
                Opcode::QueueGet,
                FLAG_DURABLE,
                1,
                request.into_vec(),
                &mut out,
            )
            .0
            .and_then(|()| BinReader::new(out.as_slice()).read_u32())
        });
        let at_deadline = until(&|| entry.pending_applies.inner.lock().unwrap().waiters != 0);
        let gate = entry.durable_gate.lock().unwrap();
        let attempts = svc.durable_timing().gate_waits;
        entry.pending_applies.finish_and_drain(key, true);
        let retry = until(&|| svc.durable_timing().gate_waits > attempts);
        let before = svc.log().last_index();
        let stopped = if close {
            q.close_and_wake();
            true
        } else {
            svc.cancel_stream(1)
        };
        drop(gate);
        let answer = get.join().unwrap();
        assert!(at_deadline && retry && stopped);
        let queued = q.stats(svc.clock.now_unix_ms()).queued;
        let after = svc.log().last_index();
        if close {
            assert_eq!((answer.unwrap(), queued, after), (0, 1, before));
        } else {
            assert!(
                matches!(answer, Err(DataError::Cancelled(_))) && queued == 1,
                "{answer:?}, queued={queued}"
            );
        }
    });
}

#[test]
fn session_close_while_the_deadline_retry_waits_for_the_gate_appends_no_ack() {
    use super::abandoned::{publisher_cluster, serve_without_reaper, wait_for};
    let (nodes, leader, mut service) = publisher_cluster();
    service.cfg.time_durable_writes = true;
    let (server, mut control) = serve_without_reaper(service);
    let svc = server.service();
    let (sid, _) = control.open_session(60_000, "reader").unwrap();
    let q = control
        .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Queue, "retry", sid))
        .unwrap()
        .object_id;
    let entry = svc.lookup_object_unchecked(q).unwrap();
    let mut reader = crate::DataClient::connect(server.bound_addr()).unwrap();
    reader
        .set_timeouts(Some(Duration::from_secs(8)), Some(Duration::from_secs(8)))
        .unwrap();
    let term = leader.leader_term();
    let before = leader.applied_index();
    for n in &nodes {
        if !Arc::ptr_eq(n, &leader) {
            n.set_partitioned(true);
        }
    }
    let put = control.queue_put_batch(q, &["pending"], true);
    std::thread::scope(|scope| {
        let get = scope.spawn(move || {
            reader.queue_get_with_durability(q, "reader", 1, 150, 60_000, true, true)
        });
        let asleep = wait_for(|| svc.queue_has_waiters(q));
        let gate = entry.durable_gate.lock().unwrap();
        let attempts = svc.durable_timing().gate_waits;
        let deadline = wait_for(|| entry.pending_applies.inner.lock().unwrap().waiters > 0);
        for n in &nodes {
            n.set_partitioned(false);
        }
        let retry = wait_for(|| svc.durable_timing().gate_waits > attempts);
        let settled = leader.applied_index();
        let closed = control.close_session(sid);
        let after_close = leader.applied_index();
        drop(gate);
        let items = get.join().unwrap();
        assert!(
            asleep && deadline && retry,
            "asleep={asleep}, deadline={deadline}, retry={retry}"
        );
        assert!(matches!(put, Err(DataError::Timeout(_))), "{put:?}");
        assert_eq!(leader.leader_term(), term);
        assert!(
            matches!(items, Err(DataError::NotFound(_))),
            "retired queue entry must refuse the waiting retry with NotFound, got {items:?}"
        );
        assert_eq!(
            (
                before,
                settled,
                closed.unwrap(),
                after_close,
                leader.applied_index()
            ),
            (3, 4, 1, 5, 5)
        );
    });
}
