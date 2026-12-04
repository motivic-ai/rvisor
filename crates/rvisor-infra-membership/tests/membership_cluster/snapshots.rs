use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::WalDurability;
use rvisor_infra_membership::{
    DepartureReason, GroupId, Locality, MembershipClient, MembershipConfig, MembershipError,
    MembershipEvent, ReplicaEndpoint, ReplicaRole, WorkerStatus,
};
use rvisor_protocol::{JoinRequest, LeaseTerm, WorkerId};

use crate::harness::{MembershipCluster, make_join_request};

// --- Test 5: Snapshot compaction + InstallSnapshot to new learner preserves worker table & group directory ---

#[test]
fn snapshot_compaction_and_install_snapshot_to_new_replica() {
    let mut cluster = MembershipCluster::start_3node(
        "install-snapshot",
        WalDurability::WriteOnly,
        MembershipConfig::default(),
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");

    // 1. Join 20 workers via join_batch + individual joins.
    let batch: Vec<(JoinRequest, Locality)> = (1..=16u8)
        .map(|i| {
            (
                make_join_request(
                    &format!("snap-w-{i:02}"),
                    14_000 + u16::from(i),
                    i % 2 == 0,
                    i,
                ),
                Locality::new(
                    "eu-west-1",
                    format!("eu-west-1{}", if i % 2 == 0 { "a" } else { "b" }),
                    "vpc-eu",
                ),
            )
        })
        .collect();
    let batch_out = leader.join_batch(batch).expect("join_batch 16");
    assert_eq!(batch_out.len(), 16);

    for i in 17..=20u8 {
        leader
            .join_with_locality(
                make_join_request(&format!("snap-w-{i:02}"), 14_000 + u16::from(i), true, i),
                Locality::new("eu-west-1", "eu-west-1c", "vpc-eu"),
            )
            .expect("join extra");
    }

    // Mark 3 draining, 2 cloud-terminated, and rejoin 2 identities (bumping LeaseTerm).
    leader
        .mark_draining(2, LeaseTerm(2), 45_000)
        .expect("drain 2");
    leader
        .mark_draining(3, LeaseTerm(3), 60_000)
        .expect("drain 3");
    leader
        .mark_draining(4, LeaseTerm(4), 75_000)
        .expect("drain 4");
    leader.mark_cloud_terminated(5).expect("terminate 5");
    leader.mark_cloud_terminated(6).expect("terminate 6");
    let rejoined1 = leader
        .join_with_locality(
            make_join_request("snap-w-01", 14_501, false, 1),
            Locality::new("eu-west-1", "eu-west-1a", "vpc-eu"),
        )
        .expect("rejoin 1");
    assert_eq!(rejoined1.response.worker_id, 1);
    assert_eq!(rejoined1.response.lease_term, LeaseTerm(21));

    // Populate 4 group directory entries.
    let g_shard = GroupId::log_shard(9);
    let g_vol = GroupId::volume(777);
    let g_mem = GroupId::membership();
    let g_reg = GroupId::registry(0);
    for (gid, base_port) in [
        (g_shard, 7000u16),
        (g_vol, 7100),
        (g_mem, 7200),
        (g_reg, 7300),
    ] {
        leader
            .set_group_replicas(
                gid,
                vec![
                    ReplicaEndpoint {
                        node_id: 1,
                        raft_addr: format!("10.9.0.1:{base_port}"),
                        client_addr: format!("10.9.0.1:{}", base_port + 1),
                        region_id: "eu-west-1".into(),
                        az_id: "eu-west-1a".into(),
                        role: ReplicaRole::Voter,
                    },
                    ReplicaEndpoint {
                        node_id: 2,
                        raft_addr: format!("10.9.0.2:{base_port}"),
                        client_addr: format!("10.9.0.2:{}", base_port + 1),
                        region_id: "eu-west-1".into(),
                        az_id: "eu-west-1b".into(),
                        role: ReplicaRole::Voter,
                    },
                ],
            )
            .expect("set group replicas");
    }

    // 2. Compact leader Raft log into a durable RVMS snapshot!
    leader.compact().expect("compact leader");
    assert!(
        leader.snapshot_index() > 0,
        "leader snapshot_index must advance after compact"
    );

    // 3. Commit additional mutations AFTER compaction (verifies snapshot + suffix replay).
    let post_join = leader
        .join_with_locality(
            make_join_request("snap-w-post-compact", 14_999, false, 21),
            Locality::new("eu-west-1", "eu-west-1a", "vpc-eu"),
        )
        .expect("post compact join");
    assert_eq!(post_join.response.worker_id, 21);
    assert_eq!(post_join.response.lease_term, LeaseTerm(22));

    let g_egress = GroupId::egress_pool(3);
    let target_idx = leader
        .set_group_replicas(
            g_egress,
            vec![ReplicaEndpoint {
                node_id: 3,
                raft_addr: "10.9.0.3:7400".into(),
                client_addr: "10.9.0.3:7401".into(),
                region_id: "eu-west-1".into(),
                az_id: "eu-west-1c".into(),
                role: ReplicaRole::Voter,
            }],
        )
        .expect("post compact set group");

    // 4. Add a brand-new blank replica (node 4) -> MUST receive InstallSnapshot + suffix!
    let addr4 = cluster.spawn_blank_learner(4);
    leader.add_learner(4, addr4).expect("add learner 4");
    leader
        .wait_learner_caught_up(4, target_idx, Duration::from_secs(5))
        .expect("learner 4 caught up via InstallSnapshot");
    cluster.wait_all_applied(&[4], target_idx, Duration::from_secs(5));

    let node4 = Arc::clone(&cluster.nodes[&4]);
    assert!(
        node4.snapshot_index() > 0,
        "brand-new replica must install snapshot (snapshot_index={})",
        node4.snapshot_index()
    );

    // Verify node 4's worker table and group directory match the leader identically!
    let leader_workers = leader.list_workers(true).expect("leader workers");
    let node4_workers = node4.list_workers_local(true).expect("node4 workers");
    assert_eq!(node4_workers, leader_workers);
    assert_eq!(node4_workers.len(), 21);
    assert_eq!(
        node4.get_worker_local(2).unwrap().unwrap().status,
        WorkerStatus::Draining {
            drain_until_ms: 45_000
        }
    );
    assert_eq!(
        node4.get_worker_local(5).unwrap().unwrap().status,
        WorkerStatus::Departed {
            reason: DepartureReason::CloudTerminated
        }
    );
    assert_eq!(
        node4.get_worker_local(1).unwrap().unwrap().lease_term,
        LeaseTerm(21)
    );

    let leader_groups = leader.list_groups().expect("leader groups");
    let node4_groups = node4.list_groups_local().expect("node4 groups");
    assert_eq!(node4_groups, leader_groups);
    assert_eq!(node4_groups.len(), 5);

    // Promote node 4 to voter and confirm it participates cleanly in future commits.
    leader.promote_learner(4).expect("promote learner 4");
    let w22 = leader
        .join(make_join_request("snap-w-22", 15_000, false, 22))
        .expect("post promote join");
    assert_eq!(w22.response.worker_id, 22);
    assert_eq!(w22.response.lease_term, LeaseTerm(23));
    cluster.wait_all_applied(&[4], w22.raft_index, Duration::from_secs(5));
    assert_eq!(node4.get_worker_local(22).unwrap(), Some(w22.record));
}

// --- Test 13 (Major #7): InstallSnapshot on lagging follower disconnects subscriber & fires departure hook ---

#[test]
fn install_snapshot_on_lagging_follower_disconnects_subscriber_and_fires_departure_hook() {
    let cluster = MembershipCluster::start_3node(
        "snap-evict",
        WalDurability::WriteOnly,
        MembershipConfig::default(),
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let follower_id = cluster.follower_id(leader.node_id());
    let follower = Arc::clone(&cluster.nodes[&follower_id]);
    let follower_addr = cluster.rpc_addr(follower_id);

    // 1. Join Worker 1 and wait for follower to apply it so follower sees Worker 1 Active.
    let w1 = leader
        .join(make_join_request("w-snap-depart", 21_001, true, 1))
        .expect("join w1");
    cluster.wait_all_applied(&[1, 2, 3], w1.raft_index, Duration::from_secs(5));
    assert_eq!(
        follower
            .get_worker_local(w1.response.worker_id)
            .unwrap()
            .unwrap()
            .status,
        WorkerStatus::Active
    );

    // Attach BOTH a TCP subscriber AND an `on_worker_departed` hook to the follower!
    let hook_fired: Arc<Mutex<Vec<(WorkerId, LeaseTerm, DepartureReason)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let hook_fired_c = Arc::clone(&hook_fired);
    follower.on_worker_departed(move |wid, lt, reason| {
        hook_fired_c.lock().unwrap().push((wid, lt, reason));
    });
    let sub_client = MembershipClient::connect(follower_addr).expect("connect follower sub");
    let mut follower_sub = sub_client
        .subscribe_events(false)
        .expect("subscribe follower");

    // 2. Partition follower, cloud-terminate Worker 1, join Worker 2, and compact leader log!
    follower.set_partitioned(true);
    leader
        .mark_cloud_terminated(w1.response.worker_id)
        .expect("cloud terminate w1");
    let w2 = leader
        .join(make_join_request("w-snap-live", 21_002, false, 2))
        .expect("join w2");
    let target_idx = w2.raft_index;
    leader.compact().expect("compact leader");
    assert!(
        leader.snapshot_index() >= target_idx,
        "leader snapshot_index ({}) should cover target_idx ({target_idx})",
        leader.snapshot_index()
    );
    // Compact the other healthy voter too so a leader change before heal cannot
    // catch up the partitioned follower from an uncompacted log via AppendEntries.
    let other_id = [1u64, 2, 3]
        .into_iter()
        .find(|&id| id != leader.node_id() && id != follower_id)
        .expect("other healthy voter");
    cluster.wait_all_applied(&[other_id], target_idx, Duration::from_secs(5));
    cluster.nodes[&other_id]
        .compact()
        .expect("compact healthy follower");
    assert!(
        cluster.nodes[&other_id].snapshot_index() >= target_idx,
        "healthy follower snapshot_index ({}) should cover target_idx ({target_idx})",
        cluster.nodes[&other_id].snapshot_index()
    );

    // 3. Heal follower -> follower receives InstallSnapshot!
    follower.set_partitioned(false);
    cluster.wait_all_applied(&[follower_id], target_idx, Duration::from_secs(5));
    // `RaftNode::applied_index()` advances immediately when `on_install_snapshot` restores
    // the snapshot in memory, while `snapshot_index()` publishes `persisted_snapshot_index()`
    // asynchronously once the WAL writer acknowledges `raft.snap` persistence.
    let snap_deadline = Instant::now() + Duration::from_secs(5);
    while follower.snapshot_index() < target_idx && Instant::now() < snap_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        follower.snapshot_index() >= target_idx,
        "lagging follower should have installed compacted snapshot >= {target_idx} (got {})",
        follower.snapshot_index()
    );

    // Existing TCP subscriber on follower MUST be disconnected so it reconnects to resync!
    let sub_res = follower_sub.recv_timeout(Duration::from_secs(1));
    assert!(
        matches!(sub_res, Err(MembershipError::Io(_))),
        "follower subscriber should disconnect on InstallSnapshot, got {sub_res:?}"
    );
    follower_sub.close();

    // Follower's `on_worker_departed` hook MUST have fired for Worker 1!
    let departures = hook_fired.lock().unwrap().clone();
    assert_eq!(
        departures,
        vec![(
            w1.response.worker_id,
            w1.response.lease_term,
            DepartureReason::CloudTerminated,
        )]
    );

    // Reconnecting to follower with `send_initial_workers = true` cleanly resyncs Worker 2!
    let resync_client = MembershipClient::connect(follower_addr).expect("reconnect follower");
    let mut resync_sub = resync_client
        .subscribe_events(true)
        .expect("resync follower");
    let ev = resync_sub
        .recv_timeout(Duration::from_millis(500))
        .expect("resync event");
    assert_eq!(ev, MembershipEvent::WorkerJoined(w2.record));
    resync_sub.close();
}
