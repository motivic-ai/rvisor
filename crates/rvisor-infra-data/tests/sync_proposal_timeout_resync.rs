#![forbid(unsafe_code)]

//! Regression tests for #1991 (remaining synchronous-proposal & tokenless-enqueue timeout cases)
//! and #2261 item 3 (timed-out named `CREATE` retrying on the same leader without allocating a
//! duplicate object ID).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataError, DataLog, DataLogEntry, DataRaftStateMachine,
    DataServer, DataServerHandle, DataService, DataServiceConfig, ListenEndpoint, LocalWalDataLog,
    LockMode, ManualClock, ObjectKind, RaftDataLog,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
};
use rvisor_protocol::LeaderTerm;

const SLOW_DISK_CHECK_QUORUM_MS: u64 = 5_000;
const ELECTION_TIMEOUT_MIN_MS: u64 = 1_000;

struct RaftReplica {
    raft: Arc<RaftNode<DataRaftStateMachine>>,
    service: Arc<DataService>,
    server: Option<DataServerHandle>,
    client_addr: String,
}

impl RaftReplica {
    fn client(&self) -> DataClient {
        DataClient::connect_str(&self.client_addr).expect("connect DataClient to replica")
    }
}

struct ShortTimeoutCluster {
    replicas: HashMap<NodeId, RaftReplica>,
}

impl Drop for ShortTimeoutCluster {
    fn drop(&mut self) {
        for replica in self.replicas.values_mut() {
            if let Some(srv) = replica.server.take() {
                srv.shutdown();
            }
            replica.raft.shutdown();
        }
    }
}

impl ShortTimeoutCluster {
    fn start_3node() -> (Self, NodeId, Vec<NodeId>) {
        let clock = Arc::new(ManualClock::new(1_000));
        let ids: [NodeId; 3] = [1, 2, 3];
        let mut bounds = Vec::with_capacity(3);
        let mut addrs: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(3);
        for &id in &ids {
            let b = BoundRaftNode::bind_ephemeral().expect("bind ephemeral raft port");
            addrs.push((id, b.addr));
            bounds.push(b);
        }
        let cluster_cfg = ClusterConfig::voters_only(addrs);

        let mut replicas = HashMap::new();
        for (id, b) in ids.into_iter().zip(bounds) {
            let mut rcfg = RaftConfig::new(id, cluster_cfg.clone(), WalDurability::InMemory, None);
            rcfg.heartbeat_interval_ms = 25;
            rcfg.election_timeout_min_ms = ELECTION_TIMEOUT_MIN_MS;
            rcfg.election_timeout_max_ms = 2 * ELECTION_TIMEOUT_MIN_MS;
            rcfg.check_quorum_timeout_ms = SLOW_DISK_CHECK_QUORUM_MS;
            rcfg.default_timeout = Duration::from_millis(300);
            let proposal_timeout = rcfg.default_timeout;
            let raft = Arc::new(
                RaftNode::spawn(rcfg, DataRaftStateMachine::new("us-east", 1), Some(b))
                    .expect("spawn RaftNode"),
            );
            let raft_log = Arc::new(
                RaftDataLog::from_node(Arc::clone(&raft)).with_proposal_timeout(proposal_timeout),
            );
            let svc_cfg = DataServiceConfig {
                region_name: "us-east".into(),
                region_id: 1,
                ..DataServiceConfig::default()
            };
            let svc = Arc::new(
                DataService::with_raft_log(
                    svc_cfg,
                    raft_log,
                    Arc::new(MemoryStore::new()),
                    Arc::clone(&clock) as Arc<dyn rvisor_infra_data::Clock>,
                )
                .expect("open DataService"),
            );
            let server =
                DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
                    .expect("bind DataServer")
                    .with_reaper(false)
                    .spawn();
            let client_addr = server.bound_addr().to_string();
            replicas.insert(
                id,
                RaftReplica {
                    raft,
                    service: svc,
                    server: Some(server),
                    client_addr,
                },
            );
        }

        let cluster = Self { replicas };
        let leader = cluster.wait_for_leader(Duration::from_secs(10));
        let followers = ids.into_iter().filter(|&id| id != leader).collect();
        (cluster, leader, followers)
    }

    fn wait_for_leader(&self, timeout: Duration) -> NodeId {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            for (&id, replica) in &self.replicas {
                if replica.raft.is_leader() && replica.raft.leader_term().0 > 0 {
                    return id;
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("no Raft leader elected within {timeout:?}");
    }

    fn set_partitioned(&self, nodes: &[NodeId], isolated: bool) {
        for id in nodes {
            self.replicas[id].raft.set_partitioned(isolated);
        }
    }

    fn wait_all_applied(&self, target_index: u64, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self
                .replicas
                .values()
                .all(|r| r.raft.applied_index() >= target_index)
            {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let indices: Vec<(NodeId, u64)> = self
            .replicas
            .iter()
            .map(|(&id, r)| (id, r.raft.applied_index()))
            .collect();
        panic!("replicas did not reach applied_index {target_index}: {indices:?}");
    }

    fn reconnect_and_wait(&self, followers: &[NodeId], applied_before: u64, entries: u64) {
        self.set_partitioned(followers, false);
        self.wait_all_applied(applied_before + entries, Duration::from_secs(10));
    }
}

/// #2261 item 3 + #1991: a named `CreateOrOpen` that times out while followers are partitioned,
/// rolls back locally, and then commits on the same leader in the same term must NOT allocate a
/// second object ID when the client retries `CreateOrOpen` for the same name.
#[test]
fn timed_out_named_create_retry_reuses_committed_id_without_duplicate() {
    let (cluster, leader, followers) = ShortTimeoutCluster::start_3node();
    let mut cli = cluster.replicas[&leader].client();
    // Establish baseline object so the timed-out create is not the very first log record.
    let baseline = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "ns", "base"))
        .expect("create baseline")
        .object_id;
    assert_eq!(baseline, 1);

    let term = cluster.replicas[&leader].raft.leader_term();
    let applied = cluster.replicas[&leader].raft.applied_index();

    cluster.set_partitioned(&followers, true);
    let timed_out = cli.create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ns", "unique"));
    assert!(
        matches!(timed_out, Err(DataError::Timeout(_))),
        "expected Timeout while followers partitioned, got {timed_out:?}"
    );

    cluster.reconnect_and_wait(&followers, applied, 1);
    assert!(cluster.replicas[&leader].raft.is_leader());
    assert_eq!(cluster.replicas[&leader].raft.leader_term(), term);

    // Retry on the SAME leader in the SAME term: must resync and return the committed ID (2).
    let retried = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ns", "unique"))
        .expect("retry create_or_open on same leader");
    assert_eq!(
        retried.object_id, 2,
        "retry must reuse the committed object ID rather than allocating a duplicate"
    );
    assert!(
        !retried.created,
        "retry must observe the already-committed object as existing"
    );

    // Verify no second CREATE was appended and only one object named "unique" exists.
    assert_eq!(
        cluster.replicas[&leader].raft.applied_index(),
        applied + 1,
        "retry must not append a duplicate CREATE record"
    );
    let listed = cli
        .list_objects("ns", Some(ObjectKind::Dict))
        .expect("list_objects");
    let unique_ids: Vec<u64> = listed
        .iter()
        .filter(|o| o.name == "unique")
        .map(|o| o.object_id)
        .collect();
    assert_eq!(unique_ids, vec![2]);

    // Forced recovery must also see exactly one object for "unique" with ID 2.
    cluster.replicas[&leader]
        .service
        .recover_leadership()
        .expect("recover_leadership");
    let after_recovery = cli
        .open_object("ns", "unique", Some(ObjectKind::Dict))
        .expect("open_object after recovery");
    assert_eq!(after_recovery.object_id, 2);
}

/// #1991 synchronous proposals: `LockAcquire` and `FutureResolve` that time out while followers
/// are partitioned and then commit in the same leader term must be visible on the SAME leader.
#[test]
fn timed_out_lock_acquire_and_future_resolve_visible_on_same_leader() {
    let (cluster, leader, followers) = ShortTimeoutCluster::start_3node();
    let mut cli = cluster.replicas[&leader].client();

    let lock_id = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "ns", "l"))
        .expect("create lock")
        .object_id;
    let fut = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Future, "ns", "f"))
        .expect("create future");

    let term = cluster.replicas[&leader].raft.leader_term();
    let applied = cluster.replicas[&leader].raft.applied_index();

    // 1. LockAcquire times out while followers are partitioned, then commits.
    cluster.set_partitioned(&followers, true);
    let acq_res = cli.lock_acquire(lock_id, "holder-a", LockMode::Exclusive, 60_000, 0);
    assert!(
        matches!(acq_res, Err(DataError::Timeout(_))),
        "expected Timeout on LockAcquire, got {acq_res:?}"
    );
    cluster.reconnect_and_wait(&followers, applied, 1);
    assert!(cluster.replicas[&leader].raft.is_leader());
    assert_eq!(cluster.replicas[&leader].raft.leader_term(), term);

    // Same leader must see holder-a holding the lock with fencing token 1, and refuse holder-b.
    let checked = cli
        .lock_check(lock_id, "holder-a", 1)
        .expect("lock_check on same leader must see committed lock");
    assert_eq!(checked.fencing_token, 1);
    assert_eq!(checked.reentrant_depth, 1);

    let competing = cli.lock_acquire(lock_id, "holder-b", LockMode::Exclusive, 60_000, 0);
    assert!(
        matches!(competing, Err(DataError::LockContended { .. })),
        "competing holder must see LockContended, got {competing:?}"
    );

    // 2. FutureResolve times out while followers are partitioned, then commits.
    let applied_before_resolve = cluster.replicas[&leader].raft.applied_index();
    cluster.set_partitioned(&followers, true);
    let resolve_res = cli.future_resolve(fut.object_id, fut.write_token, false, 0, b"resolved-val");
    assert!(
        matches!(resolve_res, Err(DataError::Timeout(_))),
        "expected Timeout on FutureResolve, got {resolve_res:?}"
    );
    cluster.reconnect_and_wait(&followers, applied_before_resolve, 1);
    assert!(cluster.replicas[&leader].raft.is_leader());
    assert_eq!(cluster.replicas[&leader].raft.leader_term(), term);

    // Same leader must immediately return the resolved value on FutureAwait.
    let awaited = cli
        .future_await(fut.object_id, fut.read_token, 0)
        .expect("future_await on same leader");
    assert!(awaited.resolved, "future must be visible as resolved");
    assert!(!awaited.is_error);
    assert_eq!(awaited.payload, b"resolved-val");
}

/// #1991 synchronous proposals: `DeleteObject` that times out while followers are partitioned
/// and then commits in the same leader term must make the object `NotFound` on the SAME leader.
#[test]
fn timed_out_delete_object_visible_on_same_leader() {
    let (cluster, leader, followers) = ShortTimeoutCluster::start_3node();
    let mut cli = cluster.replicas[&leader].client();

    let oid = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "ns", "del-me"))
        .expect("create counter")
        .object_id;
    assert_eq!(cli.counter_add(oid, 5, true).expect("seed counter"), 5);

    let term = cluster.replicas[&leader].raft.leader_term();
    let applied = cluster.replicas[&leader].raft.applied_index();

    cluster.set_partitioned(&followers, true);
    let del_res = cli.delete_object(oid);
    assert!(
        matches!(del_res, Err(DataError::Timeout(_))),
        "expected Timeout on DeleteObject, got {del_res:?}"
    );
    cluster.reconnect_and_wait(&followers, applied, 1);
    assert!(cluster.replicas[&leader].raft.is_leader());
    assert_eq!(cluster.replicas[&leader].raft.leader_term(), term);

    // Same leader must see the object deleted on both OpenObject and CounterGet.
    let open_res = cli.open_object("ns", "del-me", Some(ObjectKind::Counter));
    assert!(
        matches!(open_res, Err(DataError::NotFound(_))),
        "OpenObject must return NotFound after committed delete, got {open_res:?}"
    );
    let get_res = cli.counter_get(oid, false);
    assert!(
        matches!(get_res, Err(DataError::NotFound(_))),
        "CounterGet must return NotFound after committed delete, got {get_res:?}"
    );
}

/// #1991 finding 4: a snapshotless replicated `DataLog` whose `append_enqueue*` appends and then
/// returns `Timeout` without returning a sync token must not lose that record when subsequent
/// writes advance `applied_index`, both live and after forced recovery.
#[test]
fn tokenless_enqueue_timeout_on_snapshotless_replicated_log_preserves_sum() {
    struct TokenlessTimeoutLog {
        inner: LocalWalDataLog,
        arm_timeout: AtomicBool,
    }

    impl TokenlessTimeoutLog {
        fn new() -> Self {
            Self {
                inner: LocalWalDataLog::in_memory(),
                arm_timeout: AtomicBool::new(false),
            }
        }
    }

    impl DataLog for TokenlessTimeoutLog {
        fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
            self.inner.append(payload)
        }
        fn append_enqueue_for_term(
            &self,
            payload: &[u8],
            _expected_term: Option<LeaderTerm>,
            _unless_refused_since: Option<u64>,
        ) -> Result<(u64, u64), DataError> {
            let idx = self.inner.append(payload)?;
            if self.arm_timeout.swap(false, Ordering::AcqRel) {
                return Err(DataError::Timeout(
                    "tokenless enqueue timed out after append".into(),
                ));
            }
            Ok((idx, 0))
        }
        fn append_enqueue_prefixed_for_term(
            &self,
            prefix: &[u8],
            payload: &[u8],
            expected_term: Option<LeaderTerm>,
            unless_refused_since: Option<u64>,
        ) -> Result<(u64, u64), DataError> {
            let mut combined = Vec::with_capacity(prefix.len() + payload.len());
            combined.extend_from_slice(prefix);
            combined.extend_from_slice(payload);
            self.append_enqueue_for_term(&combined, expected_term, unless_refused_since)
        }
        fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
            self.inner.append_batch(payloads)
        }
        fn replay_from(&self, from_index: u64) -> Result<Vec<DataLogEntry>, DataError> {
            self.inner.replay_from(from_index)
        }
        fn leader_term(&self) -> LeaderTerm {
            LeaderTerm(1)
        }
        fn advance_leader_term(&self, min_term: LeaderTerm) -> Result<LeaderTerm, DataError> {
            self.inner.advance_leader_term(min_term)
        }
        fn last_index(&self) -> u64 {
            self.inner.last_index()
        }
        fn compact_up_to(&self, up_to_index: u64) -> Result<(), DataError> {
            self.inner.compact_up_to(up_to_index)
        }
        fn flush(&self) -> Result<(), DataError> {
            self.inner.flush()
        }
        fn is_replicated(&self) -> bool {
            true
        }
        fn is_leader(&self) -> bool {
            true
        }
        fn has_state_snapshot(&self) -> bool {
            false
        }
        fn state_snapshot(&self) -> Result<Option<(u64, Vec<u8>)>, DataError> {
            Ok(None)
        }
    }

    let log = Arc::new(TokenlessTimeoutLog::new());
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            Arc::clone(&log) as Arc<dyn DataLog>,
            Arc::new(MemoryStore::new()),
            Arc::new(ManualClock::new(1_000)),
        )
        .expect("open DataService"),
    );
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind DataServer")
        .with_reaper(false)
        .spawn();
    let mut cli = DataClient::connect_str(&server.bound_addr().to_string()).expect("connect");

    let cid = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "ns", "sum"))
        .expect("create counter")
        .object_id;

    // +1 appends at index 2 and returns Timeout without a sync token.
    log.arm_timeout.store(true, Ordering::Release);
    let res = cli.counter_add(cid, 1, true);
    assert!(
        matches!(res, Err(DataError::Timeout(_))),
        "expected Timeout on tokenless enqueue, got {res:?}"
    );

    // +10 runs on the same leader: must resync from index 1, see +1, and return 11.
    assert_eq!(
        cli.counter_add(cid, 10, true).expect("second add"),
        11,
        "counter must include the timed-out +1 record"
    );
    assert_eq!(cli.counter_get(cid, false).expect("live counter_get"), 11);

    // Forced recovery must also preserve the full sum of 11.
    svc.recover_leadership().expect("recover_leadership");
    assert_eq!(
        cli.counter_get(cid, false)
            .expect("post-recovery counter_get"),
        11
    );

    server.shutdown();
}

/// Orchestrator's #1991 serial reproducer: a durable `CounterSet(20)` that times out while
/// followers are partitioned and then commits in the same leader term must be visible before
/// the next `CounterAdd(+1)` on the SAME leader (returning 21, not 2).
#[test]
fn timed_out_serial_counter_set_visible_before_next_add_on_same_leader() {
    let (cluster, leader, followers) = ShortTimeoutCluster::start_3node();
    let mut cli = cluster.replicas[&leader].client();

    let cid = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "ns", "serial"))
        .expect("create counter")
        .object_id;
    assert_eq!(cli.counter_add(cid, 1, true).expect("initial add"), 1);

    let term = cluster.replicas[&leader].raft.leader_term();
    let applied = cluster.replicas[&leader].raft.applied_index();

    cluster.set_partitioned(&followers, true);
    let set_res = cli.counter_set(cid, 20, true);
    assert!(
        matches!(set_res, Err(DataError::Timeout(_))),
        "expected Timeout on CounterSet, got {set_res:?}"
    );
    cluster.reconnect_and_wait(&followers, applied, 1);
    assert!(cluster.replicas[&leader].raft.is_leader());
    assert_eq!(cluster.replicas[&leader].raft.leader_term(), term);

    // Next CounterAdd(+1) on the SAME leader must observe 20 and return 21 (not 2).
    assert_eq!(
        cli.counter_add(cid, 1, true)
            .expect("CounterAdd after timed-out CounterSet"),
        21
    );
    assert_eq!(cli.counter_get(cid, false).expect("counter_get"), 21);
}
