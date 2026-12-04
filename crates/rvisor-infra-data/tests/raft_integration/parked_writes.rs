use super::*;

#[test]
fn parked_write_replay_delivers_a_committed_put_once() {
    let (cl, l, fs) = cluster_with_short_write_wait("review-replay");
    let (s, mut c) = service_without_snapshots_or_reaper(&cl, l);
    bound_client_waits(&c);
    let q = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "r", "q"))
        .unwrap()
        .object_id;
    c.queue_put_batch(q, &["seed"], true).unwrap();
    c.queue_get(q, "c", 1, 0, 60_000, true).unwrap();
    let idx = cl.replicas[&l].raft.applied_index();
    set_partitioned(&cl, &fs, true);
    assert!(matches!(
        c.queue_put_batch(q, &["only"], true),
        Err(DataError::Timeout(_))
    ));
    reconnect_and_wait(&cl, &fs, idx, 1);
    let next = fs[0];
    let budget = Duration::from_secs(8);
    cl.replicas[&l]
        .raft_log
        .transfer_leadership(Some(next), budget)
        .unwrap();
    assert_eq!(
        c.queue_peek(q, None, 10, 64, true).unwrap().entries.len(),
        1
    );
    s.service().tick_reaper(); // old leader, now a follower
    cl.replicas[&next]
        .raft_log
        .transfer_leadership(Some(l), budget)
        .unwrap();
    let mut got = Vec::new();
    for _ in 0..2 {
        got.extend(
            c.queue_get(q, "c", 1, 0, 60_000, true)
                .unwrap()
                .into_iter()
                .map(|d| (d.seq, d.payload)),
        );
    }
    assert_eq!(got, vec![(1, b"only".to_vec())]);
}

#[test]
fn parked_write_wakes_a_gate_waiter_for_the_next_poll() {
    let (cl, l, fs) = cluster_with_short_write_wait("review-wake");
    let (s, mut c) = service_without_snapshots_or_reaper(&cl, l);
    bound_client_waits(&c);
    let q = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "r", "c"))
        .unwrap()
        .object_id;
    c.counter_add(q, 1, true).unwrap();
    let idx = cl.replicas[&l].raft.applied_index();
    let mut cas = DataClient::connect_str(&s.bound_addr().to_string()).unwrap();
    bound_client_waits(&cas);
    set_partitioned(&cl, &fs, true);
    let add = thread::spawn(move || c.counter_add(q, 1, true));
    thread::sleep(Duration::from_millis(100));
    let cas = thread::spawn(move || cas.counter_cas(q, 2, 50, true));
    assert!(matches!(add.join().unwrap(), Err(DataError::Timeout(_))));
    reconnect_and_wait(&cl, &fs, idx, 1);
    thread::sleep(Duration::from_millis(500));
    let before_tick = cas.is_finished();
    s.service().tick_reaper(); // rescue the worker before teardown
    assert!(cas.join().unwrap().unwrap().swapped);
    assert!(
        before_tick,
        "CAS still needed a manual tick after quorum recovery"
    );
}

#[test]
fn parked_write_shutdown_releases_the_log() {
    let (cl, l, fs) = cluster_with_short_write_wait("review-drop");
    let (s, mut c) = service_without_snapshots_or_reaper(&cl, l);
    let log = Arc::downgrade(s.service().log());
    bound_client_waits(&c);
    let q = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "r", "drop"))
        .unwrap()
        .object_id;
    c.queue_put_batch(q, &["seed"], true).unwrap();
    set_partitioned(&cl, &fs, true);
    assert!(matches!(
        c.queue_get(q, "c", 1, 0, 60_000, true),
        Err(DataError::Timeout(_))
    ));
    drop(c);
    s.shutdown();
    drop(cl);
    assert!(
        log.upgrade().is_none(),
        "parked removal still owns the service's adapter"
    );
}

#[test]
fn parked_write_serial_set_precedes_the_next_add() {
    let (cl, l, fs) = cluster_with_short_write_wait("review-late-set");
    let mut c = cl.replicas[&l].client();
    bound_client_waits(&c);
    let q = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "r", "s"))
        .unwrap()
        .object_id;
    assert_eq!(c.counter_add(q, 1, true).unwrap(), 1);
    let idx = cl.replicas[&l].raft.applied_index();
    let term = cl.replicas[&l].raft.leader_term();
    set_partitioned(&cl, &fs, true);
    assert!(matches!(
        c.counter_set(q, 20, true),
        Err(DataError::Timeout(_))
    ));
    reconnect_and_wait(&cl, &fs, idx, 1);
    let mut observer = cl.replicas[&fs[0]].client();
    bound_client_waits(&observer);
    let follower = observer.counter_get(q, true).unwrap();
    let reply = c.counter_add(q, 1, true).unwrap();
    assert_eq!(cl.replicas[&l].raft.leader_term(), term);
    assert_eq!((follower, reply), (20, 21));
}

#[test]
fn parked_write_read_index_can_split_a_two_record_proposal() {
    use rvisor_infra_log::raft::{
        MAX_APPEND_ENTRIES_BYTES, PersistAck, RaftCore, RaftCoreConfig, RaftEffect as E,
        RecoveredState, Role,
    };
    use std::collections::VecDeque;
    // Third voter is isolated. Nodes 1 and 2 exchange the unmodified core's own effects.
    fn pump(
        nodes: &mut [RaftCore; 2],
        origin: usize,
        effects: Vec<E>,
        now: u64,
        hold: u64,
        read: &mut Option<u64>,
    ) {
        let mut work: VecDeque<_> = effects.into_iter().map(|e| (origin, e)).collect();
        let limit = Instant::now() + Duration::from_secs(5);
        while let Some((i, eff)) = work.pop_front() {
            assert!(Instant::now() < limit);
            let mut more = vec![];
            let mut target = i;
            match eff {
                E::SendRpc { to: 3, .. } => continue,
                E::SendRpc { to, rpc } => {
                    target = to as usize - 1;
                    nodes[target].handle_rpc(rpc, now, &mut more);
                }
                E::BroadcastRpc { targets, rpc } => {
                    work.extend(targets.into_iter().map(|to| {
                        (
                            i,
                            E::SendRpc {
                                to,
                                rpc: rpc.clone(),
                            },
                        )
                    }));
                }
                E::Persist(req) => {
                    if i == 1 && req.entries.iter().any(|e| e.index >= hold) {
                        continue;
                    }
                    nodes[i].on_persisted(
                        PersistAck {
                            persist_id: req.persist_id,
                        },
                        now,
                        &mut more,
                    );
                }
                E::ApplyCommitted { up_to_index, .. } => {
                    nodes[i].on_applied(up_to_index, &mut more)
                }
                E::CompleteReadIndex { result, .. } => *read = Some(result.unwrap()),
                _ => {}
            }
            work.extend(more.into_iter().map(|e| (target, e)));
        }
    }

    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let group = ClusterConfig::voters_only(vec![(1, addr), (2, addr), (3, addr)]);
    let mut nodes = [1, 2].map(|id| {
        let mut cfg = RaftCoreConfig::new(id);
        cfg.heartbeat_interval_ms = 20;
        cfg.check_quorum_timeout_ms = 480;
        RaftCore::new(cfg, group.clone(), RecoveredState::default(), 0)
    });
    let mut now = 1000;
    let mut read = None;
    let mut e = vec![];
    nodes[0].tick(now, &mut e);
    pump(&mut nodes, 0, e, now, u64::MAX, &mut read);
    assert_eq!(nodes[0].role(), Role::Leader);
    let term = nodes[0].current_term();
    let mut e = vec![];
    let entries = nodes[0]
        .propose_batch(
            vec![vec![1; MAX_APPEND_ENTRIES_BYTES], vec![2]],
            Some(term),
            now,
            &mut e,
        )
        .unwrap();
    let (first, last) = (entries[0].0, entries[1].0);
    pump(&mut nodes, 0, e, now, last, &mut read);
    for _ in 0..250 {
        now += 20;
        for i in 0..2 {
            let mut e = vec![];
            nodes[i].tick(now, &mut e);
            pump(&mut nodes, i, e, now, last, &mut read);
        }
    }
    let mut e = vec![];
    nodes[0].read_index(9, now, &mut e);
    pump(&mut nodes, 0, e, now, last, &mut read);
    assert_eq!(nodes[0].role(), Role::Leader);
    assert_eq!(nodes[0].current_term(), term);
    assert_eq!(
        (nodes[1].applied_index(), nodes[0].commit_index(), read),
        (first, first, Some(first))
    );
    assert_eq!(last, first + 1);
}

#[test]
fn delete_by_follower_handle_after_a_timed_out_create_deletes_the_committed_object() {
    let (cl, leader, followers) = cluster_with_short_write_wait("delete-after-create-timeout");
    let replica = &cl.replicas[&leader];
    let mut publisher = replica.client();
    let mut follower = cl.replicas[&followers[0]].client();
    bound_client_waits(&publisher);
    bound_client_waits(&follower);
    publisher
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "late", "seed"))
        .unwrap();
    let req = CreateOrOpenReq::named(ObjectKind::Dict, "late", "dict");
    let term = replica.raft.leader_term();
    let before = replica.raft.commit_index();
    set_partitioned(&cl, &followers, true);
    let answer = publisher.create_or_open(&req);
    reconnect_and_wait(&cl, &followers, before, 1);
    assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
    let id = follower
        .open_object_with_flags("late", "dict", Some(ObjectKind::Dict), FLAG_STALE_OK)
        .unwrap()
        .object_id;
    let committed = replica.raft.commit_index();
    let deleted = publisher.delete_object(id).unwrap();
    let after_delete = replica.raft.commit_index();
    replica
        .server
        .as_ref()
        .unwrap()
        .service()
        .recover_leadership()
        .unwrap();
    let reopened = publisher.open_object("late", "dict", Some(ObjectKind::Dict));
    assert_eq!(replica.raft.leader_term(), term);
    assert_eq!(
        (deleted, committed, after_delete),
        (true, before + 1, committed + 1)
    );
    assert!(
        matches!(reopened, Err(DataError::NotFound(_))),
        "deleted object must stay absent after recovery, got {reopened:?}"
    );
}

#[test]
fn replay_after_a_lost_create_installs_the_winning_counter_on_the_old_member() {
    let (cl, leader, _) = cluster_with_short_write_wait("replay-lost-create");
    let (_server, mut old) = service_without_snapshots_or_reaper(&cl, leader);
    bound_client_waits(&old);
    let seed = old
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "lost", "seed"))
        .unwrap()
        .object_id;
    cl.wait_all_applied(
        cl.replicas[&leader].raft.commit_index(),
        Duration::from_secs(8),
    );
    let lost = CreateOrOpenReq::named(ObjectKind::Dict, "lost", "dict");
    set_partitioned(&cl, &[leader], true);
    let answer = old.create_or_open(&lost);
    let next = cl
        .wait_for_leader(Duration::from_secs(12), Some(leader))
        .unwrap();
    let mut client = cl.replicas[&next].client();
    bound_client_waits(&client);
    let winner = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "won",
            "counter",
        ))
        .unwrap();
    let id = winner.object_id;
    let added = client.counter_add(id, 7, true).unwrap();
    let retry = client.create_or_open(&lost).unwrap();
    set_partitioned(&cl, &[leader], false);
    cl.wait_all_applied(
        cl.replicas[&next].raft.commit_index(),
        Duration::from_secs(8),
    );
    let mut read = |stale| {
        let flags = if stale { FLAG_STALE_OK } else { 0 };
        (
            old.open_object_with_flags("won", "counter", Some(ObjectKind::Counter), flags)
                .map(|r| r.object_id)
                .map_err(|e| e.status_code()),
            old.counter_get(id, stale).map_err(|e| e.status_code()),
        )
    };
    let follower_read = read(true);
    cl.replicas[&next]
        .raft_log
        .transfer_leadership(Some(leader), Duration::from_secs(5))
        .unwrap();
    assert_eq!(
        cl.wait_for_leader(Duration::from_secs(8), Some(next)),
        Some(leader)
    );
    let leader_read = read(false);
    assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
    assert!(winner.created && retry.created);
    assert_eq!((id, added, retry.object_id), (seed + 1, 7, id + 1));
    assert_eq!(
        (follower_read, leader_read),
        ((Ok(id), Ok(7)), (Ok(id), Ok(7)))
    );
}
