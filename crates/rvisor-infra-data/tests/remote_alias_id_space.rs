#![forbid(unsafe_code)]
//! Regression tests for GitHub issue #2261 (Item 1):
//! Unlogged local handles of remote `Consistency::Global` objects live in a dedicated
//! process-lifetime monotonic ID space (`>= 1 << 63`) that never collides with local/logged
//! object IDs (`1..(1 << 63)`) across snapshot restores or leadership resyncs.

use std::collections::HashMap;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    Consistency, CreateOrOpenReq, DataClient, DataError, DataRaftStateMachine, DataServer,
    DataServerHandle, DataService, DataServiceConfig, ListenEndpoint, LocalWalDataLog, ManualClock,
    ObjectKind, RaftDataLog,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
};
use rvisor_protocol::LeaderTerm;

const REMOTE_ALIAS_ID_BASE: u64 = 1u64 << 63;

fn spawn_server(svc: Arc<DataService>) -> DataServerHandle {
    DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".parse().expect("loopback addr")),
        svc,
    )
    .expect("bind data server")
    .with_reaper(false)
    .spawn()
}

fn spawn_single_voter_raft(
    region_name: &str,
    region_id: u32,
) -> Arc<RaftNode<DataRaftStateMachine>> {
    let bound = BoundRaftNode::bind_ephemeral().expect("bind raft");
    let id: NodeId = 1;
    let cluster = ClusterConfig::voters_only(vec![(id, bound.addr)]);
    let mut cfg = RaftConfig::new(id, cluster, WalDurability::InMemory, None);
    cfg.heartbeat_interval_ms = 25;
    cfg.election_timeout_min_ms = 100;
    cfg.election_timeout_max_ms = 200;
    cfg.check_quorum_timeout_ms = 2_000;
    let node = Arc::new(
        RaftNode::spawn(
            cfg,
            DataRaftStateMachine::new(region_name, region_id),
            Some(bound),
        )
        .expect("spawn raft node"),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if node.is_leader() && node.read_index().is_ok() {
            return node;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("single-voter raft node did not become leader within 5s");
}

#[test]
fn remote_global_alias_handle_never_collides_with_local_object_after_resync() {
    // 1. Start home region (`us-east`).
    let home_cfg = DataServiceConfig {
        region_name: "us-east".into(),
        region_id: 1,
        ..DataServiceConfig::default()
    };
    let home_svc = Arc::new(
        DataService::open(
            home_cfg,
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(ManualClock::new(1_000)),
        )
        .expect("open home service"),
    );
    let home_srv = spawn_server(Arc::clone(&home_svc));
    let mut home_client = DataClient::connect(home_srv.bound_addr()).expect("connect home client");

    // 2. Start proxy region (`us-west`) backed by a replicated RaftDataLog.
    let raft = spawn_single_voter_raft("us-west", 2);
    let raft_log = Arc::new(
        RaftDataLog::from_node(Arc::clone(&raft)).with_proposal_timeout(Duration::from_secs(5)),
    );
    let mut remotes = HashMap::new();
    remotes.insert("us-east".into(), home_srv.bound_addr().to_string());
    let west_cfg = DataServiceConfig {
        region_name: "us-west".into(),
        region_id: 2,
        remote_regions: remotes,
        raft_compact_entries: 0,
        ..DataServiceConfig::default()
    };
    let west_svc = Arc::new(
        DataService::with_raft_log(
            west_cfg,
            raft_log,
            Arc::new(MemoryStore::new()),
            Arc::new(ManualClock::new(1_000)),
        )
        .expect("open west raft service"),
    );
    let west_srv = spawn_server(Arc::clone(&west_svc));
    let mut west_client = DataClient::connect(west_srv.bound_addr()).expect("connect west client");

    // 3. Open a Global Dict homed in `us-east` through `us-west`.
    let tail_before_alias = raft.last_index();
    let mut global_req = CreateOrOpenReq::named(ObjectKind::Dict, "ns", "shared-global");
    global_req.consistency = Consistency::Global;
    global_req.home_region = "us-east".into();
    let alias_resp = west_client
        .create_or_open(&global_req)
        .expect("create remote global alias on us-west");
    let alias_id = alias_resp.object_id;
    assert!(
        alias_id >= REMOTE_ALIAS_ID_BASE,
        "remote global alias handle ({alias_id}) must live in dedicated >= 1<<63 ID space"
    );
    assert_eq!(
        raft.last_index(),
        tail_before_alias,
        "remote global alias must not append a local Raft WAL entry"
    );

    // 4. Force leadership resync / snapshot restore on `us-west` (drops unlogged remote alias,
    //    restores local object allocator from committed snapshot).
    west_svc
        .recover_leadership()
        .expect("recover leadership on us-west");

    // 5. Create an unrelated local Dict on `us-west`.
    let local_req = CreateOrOpenReq::named(ObjectKind::Dict, "ns", "local-replacement");
    let replacement_resp = west_client
        .create_or_open(&local_req)
        .expect("create local replacement dict on us-west");
    let replacement_id = replacement_resp.object_id;
    assert_eq!(
        replacement_id, 1,
        "first local object after resync must allocate local ID 1"
    );
    assert_ne!(
        replacement_id, alias_id,
        "local object ID must never collide with stale remote alias handle"
    );

    // 6. Writing through the stale remote alias handle must fail with NotFound and must NOT
    //    mutate the unrelated local replacement object!
    let stale_put = west_client.dict_put(alias_id, &[(b"k", b"v")], false);
    assert!(
        matches!(stale_put, Err(DataError::NotFound(_))),
        "put through stale remote alias handle must return NotFound, got {stale_put:?}"
    );
    assert_eq!(
        west_client
            .dict_len(replacement_id, false)
            .expect("dict_len on local replacement"),
        0,
        "unrelated local replacement dict must remain untouched"
    );

    // 7. Re-opening the remote Global Dict by name allocates a strictly higher alias ID and
    //    forwards DictPut/DictGet to `us-east` cleanly.
    let reopen_resp = west_client
        .create_or_open(&global_req)
        .expect("reopen remote global alias on us-west");
    let alias_id_2 = reopen_resp.object_id;
    assert!(
        alias_id_2 > alias_id,
        "reopened remote alias handle ({alias_id_2}) must be strictly greater than stale handle ({alias_id})"
    );
    west_client
        .dict_put(alias_id_2, &[(b"hello", b"world")], false)
        .expect("forwarded dict_put via new alias");
    let fetched = west_client
        .dict_get(alias_id_2, &[b"hello"], false)
        .expect("forwarded dict_get via new alias");
    assert_eq!(
        fetched[0].as_ref().map(|v| v.value.as_slice()),
        Some(b"world".as_slice())
    );
    // Verify home region actually holds the value and local replacement is still empty.
    let home_dict = home_client
        .open_object("ns", "shared-global", None)
        .expect("open global dict at home");
    let home_val = home_client
        .dict_get(home_dict.object_id, &[b"hello"], false)
        .expect("dict_get at home");
    assert_eq!(
        home_val[0].as_ref().map(|v| v.value.as_slice()),
        Some(b"world".as_slice())
    );
    assert_eq!(
        west_client
            .dict_len(replacement_id, false)
            .expect("dict_len on local replacement after reopen"),
        0
    );

    drop(west_client);
    drop(home_client);
    west_srv.shutdown();
    home_srv.shutdown();
    raft.shutdown();
}

#[test]
fn remote_global_alias_does_not_advance_local_object_id_allocator() {
    let home_cfg = DataServiceConfig {
        region_name: "us-east".into(),
        region_id: 1,
        ..DataServiceConfig::default()
    };
    let home_svc = Arc::new(
        DataService::open(
            home_cfg,
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(ManualClock::new(1_000)),
        )
        .expect("open home service"),
    );
    let home_srv = spawn_server(Arc::clone(&home_svc));

    let mut remotes = HashMap::new();
    remotes.insert("us-east".into(), home_srv.bound_addr().to_string());
    let west_cfg = DataServiceConfig {
        region_name: "us-west".into(),
        region_id: 2,
        remote_regions: remotes,
        ..DataServiceConfig::default()
    };
    let west_svc = Arc::new(
        DataService::open(
            west_cfg,
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(ManualClock::new(1_000)),
        )
        .expect("open west service"),
    );
    let west_srv = spawn_server(Arc::clone(&west_svc));
    let mut west_client = DataClient::connect(west_srv.bound_addr()).expect("connect west client");

    // Open remote-global alias first.
    let mut global_req = CreateOrOpenReq::named(ObjectKind::Dict, "ns", "remote-first");
    global_req.consistency = Consistency::Global;
    global_req.home_region = "us-east".into();
    let alias_1 = west_client
        .create_or_open(&global_req)
        .expect("open remote global alias")
        .object_id;
    assert!(alias_1 >= REMOTE_ALIAS_ID_BASE);

    // First local object must still get ID 1 (remote alias did not bump next_object_id).
    let local_1 = west_client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ns", "local-1"))
        .expect("create local-1")
        .object_id;
    assert_eq!(local_1, 1);
    west_client
        .dict_put(local_1, &[(b"a", b"1")], false)
        .expect("put local-1");

    // Snapshot & restore: local-1 is preserved with ID 1, remote alias is dropped, and
    // next local object gets ID 2.
    let snap = west_svc
        .encode_snapshot(1, LeaderTerm(1))
        .expect("encode snapshot");
    west_svc.restore_snapshot(&snap).expect("restore snapshot");

    // Stale remote alias must return NotFound.
    let stale = west_client.dict_put(alias_1, &[(b"x", b"y")], false);
    assert!(
        matches!(stale, Err(DataError::NotFound(_))),
        "expected NotFound for stale alias after snapshot restore, got {stale:?}"
    );

    // Existing local-1 is still intact.
    let val = west_client
        .dict_get(local_1, &[b"a"], false)
        .expect("get local-1 after restore");
    assert_eq!(
        val[0].as_ref().map(|v| v.value.as_slice()),
        Some(b"1".as_slice())
    );

    // Next local object gets ID 2.
    let local_2 = west_client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ns", "local-2"))
        .expect("create local-2")
        .object_id;
    assert_eq!(local_2, 2);

    // Reopening the remote global alias allocates a strictly higher alias ID.
    let alias_2 = west_client
        .create_or_open(&global_req)
        .expect("reopen remote global alias")
        .object_id;
    assert!(alias_2 > alias_1);

    drop(west_client);
    west_srv.shutdown();
    home_srv.shutdown();
}
