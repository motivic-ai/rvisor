use super::*;

/// A grant's raise is a committed record: the member that takes over reads the fence from the
/// group's log before it admits a grant, and a member that does not lead raises nothing.
#[test]
fn a_fence_raised_by_a_grant_holds_on_the_next_leader() {
    let mut cluster = RaftCluster::start_3node("grant-fence", 2_000_000);
    let (job, signed) = signed_grants(&cluster);
    let leader1 = cluster.wait_for_leader(Duration::from_secs(10));
    // A member without its server applies nothing in the background, so what it knows of the
    // fence below is what admitting a grant made it read.
    for (id, replica) in cluster.replicas.iter_mut() {
        if *id != leader1
            && let Some(server) = replica.server.take()
        {
            server.shutdown();
        }
    }
    let first = &cluster.replicas[&leader1].svc;
    first
        .verify_grant(&signed(1), HOLDER)
        .expect("the first placement");
    first
        .verify_grant(&signed(2), HOLDER)
        .expect("the second placement");

    cluster.stop_node(leader1);
    let leader2 = cluster.wait_for_leader(Duration::from_secs(10));
    assert_ne!(leader2, leader1);
    let next = &cluster.replicas[&leader2].svc;
    let err = next.verify_grant(&signed(1), HOLDER).unwrap_err();
    assert!(matches!(err, DataError::FencingTokenStale(_)), "{err:?}");
    assert_eq!(
        next.highest_fence(job),
        Some(JobFence {
            incarnation: 1,
            epoch: 2
        })
    );
    next.verify_grant(&signed(2), HOLDER)
        .expect("the current placement");

    let follower = cluster
        .replicas
        .iter()
        .find(|(id, _)| **id != leader1 && **id != leader2)
        .unwrap()
        .1;
    for epoch in [1, 2, 3] {
        assert!(
            matches!(follower.svc.verify_grant(&signed(epoch), HOLDER), Err(DataError::NotLeader { leader_addr, .. }) if leader_addr == cluster.replicas[&leader2].client_addr)
        );
    }
}

#[test]
fn grant_admission_on_an_isolated_follower_redirects_even_an_equal_pair() {
    let cluster = RaftCluster::start_3node("grant-follower", 2_000_000);
    let (job, signed) = signed_grants(&cluster);
    let leader = cluster.wait_for_leader(Duration::from_secs(10));
    let head = &cluster.replicas[&leader];
    let follower = cluster
        .replicas
        .iter()
        .find(|(id, _)| **id != leader)
        .unwrap()
        .1;
    head.svc.verify_grant(&signed(1), HOLDER).unwrap();
    wait_until(Duration::from_secs(5), "follower learned epoch one", || {
        follower.svc.sync_from_log().unwrap();
        follower
            .svc
            .highest_fence(job)
            .is_some_and(|f| f.epoch == 1)
    });
    follower.raft.set_partitioned(true);
    head.svc.verify_grant(&signed(2), HOLDER).unwrap();
    for epoch in [1, 3] {
        assert!(
            matches!(follower.svc.verify_grant(&signed(epoch), HOLDER), Err(DataError::NotLeader { leader_addr, .. }) if leader_addr == head.client_addr)
        );
    }
}

#[test]
fn grant_admission_on_a_deposed_leader_requires_a_current_barrier() {
    let cluster = RaftCluster::start_3node("grant-old-leader", 2_000_000);
    let (_, signed) = signed_grants(&cluster);
    let leader = cluster.wait_for_leader(Duration::from_secs(10));
    let old = &cluster.replicas[&leader];
    old.svc.verify_grant(&signed(1), HOLDER).unwrap();
    old.raft.set_partitioned(true);
    let mut successor = None;
    wait_until(Duration::from_secs(10), "another majority leader", || {
        successor = cluster
            .replicas
            .iter()
            .find(|(id, member)| {
                **id != leader && member.raft.is_leader() && member.raft.read_index().is_ok()
            })
            .map(|(_, member)| member);
        successor.is_some()
    });
    successor
        .unwrap()
        .svc
        .verify_grant(&signed(2), HOLDER)
        .unwrap();
    assert!(old.raft.is_leader());
    assert!(!old.raft.has_lease());
    let refused = old.svc.verify_grant(&signed(1), HOLDER);
    old.raft.set_partitioned(false);
    assert!(matches!(
        refused,
        Err(DataError::NotLeader { .. } | DataError::Timeout(_))
    ));
}

#[test]
fn grant_ping_on_a_follower_after_the_raise_returns_only_liveness() {
    use rvisor_infra_data::{BinWriter, Caller, FLAG_GRANT, Opcode};
    let cluster = RaftCluster::start_3node("grant-follower-ping", 2_000_000);
    let (job, signed) = signed_grants(&cluster);
    let leader = cluster.wait_for_leader(Duration::from_secs(10));
    let old = &cluster.replicas[&leader];
    let low = old.svc.verify_grant(&signed(1), HOLDER).unwrap();
    let target = *cluster.replicas.keys().find(|id| **id != leader).unwrap();
    old.raft_log
        .transfer_leadership(Some(target), Duration::from_secs(5))
        .unwrap();
    assert_eq!(cluster.wait_for_leader(Duration::from_secs(10)), target);
    cluster.replicas[&target]
        .svc
        .verify_grant(&signed(2), HOLDER)
        .unwrap();
    // The old connection still has its member-local handle after this node becomes a follower.
    wait_until(
        Duration::from_secs(10),
        "follower applied epoch two",
        || {
            !old.raft.is_leader()
                && old
                    .raft
                    .query_state(move |sm| sm.service().highest_fence(job))
                    .unwrap()
                    .is_some_and(|f| f.epoch == 2)
        },
    );
    let ping = || {
        let mut out = BinWriter::new();
        old.svc
            .dispatch_frame_for_caller(
                8,
                Caller::Job(&low),
                Opcode::Ping,
                FLAG_GRANT,
                2,
                123u64.to_le_bytes().to_vec(),
                &mut out,
            )
            .0
            .unwrap();
        assert_eq!(
            out.as_slice(),
            [123u64.to_le_bytes(), 2_000_000u64.to_le_bytes()].concat()
        );
    };
    ping();
    old.svc.sync_from_log().unwrap();
    assert_eq!(old.svc.highest_fence(job).unwrap().epoch, 2);
    ping();
}

#[test]
fn forced_resync_hides_the_snapshot_fence_until_the_suffix_is_applied() {
    use rvisor_infra_data::{BinWriter, Caller, FLAG_GRANT, Opcode};
    let log = Arc::new(PauseOnWalCmdLog::new());
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(100)),
    )
    .unwrap();
    svc.start_serving().unwrap();
    let (job, signed) = placement_grants(&[&svc], vec![]);
    let low = svc.verify_grant(&signed(1), HOLDER).unwrap();
    let snapshot = svc.encode_snapshot(1, log.leader_term()).unwrap();
    svc.verify_grant(&signed(2), HOLDER).unwrap();
    let read = || {
        svc.dispatch_frame_for_caller(
            1,
            Caller::Job(&low),
            Opcode::DictLen,
            FLAG_GRANT,
            1,
            1u64.to_le_bytes().to_vec(),
            &mut BinWriter::new(),
        )
        .0
    };
    assert!(matches!(read(), Err(DataError::FencingTokenStale(_))));
    *log.snapshot.lock().unwrap() = Some((1, snapshot));
    log.state.lock().unwrap().pause_at = Some(LogPause::Replay);
    thread::scope(|scope| {
        let sync = scope.spawn(|| svc.recover_leadership().unwrap());
        log.wait_until_paused(Duration::from_secs(5));
        assert_eq!(svc.highest_fence(job).unwrap().epoch, 1);
        let (tx, rx) = std::sync::mpsc::channel();
        let (start, started) = std::sync::mpsc::channel();
        scope.spawn(move || {
            start.send(()).unwrap();
            tx.send(read()).unwrap()
        });
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let early = rx.recv_timeout(Duration::from_millis(250));
        log.release();
        assert_eq!(sync.join().unwrap(), 2);
        assert!(matches!(
            early,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            Err(DataError::FencingTokenStale(_))
        ));
    });
    log.fail_replay.store(true, Ordering::Relaxed);
    assert!(matches!(svc.recover_leadership(), Err(DataError::Io(_))));
    assert!(matches!(read(), Err(DataError::Draining(_))));
    assert!(matches!(
        svc.verify_grant(&signed(1), HOLDER),
        Err(DataError::Draining(_))
    ));
    svc.sync_from_log().unwrap();
    assert!(matches!(read(), Err(DataError::FencingTokenStale(_))));
}
