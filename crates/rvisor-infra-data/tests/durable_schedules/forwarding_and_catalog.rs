use super::*;

fn forwarding_member(home: &DataServerHandle) -> (Arc<ScheduledLog>, Arc<DataService>) {
    let log = Arc::new(ScheduledLog::default());
    log.term.store(1, Ordering::Release);
    let cfg = DataServiceConfig {
        region_name: "away".into(),
        remote_regions: [("local".into(), home.bound_addr().to_string())].into(),
        ..Default::default()
    };
    let svc =
        DataService::open(cfg, log.clone(), Arc::new(MemoryStore::new()), log.clone()).unwrap();
    svc.recover_leadership().unwrap();
    (log, Arc::new(svc))
}

/// An ephemeral create already committed at home must never invite a retry when the
/// forwarding member cannot confirm its proxy, whether at publication or at its final barrier.
#[test]
fn a_remote_create_whose_proxy_cannot_be_confirmed_has_unknown_outcome() {
    for before_publication in [false, true] {
        let (home_log, home, mut at_home, _) = setup_server(ObjectKind::Counter, true, false);
        let (log, away) = forwarding_member(&home);
        let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Dict, "remote-create", 0);
        req.consistency = rvisor_infra_data::Consistency::Global;
        req.home_region = "local".into();
        let mut body = BinWriter::new();
        req.encode(&mut body);
        let body = body.into_vec();
        let before = home_log.last_index();
        home_log
            .hold_serial
            .store(before_publication, Ordering::Release);
        let create = prepared_frame(away.clone(), Opcode::CreateOrOpenObject, body.clone());
        if before_publication {
            wait_for(&home_log.entered);
            log.term.store(2, Ordering::Release);
            away.recover_leadership().unwrap();
            home_log.release.store(true, Ordering::Release);
            // A handler Timeout bypasses the final barrier.
            log.release.store(true, Ordering::Release);
        } else {
            wait_for(&log.entered);
            assert_eq!(
                at_home.list_objects("remote-create", None).unwrap().len(),
                1
            );
            log.term.store(2, Ordering::Release);
            log.release.store(true, Ordering::Release);
        }
        let answer = join(create);
        if matches!(answer, Err(DataError::NotLeader { .. })) {
            away.dispatch_frame(
                Opcode::CreateOrOpenObject,
                0,
                2,
                body,
                &mut BinWriter::new(),
            )
            .0
            .unwrap();
        }
        let objects = at_home.list_objects("remote-create", None).unwrap();
        assert_eq!(
            (objects.len(), home_log.last_index()),
            (1, before + 1),
            "{answer:?}"
        );
        assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
        assert_eq!(log.entered.load(Ordering::Acquire), !before_publication);
        home.shutdown();
    }
}

/// A direct caller also confirms a remote proxy, including when another creator won the
/// second name lookup while the home was processing CREATE.
#[test]
fn a_direct_remote_open_confirms_its_local_handle() {
    for race in [false, true] {
        let (home_log, home, mut at_home, _) = setup_server(ObjectKind::Counter, true, false);
        let (log, away) = forwarding_member(&home);
        let mut req = CreateOrOpenReq::named(ObjectKind::Dict, "test", "race");
        req.consistency = rvisor_infra_data::Consistency::Global;
        req.home_region = "local".into();
        home_log.hold_serial.store(true, Ordering::Release);
        let svc = away.clone();
        let open = thread::spawn(move || svc.create_or_open_internal(req));
        wait_for(&home_log.entered);
        if race {
            away.create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Dict, "test", "race"))
                .unwrap();
        }
        log.advance_at_barrier.store(true, Ordering::Release);
        home_log.release.store(true, Ordering::Release);
        let answer = join(open);
        assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
        assert_eq!(
            at_home.open_object("test", "race", None).unwrap().kind,
            ObjectKind::Dict
        );
        home.shutdown();
    }
}

/// Once the home has answered, an unconfirmed racing local name cannot turn the
/// remote create into a clean refusal.
#[test]
fn a_refused_pending_open_after_a_home_create_reports_unknown() {
    let (home_log, home, mut at_home, _) = setup_server(ObjectKind::Dict, true, false);
    let (log, away) = forwarding_member(&home);
    let local = CreateOrOpenReq::named(ObjectKind::Dict, "test", "racing-create");
    let mut remote = local.clone();
    remote.consistency = rvisor_infra_data::Consistency::Global;
    remote.home_region = "local".into();
    let mut body = BinWriter::new();
    remote.encode(&mut body);
    home_log.hold_serial.store(true, Ordering::Release);
    let opener = away.clone();
    let open = thread::spawn(move || {
        opener
            .dispatch_frame(
                Opcode::CreateOrOpenObject,
                0,
                1,
                body.into_vec(),
                &mut BinWriter::new(),
            )
            .0
    });
    wait_for(&home_log.entered);
    let publisher = thread::Builder::new()
        .name("publishing-create".into())
        .spawn(move || away.create_or_open_internal(local))
        .unwrap();
    wait_for(&log.entered);
    let before = log.last_index();
    home_log.release.store(true, Ordering::Release);
    let answer = join(open);
    let pending = log.last_index();
    log.release.store(true, Ordering::Release);
    join(publisher).unwrap();
    assert_eq!((pending, log.last_index()), (before, before + 1));
    assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
    assert_eq!(
        at_home
            .open_object("test", "racing-create", None)
            .unwrap()
            .kind,
        ObjectKind::Dict
    );
    home.shutdown();
}

/// A successful later-term barrier preserves the count after another consumer gets the nacked
/// message. Losing the barrier leaves that same nack's outcome unknown.
#[test]
fn a_nack_after_redelivery_keeps_its_count_or_reports_unknown() {
    for fail in [false, true] {
        let (log, server, mut c, q) = setup_server(ObjectKind::Queue, true, false);
        c.queue_put_batch(q, &["m"], true).unwrap();
        let first = c.queue_get(q, "a", 1, 0, 60000, false).unwrap();
        let mut body = BinWriter::new();
        body.write_u64(q);
        body.write_u32(1);
        body.write_u64(first[0].delivery_id);
        let nack = prepared_frame(server.service().clone(), Opcode::QueueNack, body.into_vec());
        wait_for(&log.entered);
        let next = c.queue_get(q, "b", 1, 0, 60000, false).unwrap();
        assert_eq!(next[0].seq, first[0].seq);
        assert_ne!(next[0].delivery_id, first[0].delivery_id);
        log.term.store(2, Ordering::Release);
        log.fail_barrier.store(fail, Ordering::Release);
        log.release.store(true, Ordering::Release);
        let answer = join(nack);
        if fail {
            assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
        } else {
            assert_eq!(answer.unwrap(), 1u32.to_le_bytes());
        }
        server.shutdown();
    }
}

/// A same-term rebuild can clear the synchronized term while a read or mutation validates its
/// arguments. The validation status survives that rebuild, but remains fenced across an election.
#[test]
fn a_validation_error_survives_same_term_recovery() {
    let mut scan = BinWriter::new();
    scan.write_str("");
    scan.write_u8(0);
    scan.write_str("");
    scan.write_opt_str(None);
    scan.write_u32(1);
    for (op, body) in [
        (Opcode::ObjectScan, scan.into_vec()),
        (Opcode::CounterAdd, vec![]),
    ] {
        for changed in [false, true] {
            let (log, server, _, _) = setup_server(ObjectKind::Counter, true, false);
            let frame = prepared_frame(server.service().clone(), op, body.clone());
            wait_for(&log.entered);
            log.hold_snapshot.store(true, Ordering::Release);
            if changed {
                log.term.store(2, Ordering::Release);
            }
            let svc = server.service().clone();
            let sync = thread::spawn(move || svc.recover_leadership());
            wait_for(&log.snapshot_taken);
            log.release.store(true, Ordering::Release);
            let answer = join(frame);
            log.release_snapshot.store(true, Ordering::Release);
            join(sync).unwrap();
            server.shutdown();
            if changed {
                assert!(
                    matches!(answer, Err(DataError::NotLeader { .. })),
                    "{answer:?}"
                );
            } else if op == Opcode::ObjectScan {
                assert!(
                    matches!(answer, Err(DataError::InvalidArgument(_))),
                    "{answer:?}"
                );
            } else {
                assert!(
                    matches!(answer, Err(DataError::InvalidFrame(_))),
                    "{answer:?}"
                );
            }
        }
    }
}

/// A direct opener observes publication and fences its later existing-name answer.
#[test]
fn a_direct_opener_refuses_a_pending_name_and_confirms_after_publication() {
    let (log, server, _, _) = setup_server(ObjectKind::Dict, true, false);
    let before = log.last_index();
    let make = || CreateOrOpenReq::named(ObjectKind::Dict, "test", "pending");
    let svc = server.service().clone();
    let creator = thread::Builder::new()
        .name("publishing-create".into())
        .spawn(move || svc.create_or_open_internal(make()))
        .unwrap();
    wait_for(&log.entered);
    log.advance_after_append.store(true, Ordering::Release);
    let answer = server.service().create_or_open_internal(make());
    let pending = (log.last_index(), log.leader_term());
    log.release.store(true, Ordering::Release);
    let created = join(creator).unwrap();
    assert!(created.created);
    assert_eq!(pending, (before, LeaderTerm(1)));
    assert_eq!(
        (log.last_index(), log.leader_term()),
        (before + 1, LeaderTerm(2))
    );
    assert!(
        matches!(&answer, Err(DataError::NotLeader { msg, .. }) if msg == "the object's creation is not confirmed"),
        "{answer:?}"
    );
    server.service().recover_leadership().unwrap();
    log.advance_at_barrier.store(true, Ordering::Release);
    assert!(matches!(
        server.service().create_or_open_internal(make()),
        Err(DataError::NotLeader { .. })
    ));
    server.shutdown();
}

/// A forwarded add that commits once at home keeps the home's value when the forwarding
/// member's term advances while the request is in flight, without running a local barrier.
#[test]
fn a_forwarded_add_keeps_its_home_result_across_a_local_term_change() {
    let (home_log, home, mut at_home, _) = setup_server(ObjectKind::Counter, true, false);
    let (log, away) = forwarding_member(&home);
    let mut req = CreateOrOpenReq::named(ObjectKind::Counter, "test", "remote-counter");
    req.consistency = rvisor_infra_data::Consistency::Global;
    req.home_region = "local".into();
    let proxy = away.create_or_open_internal(req).unwrap().object_id;
    let id = at_home
        .open_object("test", "remote-counter", None)
        .unwrap()
        .object_id;
    let before = home_log.last_index();
    *home_log.next_action.lock().unwrap() = Action::HoldReceipt;
    let mut body = BinWriter::new();
    body.write_u64(proxy);
    body.write_i64(9);
    let add = prepared_frame(away, Opcode::CounterAdd, body.into_vec());
    wait_for(&home_log.entered);
    log.term.store(2, Ordering::Release);
    home_log.release.store(true, Ordering::Release);
    assert_eq!(join(add).unwrap(), 9i64.to_le_bytes());
    assert!(!log.entered.load(Ordering::Acquire));
    assert_eq!(
        (
            at_home.counter_get(id, false).unwrap(),
            home_log.last_index()
        ),
        (9, before + 1)
    );
    home.shutdown();
}

/// Each unproposed catalog answer needs the term of its lookup, including zero-count batches
/// and repeated acknowledgments or subscriptions.
#[test]
fn catalog_observations_require_their_admission_term() {
    use rvisor_infra_data::{Caller, JobGrant};
    use rvisor_protocol::{Attempt, DataGrant, DataGrantEntry, JobId, PlacementEpoch};
    let (log, server, mut c, dict) = setup_server(ObjectKind::Dict, true, false);
    let svc = server.service();
    let mut create = |kind, name| {
        c.create_or_open(&CreateOrOpenReq::named(kind, "test", name))
            .unwrap()
    };
    let q = create(ObjectKind::Queue, "q").object_id;
    let ring = create(ObjectKind::Ring, "r").object_id;
    let future = create(ObjectKind::Future, "f");
    create(ObjectKind::Counter, "c");
    c.future_subscribe(future.object_id, future.read_token, "sub", 0)
        .unwrap();
    macro_rules! refused {
        ($call:expr) => {{
            svc.recover_leadership().unwrap();
            log.advance_at_barrier.store(true, Ordering::Release);
            let answer = $call;
            assert!(
                matches!(answer, Err(DataError::NotLeader { .. })),
                "{}: {answer:?}",
                stringify!($call)
            );
        }};
    }
    refused!(c.close_session(999));
    refused!(c.delete_object(999));
    refused!(c.ring_append_batch::<&str>(ring, &[], true));
    refused!(c.dict_put::<&str, &str>(dict, &[], true));
    refused!(c.dict_delete::<&str>(dict, &[], true));
    refused!(c.dict_clear(dict, true));
    refused!(c.dict_cas(dict, b"k", Some(b"other"), None, true));
    refused!(c.queue_ack(q, &[999], true));
    for auto_ack in [false, true] {
        refused!(c.queue_get(q, "reader", 1, 0, 60000, auto_ack));
    }
    refused!(c.future_subscribe(future.object_id, future.read_token, "sub", 0));
    refused!(c.future_ack_notification(future.object_id, 999));
    refused!(c.sync_dict_delta("test", "obj", 1, &[]));
    refused!(c.sync_counter_delta("test", "c", 1, &[]));
    refused!(svc.create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Ring, "test", "obj")));

    let req = CreateOrOpenReq::named(ObjectKind::Dict, "test", "obj");
    let mut body = BinWriter::new();
    req.encode(&mut body);
    let grant = JobGrant::new(DataGrant {
        kid: 1,
        job_id: JobId::new(0, 1),
        incarnation: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        worker_id: 1,
        not_after_unix_ms: 10000,
        ephemeral_kinds: 0,
        audience: "data".into(),
        namespace: "test".into(),
        holder: "spiffe://test/worker".into(),
        entries: vec![DataGrantEntry::new(dict, ObjectKind::Dict as u8, 1)],
    });
    refused!(
        svc.dispatch_frame_for_caller(
            0,
            Caller::Job(&grant),
            Opcode::CreateOrOpenObject,
            0,
            1,
            body.into_vec(),
            &mut BinWriter::new()
        )
        .0
    );
    server.shutdown();
}

/// An observation and a nack on one dispatch thread use only their own confirmation flags.
#[test]
fn consecutive_frames_do_not_inherit_observations_or_effects() {
    let (log, server, _, q) = setup_server(ObjectKind::Queue, true, false);
    let svc = server.service();
    let missing = (q + 1).to_le_bytes().to_vec();
    let call = |op, body| svc.dispatch_frame(op, 0, 1, body, &mut BinWriter::new()).0;
    call(Opcode::DeleteObject, missing.clone()).unwrap();
    let mut nack = BinWriter::new();
    nack.write_u64(q);
    nack.write_u32(0);
    log.advance_at_barrier.store(true, Ordering::Release);
    call(Opcode::QueueNack, nack.into_vec()).unwrap();
    svc.recover_leadership().unwrap();
    log.advance_at_barrier.store(true, Ordering::Release);
    assert!(matches!(
        call(Opcode::DeleteObject, missing),
        Err(DataError::NotLeader { .. })
    ));
    server.shutdown();
}

/// An empty put can expire a waiting message so a failed final barrier leaves its outcome
/// unknown, whereas deleting a pending name whose CREATE never committed has no effect and
/// reports the barrier's refusal directly.
#[test]
fn a_failed_barrier_after_an_unlogged_queue_sweep_or_delete_reports_unknown() {
    let (log, server, mut c, q) = setup_server(ObjectKind::Queue, true, false);
    c.queue_put_batch_with_max_wait(q, &["expires"], 10, true)
        .unwrap();
    log.clock_ms.store(20, Ordering::Release);
    let mut body = BinWriter::new();
    body.write_u64(q);
    body.write_u64(0);
    body.write_u32(0);
    log.fail_barrier.store(true, Ordering::Release);
    log.release.store(true, Ordering::Release);
    assert!(matches!(
        join(prepared_frame(
            server.service().clone(),
            Opcode::QueuePut,
            body.into_vec()
        )),
        Err(DataError::Timeout(_))
    ));
    assert!(
        c.queue_get(q, "reader", 1, 0, 1000, false)
            .unwrap()
            .is_empty()
    );
    log.entered.store(false, Ordering::Release);
    log.release.store(false, Ordering::Release);
    let svc = server.service().clone();
    let creator = thread::Builder::new()
        .name("publishing-create".into())
        .spawn(move || {
            svc.create_or_open_internal(CreateOrOpenReq::named(
                ObjectKind::Queue,
                "test",
                "pending",
            ))
        })
        .unwrap();
    wait_for(&log.entered);
    // Give the deleting thread its own barrier signal while the publisher stays parked.
    log.entered.store(false, Ordering::Release);
    let delete = prepared_frame(
        server.service().clone(),
        Opcode::DeleteObject,
        (q + 1).to_le_bytes().to_vec(),
    );
    wait_for(&log.entered);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(delete), Err(DataError::NotLeader { .. })));
    assert_eq!(join(creator).unwrap().object_id, q + 1);
    assert_eq!(log.last_index(), 3);
    server.shutdown();
}

fn named_fetch(svc: Arc<DataService>, ring: u64) -> thread::JoinHandle<Result<(), DataError>> {
    thread::Builder::new()
        .name("prepared-read".into())
        .spawn(move || {
            let mut req = BinWriter::new();
            req.write_u64(ring);
            req.write_str("r");
            req.write_u64(u64::MAX);
            req.write_u32(1);
            req.write_u32(1024);
            req.write_u32(0);
            svc.dispatch_frame(
                Opcode::RingFetch,
                0,
                1,
                req.into_vec(),
                &mut BinWriter::new(),
            )
            .0
        })
        .unwrap()
}

/// A fetch with a named reader on a ring homed in another region is answered by that region,
/// which has moved the cursor. The answer does not rest on this member's catalog, so a change
/// of term here does not drop it: a refusal would have the client fetch again and skip an item.
#[test]
fn a_forwarded_fetch_keeps_its_answer_when_the_term_changes_here() {
    let home = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::new(DataService::in_memory()),
    )
    .unwrap()
    .with_reaper(false)
    .spawn();
    let mut at_home = client(&home);
    let log = Arc::new(ScheduledLog::default());
    log.term.store(1, Ordering::Release);
    let cfg = DataServiceConfig {
        region_name: "away".into(),
        remote_regions: [("local".into(), home.bound_addr().to_string())].into(),
        ..Default::default()
    };
    let svc = Arc::new(
        DataService::open(cfg, log.clone(), Arc::new(MemoryStore::new()), log.clone()).unwrap(),
    );
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .unwrap()
        .with_reaper(false)
        .spawn();
    let mut req = CreateOrOpenReq::named(ObjectKind::Ring, "test", "remote-ring");
    req.consistency = rvisor_infra_data::Consistency::Global;
    req.home_region = "local".into();
    let ring = client(&server).create_or_open(&req).unwrap().object_id;
    let ring_at_home = at_home
        .open_object("test", "remote-ring", None)
        .unwrap()
        .object_id;
    at_home
        .ring_append_batch(ring_at_home, &["a", "b"], true)
        .unwrap();
    at_home.ring_seek(ring_at_home, "r", 0).unwrap();

    let fetch = named_fetch(server.service().clone(), ring);
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    let answer = join(fetch);
    let next = at_home
        .ring_fetch(ring_at_home, "r", u64::MAX, 1, 1024, 0)
        .unwrap()
        .items[0]
        .seq;
    server.shutdown();
    home.shutdown();
    assert!(answer.is_ok(), "{answer:?}");
    assert_eq!(next, 1);
}

/// A forwarded mutation is proposed, applied, and answered by its home region. Skipping the
/// forwarding member's local barrier keeps the home region's answer (both `Ok` and a remote
/// error) when leadership is lost here, while a local unconfirmed mutation still requires the
/// local barrier.
#[test]
fn a_forwarded_add_keeps_its_answer_when_the_barrier_fails_here() {
    let home = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::new(DataService::in_memory()),
    )
    .unwrap()
    .with_reaper(false)
    .spawn();
    let mut at_home = client(&home);
    let (log, svc) = forwarding_member(&home);
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .unwrap()
        .with_reaper(false)
        .spawn();

    let mut req = CreateOrOpenReq::named(ObjectKind::Counter, "test", "remote-counter");
    req.consistency = rvisor_infra_data::Consistency::Global;
    req.home_region = "local".into();
    req.max_val = Some(10);
    let counter = client(&server).create_or_open(&req).unwrap().object_id;
    let counter_at_home = at_home
        .open_object("test", "remote-counter", None)
        .unwrap()
        .object_id;

    log.fail_barrier.store(true, Ordering::Release);
    log.release.store(true, Ordering::Release);

    // 1. Forwarded mutation succeeds at home: home's Ok answer stands without running a local barrier.
    let mut add_ok = BinWriter::new();
    add_ok.write_u64(counter);
    add_ok.write_i64(5);
    let ok_answer = join(prepared_frame(
        server.service().clone(),
        Opcode::CounterAdd,
        add_ok.into_vec(),
    ));
    let ok_bytes = ok_answer.expect("forwarded CounterAdd must keep home's Ok answer");
    let mut r = BinReader::new(&ok_bytes);
    assert_eq!(r.read_i64().unwrap(), 5);
    r.finish().unwrap();
    assert!(
        !log.entered.load(Ordering::Acquire),
        "forwarded mutation must not run the forwarding member's local barrier"
    );
    assert_eq!(at_home.counter_get(counter_at_home, false).unwrap(), 5);

    // 2. Forwarded mutation returns a deterministic error from home: home's error stands.
    let mut add_oob = BinWriter::new();
    add_oob.write_u64(counter);
    add_oob.write_i64(20);
    let err_answer = join(prepared_frame(
        server.service().clone(),
        Opcode::CounterAdd,
        add_oob.into_vec(),
    ));
    assert!(
        matches!(
            err_answer,
            Err(DataError::BoundViolated {
                current_value: 5,
                ..
            })
        ),
        "{err_answer:?}"
    );
    assert!(
        !log.entered.load(Ordering::Acquire),
        "forwarded error must not run the forwarding member's local barrier"
    );
    assert_eq!(at_home.counter_get(counter_at_home, false).unwrap(), 5);

    // 3. A local (non-forwarded) unconfirmed mutation still runs the local barrier and is refused.
    let mut add_missing = BinWriter::new();
    add_missing.write_u64(u64::MAX);
    add_missing.write_i64(1);
    let local_answer = join(prepared_frame(
        server.service().clone(),
        Opcode::CounterAdd,
        add_missing.into_vec(),
    ));
    assert!(
        matches!(local_answer, Err(DataError::NotLeader { .. })),
        "{local_answer:?}"
    );
    assert!(
        log.entered.load(Ordering::Acquire),
        "local unconfirmed mutation must still run the local barrier"
    );

    server.shutdown();
    home.shutdown();
}

/// The same fetch on a ring this member holds: the cursor moved here, so the read is not
/// refused as if nothing had happened; its outcome is unknown.
#[test]
fn a_fetch_that_moved_its_cursor_is_not_refused_as_not_applied() {
    for payload in [
        vec![1],
        vec![1; rvisor_infra_data::DEFAULT_BLOB_SPILL_THRESHOLD + 1],
    ] {
        let (log, server, mut c, ring) = setup_server(ObjectKind::Ring, false, false);
        c.ring_append_batch(ring, &[payload.as_slice(), b"next"], true)
            .unwrap();
        c.ring_seek(ring, "r", 0).unwrap();
        let fetch = named_fetch(server.service().clone(), ring);
        wait_for(&log.entered);
        log.term.store(2, Ordering::Release);
        log.release.store(true, Ordering::Release);
        let answer = join(fetch);
        assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
        let next = c.ring_fetch(ring, "r", u64::MAX, 1, 1024, 0).unwrap();
        assert_eq!(next.items[0].payload, b"next");
        log.advance_at_barrier.store(true, Ordering::Release);
        let anonymous = c.ring_fetch(ring, "", 0, 1, 1024, 0);
        assert!(
            matches!(anonymous, Err(DataError::NotLeader { .. })),
            "{anonymous:?}"
        );
    }
}

/// A linearizable read that found this member a follower is refused, though an election has
/// made it the leader by the time it looks again.
#[test]
fn a_read_that_found_a_follower_is_refused_though_the_member_leads_by_then() {
    let (log, server, _, oid) = setup(ObjectKind::Counter);
    let svc = server.service().clone();
    let read = thread::Builder::new()
        .name("delayed-follower".into())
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
    wait_for(&log.follower_path);
    log.resume_follower.store(true, Ordering::Release);
    assert!(matches!(join(read), Err(DataError::NotLeader { .. })));
    server.shutdown();
}
