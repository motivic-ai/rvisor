use super::*;
use crate::{BinWriter, Consistency, CreateOrOpenReq, FLAG_STALE_OK, ObjectKind, Opcode};
use rvisor_infra_log::raft::{BoundRaftNode, ClusterConfig, RaftConfig, WalDurability};
use std::time::Instant;

fn create_counter(min: Option<i64>, max: Option<i64>, consistency: Consistency) -> Vec<u8> {
    let mut req = CreateOrOpenReq::named(ObjectKind::Counter, "ns", "counter");
    req.min_val = min;
    req.max_val = max;
    req.consistency = consistency;
    create_record(1, req)
}

fn create_record(id: u64, req: CreateOrOpenReq) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u8(1);
    w.write_u64(id);
    req.encode(&mut w);
    w.write_u128(0);
    w.write_u128(0);
    w.into_vec()
}

fn counter_command(tag: u8, value: i64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u8(tag);
    w.write_u64(1);
    w.write_i64(value);
    w.into_vec()
}

fn counter(service: &DataService, flags: u16) -> Result<i64, DataError> {
    let mut out = BinWriter::new();
    service
        .dispatch_frame(
            Opcode::CounterGet,
            flags,
            1,
            1u64.to_le_bytes().to_vec(),
            &mut out,
        )
        .0?;
    Ok(i64::from_le_bytes(out.as_slice().try_into().unwrap()))
}

fn check_reason(message: &str, index: u64, reason: &str) {
    assert!(
        message.contains(&format!("index {index}:")) && message.contains(reason),
        "{message}"
    );
}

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

fn wait_for<T>(mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(result) = poll() {
            return result;
        }
        assert!(Instant::now() < deadline, "timed out waiting for Raft");
        std::thread::sleep(Duration::from_millis(10));
    }
}

type Node = Arc<RaftNode<DataRaftStateMachine>>;

fn nodes(count: usize, truncated: &[u8]) -> Vec<Node> {
    let bounds: Vec<_> = (0..count)
        .map(|_| BoundRaftNode::bind_ephemeral().unwrap())
        .collect();
    let voters = ClusterConfig::voters_only(
        bounds
            .iter()
            .enumerate()
            .map(|(i, b)| ((i + 1) as u64, b.addr))
            .collect(),
    );
    bounds
        .into_iter()
        .enumerate()
        .map(|(i, b)| {
            let cfg = RaftConfig::new(
                (i + 1) as u64,
                voters.clone(),
                WalDurability::InMemory,
                None,
            );
            let sm = DataRaftStateMachine {
                truncate_record: (i == 0).then(|| truncated.to_vec()),
                ..DataRaftStateMachine::default()
            };
            Arc::new(RaftNode::spawn(cfg, sm, Some(b)).unwrap())
        })
        .collect()
}

fn service(log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>) -> DataService {
    DataService::with_raft_log(
        DataServiceConfig::default(),
        log,
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(0)),
    )
    .unwrap()
}

fn propose_bad(node: &Node, payload: Vec<u8>) -> u64 {
    match node.propose(payload) {
        Ok(receipt) => receipt.index,
        Err(RaftError::StateMachineStopped(idx)) => idx,
        Err(other) => panic!("unexpected propose error: {other:?}"),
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

fn create_kind(kind: ObjectKind, id: u64) -> Vec<u8> {
    create_record(id, CreateOrOpenReq::named(kind, "ns", "object"))
}

fn stops_at_second_record(kind: ObjectKind, record: &[u8], reason: &str) {
    let mut sm = DataRaftStateMachine::default();
    assert!(sm.apply(1, LeaderTerm(1), &create_kind(kind, 1)).is_empty());
    let response = sm.apply(2, LeaderTerm(2), record);
    assert_eq!(response.first(), Some(&1));
    check_reason(std::str::from_utf8(&response[1..]).unwrap(), 2, reason);
    assert_eq!(sm.apply(3, LeaderTerm(2), &[255]), response);
    assert_eq!(sm.last_applied_index(), 1);
    assert_eq!(sm.last_applied_term(), LeaderTerm(1));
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

fn serving_ring() -> (Node, Arc<DataService>) {
    let node = nodes(1, &[]).pop().unwrap();
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    node.propose(create_kind(ObjectKind::Ring, 1)).unwrap();
    let svc = service(Arc::new(RaftDataLog::from_node(node.clone())));
    (node, Arc::new(svc))
}

#[test]
fn serving_snapshots_refuse_the_failed_index() {
    let (node, svc) = serving_ring();
    let term = node.leader_term();
    let replacement = svc.encode_snapshot(node.applied_index() + 2, term).unwrap();
    let bad = propose_bad(&node, vec![255]);
    let capture = svc
        .capture_frozen_snapshot(node.applied_index(), term)
        .map(drop);
    let encode = svc.encode_snapshot(node.applied_index(), term).map(drop);
    let restore = svc.restore_snapshot(&replacement);
    assert!(
        capture.is_err() && encode.is_err() && restore.is_err(),
        "capture {capture:?}, encode {encode:?}, restore {restore:?}"
    );
    for err in [
        capture.unwrap_err(),
        encode.unwrap_err(),
        restore.unwrap_err(),
    ] {
        check_reason(&err.to_string(), bad, "unknown WAL command");
    }
}

#[test]
fn parked_dispatch_refuses_a_stop_after_admission() {
    let (node, svc) = serving_ring();
    let mut w = BinWriter::new();
    w.write_u64(1);
    w.write_str("");
    w.write_u64(0);
    w.write_u32(1);
    w.write_u32(0);
    w.write_u32(2000);
    let bad = std::thread::scope(|scope| {
        let svc_ref = &svc;
        let waiter = scope.spawn(move || {
            let mut out = BinWriter::new();
            let (result, _) =
                svc_ref.dispatch_frame(Opcode::RingFetch, 0, 41, w.into_vec(), &mut out);
            (result, out.into_vec())
        });
        wait_for(|| (svc.inflight_streams_with_id(41) == 1).then_some(()));
        let bad = match node.propose(vec![255]) {
            Ok(receipt) => receipt.index,
            Err(RaftError::StateMachineStopped(idx)) => idx,
            Err(other) => panic!("unexpected propose error: {other:?}"),
        };
        let (result, body) = waiter.join().unwrap();
        check_reason(&result.unwrap_err().to_string(), bad, "unknown WAL command");
        assert!(body.is_empty());
        bad
    });
    assert_eq!(node.stopped_at(), Some(bad));
}

#[test]
fn dispatch_keeps_a_stopped_proposal_ambiguous() {
    let node = nodes(1, &counter_command(12, 7)).pop().unwrap();
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    node.propose(create_counter(None, None, Consistency::Global))
        .unwrap();
    let svc = service(Arc::new(RaftDataLog::from_node(node.clone())));
    let mut w = BinWriter::new();
    w.write_u64(1);
    w.write_i64(7);
    let mut out = BinWriter::new();
    let err = svc
        .dispatch_frame(Opcode::CounterAdd, 0, 1, w.into_vec(), &mut out)
        .0
        .unwrap_err();
    assert!(err.outcome_unknown(), "{err}");
    check_reason(&err.to_string(), node.last_index(), "truncated");
}

#[test]
fn parked_subscription_reports_ambiguous_commit_after_stop() {
    let node = nodes(1, &[]).pop().unwrap();
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    node.propose(create_kind(ObjectKind::Future, 1)).unwrap();
    let svc = Arc::new(service(Arc::new(RaftDataLog::from_node(node.clone()))));
    let mut w = BinWriter::new();
    w.write_u64(1);
    w.write_u128(0);
    w.write_str("subscriber");
    w.write_u32(2000);
    std::thread::scope(|scope| {
        let svc_ref = &svc;
        let waiter = scope.spawn(move || {
            svc_ref
                .dispatch_frame(
                    Opcode::FutureSubscribe,
                    0,
                    42,
                    w.into_vec(),
                    &mut BinWriter::new(),
                )
                .0
        });
        wait_for(|| (svc.inflight_streams_with_id(42) == 1).then_some(()));
        let bad = match node.propose(vec![255]) {
            Ok(receipt) => receipt.index,
            Err(RaftError::StateMachineStopped(idx)) => idx,
            Err(other) => panic!("unexpected propose error: {other:?}"),
        };
        let err = waiter.join().unwrap().unwrap_err();
        assert!(err.outcome_unknown(), "{err}");
        check_reason(&err.to_string(), bad, "unknown WAL command");
    });
}

#[test]
fn cancelled_parked_subscription_reports_ambiguous_after_stop() {
    let node = nodes(1, &[]).pop().unwrap();
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    node.propose(create_kind(ObjectKind::Future, 1)).unwrap();
    let svc = Arc::new(service(Arc::new(RaftDataLog::from_node(node.clone()))));
    let mut w = BinWriter::new();
    w.write_u64(1);
    w.write_u128(0);
    w.write_str("subscriber");
    w.write_u32(10_000);
    std::thread::scope(|scope| {
        let svc_ref = &svc;
        let waiter = scope.spawn(move || {
            svc_ref
                .dispatch_frame(
                    Opcode::FutureSubscribe,
                    0,
                    43,
                    w.into_vec(),
                    &mut BinWriter::new(),
                )
                .0
        });
        wait_for(|| (svc.inflight_streams_with_id(43) == 1).then_some(()));
        let bad = propose_bad(&node, vec![255]);
        wait_for(|| (node.stopped_at() == Some(bad)).then_some(()));
        assert!(svc.cancel_stream(43));
        let err = waiter.join().unwrap().unwrap_err();
        assert!(err.outcome_unknown(), "{err:?}");
        check_reason(&err.to_string(), bad, "unknown WAL command");
    });
}

#[test]
fn sync_counter_delta_reports_ambiguous_after_stop() {
    // Truncating WAL_CMD_COUNTER_MERGE_DELTA (tag 13) on the applying voter must return an
    // unknown outcome (Timeout) rather than definite Draining.
    let mut merge_wal = BinWriter::new();
    merge_wal.write_u8(13);
    merge_wal.write_u64(1);
    merge_wal.write_u32(1);
    merge_wal.write_u32(2);
    merge_wal.write_u64(9);
    merge_wal.write_u64(0);
    let node = nodes(1, merge_wal.as_slice()).pop().unwrap();
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    node.propose(create_counter(None, None, Consistency::Regional))
        .unwrap();
    let svc = service(Arc::new(RaftDataLog::from_node(node.clone())));

    let mut req = BinWriter::new();
    req.write_str("ns");
    req.write_str("counter");
    req.write_u32(2);
    req.write_u32(1);
    req.write_u32(2);
    req.write_u64(9);
    req.write_u64(0);
    let mut out = BinWriter::new();
    let err = svc
        .dispatch_frame(Opcode::SyncCounterDelta, 0, 1, req.into_vec(), &mut out)
        .0
        .unwrap_err();
    assert!(err.outcome_unknown(), "{err:?}");
    assert!(out.as_slice().is_empty());
    check_reason(
        &err.to_string(),
        node.last_index(),
        "requires at least 20 bytes",
    );
}

#[test]
fn forwarded_counter_add_reports_ambiguous_after_stop() {
    use crate::error::StatusCode;
    use crate::proto::{CreateOrOpenResp, FrameHeader, read_raw_frame, write_frame};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicI64;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let home_addr = listener.local_addr().unwrap().to_string();
    let home_value = AtomicI64::new(0);

    let west_node = nodes(1, &[]).pop().unwrap();
    wait_for(|| (west_node.is_leader() && west_node.read_index().is_ok()).then_some(()));

    let mut cfg = DataServiceConfig {
        region_name: "west".into(),
        region_id: 2,
        ..DataServiceConfig::default()
    };
    cfg.remote_regions.insert("east".into(), home_addr);
    let west_svc = DataService::with_raft_log(
        cfg,
        Arc::new(RaftDataLog::from_node(west_node.clone())),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(0)),
    )
    .unwrap();

    std::thread::scope(|scope| {
        let west_node_ref = &west_node;
        let home_value_ref = &home_value;
        let server = scope.spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut buf = Vec::new();
            while let Some(raw) = read_raw_frame(&mut stream, &mut buf).unwrap() {
                let opcode = Opcode::from_u16(raw.opcode).unwrap();
                let mut reply = BinWriter::new();
                match opcode {
                    Opcode::CreateOrOpenObject => {
                        let resp = CreateOrOpenResp {
                            object_id: 77,
                            kind: ObjectKind::Counter,
                            consistency: Consistency::Global,
                            created: true,
                            read_token: 0,
                            write_token: 0,
                        };
                        resp.encode(&mut reply);
                    }
                    Opcode::CounterAdd => {
                        let mut r = crate::BinReader::new(&buf);
                        let _oid = r.read_u64().unwrap();
                        let delta = r.read_i64().unwrap();
                        let new_val = home_value_ref.fetch_add(delta, Ordering::SeqCst) + delta;
                        // Stop the forwarding member AFTER home has applied the mutation,
                        // before sending back the Ok reply.
                        let bad = propose_bad(west_node_ref, vec![255]);
                        wait_for(|| (west_node_ref.stopped_at() == Some(bad)).then_some(()));
                        reply.write_i64(new_val);
                    }
                    other => panic!("unexpected forwarded opcode: {other:?}"),
                }
                let hdr = FrameHeader::response(opcode, StatusCode::Ok, raw.stream_id, 0);
                write_frame(&mut stream, &hdr, reply.as_slice()).unwrap();
                if opcode == Opcode::CounterAdd {
                    break;
                }
            }
        });

        let mut create_req = CreateOrOpenReq::named(ObjectKind::Counter, "ns", "global-c");
        create_req.consistency = Consistency::Global;
        create_req.home_region = "east".into();
        let mut cw = BinWriter::new();
        create_req.encode(&mut cw);
        let mut out = BinWriter::new();
        west_svc
            .dispatch_frame(Opcode::CreateOrOpenObject, 0, 1, cw.into_vec(), &mut out)
            .0
            .unwrap();
        let mut rr = crate::BinReader::new(out.as_slice());
        let created = CreateOrOpenResp::decode(&mut rr).unwrap();

        let mut add_w = BinWriter::new();
        add_w.write_u64(created.object_id);
        add_w.write_i64(7);
        out.clear();
        let err = west_svc
            .dispatch_frame(Opcode::CounterAdd, 0, 2, add_w.into_vec(), &mut out)
            .0
            .unwrap_err();
        server.join().unwrap();

        assert_eq!(home_value.load(Ordering::SeqCst), 7);
        assert!(
            err.outcome_unknown(),
            "applied forwarded write must not return definite error: {err:?}"
        );
        assert!(out.as_slice().is_empty());
    });
}

struct HookBlobStore {
    inner: MemoryStore,
    on_get: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl HookBlobStore {
    fn new() -> Self {
        Self {
            inner: MemoryStore::new(),
            on_get: Mutex::new(None),
        }
    }

    fn arm_on_get(&self, f: impl FnOnce() + Send + 'static) {
        *self.on_get.lock().unwrap() = Some(Box::new(f));
    }
}

impl rvisor_blob::BlobStore for HookBlobStore {
    fn put(
        &self,
        id: &rvisor_blob::BlobId,
        data: &[u8],
    ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
        self.inner.put(id, data)
    }

    fn get(&self, id: &rvisor_blob::BlobId) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        let hook = self.on_get.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
        self.inner.get(id)
    }

    fn get_range(
        &self,
        id: &rvisor_blob::BlobId,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        self.inner.get_range(id, offset, len)
    }

    fn head(
        &self,
        id: &rvisor_blob::BlobId,
    ) -> Result<Option<rvisor_blob::BlobMeta>, rvisor_blob::BlobError> {
        self.inner.head(id)
    }

    fn delete(
        &self,
        id: &rvisor_blob::BlobId,
        expected_version: Option<&str>,
    ) -> Result<bool, rvisor_blob::BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(
        &self,
        class: Option<rvisor_blob::BlobClass>,
    ) -> Result<Vec<(rvisor_blob::BlobId, rvisor_blob::BlobMeta)>, rvisor_blob::BlobError> {
        self.inner.list(class)
    }
}

struct HookClock {
    on_now: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl HookClock {
    fn new() -> Self {
        Self {
            on_now: Mutex::new(None),
        }
    }

    fn arm_on_now(&self, f: impl FnOnce() + Send + 'static) {
        *self.on_now.lock().unwrap() = Some(Box::new(f));
    }
}

impl crate::util::Clock for HookClock {
    fn now_ms(&self) -> u64 {
        let hook = self.on_now.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
        1000
    }
}

#[test]
fn leased_queue_get_returns_draining_and_gives_back_item_after_stop() {
    let node = nodes(1, &[]).pop().unwrap();
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    node.propose(create_kind(ObjectKind::Queue, 1)).unwrap();
    let blobs = Arc::new(HookBlobStore::new());
    let cfg = DataServiceConfig {
        blob_spill_threshold: 0,
        ..DataServiceConfig::default()
    };
    let svc = DataService::with_raft_log(
        cfg,
        Arc::new(RaftDataLog::from_node(node.clone())),
        blobs.clone(),
        Arc::new(ManualClock::new(1000)),
    )
    .unwrap();

    let mut put = BinWriter::new();
    put.write_u64(1);
    put.write_u64(0);
    put.write_u32(1);
    put.write_bytes(b"payload");
    let mut out = BinWriter::new();
    svc.dispatch_frame(
        Opcode::QueuePut,
        crate::FLAG_DURABLE,
        1,
        put.into_vec(),
        &mut out,
    )
    .0
    .unwrap();

    let node_stop = node.clone();
    blobs.arm_on_get(move || {
        let bad = propose_bad(&node_stop, vec![255]);
        wait_for(|| (node_stop.stopped_at() == Some(bad)).then_some(()));
    });

    // Non-auto-ack QueueGet leases the item, reads its spilled payload (triggering stop), and
    // must give the item back and return definite Draining rather than Timeout.
    let mut get = BinWriter::new();
    get.write_u64(1);
    get.write_str("consumer-a");
    get.write_u32(1);
    get.write_u32(0);
    get.write_u64(30_000);
    get.write_u8(0);
    out.clear();
    let err = svc
        .dispatch_frame(Opcode::QueueGet, 0, 2, get.into_vec(), &mut out)
        .0
        .unwrap_err();
    assert!(
        matches!(err, DataError::Draining(_)),
        "expected Draining for refused leased delivery, got {err:?}"
    );
    assert!(out.as_slice().is_empty());
    // Verify the item was returned to ready (not left hidden in in_flight).
    let (ready, in_flight) = svc.queue_counts_for_test(1);
    assert_eq!((ready, in_flight), (1, 0));
}

#[test]
fn direct_ready_ring_fetch_refuses_stop_during_blob_read() {
    let node = nodes(1, &[]).pop().unwrap();
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    node.propose(create_kind(ObjectKind::Ring, 1)).unwrap();
    let blobs = Arc::new(HookBlobStore::new());
    let cfg = DataServiceConfig {
        blob_spill_threshold: 0,
        ..DataServiceConfig::default()
    };
    let svc = DataService::with_raft_log(
        cfg,
        Arc::new(RaftDataLog::from_node(node.clone())),
        blobs.clone(),
        Arc::new(ManualClock::new(1000)),
    )
    .unwrap();

    let mut append = BinWriter::new();
    append.write_u64(1);
    append.write_u32(1);
    append.write_bytes(b"prefix");
    let mut out = BinWriter::new();
    svc.dispatch_frame(
        Opcode::RingAppend,
        crate::FLAG_DURABLE,
        1,
        append.into_vec(),
        &mut out,
    )
    .0
    .unwrap();

    let node_stop = node.clone();
    blobs.arm_on_get(move || {
        let bad = propose_bad(&node_stop, vec![255]);
        wait_for(|| (node_stop.stopped_at() == Some(bad)).then_some(()));
    });

    let mut fetch = BinWriter::new();
    fetch.write_u64(1);
    fetch.write_str("");
    fetch.write_u64(0);
    fetch.write_u32(1);
    fetch.write_u32(0);
    fetch.write_u32(0);
    out.clear();
    let res = svc
        .try_ring_fetch_or_park(
            crate::auth::Caller::None,
            FLAG_STALE_OK,
            fetch.as_slice(),
            &mut out,
            |_, _, _, _, _, _, _| -> Result<_, ()> { unreachable!("ready fetch must not park") },
        )
        .unwrap();
    let Err(err) = res else {
        panic!("expected Draining when member stops during direct ready blob read");
    };
    assert!(
        matches!(err, DataError::Draining(_)),
        "expected Draining when member stops during direct ready blob read, got {err:?}"
    );
    assert!(out.as_slice().is_empty());
    check_reason(
        &err.to_string(),
        node.stopped_at().unwrap(),
        "unknown WAL command",
    );
}

#[test]
fn serving_restore_refuses_stop_during_decode() {
    // Build a valid replacement snapshot containing a Queue (whose decode calls clock.now_ms())
    // and Counter value 99 at a higher index.
    let donor = DataService::in_memory();
    let mut cw = BinWriter::new();
    CreateOrOpenReq::named(ObjectKind::Counter, "ns", "counter").encode(&mut cw);
    donor
        .dispatch_frame(
            Opcode::CreateOrOpenObject,
            0,
            1,
            cw.into_vec(),
            &mut BinWriter::new(),
        )
        .0
        .unwrap();
    let mut qw = BinWriter::new();
    CreateOrOpenReq::named(ObjectKind::Queue, "ns", "q").encode(&mut qw);
    donor
        .dispatch_frame(
            Opcode::CreateOrOpenObject,
            0,
            2,
            qw.into_vec(),
            &mut BinWriter::new(),
        )
        .0
        .unwrap();
    let mut add = BinWriter::new();
    add.write_u64(1);
    add.write_i64(99);
    donor
        .dispatch_frame(
            Opcode::CounterAdd,
            crate::FLAG_DURABLE,
            3,
            add.into_vec(),
            &mut BinWriter::new(),
        )
        .0
        .unwrap();
    let replacement = donor.encode_snapshot(10, LeaderTerm(1)).unwrap();

    // Target serving service on a 1-voter Raft node with counter value 1 and a HookClock.
    let node = nodes(1, &[]).pop().unwrap();
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    node.propose(create_counter(None, None, Consistency::Global))
        .unwrap();
    node.propose(counter_command(12, 1)).unwrap();
    let clock = Arc::new(HookClock::new());
    let svc = DataService::with_raft_log(
        DataServiceConfig::default(),
        Arc::new(RaftDataLog::from_node(node.clone())),
        Arc::new(MemoryStore::new()),
        clock.clone(),
    )
    .unwrap();

    let node_stop = node.clone();
    clock.arm_on_now(move || {
        let bad = propose_bad(&node_stop, vec![255]);
        wait_for(|| (node_stop.stopped_at() == Some(bad)).then_some(()));
    });

    let err = svc.restore_snapshot(&replacement).unwrap_err();
    assert!(
        matches!(err, DataError::Draining(_)),
        "expected Draining when member stops during restore decode, got {err:?}"
    );
    check_reason(
        &err.to_string(),
        node.stopped_at().unwrap(),
        "unknown WAL command",
    );
    // Catalog must remain untouched (counter still 1, not replaced by 99).
    let raw_snap = svc
        .capture_snapshot_state(node.applied_index(), node.leader_term())
        .unwrap()
        .encode()
        .unwrap();
    let check_svc = DataService::in_memory();
    check_svc.restore_snapshot(&raw_snap).unwrap();
    assert_eq!(counter(&check_svc, 0).unwrap(), 1);
}

struct FailingPutBlobStore;

impl rvisor_blob::BlobStore for FailingPutBlobStore {
    fn put(
        &self,
        _id: &rvisor_blob::BlobId,
        _data: &[u8],
    ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
        Err(rvisor_blob::BlobError::Io(std::io::Error::other(
            "injected blob write failure",
        )))
    }

    fn get(&self, _id: &rvisor_blob::BlobId) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        Err(rvisor_blob::BlobError::Io(std::io::Error::other(
            "injected blob read failure",
        )))
    }

    fn get_range(
        &self,
        _id: &rvisor_blob::BlobId,
        _offset: u64,
        _len: usize,
    ) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        Err(rvisor_blob::BlobError::Io(std::io::Error::other(
            "injected blob read failure",
        )))
    }

    fn head(
        &self,
        _id: &rvisor_blob::BlobId,
    ) -> Result<Option<rvisor_blob::BlobMeta>, rvisor_blob::BlobError> {
        Ok(None)
    }

    fn delete(
        &self,
        _id: &rvisor_blob::BlobId,
        _expected_version: Option<&str>,
    ) -> Result<bool, rvisor_blob::BlobError> {
        Ok(false)
    }

    fn list(
        &self,
        _class: Option<rvisor_blob::BlobClass>,
    ) -> Result<Vec<(rvisor_blob::BlobId, rvisor_blob::BlobMeta)>, rvisor_blob::BlobError> {
        Ok(Vec::new())
    }
}

#[test]
fn broken_blob_store_stops_raft_state_machine_on_malformed_spilling_record() {
    // 1. Direct state-machine apply: malformed spilling records stop at that index
    //    instead of returning a blob storage error and advancing last_applied_index.
    let mut bad_ring = BinWriter::new();
    bad_ring.write_u8(3); // WAL_CMD_RING_APPEND
    bad_ring.write_u64(1);
    bad_ring.write_u32(1);
    bad_ring.write_u8(0);
    bad_ring.write_bytes(b"would-spill");
    bad_ring.write_u8(0xAA); // trailing garbage byte

    let mut bad_tx = BinWriter::new();
    bad_tx.write_u8(10); // WAL_CMD_DICT_TX
    bad_tx.write_u64(1);
    bad_tx.write_u64(100);
    bad_tx.write_u32(2);
    bad_tx.write_u8(1); // Put
    bad_tx.write_bytes(b"k1");
    bad_tx.write_u8(0);
    bad_tx.write_bytes(b"would-spill");
    bad_tx.write_u8(99); // invalid op
    bad_tx.write_bytes(b"k2");

    for (kind, bad, reason) in [
        (ObjectKind::Ring, bad_ring.into_vec(), "trailing bytes"),
        (
            ObjectKind::Dict,
            bad_tx.into_vec(),
            "invalid WAL_CMD_DICT_TX op 99",
        ),
    ] {
        let mut sm =
            DataRaftStateMachine::with_blob_store_for_test(Arc::new(FailingPutBlobStore), 0);
        let create = create_kind(kind, 1);
        assert!(sm.apply(1, LeaderTerm(1), &create).is_empty());
        let resp = sm.apply(2, LeaderTerm(1), &bad);
        assert_eq!(sm.stopped_at(), Some(2));
        assert_eq!(sm.last_applied_index(), 1);
        assert_eq!(resp.first(), Some(&1));
        check_reason(std::str::from_utf8(&resp[1..]).unwrap(), 2, reason);
    }

    // 2. Valid spilling record with broken blob store returns a storage error without stopping.
    let mut valid_ring = BinWriter::new();
    valid_ring.write_u8(3); // WAL_CMD_RING_APPEND
    valid_ring.write_u64(1);
    valid_ring.write_u32(1);
    valid_ring.write_u8(0);
    valid_ring.write_bytes(b"would-spill");
    let mut sm = DataRaftStateMachine::with_blob_store_for_test(Arc::new(FailingPutBlobStore), 0);
    assert!(
        sm.apply(1, LeaderTerm(1), &create_kind(ObjectKind::Ring, 1))
            .is_empty()
    );
    let resp = sm.apply(2, LeaderTerm(1), valid_ring.as_slice());
    assert_eq!(sm.stopped_at(), None);
    assert_eq!(sm.last_applied_index(), 2);
    assert_eq!(resp.first(), Some(&1));
    let msg = std::str::from_utf8(&resp[1..]).unwrap();
    assert!(msg.contains("blob store error"), "{msg}");

    // 3. Full 1-node RaftNode with broken blob store stops at the malformed spilling record's index.
    let bound = BoundRaftNode::bind_ephemeral().unwrap();
    let voters = ClusterConfig::voters_only(vec![(1, bound.addr)]);
    let mut cfg = RaftConfig::new(1, voters, WalDurability::InMemory, None);
    cfg.heartbeat_interval_ms = 25;
    cfg.election_timeout_min_ms = 120;
    cfg.election_timeout_max_ms = 220;
    let node = Arc::new(
        RaftNode::spawn(
            cfg,
            DataRaftStateMachine::with_blob_store_for_test(Arc::new(FailingPutBlobStore), 0),
            Some(bound),
        )
        .unwrap(),
    );
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    node.propose(create_kind(ObjectKind::Ring, 1)).unwrap();

    let mut bad_ring_raft = BinWriter::new();
    bad_ring_raft.write_u8(3);
    bad_ring_raft.write_u64(1);
    bad_ring_raft.write_u32(1);
    bad_ring_raft.write_u8(0);
    bad_ring_raft.write_bytes(b"would-spill");
    bad_ring_raft.write_u8(0xAA);
    let bad_index = propose_bad(&node, bad_ring_raft.into_vec());
    wait_for(|| (node.stopped_at() == Some(bad_index)).then_some(()));
    node.shutdown();
}
