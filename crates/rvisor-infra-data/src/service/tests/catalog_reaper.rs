use super::*;

#[test]
fn try_ring_fetch_or_park_enforces_reserved_role_and_reader_id_rules() {
    use crate::ring::RingWaiterHandle;
    use rvisor_infra_svid::SvidRoleKind;

    struct NoopWaiter;
    impl RingWaiterHandle for NoopWaiter {
        fn is_cancelled(&self) -> bool {
            false
        }
        fn complete(self: Box<Self>, _res: Result<Vec<u8>, DataError>) {}
    }

    let encode_fetch = |object_id: u64,
                        reader_id: &str,
                        from_seq: u64,
                        max_items: u32,
                        max_bytes: u32,
                        wait_ms: u32| {
        let mut w = BinWriter::with_capacity(64);
        w.write_u64(object_id);
        w.write_str(reader_id);
        w.write_u64(from_seq);
        w.write_u32(max_items);
        w.write_u32(max_bytes);
        w.write_u32(wait_ms);
        w.into_vec()
    };

    let svc = DataService::in_memory();
    let ring = svc
        .create_or_open_internal(CreateOrOpenReq::named(
            ObjectKind::Ring,
            "rvisor.control",
            "ctrl-ring",
        ))
        .expect("create reserved ring");

    let mut out = BinWriter::with_capacity(256);

    let call_must_not_park = |caller: Caller<'_>, payload: &[u8], out: &mut BinWriter| {
        let mut parked = false;
        let res = svc
            .try_ring_fetch_or_park::<_, ()>(
                caller,
                0,
                payload,
                out,
                |reader_id, from_seq, start_seq, item_limit, byte_budget, deadline, spiller| {
                    parked = true;
                    Ok(AsyncRingWaiter {
                        conn_id: 1,
                        stream_id: 1,
                        reader_id,
                        from_seq,
                        start_seq,
                        item_limit,
                        byte_budget,
                        deadline,
                        spiller,
                        handle: Box::new(NoopWaiter),
                    })
                },
            )
            .unwrap();
        assert!(!parked, "refused or ready call must not park a waiter");
        res
    };

    let expect_refused = |res: Result<TryRingFetch, DataError>, ctx: &str| match res {
        Err(e) => e,
        Ok(_) => panic!("{ctx}: expected refusal, got Ok"),
    };

    // Empty ring with wait_ms = 5_000: refused callers must fail immediately without parking.
    for reader_id in ["", "w-cur"] {
        let payload = encode_fetch(ring.object_id, reader_id, 0, 10, 4096, 5_000);
        let err = expect_refused(
            call_must_not_park(Caller::Role(SvidRoleKind::Worker), &payload, &mut out),
            "worker try_ring_fetch_or_park",
        );
        assert_eq!(err.status_code(), StatusCode::NotFound);
    }
    let named_wait = encode_fetch(ring.object_id, "api-cur", 0, 10, 4096, 5_000);
    let err = expect_refused(
        call_must_not_park(
            Caller::Role(SvidRoleKind::Autoscaler),
            &named_wait,
            &mut out,
        ),
        "autoscaler named try_ring_fetch_or_park",
    );
    assert_eq!(err.status_code(), StatusCode::Unauthorized);
    let msg = err.to_string();
    assert!(msg.contains("autoscaler") && msg.contains("reserved"));

    // Append two entries and let `api` advance `"api-cur"` to seq 1.
    let mut append_req = BinWriter::with_capacity(32);
    append_req.write_u64(ring.object_id);
    append_req.write_u32(2);
    append_req.write_bytes(b"e0");
    append_req.write_bytes(b"e1");
    let (res, _) = svc.dispatch_frame_for_caller(
        1,
        Caller::Role(SvidRoleKind::Api),
        Opcode::RingAppend,
        0,
        1,
        append_req.into_vec(),
        &mut out,
    );
    res.expect("api append");

    let api_fetch_one = encode_fetch(ring.object_id, "api-cur", u64::MAX, 1, 4096, 0);
    assert!(matches!(
        call_must_not_park(Caller::Role(SvidRoleKind::Api), &api_fetch_one, &mut out),
        Ok(TryRingFetch::Ready)
    ));

    // Non-empty ring: worker still gets NotFound; autoscaler with reader_id gets Unauthorized;
    // autoscaler with empty reader_id and explicit from_seq reads without moving api's cursor.
    for reader_id in ["", "api-cur"] {
        let payload = encode_fetch(ring.object_id, reader_id, 0, 10, 4096, 0);
        let err = expect_refused(
            call_must_not_park(Caller::Role(SvidRoleKind::Worker), &payload, &mut out),
            "worker non-empty try_ring_fetch_or_park",
        );
        assert_eq!(err.status_code(), StatusCode::NotFound);
    }

    let as_named = encode_fetch(ring.object_id, "api-cur", 0, 10, 4096, 0);
    let err = expect_refused(
        call_must_not_park(Caller::Role(SvidRoleKind::Autoscaler), &as_named, &mut out),
        "autoscaler named non-empty try_ring_fetch_or_park",
    );
    assert_eq!(err.status_code(), StatusCode::Unauthorized);

    let as_anon = encode_fetch(ring.object_id, "", 0, 10, 4096, 0);
    assert!(matches!(
        call_must_not_park(Caller::Role(SvidRoleKind::Autoscaler), &as_anon, &mut out),
        Ok(TryRingFetch::Ready)
    ));
    let mut r = BinReader::new(out.as_slice());
    assert_eq!(r.read_u64().unwrap(), 2);
    assert_eq!(r.read_u64().unwrap(), 2);
    assert_eq!(r.read_u32().unwrap(), 2);
    assert_eq!(r.read_u64().unwrap(), 0);
    assert_eq!(r.read_bytes_slice().unwrap(), b"e0");
    assert_eq!(r.read_u64().unwrap(), 1);
    assert_eq!(r.read_bytes_slice().unwrap(), b"e1");
    r.finish().unwrap();

    // `api`'s cursor for `"api-cur"` must still be at seq 1.
    let api_fetch_next = encode_fetch(ring.object_id, "api-cur", u64::MAX, 10, 4096, 0);
    assert!(matches!(
        call_must_not_park(Caller::Role(SvidRoleKind::Api), &api_fetch_next, &mut out),
        Ok(TryRingFetch::Ready)
    ));
    let mut r = BinReader::new(out.as_slice());
    assert_eq!(r.read_u64().unwrap(), 2);
    assert_eq!(r.read_u64().unwrap(), 2);
    assert_eq!(r.read_u32().unwrap(), 1);
    assert_eq!(r.read_u64().unwrap(), 1);
    assert_eq!(r.read_bytes_slice().unwrap(), b"e1");
    r.finish().unwrap();
}

#[test]
fn a_scan_bounds_its_walk_over_pending_names() {
    let svc = DataService::in_memory();
    let prefix = "x\u{d7ff}\u{10ffff}";
    let make_name = |i: usize| format!("{prefix}{i:04}");
    let mut ids = Vec::new();
    for i in 0..=4100 {
        let name = make_name(i);
        let id = svc
            .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "test", name))
            .unwrap()
            .object_id;
        svc.catalog.read().unwrap().by_id[&id]
            .logged_in_wal_fast
            .store(i == 0, Ordering::Release);
        ids.push(id);
    }
    let scan = |prefix, after: Option<&str>, limit| {
        let mut req = BinWriter::new();
        req.write_str("test");
        req.write_u8(0);
        req.write_str(prefix);
        req.write_opt_str(after);
        req.write_u32(limit);
        let mut out = BinWriter::new();
        CHECK_SCAN_HOLDS.set(true);
        svc.handle_object_scan(
            &RequestCtx::default(),
            Caller::None,
            true,
            false,
            req.as_slice(),
            &mut out,
        )
        .unwrap();
        CHECK_SCAN_HOLDS.set(false);
        let mut r = BinReader::new(out.as_slice());
        let done = r.read_bool_u8("done").unwrap();
        let cursor = r.read_string().unwrap();
        let mut names = Vec::new();
        for _ in 0..r.read_u32().unwrap() {
            r.read_u64().unwrap();
            r.read_u8().unwrap();
            r.read_u8().unwrap();
            names.push(r.read_string().unwrap());
            r.read_u64().unwrap();
        }
        r.finish().unwrap();
        (done, cursor, names)
    };
    assert_eq!(scan("", None, 1), (false, make_name(0), vec![make_name(0)]));
    let last = svc.lookup_object_unchecked(ids[4100]).unwrap();
    last.logged_in_wal_fast.store(true, Ordering::Release);
    assert_eq!(
        scan(prefix, Some(&make_name(0)), 1),
        (true, make_name(4100), vec![make_name(4100)])
    );
    last.logged_in_wal_fast.store(false, Ordering::Release);
    svc.create_or_open_internal(CreateOrOpenReq::named(
        ObjectKind::Counter,
        "test",
        "x\u{e000}",
    ))
    .unwrap();
    // Exactly 4096 pending names remain in the prefix, followed by an unrelated name.
    assert_eq!(
        scan(prefix, Some(&make_name(4)), 1),
        (true, String::new(), vec![])
    );
    // Place visible rows immediately on either side of the first page's budget.
    for i in [MAX_OBJECT_SCAN_EXAMINED - 1, MAX_OBJECT_SCAN_EXAMINED] {
        svc.catalog.read().unwrap().by_id[&ids[i]]
            .logged_in_wal_fast
            .store(true, Ordering::Release);
    }
    assert_eq!(
        scan(prefix, None, 3),
        (false, make_name(4095), vec![make_name(0), make_name(4095)])
    );
    assert_eq!(
        scan(prefix, Some(&make_name(4095)), 1),
        (true, make_name(4096), vec![make_name(4096)])
    );
}

#[test]
fn delete_object_removes_entry_from_by_name() {
    let svc = DataService::in_memory();

    let a_id = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Dict, "ns-rm", "a"))
        .unwrap()
        .object_id;
    let b_id = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Dict, "ns-rm", "b"))
        .unwrap()
        .object_id;

    let mut out = BinWriter::with_capacity(64);
    let mut del_a = BinWriter::with_capacity(8);
    del_a.write_u64(a_id);
    svc.dispatch_frame_for_conn(1, Opcode::DeleteObject, 0, 1, del_a.into_vec(), &mut out)
        .0
        .unwrap();
    {
        let cat = svc.catalog.read().unwrap();
        assert_eq!(cat.get_by_name("ns-rm", "a"), None);
        assert_eq!(cat.get_by_name("ns-rm", "b"), Some(b_id));
    }

    let mut del_b = BinWriter::with_capacity(8);
    del_b.write_u64(b_id);
    out.clear();
    svc.dispatch_frame_for_conn(1, Opcode::DeleteObject, 0, 2, del_b.into_vec(), &mut out)
        .0
        .unwrap();
    {
        let cat = svc.catalog.read().unwrap();
        assert_eq!(cat.get_by_name("ns-rm", "b"), None);
        assert!(
            !cat.by_name.contains_key("ns-rm"),
            "empty namespace map must be removed on last delete"
        );
    }
}

#[test]
fn an_entry_that_left_the_catalog_cannot_register_with_the_reaper_again() {
    let svc = DataService::in_memory();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Queue, "ns", "q"))
        .unwrap()
        .object_id;
    let entry = |svc: &DataService| Arc::clone(&svc.catalog.read().unwrap().by_id[&oid]);

    let replaced = entry(&svc);
    let snap = svc
        .capture_frozen_snapshot(1, LeaderTerm(1))
        .unwrap()
        .encode()
        .unwrap();
    svc.restore_snapshot(&snap).unwrap();
    svc.reaper.register_leader(&replaced);
    svc.reaper.unregister_leader_if_idle(&replaced);
    assert!(svc.reaper.leader.lock().unwrap().is_empty());
    assert_eq!(
        replaced.reaper_state.load(Ordering::Acquire),
        REAPER_RETIRED
    );

    let deleted = entry(&svc);
    svc.reaper.register_leader(&deleted);
    let mut del = BinWriter::with_capacity(8);
    del.write_u64(oid);
    let mut out = BinWriter::with_capacity(8);
    svc.dispatch_frame_for_conn(1, Opcode::DeleteObject, 0, 1, del.into_vec(), &mut out)
        .0
        .unwrap();
    svc.reaper.register_leader(&deleted);
    assert!(svc.reaper.leader.lock().unwrap().is_empty());
}
/// The storage lead's probe from the second review of #1931. A delete has taken its entry
/// out of the catalog and not yet retired it when a restore reinstalls the id: the late
/// `retire` must not remove the restored entry's slot. It is why the registry is keyed per
/// entry and not per object id.
#[test]
fn retiring_a_deleted_entry_after_a_restore_keeps_the_restored_one() {
    let svc = DataService::in_memory();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Queue, "ns", "q"))
        .unwrap()
        .object_id;
    let mut put = BinWriter::with_capacity(32);
    put.write_u64(oid);
    put.write_u64(3_600_000);
    put.write_u32(1);
    put.write_bytes(b"m");
    let mut out = BinWriter::with_capacity(32);
    svc.dispatch_frame_for_conn(1, Opcode::QueuePut, 0, 1, put.into_vec(), &mut out)
        .0
        .unwrap();
    let snap = svc
        .capture_frozen_snapshot(1, LeaderTerm(1))
        .unwrap()
        .encode()
        .unwrap();

    // The delete handler's two steps, with a restore between them.
    let deleted = svc.catalog.write().unwrap().by_id.remove(&oid).unwrap();
    svc.restore_snapshot(&snap).unwrap();
    svc.reaper.retire(&deleted);

    let restored = Arc::clone(&svc.catalog.read().unwrap().by_id[&oid]);
    assert!(restored.needs_leader_tick());
    let report = svc.reaper_verify_coverage();
    assert!(report.is_complete(), "{report:?}");
}

/// `register_in` looks at the entry's state before it takes the registry's lock and again
/// under it. A retire that gets the lock in between must win.
#[test]
fn a_register_that_waits_for_the_lock_behind_a_retire_does_not_put_the_entry_back() {
    let svc = DataService::in_memory();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Queue, "ns", "q"))
        .unwrap()
        .object_id;
    let entry = Arc::clone(&svc.catalog.read().unwrap().by_id[&oid]);
    assert_eq!(entry.reaper_state.load(Ordering::Acquire), REAPER_IDLE);

    let held = svc.reaper.leader.lock().unwrap();
    std::thread::scope(|s| {
        let registering = s.spawn(|| svc.reaper.register_leader(&entry));
        // Long enough for the register to pass its first look and wait for the lock. If it
        // has not, it sees the retired state at once and the test passes without the race.
        std::thread::sleep(Duration::from_millis(100));
        // What `retire` does while it holds the lock.
        entry.reaper_state.store(REAPER_RETIRED, Ordering::Release);
        drop(held);
        registering.join().unwrap();
    });

    assert!(svc.reaper.leader.lock().unwrap().is_empty());
    assert_eq!(entry.reaper_state.load(Ordering::Acquire), REAPER_RETIRED);
}

/// An expiry popped for one entry must not delete another entry that holds the same object
/// id by then (a restore to an older snapshot issues ids again).
#[test]
fn a_standalone_expiry_for_a_replaced_entry_leaves_the_object_that_has_its_id() {
    let svc = DataService::in_memory();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Queue, "ns", "q"))
        .unwrap()
        .object_id;
    let key = svc.catalog.read().unwrap().by_id[&oid].reaper_key;
    svc.reaper
        .standalone
        .lock()
        .unwrap()
        .insert((0, oid, key + 1));

    svc.tick_reaper();

    assert!(svc.reaper.standalone.lock().unwrap().is_empty());
    let cat = svc.catalog.read().unwrap();
    assert!(cat.by_id.contains_key(&oid));
    assert_eq!(cat.get_by_name("ns", "q"), Some(oid));
}
