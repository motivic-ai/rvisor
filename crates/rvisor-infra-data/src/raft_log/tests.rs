use super::*;
use rvisor_infra_log::raft::{ClusterConfig, RaftConfig, WalDurability};

#[test]
fn an_entry_over_the_log_limit_is_refused_before_it_is_proposed() {
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let cfg = ClusterConfig::voters_only(vec![(1, addr)]);
    let raft_cfg = RaftConfig::new(1, cfg, WalDurability::InMemory, None);
    let node = Arc::new(
        RaftNode::spawn(raft_cfg, DataRaftStateMachine::default(), None).expect("spawn node"),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !node.is_leader() {
        assert!(std::time::Instant::now() < deadline, "lone voter never led");
        std::thread::sleep(Duration::from_millis(5));
    }
    let log = RaftDataLog::from_node(Arc::clone(&node));
    let last = node.last_index();

    let big = vec![0u8; MAX_PROPOSAL_BYTES + 1];
    for err in [
        log.append(&big).unwrap_err(),
        log.append_batch(&[b"ok".to_vec(), big.clone()])
            .unwrap_err(),
        log.append_enqueue(&big).unwrap_err(),
        log.append_enqueue_prefixed(b"p", &big[1..]).unwrap_err(),
        log.append_batch_enqueue(std::slice::from_ref(&big))
            .unwrap_err()
            .into_data_error(),
    ] {
        assert!(
            matches!(err, DataError::InvalidArgument(_)),
            "an oversized entry must be a definite refusal, got {err:?}"
        );
    }
    assert_eq!(node.last_index(), last, "nothing may have been appended");
    assert!(log.pending_proposals.lock().unwrap().is_empty());

    let mut w = crate::BinWriter::with_capacity(MAX_PROPOSAL_BYTES);
    w.write_u8(21);
    w.write_u64(1);
    w.write_u64(60_000);
    w.write_u64(60_000);
    w.write_u32((MAX_PROPOSAL_BYTES - 29) as u32);
    w.write_raw(&vec![b'x'; MAX_PROPOSAL_BYTES - 29]);
    let at_limit = w.into_vec();
    assert_eq!(at_limit.len(), MAX_PROPOSAL_BYTES);
    log.append(&at_limit).expect("an entry at the limit");
    node.shutdown();
}

#[test]
fn enqueue_reports_indices_only_on_commit() {
    use rvisor_infra_log::raft::NoopStateMachine;
    let cfg = ClusterConfig::voters_only(vec![(1, "127.0.0.1:0".parse().unwrap())]);
    let node = Arc::new(
        RaftNode::spawn(
            RaftConfig::new(1, cfg, WalDurability::InMemory, None),
            NoopStateMachine,
            None,
        )
        .unwrap(),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !node.is_leader() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    let log = RaftDataLog::new(node.clone());
    let (single, a) = log.append_enqueue(b"a").unwrap();
    let (prefixed, b) = log.append_enqueue_prefixed(b"b", b"c").unwrap();
    let (batch, c) = log
        .append_batch_enqueue(&[b"d".to_vec(), b"e".to_vec()])
        .unwrap();
    assert_eq!((single, prefixed, batch), (0, 0, vec![0, 0]));
    let first = log.wait_synced_index(a).unwrap();
    assert!(first > 0);
    assert_eq!(log.wait_synced_index(b).unwrap(), first + 1);
    assert_eq!(log.wait_synced_index(c).unwrap(), first + 3);
    node.shutdown();
}

#[test]
fn raft_error_mapping_uses_peer_addr_table_and_fallback() {
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let cfg = ClusterConfig::voters_only(vec![(1, addr)]);
    let raft_cfg = RaftConfig::new(1, cfg, WalDurability::InMemory, None);
    let node = Arc::new(
        RaftNode::spawn(raft_cfg, DataRaftStateMachine::default(), None).expect("spawn node"),
    );

    let mut peers = HashMap::new();
    peers.insert(2, "127.0.0.1:41002".to_string());
    let log = RaftDataLog::from_node(Arc::clone(&node)).with_peer_addrs(peers);

    let err_known = log.map_raft_error(RaftError::NotLeader {
        leader_hint: Some(2),
        current_term: LeaderTerm(3),
    });
    assert!(matches!(
        err_known,
        DataError::NotLeader { ref leader_addr, .. } if leader_addr == "127.0.0.1:41002"
    ));

    let err_fallback = log.map_raft_error(RaftError::NotLeader {
        leader_hint: Some(9),
        current_term: LeaderTerm(4),
    });
    assert!(matches!(
        err_fallback,
        DataError::NotLeader { ref leader_addr, .. } if leader_addr == "node-9"
    ));

    let err_stale = log.map_raft_error(RaftError::StaleLeaderTerm {
        expected: LeaderTerm(1),
        actual: LeaderTerm(5),
    });
    assert!(matches!(err_stale, DataError::NotLeader { .. }));

    assert!(matches!(
        log.map_raft_error(RaftError::Timeout),
        DataError::Timeout(_)
    ));
    assert!(matches!(
        log.map_raft_error(RaftError::NodeStopped),
        DataError::Draining(_)
    ));
    assert!(matches!(
        log.map_raft_error(RaftError::InvalidConfig("bad".into())),
        DataError::InvalidArgument(_)
    ));
    assert!(matches!(
        log.map_raft_error(RaftError::Io("disk".into())),
        DataError::Io(_)
    ));
    assert!(matches!(
        log.map_raft_error(RaftError::Corruption("crc".into())),
        DataError::InternalError(_)
    ));

    // Clean pre-append proposal rejections preserve their definite error class.
    assert!(matches!(
        log.map_propose_error(RaftError::NotLeader {
            leader_hint: Some(2),
            current_term: LeaderTerm(3),
        }),
        DataError::NotLeader { ref leader_addr, .. } if leader_addr == "127.0.0.1:41002"
    ));
    assert!(matches!(
        log.map_propose_error(RaftError::StaleLeaderTerm {
            expected: LeaderTerm(1),
            actual: LeaderTerm(5),
        }),
        DataError::NotLeader { .. }
    ));
    assert!(matches!(
        log.map_propose_error(RaftError::InvalidConfig("bad".into())),
        DataError::InvalidArgument(_)
    ));
    assert!(matches!(
        log.map_propose_error(RaftError::ConfChangeInProgress),
        DataError::InternalError(_)
    ));

    // Post-append or uncertain proposal errors must stay ambiguous Timeouts.
    assert!(matches!(
        log.map_propose_error(RaftError::OutcomeUnknown {
            leader_hint: Some(2),
            current_term: LeaderTerm(4),
        }),
        DataError::Timeout(_)
    ));
    assert!(matches!(
        log.map_propose_error(RaftError::Timeout),
        DataError::Timeout(_)
    ));
    assert!(matches!(
        log.map_propose_error(RaftError::NodeStopped),
        DataError::Timeout(_)
    ));
    assert!(matches!(
        log.map_propose_error(RaftError::Io("disk".into())),
        DataError::Timeout(_)
    ));

    node.shutdown();
}

#[test]
fn snapshot_detects_crc_corruption() {
    let sm = DataRaftStateMachine::default();
    let mut snap = sm.encode_snapshot().expect("encode empty snapshot");
    assert!(snap.len() >= 40);

    let mut restored = DataRaftStateMachine::default();
    restored
        .restore_snapshot(&snap)
        .expect("valid snapshot restores cleanly");

    let last = snap.len() - 1;
    snap[last] ^= 0xFF;
    let err = restored.restore_snapshot(&snap).unwrap_err();
    assert!(err.contains("CRC32C"), "unexpected error: {err}");
}
