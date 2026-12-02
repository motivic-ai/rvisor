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
