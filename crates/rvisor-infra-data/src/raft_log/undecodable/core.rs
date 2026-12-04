use crate::FLAG_STALE_OK;
use crate::log::LocalWalDataLog;

use super::*;

#[test]
fn malformed_fields_freeze_the_prefix_and_all_snapshot_paths() {
    let mut lock = create_counter(None, None, Consistency::Global);
    lock[9] = ObjectKind::Lock as u8;
    let close = [23, 1, 0, 0, 0, 0, 0, 0, 0];
    let mut unknown_kind = create_counter(None, None, Consistency::Global);
    unknown_kind[9] = 255;
    for (bad, reason) in [
        (vec![255], "unknown WAL command tag 255"),
        (close[..8].to_vec(), "truncated"),
        ([close.as_slice(), &[0]].concat(), "trailing bytes"),
        (unknown_kind, "unknown object kind"),
    ] {
        let mut sm = DataRaftStateMachine::default();
        assert!(sm.apply(5, LeaderTerm(1), &lock).is_empty());
        let previous = sm.encode_snapshot().unwrap();
        let response = sm.apply(7, LeaderTerm(2), &bad);
        assert_eq!(response.first(), Some(&1));
        check_reason(std::str::from_utf8(&response[1..]).unwrap(), 7, reason);
        assert_eq!(sm.apply(8, LeaderTerm(3), &close), response);
        sm.on_leader_noop(LeaderTerm(4));
        assert_eq!(sm.last_applied_index(), 5);
        assert_eq!(sm.last_applied_term(), LeaderTerm(1));
        assert_eq!(sm.applied_bytes(), lock.len() as u64);
        assert_eq!(
            sm.service()
                .capture_snapshot_state(5, LeaderTerm(1))
                .unwrap()
                .encode()
                .unwrap(),
            previous
        );
        check_reason(
            &sm.service()
                .encode_snapshot(7, LeaderTerm(2))
                .unwrap_err()
                .to_string(),
            7,
            reason,
        );
        check_reason(
            &sm.service()
                .restore_snapshot(&previous)
                .unwrap_err()
                .to_string(),
            7,
            reason,
        );
        check_reason(&sm.encode_snapshot().unwrap_err(), 7, reason);
        assert!(sm.begin_async_snapshot().is_none());
        check_reason(&sm.restore_snapshot(&previous).unwrap_err(), 7, reason);
    }
}

#[test]
fn replay_counts_rejections_and_retries_only_the_unapplied_suffix() {
    let log = Arc::new(LocalWalDataLog::in_memory());
    let service = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(0)),
    )
    .unwrap();
    service.start_serving().unwrap();
    for record in [
        create_counter(Some(4), Some(2), Consistency::Global),
        create_counter(Some(2), None, Consistency::Regional),
        create_counter(None, None, Consistency::Global),
        counter_command(12, 1),
    ] {
        log.append(&record).unwrap();
    }
    let bad = log.append(&[255]).unwrap();
    for _ in 0..2 {
        check_reason(
            &service.sync_from_log().unwrap_err().to_string(),
            bad,
            "unknown WAL command tag",
        );
        assert_eq!(counter(&service, 0).unwrap(), 1);
    }
}

#[test]
fn one_stopped_voter_refuses_takeover_and_the_other_two_serve() {
    let set = counter_command(11, 41);
    let nodes = nodes(3, &set);
    let services: Vec<_> = nodes
        .iter()
        .map(|n| service(Arc::new(RaftDataLog::from_node(n.clone()))))
        .collect();
    let mut leader = wait_for(|| {
        nodes
            .iter()
            .position(|n| n.is_leader() && n.read_index().is_ok())
    });
    let budget = Duration::from_secs(5);
    if leader == 0 {
        nodes[0].transfer_leadership(Some(2), budget).unwrap();
        leader = 1;
    }
    let healthy = &nodes[leader];
    for (record, reason) in [
        (
            create_counter(Some(4), Some(2), Consistency::Global),
            "min_val (4) > max_val (2)",
        ),
        (
            create_counter(Some(2), None, Consistency::Regional),
            "require Consistency::Global",
        ),
    ] {
        let receipt = healthy.propose(record).unwrap();
        assert_eq!(receipt.response.first(), Some(&1));
        assert!(
            std::str::from_utf8(&receipt.response[1..])
                .unwrap()
                .contains(reason)
        );
        for node in &nodes {
            wait_for(|| {
                (node.query_state(|sm| sm.last_applied_index()).unwrap() == receipt.index)
                    .then_some(())
            });
        }
    }
    let prefix = healthy
        .propose(create_counter(None, None, Consistency::Global))
        .unwrap()
        .index;
    let bad = healthy.propose(set).unwrap().index;
    let end = healthy.propose(counter_command(12, 1)).unwrap().index;
    for (i, node) in nodes.iter().enumerate() {
        if i == 0 {
            wait_for(|| (node.stopped_at() == Some(bad)).then_some(()));
            assert_eq!(node.applied_index(), prefix);
            assert!(matches!(
                node.query_state(|sm| sm.last_applied_index()),
                Err(RaftError::StateMachineStopped(idx)) if idx == bad
            ));
        } else {
            wait_for(|| (node.applied_index() >= end).then_some(()));
            let (idx, value) = node
                .query_state(|sm| (sm.last_applied_index(), counter(sm.service(), 0).unwrap()))
                .unwrap();
            assert_eq!((idx, value), (end, 42));
            services[i].sync_from_log().unwrap();
            assert_eq!(counter(&services[i], FLAG_STALE_OK).unwrap(), 42);
        }
    }
    assert!(matches!(
        nodes[0].compact_up_to(end),
        Err(RaftError::StateMachineStopped(idx)) if idx == bad
    ));
    assert!(nodes[0].snapshot_index() < bad);
    assert_eq!(counter(&services[leader], 0).unwrap(), 42);
    // Transferring to an explicitly named stopped voter is refused (#2356), and
    // transferring to None picks the healthy peer rather than the stopped voter.
    let other = 3 - leader;
    nodes[leader].transfer_leadership(None, budget).unwrap();
    let next = wait_for(|| {
        nodes
            .iter()
            .position(|n| n.is_leader() && n.read_index().is_ok())
    });
    assert_eq!(next, other);
    assert_eq!(counter(&services[next], 0).unwrap(), 42);
    check_reason(
        &counter(&services[0], FLAG_STALE_OK)
            .unwrap_err()
            .to_string(),
        bad,
        "truncated",
    );
}

#[test]
fn cached_leader_and_committed_proposals_report_the_stop() {
    for batch in [false, true] {
        let bad_record = counter_command(11, 41);
        let node = nodes(1, &bad_record).pop().unwrap();
        wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
        node.propose(create_counter(None, None, Consistency::Global))
            .unwrap();
        let log = Arc::new(RaftDataLog::from_node(node.clone()));
        let stop = node.query_state(|sm| sm.stopped.clone()).unwrap();
        let svc = service(log.clone());
        assert_eq!(counter(&svc, FLAG_STALE_OK).unwrap(), 0);
        let index = node.last_index() + 1;
        let err = if batch {
            log.append_batch(&[bad_record, counter_command(12, 1)])
                .unwrap_err()
        } else {
            log.append(&bad_record).unwrap_err()
        };
        assert!(err.outcome_unknown());
        check_reason(&err.to_string(), index, "truncated");
        check_reason(
            &counter(&svc, FLAG_STALE_OK).unwrap_err().to_string(),
            index,
            "truncated",
        );
        check_reason(
            &log.linearize_barrier().unwrap_err().to_string(),
            index,
            "truncated",
        );
        check_reason(
            &log.replay_from(index).unwrap_err().to_string(),
            index,
            "truncated",
        );
        let end = node.last_index();
        assert!(matches!(log.append(&[255]), Err(DataError::Draining(_))));
        assert_eq!(node.last_index(), end);
        let stop = stop.get().unwrap();
        assert!(!stop.claim_transfer(node.leader_term().0));
    }
}

#[test]
fn snapshot_request_on_stopped_leader_attempts_handoff() {
    let node = nodes(1, &[]).pop().unwrap();
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    let log = RaftDataLog::from_node(node.clone());
    let stop = node.query_state(|sm| sm.stopped.clone()).unwrap();
    let index = propose_bad(&node, vec![255]);
    check_reason(
        &log.check_state().unwrap_err().to_string(),
        index,
        "unknown WAL command",
    );
    assert_eq!(stop.get().unwrap().transfer_term.load(Ordering::Relaxed), 0);
    check_reason(
        &log.state_snapshot().unwrap_err().to_string(),
        index,
        "unknown WAL command",
    );
    assert_eq!(
        stop.get().unwrap().transfer_term.load(Ordering::Relaxed),
        node.leader_term().0
    );
}

#[test]
fn blob_reference_requires_a_valid_tag() {
    for tag in [0x01, 0x02, 0x11] {
        let mut w = BinWriter::new();
        w.write_u8(3);
        w.write_u64(1);
        w.write_u32(1);
        w.write_u8(1);
        w.write_u8(tag);
        w.write_raw(&[0; 32]);
        w.write_u32(1);
        if tag == 0x01 {
            let mut sm = DataRaftStateMachine::default();
            sm.apply(1, LeaderTerm(1), &create_kind(ObjectKind::Ring, 1));
            assert!(sm.apply(2, LeaderTerm(2), w.as_slice()).is_empty());
            assert_eq!(sm.last_applied_index(), 2);
        } else {
            stops_at_second_record(ObjectKind::Ring, w.as_slice(), "blob_tag");
        }
    }
}

#[test]
fn create_requires_representable_successor() {
    let mut sm = DataRaftStateMachine::default();
    assert!(
        sm.apply(1, LeaderTerm(1), &create_kind(ObjectKind::Counter, 1))
            .is_empty()
    );
    let previous = sm.service().encode_snapshot(1, LeaderTerm(1)).unwrap();
    let response = sm.apply(2, LeaderTerm(2), &create_kind(ObjectKind::Ring, u64::MAX));
    assert_eq!(response.first(), Some(&1));
    assert!(
        std::str::from_utf8(&response[1..])
            .unwrap()
            .contains("object ID")
    );
    // Complete record from an existing producer is a deterministic rejection: index is consumed,
    // member does not stop, and subsequent records apply.
    assert_eq!(sm.stopped_at(), None);
    assert_eq!(sm.last_applied_index(), 2);
    assert_eq!(
        sm.service().encode_snapshot(1, LeaderTerm(1)).unwrap(),
        previous
    );
    assert!(
        sm.apply(3, LeaderTerm(2), &create_kind(ObjectKind::Ring, 2))
            .is_empty()
    );
    assert_eq!(sm.last_applied_index(), 3);
}

#[test]
fn future_requires_representable_delivery_successor() {
    let mut w = BinWriter::new();
    w.write_u8(18);
    w.write_u64(1);
    w.write_str("subscriber");
    w.write_u64(u64::MAX);
    let mut sm = DataRaftStateMachine::default();
    assert!(
        sm.apply(1, LeaderTerm(1), &create_kind(ObjectKind::Future, 1))
            .is_empty()
    );
    let previous = sm.service().encode_snapshot(1, LeaderTerm(1)).unwrap();
    let response = sm.apply(2, LeaderTerm(1), w.as_slice());
    assert_eq!(response.first(), Some(&1));
    assert!(
        std::str::from_utf8(&response[1..])
            .unwrap()
            .contains("delivery ID")
    );
    assert_eq!(sm.last_applied_index(), 2);
    assert_eq!(
        sm.service().encode_snapshot(1, LeaderTerm(1)).unwrap(),
        previous
    );
    assert!(
        sm.apply(3, LeaderTerm(1), &create_kind(ObjectKind::Ring, 2))
            .is_empty()
    );
}

#[test]
fn queue_requires_representable_end_sequence() {
    let mut w = BinWriter::new();
    w.write_u8(25);
    w.write_u64(1);
    w.write_u64(u64::MAX);
    w.write_u64(0);
    w.write_u32(1);
    w.write_u8(0);
    w.write_bytes(b"item");
    let mut sm = DataRaftStateMachine::default();
    assert!(
        sm.apply(1, LeaderTerm(1), &create_kind(ObjectKind::Queue, 1))
            .is_empty()
    );
    let previous = sm.service().encode_snapshot(1, LeaderTerm(1)).unwrap();
    let response = sm.apply(2, LeaderTerm(2), w.as_slice());
    assert_eq!(response.first(), Some(&1));
    assert!(
        std::str::from_utf8(&response[1..])
            .unwrap()
            .contains("sequence")
    );
    // Complete record is a deterministic rejection: index is consumed, member does not stop.
    assert_eq!(sm.stopped_at(), None);
    assert_eq!(sm.last_applied_index(), 2);
    assert_eq!(
        sm.service().encode_snapshot(1, LeaderTerm(1)).unwrap(),
        previous
    );
    assert!(
        sm.apply(3, LeaderTerm(2), &create_kind(ObjectKind::Ring, 2))
            .is_empty()
    );
    assert_eq!(sm.last_applied_index(), 3);
}

#[test]
fn live_producers_refuse_exhausted_object_id_and_queue_sequence_before_logging() {
    // 1. Replicated CREATE at next_object_id == REMOTE_ALIAS_ID_BASE is refused before logging; member stays healthy.
    let node = nodes(1, &[]).pop().unwrap();
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    node.propose(create_kind(
        ObjectKind::Counter,
        crate::service::REMOTE_ALIAS_ID_BASE - 1,
    ))
    .unwrap();
    let log = Arc::new(RaftDataLog::from_node(node.clone()));
    let svc = service(log.clone());
    let before = node.last_index();
    let err = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Ring, "ns", "next"))
        .unwrap_err();
    assert!(matches!(err, DataError::InvalidArgument(_)), "{err:?}");
    assert_eq!(node.last_index(), before);
    assert_eq!(node.stopped_at(), None);

    // 2. Replicated durable QueuePut at next_seq == u64::MAX is refused before logging; member stays healthy.
    let node2 = nodes(1, &[]).pop().unwrap();
    wait_for(|| (node2.is_leader() && node2.read_index().is_ok()).then_some(()));
    node2.propose(create_kind(ObjectKind::Queue, 1)).unwrap();
    let mut seed_put = BinWriter::new();
    seed_put.write_u8(25);
    seed_put.write_u64(1);
    seed_put.write_u64(u64::MAX - 1);
    seed_put.write_u64(0);
    seed_put.write_u32(1);
    seed_put.write_u8(0);
    seed_put.write_bytes(b"seed");
    node2.propose(seed_put.into_vec()).unwrap();
    let log2 = Arc::new(RaftDataLog::from_node(node2.clone()));
    let svc2 = service(log2.clone());
    let before2 = node2.last_index();
    let mut put_req = BinWriter::new();
    put_req.write_u64(1);
    put_req.write_u64(0);
    put_req.write_u32(1);
    put_req.write_bytes(b"overflow");
    let mut out = BinWriter::new();
    let err = svc2
        .dispatch_frame(
            Opcode::QueuePut,
            crate::FLAG_DURABLE,
            1,
            put_req.into_vec(),
            &mut out,
        )
        .0
        .unwrap_err();
    assert!(matches!(err, DataError::InvalidArgument(_)), "{err:?}");
    assert_eq!(node2.last_index(), before2);
    assert_eq!(node2.stopped_at(), None);
}

#[test]
fn ping_and_blob_roots_still_succeed_on_a_stopped_member() {
    let (node, svc) = serving_ring();
    let _ = node.propose(vec![255]);
    wait_for(|| node.stopped_at());
    let mut out = BinWriter::new();
    svc.dispatch_frame(Opcode::Ping, 0, 1, 42u64.to_le_bytes().to_vec(), &mut out)
        .0
        .unwrap();
    assert_eq!(out.as_slice().len(), 16);
    assert_eq!(&out.as_slice()[..8], &42u64.to_le_bytes());

    out.clear();
    let mut roots_req = BinWriter::new();
    roots_req.write_raw(&[0u8; 33]);
    roots_req.write_u32(16);
    svc.dispatch_frame(Opcode::BlobRoots, 0, 2, roots_req.into_vec(), &mut out)
        .0
        .unwrap();
}
