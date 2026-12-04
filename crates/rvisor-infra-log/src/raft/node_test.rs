use super::*;

#[test]
fn compact_up_to_waits_for_a_snapshot_write_in_flight() {
    let bound = BoundRaftNode::<NoopStateMachine>::bind_ephemeral().unwrap();
    let cluster = ClusterConfig {
        voters: vec![1],
        learners: Vec::new(),
        addrs: vec![(1, bound.addr)],
    };
    let config = RaftConfig::new(1, cluster, WalDurability::InMemory, None);
    let step_ms = config.election_timeout_max_ms;
    let (node, mut actor) = RaftNode::build(config, NoopStateMachine, Some(bound)).unwrap();

    // A lone voter elects itself; in-memory durability acknowledges inside `drain_effects`.
    let mut effects = Vec::new();
    let mut now_ms = 0;
    while actor.core.applied_index() == 0 {
        now_ms += step_ms;
        assert!(now_ms <= 20 * step_ms, "lone voter never applied an entry");
        actor.core.tick(now_ms, &mut effects);
        actor.drain_effects(now_ms, &mut effects);
    }
    let index = actor.core.applied_index();
    assert_eq!(actor.core.persisted_index(), index);

    // Compact without draining: the snapshot write stays in flight.
    assert!(actor.core.compact(index, Vec::new(), &mut effects).unwrap());
    let persist_id = actor.core.in_flight_snapshot_persist(index).unwrap();
    assert_eq!(actor.core.snapshot_index(), index);
    assert_eq!(actor.core.persisted_snapshot_index(), 0);

    let (exact_tx, exact_rx) = mpsc::sync_channel(1);
    actor.execute_or_defer_compact(index, exact_tx, &mut effects);
    let (beyond_tx, beyond_rx) = mpsc::sync_channel(1);
    actor.execute_or_defer_compact(u64::MAX, beyond_tx, &mut effects);
    assert!(exact_rx.try_recv().is_err(), "answered before the write");
    assert!(beyond_rx.try_recv().is_err(), "answered before the write");
    assert_eq!(node.snapshot_index(), 0);

    actor
        .core
        .on_persisted(PersistAck { persist_id }, now_ms, &mut effects);
    actor.resolve_compact_waiters(persist_id, Ok(()));
    assert_eq!(exact_rx.try_recv().unwrap(), Ok(()));
    assert_eq!(beyond_rx.try_recv().unwrap(), Ok(()));
    assert_eq!(node.snapshot_index(), index);
}

fn take_queued_proposes<S: StateMachine>(actor: &mut RaftActor<S>) -> Vec<QueuedPropose> {
    let mut proposes = Vec::new();
    while let Ok(ev) = actor.event_rx.try_recv() {
        if let ActorEvent::Cmd(NodeCmd::ProposeBatch {
            payloads,
            expected_term,
            unless_refused_since,
            reply,
        }) = ev
        {
            proposes.push(QueuedPropose {
                payloads,
                expected_term,
                unless_refused_since,
                reply,
            });
        }
    }
    proposes
}

fn drain_queued_proposes<S: StateMachine>(
    actor: &mut RaftActor<S>,
    now_ms: u64,
    effects: &mut Vec<RaftEffect>,
) {
    let proposes = take_queued_proposes(actor);
    actor.handle_coalesced_proposals(proposes, now_ms, effects);
    actor.drain_effects(now_ms, effects);
}

#[test]
fn submit_batch_preserves_submission_order() {
    let bound = BoundRaftNode::<NoopStateMachine>::bind_ephemeral().unwrap();
    let cluster = ClusterConfig::voters_only(vec![(1, bound.addr)]);
    let config = RaftConfig::new(1, cluster, WalDurability::InMemory, None);
    let node = RaftNode::spawn(config, NoopStateMachine, Some(bound)).unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !node.is_leader() {
        assert!(Instant::now() < deadline, "lone voter never became leader");
        thread::sleep(Duration::from_millis(5));
    }

    let term = node.leader_term();
    let first = node
        .submit_batch(vec![b"first-a".to_vec(), b"first-b".to_vec()], term)
        .unwrap();
    let second = node.submit_batch(vec![b"second".to_vec()], term).unwrap();

    let r1 = first.wait().unwrap();
    let r2 = second.wait().unwrap();
    assert_eq!(r1.len(), 2);
    assert_eq!(r2.len(), 1);
    assert_eq!(r1[0].index + 1, r1[1].index);
    assert_eq!(r1[1].index + 1, r2[0].index);

    let replayed = node.replay_from(r1[0].index).unwrap();
    let payloads: Vec<&[u8]> = replayed.iter().map(|e| e.payload.as_slice()).collect();
    assert_eq!(
        payloads,
        vec![
            b"first-a".as_slice(),
            b"first-b".as_slice(),
            b"second".as_slice()
        ]
    );
    node.shutdown();
}

/// One drain that holds more than `MAX_APPEND_ENTRIES_BYTES` of proposals is appended in
/// several chunks. The chunks keep the order of submission and every submission gets the
/// receipt of its own entry.
#[test]
fn submit_batch_keeps_order_across_the_chunks_of_one_drain() {
    let bound = BoundRaftNode::<NoopStateMachine>::bind_ephemeral().unwrap();
    let cluster = ClusterConfig::voters_only(vec![(1, bound.addr)]);
    let config = RaftConfig::new(1, cluster, WalDurability::InMemory, None);
    let step_ms = config.election_timeout_max_ms;
    let (node, mut actor) = RaftNode::build(config, NoopStateMachine, Some(bound)).unwrap();

    let mut effects = Vec::new();
    let mut now_ms = 0;
    while actor.core.applied_index() == 0 {
        now_ms += step_ms;
        assert!(now_ms <= 20 * step_ms, "lone voter never applied an entry");
        actor.core.tick(now_ms, &mut effects);
        actor.drain_effects(now_ms, &mut effects);
    }

    // Three of these fit in one chunk and a fourth does not: seven make three chunks.
    let len = MAX_APPEND_ENTRIES_BYTES / 3 - 64;
    let term = actor.core.current_term();
    let pending: Vec<PendingProposal> = (0..7u8)
        .map(|i| node.submit_batch(vec![vec![i; len]], term).unwrap())
        .collect();
    let proposes = take_queued_proposes(&mut actor);
    assert_eq!(proposes.len(), 7);
    actor.handle_coalesced_proposals(proposes, now_ms, &mut effects);
    let appends = effects
        .iter()
        .filter(|e| matches!(e, RaftEffect::Persist(_)))
        .count();
    assert_eq!(appends, 3, "seven proposals of {len} bytes in one drain");
    actor.drain_effects(now_ms, &mut effects);

    let indices: Vec<u64> = pending
        .into_iter()
        .map(|p| {
            let receipts = p.wait_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(receipts.len(), 1);
            receipts[0].index
        })
        .collect();
    assert!(
        indices.windows(2).all(|w| w[0] + 1 == w[1]),
        "receipts out of submission order: {indices:?}"
    );
    for (i, &index) in indices.iter().enumerate() {
        let entry = actor.core.entry_at(index).expect("entry in the log");
        assert_eq!(entry.payload.len(), len);
        assert_eq!(
            entry.payload[0], i as u8,
            "entry {index} holds another payload"
        );
    }
}

#[test]
fn submit_batch_reports_not_leader_stale_term_transfer_stopped_and_leadership_loss() {
    // 1. Follower rejects pre-append with NotLeader; stopped node rejects at submit_batch.
    let b1 = BoundRaftNode::<NoopStateMachine>::bind_ephemeral().unwrap();
    let b2 = BoundRaftNode::<NoopStateMachine>::bind_ephemeral().unwrap();
    let cluster = ClusterConfig::voters_only(vec![(1, b1.addr), (2, b2.addr)]);
    let mut config = RaftConfig::new(1, cluster.clone(), WalDurability::InMemory, None);
    config.default_timeout = Duration::from_millis(5);
    let (node, mut actor) = RaftNode::build(config, NoopStateMachine, Some(b1)).unwrap();

    let mut effects = Vec::new();
    let follower_pending = node
        .submit_batch(vec![b"x".to_vec()], actor.core.current_term())
        .unwrap();
    drain_queued_proposes(&mut actor, 0, &mut effects);
    assert!(matches!(
        follower_pending.wait(),
        Err(RaftError::NotLeader { .. })
    ));

    // 2. Elect node 1 as leader in a 2-node cluster (peer 2 votes, then stays silent so
    //    entries append locally on leader 1 without committing yet).
    let step_ms = 500;
    let mut now_ms = step_ms;
    actor.core.tick(now_ms, &mut effects);
    actor.drain_effects(now_ms, &mut effects);
    let pre_term = LeaderTerm(actor.core.current_term().0 + 1);
    actor.core.handle_rpc(
        RaftRpc::PreVoteResp {
            from: 2,
            term: pre_term,
            vote_granted: true,
        },
        now_ms,
        &mut effects,
    );
    actor.drain_effects(now_ms, &mut effects);
    let elect_term = actor.core.current_term();
    actor.core.handle_rpc(
        RaftRpc::RequestVoteResp {
            from: 2,
            term: elect_term,
            vote_granted: true,
        },
        now_ms,
        &mut effects,
    );
    actor.drain_effects(now_ms, &mut effects);
    assert_eq!(actor.core.role(), Role::Leader);

    // 3. Stale expected_term is rejected pre-append with StaleLeaderTerm.
    let stale = node
        .submit_batch(vec![b"stale".to_vec()], LeaderTerm(elect_term.0 + 1))
        .unwrap();
    drain_queued_proposes(&mut actor, now_ms, &mut effects);
    assert!(matches!(
        stale.wait(),
        Err(RaftError::StaleLeaderTerm { expected, actual })
            if expected == LeaderTerm(elect_term.0 + 1) && actual == elect_term
    ));

    // 4. Two valid proposals append in order without committing yet (peer 2 silent).
    let p1 = node
        .submit_batch(vec![b"in-flight-1".to_vec()], elect_term)
        .unwrap();
    let p2 = node
        .submit_batch(vec![b"in-flight-2".to_vec()], elect_term)
        .unwrap();
    drain_queued_proposes(&mut actor, now_ms, &mut effects);

    // The receive deadline returns the same pending proposal. Step 7 resolves it.
    let pending = node
        .submit_batch(vec![b"timeout".to_vec()], elect_term)
        .unwrap();
    drain_queued_proposes(&mut actor, now_ms, &mut effects);
    let mut kept = pending
        .wait_or_keep()
        .expect_err("still waiting for the second voter");
    assert!(kept.poll().is_none());

    // 6. Leadership transfer in progress rejects new submissions pre-append with NotLeader.
    actor
        .core
        .start_transfer_leadership(Some(2), now_ms, &mut effects)
        .unwrap();
    actor.drain_effects(now_ms, &mut effects);
    let before_transfer = node.refusal_generation();
    let during_transfer = node
        .submit_batch(vec![b"transfer".to_vec()], elect_term)
        .unwrap();
    drain_queued_proposes(&mut actor, now_ms, &mut effects);
    assert!(matches!(
        during_transfer.wait(),
        Err(RaftError::NotLeader { .. })
    ));

    // 6b. The transfer is abandoned: the node leads on in the same term and appends the
    //     next submission pinned to it, although the one before was refused.
    actor.core.abort_transfer_leadership();
    let log_end_before = actor.core.last_log_index();
    assert_eq!(node.refusal_generation(), before_transfer + 1);
    let dependent = node
        .submit_batch_unless_refused_since(
            vec![b"dependent".to_vec()],
            elect_term,
            Some(before_transfer),
        )
        .unwrap();
    drain_queued_proposes(&mut actor, now_ms, &mut effects);
    assert!(matches!(dependent.wait(), Err(RaftError::NotLeader { .. })));
    assert_eq!(actor.core.last_log_index(), log_end_before);
    // A refusal for a dependency is not counted, so one that read the count after the
    // transfer's refusal and before this one is accepted.
    let after_abort = node
        .submit_batch_unless_refused_since(
            vec![b"after-abort".to_vec()],
            elect_term,
            Some(before_transfer + 1),
        )
        .unwrap();
    drain_queued_proposes(&mut actor, now_ms, &mut effects);
    assert!(matches!(
        after_abort.wait_timeout(Duration::from_millis(5)),
        Err(RaftError::Timeout)
    ));
    assert_eq!(actor.core.last_log_index(), log_end_before + 1);

    // 7. Losing leadership after append resolves previously-appended waiters with OutcomeUnknown.
    now_ms += 10;
    actor.core.handle_rpc(
        RaftRpc::AppendEntries {
            term: LeaderTerm(elect_term.0 + 1),
            leader_id: 2,
            prev_log_index: 0,
            prev_log_term: LeaderTerm(0),
            entries: Vec::new(),
            leader_commit: 0,
            read_ctx: 0,
        },
        now_ms,
        &mut effects,
    );
    actor.drain_effects(now_ms, &mut effects);
    assert!(matches!(p1.wait(), Err(RaftError::OutcomeUnknown { .. })));
    assert!(matches!(p2.wait(), Err(RaftError::OutcomeUnknown { .. })));
    assert!(matches!(
        kept.poll(),
        Some(Err(RaftError::OutcomeUnknown { .. }))
    ));

    // 8. Dropping the actor before processing resolves queued handle as OutcomeUnknown,
    //    and subsequent submit_batch after stop/drop returns NodeStopped immediately.
    let orphan = node
        .submit_batch(vec![b"orphan".to_vec()], elect_term)
        .unwrap();
    drop(actor);
    assert!(matches!(
        orphan.wait(),
        Err(RaftError::OutcomeUnknown { .. })
    ));
    assert!(matches!(
        node.submit_batch(vec![b"after-drop".to_vec()], elect_term),
        Err(RaftError::NodeStopped)
    ));
    node.stopped.store(true, Ordering::Release);
    assert!(matches!(
        node.submit_batch(vec![b"stopped".to_vec()], elect_term),
        Err(RaftError::NodeStopped)
    ));
    drop(b2);
}
