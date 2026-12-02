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
        wait_for(|| (node.applied_index() >= end).then_some(()));
        let (idx, value) = node
            .query_state(|sm| (sm.last_applied_index(), counter(sm.service(), 0).unwrap()))
            .unwrap();
        if i == 0 {
            assert_eq!((idx, value), (prefix, 0));
        } else {
            assert_eq!((idx, value), (end, 42));
            services[i].sync_from_log().unwrap();
            assert_eq!(counter(&services[i], FLAG_STALE_OK).unwrap(), 42);
        }
    }
    check_reason(
        &nodes[0].compact_up_to(end).unwrap_err().to_string(),
        bad,
        "truncated",
    );
    assert!(nodes[0].snapshot_index() < bad);
    assert_eq!(counter(&services[leader], 0).unwrap(), 42);
    healthy.transfer_leadership(Some(1), budget).unwrap();
    assert!(nodes[0].is_leader());
    check_reason(
        &counter(&services[0], 0).unwrap_err().to_string(),
        bad,
        "truncated",
    );
    let next = wait_for(|| {
        nodes
            .iter()
            .position(|n| n.is_leader() && n.read_index().is_ok())
    });
    assert_ne!(next, 0);
    assert_eq!(counter(&services[next], 0).unwrap(), 42);
    let other = 3 - next;
    nodes[next]
        .transfer_leadership(Some((other + 1) as u64), budget)
        .unwrap();
    assert_eq!(counter(&services[other], 0).unwrap(), 42);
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
        let stop = node.query_state(|sm| sm.stopped.clone()).unwrap();
        let stop = stop.get().unwrap();
        assert!(!stop.claim_transfer(node.leader_term().0));
    }
}

#[test]
fn snapshot_request_on_stopped_leader_attempts_handoff() {
    let node = nodes(1, &[]).pop().unwrap();
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    let index = node.propose(vec![255]).unwrap().index;
    let log = RaftDataLog::from_node(node.clone());
    let stop = node.query_state(|sm| sm.stopped.clone()).unwrap();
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
    stops_at_second_record(
        ObjectKind::Counter,
        &create_kind(ObjectKind::Ring, u64::MAX),
        "object ID",
    );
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
    stops_at_second_record(ObjectKind::Queue, w.as_slice(), "sequence");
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
    let bad = node.propose(vec![255]).unwrap().index;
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
    let waiter = std::thread::spawn({
        let svc = svc.clone();
        move || {
            let mut out = BinWriter::new();
            let (result, _) = svc.dispatch_frame(Opcode::RingFetch, 0, 41, w.into_vec(), &mut out);
            (result, out.into_vec())
        }
    });
    wait_for(|| (svc.inflight_streams_with_id(41) == 1).then_some(()));
    let bad = node.propose(vec![255]).unwrap().index;
    wait_for(|| waiter.is_finished().then_some(()));
    let (result, body) = waiter.join().unwrap();
    check_reason(&result.unwrap_err().to_string(), bad, "unknown WAL command");
    assert!(body.is_empty());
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
    let waiter = std::thread::spawn({
        let svc = svc.clone();
        move || {
            svc.dispatch_frame(
                Opcode::FutureSubscribe,
                0,
                42,
                w.into_vec(),
                &mut BinWriter::new(),
            )
            .0
        }
    });
    wait_for(|| (svc.inflight_streams_with_id(42) == 1).then_some(()));
    let bad = node.propose(vec![255]).unwrap().index;
    wait_for(|| waiter.is_finished().then_some(()));
    let err = waiter.join().unwrap().unwrap_err();
    assert!(err.outcome_unknown(), "{err}");
    check_reason(&err.to_string(), bad, "unknown WAL command");
}
