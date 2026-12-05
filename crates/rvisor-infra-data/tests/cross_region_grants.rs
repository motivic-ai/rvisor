#![forbid(unsafe_code)]

//! End-to-end integration tests for D10: Cross-Region `DataGrant` Forwarding (#2116, #1606).
//!
//! Verifies authoritative home-region `object_id` matching, `Opcode::GrantPresentForwarded`
//! (`0x000F`) authentication and fail-closed refusals, per-connection handle caching and
//! invalidation, independent home-region scope/expiry/fence enforcement, and 3-node Raft
//! home-cluster leader failover.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rustls::{ClientConfig, ServerConfig};
use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BinWriter, BoundAddress, Clock, Consistency, CreateOrOpenReq, DEFAULT_DATA_CLIENT_ROLES,
    DEFAULT_DATA_SVID_SHARD, DICT_DEBIT_FLAG_CREATE_IF_MISSING, DataClient, DataError,
    DataRaftStateMachine, DataServer, DataServerHandle, DataService, DataServiceConfig,
    DictDebitItem, DictDebitStatus, FLAG_GRANT, JobId, ListenEndpoint, LocalWalDataLog, LockMode,
    ObjectKind, Opcode, RaftDataLog, SystemClock,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, DataGrantIssuer,
    DataGrantKeyPair, DataGrantVerifier, PeerPolicy, RotatingSvidStore, SvidId, SvidRole,
    SvidRoleKind, TwoLoopAuthority, build_mtls_client_config, build_mtls_server_config,
    now_unix_secs,
};
use rvisor_protocol::{
    Attempt, DATA_GRANT_OP_DELETE, DATA_GRANT_OP_READ, DATA_GRANT_OP_WRITE, DataGrant,
    DataGrantEntry, PlacementEpoch,
};

const TRUST_DOMAIN: &str = "rvisor.test";
const HOME_REGION: &str = "us-east";
const PROXY_REGION: &str = "us-west";
const PROXY2_REGION: &str = "eu-west";
const AUDIENCE: &str = "rvisor.test/data";
const NS: &str = "tenant-a";
const HOUR_MS: u64 = 3_600_000;
const WORKER_1: &str = "w-1";
const WORKER_2: &str = "w-2";

fn worker_uri(region: &str, id: &str) -> String {
    SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(region, id))
        .unwrap()
        .to_spiffe_uri()
}

fn new_authority() -> Arc<TwoLoopAuthority> {
    Arc::new(
        TwoLoopAuthority::new(
            TRUST_DOMAIN,
            now_unix_secs(),
            DEFAULT_ROOT_TTL_SECS,
            DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .unwrap(),
    )
}

fn server_cfg(authority: &TwoLoopAuthority, region: &str, id: &str) -> Arc<ServerConfig> {
    let role = SvidRole::log(region, DEFAULT_DATA_SVID_SHARD, id);
    let svid = SvidId::from_role(TRUST_DOMAIN, &role).unwrap();
    let leaf = authority
        .issue_leaf(&svid, now_unix_secs(), DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    build_mtls_server_config(
        Arc::new(RotatingSvidStore::new(&leaf).unwrap()),
        authority.trust_bundle_store(),
        PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, DEFAULT_DATA_CLIENT_ROLES),
    )
    .unwrap()
}

fn client_cfg(authority: &TwoLoopAuthority, role: &SvidRole) -> Arc<ClientConfig> {
    let svid = SvidId::from_role(TRUST_DOMAIN, role).unwrap();
    let leaf = authority
        .issue_leaf(&svid, now_unix_secs(), DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&leaf).unwrap()),
        authority.trust_bundle_store(),
        PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, [SvidRoleKind::Log]),
    )
    .unwrap()
}

fn encode_forwarded_present(holder: &str, grant_bytes: &[u8]) -> Vec<u8> {
    let mut w = BinWriter::with_capacity(8 + holder.len() + grant_bytes.len());
    w.write_str(holder);
    w.write_bytes(grant_bytes);
    w.into_vec()
}

fn make_grant(
    kid: u32,
    job_seq: u64,
    incarnation: u64,
    epoch: u64,
    holder: String,
    not_after_unix_ms: u64,
    entries: &[(u64, ObjectKind, u8)],
) -> DataGrant {
    let mut entries: Vec<_> = entries
        .iter()
        .map(|&(id, kind, ops)| DataGrantEntry::new(id, kind as u8, ops))
        .collect();
    entries.sort_by_key(|e| (e.object_id, e.kind));
    DataGrant {
        kid,
        job_id: JobId::new(0, job_seq),
        incarnation,
        attempt: Attempt(1),
        epoch: PlacementEpoch(epoch),
        worker_id: 9,
        not_after_unix_ms,
        ephemeral_kinds: 0,
        audience: AUDIENCE.into(),
        namespace: NS.into(),
        holder,
        entries,
    }
}

struct RegionNode {
    authority: Arc<TwoLoopAuthority>,
    region: String,
    clock: Arc<SystemClock>,
    svc: Arc<DataService>,
    addr: SocketAddr,
    peer_frames: Arc<AtomicU64>,
    _handle: DataServerHandle,
}

impl RegionNode {
    fn start(
        authority: Arc<TwoLoopAuthority>,
        verifier: Option<DataGrantVerifier>,
        cfg: DataServiceConfig,
    ) -> Self {
        let region = cfg.region_name.clone();
        let clock = Arc::new(SystemClock::new());
        let svc = Arc::new(
            DataService::open(
                cfg,
                Arc::new(LocalWalDataLog::in_memory()),
                Arc::new(MemoryStore::new()),
                Arc::clone(&clock) as _,
            )
            .unwrap(),
        );
        if let Some(v) = verifier {
            assert!(svc.require_grants(v, AUDIENCE));
        }
        let peer_frames = Arc::new(AtomicU64::new(0));
        let handle = DataServer::bind_tcp_tls(
            "127.0.0.1:0",
            Arc::clone(&svc),
            server_cfg(&authority, &region, &format!("node-{region}")),
        )
        .unwrap()
        .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
        .with_peer_operation_counter(Arc::clone(&peer_frames))
        .spawn();
        let addr = match handle.bound_addr() {
            BoundAddress::Tcp(addr) => *addr,
            #[cfg(unix)]
            BoundAddress::Unix(path) => panic!("expected TCP, got {}", path.display()),
        };
        Self {
            authority,
            region,
            clock,
            svc,
            addr,
            peer_frames,
            _handle: handle,
        }
    }

    fn connect(&self, role: &SvidRole) -> DataClient {
        let client =
            DataClient::connect_tcp_tls_default_name(self.addr, client_cfg(&self.authority, role))
                .unwrap();
        let timeout = Some(Duration::from_secs(10));
        client.set_timeouts(timeout, timeout).unwrap();
        client
    }

    fn api(&self) -> DataClient {
        self.connect(&SvidRole::api(&self.region, "api-1"))
    }

    fn worker(&self, id: &str) -> DataClient {
        self.connect(&SvidRole::worker(&self.region, id))
    }

    fn job(&self, worker_id: &str, signed_grant: &[u8]) -> DataClient {
        let mut client = self.worker(worker_id);
        let handle = client.present_grant(signed_grant).expect("present grant");
        client.act_under_grant(Some(handle));
        client
    }
}

fn setup_home_and_proxy() -> (
    Arc<TwoLoopAuthority>,
    DataGrantIssuer,
    RegionNode,
    RegionNode,
) {
    let authority = new_authority();
    let issuer = DataGrantIssuer::new(DataGrantKeyPair::generate(7).unwrap());
    let pub_key = issuer.active_public_key();
    let home = RegionNode::start(
        Arc::clone(&authority),
        Some(DataGrantVerifier::new([pub_key])),
        DataServiceConfig {
            region_name: HOME_REGION.into(),
            region_id: 1,
            ..DataServiceConfig::default()
        },
    );
    let proxy = RegionNode::start(
        Arc::clone(&authority),
        Some(DataGrantVerifier::new([pub_key])),
        DataServiceConfig {
            region_name: PROXY_REGION.into(),
            region_id: 2,
            remote_regions: [(HOME_REGION.into(), home.addr.to_string())].into(),
            peer_tls_config: Some(client_cfg(
                &authority,
                &SvidRole::log(PROXY_REGION, DEFAULT_DATA_SVID_SHARD, "proxy-1"),
            )),
            ..DataServiceConfig::default()
        },
    );
    (authority, issuer, home, proxy)
}

fn create_global(
    proxy_api: &mut DataClient,
    home_api: &mut DataClient,
    kind: ObjectKind,
    name: &str,
) -> (u64, u64) {
    let mut req = CreateOrOpenReq::named(kind, NS, name);
    req.consistency = Consistency::Global;
    req.home_region = HOME_REGION.into();
    let proxy_id = proxy_api.create_or_open(&req).unwrap().object_id;
    let home_id = home_api
        .open_object(NS, name, Some(kind))
        .unwrap()
        .object_id;
    assert!(proxy_id >= (1u64 << 63), "expected remote alias id");
    assert!(home_id < (1u64 << 63), "expected authoritative home id");
    (proxy_id, home_id)
}

#[test]
fn cross_region_happy_path_all_primitives_and_alias_rejection() {
    let (_authority, issuer, home, proxy) = setup_home_and_proxy();
    let mut home_api = home.api();
    let mut proxy_api = proxy.api();

    let (p_counter, h_counter) =
        create_global(&mut proxy_api, &mut home_api, ObjectKind::Counter, "ctr");
    let (p_dict, h_dict) = create_global(&mut proxy_api, &mut home_api, ObjectKind::Dict, "dct");
    let (p_queue, h_queue) = create_global(&mut proxy_api, &mut home_api, ObjectKind::Queue, "q");
    let (p_lock, h_lock) = create_global(&mut proxy_api, &mut home_api, ObjectKind::Lock, "lck");
    let (p_ring, h_ring) = create_global(&mut proxy_api, &mut home_api, ObjectKind::Ring, "rng");
    let (p_future, h_future) =
        create_global(&mut proxy_api, &mut home_api, ObjectKind::Future, "fut");
    let (p_del, h_del) = create_global(&mut proxy_api, &mut home_api, ObjectKind::Counter, "del");

    let all_ops = DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE | DATA_GRANT_OP_DELETE;
    let now = home.clock.now_unix_ms();

    // Grant naming proxy alias IDs must fail with NotFound (only authoritative home IDs work).
    let alias_grant = make_grant(
        7,
        1,
        1,
        1,
        worker_uri(PROXY_REGION, WORKER_1),
        now + HOUR_MS,
        &[(p_counter, ObjectKind::Counter, all_ops)],
    );
    let mut alias_job = proxy.job(WORKER_1, &issuer.issue(&alias_grant).unwrap());
    assert!(matches!(
        alias_job.open_object(NS, "ctr", Some(ObjectKind::Counter)),
        Err(DataError::NotFound(_))
    ));
    assert!(matches!(
        alias_job.counter_get(p_counter, false),
        Err(DataError::NotFound(_))
    ));

    // Grant naming authoritative home IDs works across every primitive via OpenObject,
    // CreateOrOpenObject, reads, mutations, and DeleteObject.
    let grant = make_grant(
        7,
        2,
        1,
        1,
        worker_uri(PROXY_REGION, WORKER_1),
        now + HOUR_MS,
        &[
            (h_counter, ObjectKind::Counter, all_ops),
            (h_dict, ObjectKind::Dict, all_ops),
            (h_queue, ObjectKind::Queue, all_ops),
            (h_lock, ObjectKind::Lock, all_ops),
            (h_ring, ObjectKind::Ring, all_ops),
            (h_future, ObjectKind::Future, all_ops),
            (h_del, ObjectKind::Counter, all_ops),
        ],
    );
    let mut job = proxy.job(WORKER_1, &issuer.issue(&grant).unwrap());

    // OpenObject and CreateOrOpenObject resolve the proxy alias ID and Future capability tokens.
    assert_eq!(
        job.open_object(NS, "ctr", Some(ObjectKind::Counter))
            .unwrap()
            .object_id,
        p_counter
    );
    let mut open_req = CreateOrOpenReq::named(ObjectKind::Dict, NS, "dct");
    open_req.consistency = Consistency::Global;
    open_req.home_region = HOME_REGION.into();
    assert_eq!(job.create_or_open(&open_req).unwrap().object_id, p_dict);
    let fut_open = job
        .open_object(NS, "fut", Some(ObjectKind::Future))
        .unwrap();
    assert_eq!(fut_open.object_id, p_future);
    assert_ne!(fut_open.read_token, 0);
    assert_ne!(fut_open.write_token, 0);

    let frames_before = home.peer_frames.load(Ordering::Relaxed);

    // Counter
    assert_eq!(job.counter_add(p_counter, 15, false).unwrap(), 15);
    assert_eq!(job.counter_get(p_counter, false).unwrap(), 15);
    assert_eq!(home_api.counter_get(h_counter, false).unwrap(), 15);

    // Dict + DictDebit
    job.dict_put(p_dict, &[(b"k1", b"v1")], false).unwrap();
    let got = job.dict_get(p_dict, &[b"k1"], false).unwrap();
    assert_eq!(got[0].as_ref().unwrap().value, b"v1");
    let debit = job
        .dict_debit(
            p_dict,
            &[DictDebitItem {
                account_key: b"acct".to_vec(),
                amount: -100,
                floor: 0,
                debit_id: 1,
                flags: DICT_DEBIT_FLAG_CREATE_IF_MISSING,
            }],
            false,
        )
        .unwrap();
    assert_eq!(debit.outcomes[0].status, DictDebitStatus::Applied);
    assert_eq!(debit.outcomes[0].new_balance, 100);

    // Queue
    job.queue_put_batch(p_queue, &[b"msg-1"], false).unwrap();
    let msgs = job.queue_get(p_queue, "c1", 1, 0, 0, true).unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].payload, b"msg-1");
    assert_eq!(home_api.queue_stats(h_queue).unwrap().queued, 0);

    // Lock
    let acq = job
        .lock_acquire(p_lock, "holder-1", LockMode::Exclusive, 30_000, 0)
        .unwrap();
    let ren = job
        .lock_renew(p_lock, "holder-1", acq.fencing_token, 60_000)
        .unwrap();
    assert_eq!(ren.fencing_token, acq.fencing_token);
    assert_eq!(
        job.lock_release(p_lock, "holder-1", acq.fencing_token)
            .unwrap(),
        0
    );

    // Ring (0-indexed sequence numbers)
    let app = job.ring_append_batch(p_ring, &[b"ev-1"], false).unwrap();
    assert_eq!(app.first_seq, 0);
    assert_eq!(app.last_seq, 0);
    let fetched = job.ring_fetch(p_ring, "", 0, 10, 0, 0).unwrap();
    assert_eq!(fetched.items.len(), 1);
    assert_eq!(fetched.items[0].payload, b"ev-1");

    // Future
    job.future_resolve(p_future, fut_open.write_token, false, 0, b"done")
        .unwrap();
    let awaited = job.future_await(p_future, fut_open.read_token, 0).unwrap();
    assert!(awaited.resolved);
    assert_eq!(awaited.payload, b"done");

    // DeleteObject
    assert!(job.delete_object(p_del).unwrap());
    assert!(matches!(
        home_api.counter_get(h_del, false),
        Err(DataError::NotFound(_))
    ));

    // 15 forwarded ops + exactly 1 GrantPresentForwarded (cached on the pooled mTLS connection!).
    let frames_after = home.peer_frames.load(Ordering::Relaxed);
    assert_eq!(frames_after - frames_before, 16);
}

#[test]
fn home_enforces_scope_and_expiry_independently() {
    let (_authority, issuer, home, proxy) = setup_home_and_proxy();
    let mut home_api = home.api();
    let mut proxy_api = proxy.api();

    let (p_ctr, h_ctr) = create_global(&mut proxy_api, &mut home_api, ObjectKind::Counter, "ctr");
    let (p_dict, h_dict) = create_global(&mut proxy_api, &mut home_api, ObjectKind::Dict, "dct");
    let (p_sib, _h_sib) = create_global(&mut proxy_api, &mut home_api, ObjectKind::Dict, "sibling");
    home_api.counter_add(h_ctr, 7, false).unwrap();
    home_api.dict_put(h_dict, &[(b"a", b"b")], false).unwrap();

    let now = home.clock.now_unix_ms();
    let ro_grant = make_grant(
        7,
        10,
        1,
        1,
        worker_uri(PROXY_REGION, WORKER_1),
        now + 60_000,
        &[
            (h_ctr, ObjectKind::Counter, DATA_GRANT_OP_READ),
            (h_dict, ObjectKind::Dict, DATA_GRANT_OP_READ),
        ],
    );
    let mut job = proxy.job(WORKER_1, &issuer.issue(&ro_grant).unwrap());

    // Read-only grant allows reads.
    assert_eq!(job.counter_get(p_ctr, false).unwrap(), 7);
    assert_eq!(
        job.dict_get(p_dict, &[b"a"], false).unwrap()[0]
            .as_ref()
            .unwrap()
            .value,
        b"b"
    );

    // Refuses writes and deletes with Unauthorized.
    assert!(matches!(
        job.counter_add(p_ctr, 1, false),
        Err(DataError::Unauthorized(_))
    ));
    assert!(matches!(
        job.dict_put(p_dict, &[(b"a", b"c")], false),
        Err(DataError::Unauthorized(_))
    ));
    assert!(matches!(
        job.delete_object(p_ctr),
        Err(DataError::Unauthorized(_))
    ));

    // Refuses sibling Global object with NotFound and wrong primitive kind with NotFound/KindMismatch.
    assert!(matches!(
        job.dict_get(p_sib, &[b"a"], false),
        Err(DataError::NotFound(_))
    ));
    assert!(matches!(
        job.dict_get(p_ctr, &[b"a"], false),
        Err(DataError::KindMismatch(_) | DataError::NotFound(_))
    ));

    // Advance ONLY home's clock past not_after_unix_ms (proxy's clock still considers it live!).
    // Home must independently refuse with Unauthorized and increment its expired counter.
    let expired_before = home.svc.grant_refusals().expired;
    home.clock.advance_ms(120_000);
    assert!(matches!(
        job.counter_get(p_ctr, false),
        Err(DataError::Unauthorized(_))
    ));
    assert_eq!(home.svc.grant_refusals().expired, expired_before + 1);
}

#[test]
fn forged_and_unauthorized_forwarded_grant_presentations_fail_closed() {
    let (authority, issuer, home, _proxy) = setup_home_and_proxy();
    let now = home.clock.now_unix_ms();
    let holder = worker_uri(PROXY_REGION, WORKER_1);
    let valid_grant = make_grant(7, 20, 1, 1, holder.clone(), now + HOUR_MS, &[]);
    let valid_bytes = issuer.issue(&valid_grant).unwrap();
    let valid_payload = encode_forwarded_present(&holder, &valid_bytes);

    // Non-DataNode callers (Worker, Api, non-data Log shard "0") MUST be refused with Unauthorized.
    for role in [
        SvidRole::worker(PROXY_REGION, WORKER_1),
        SvidRole::api(PROXY_REGION, "api-1"),
        SvidRole::log(PROXY_REGION, "0", "log-0"),
    ] {
        let mut cli = home.connect(&role);
        cli.send_pipelined(Opcode::GrantPresentForwarded, 0, &valid_payload)
            .unwrap();
        cli.flush().unwrap();
        let err = cli.recv_raw().unwrap_err();
        assert!(
            matches!(err, DataError::Unauthorized(_)),
            "role {role:?} must be refused: {err:?}"
        );
    }

    // Authenticated DataNode peer sending bad/forged payloads must fail closed.
    let mut peer = home.connect(&SvidRole::log(
        PROXY_REGION,
        DEFAULT_DATA_SVID_SHARD,
        "proxy-peer",
    ));

    // (1) Wrong asserted_holder != grant.holder -> Unauthorized
    let wrong_holder = encode_forwarded_present(&worker_uri(PROXY_REGION, WORKER_2), &valid_bytes);
    peer.send_pipelined(Opcode::GrantPresentForwarded, 0, &wrong_holder)
        .unwrap();
    peer.flush().unwrap();
    assert!(matches!(peer.recv_raw(), Err(DataError::Unauthorized(_))));

    // (2) Empty asserted_holder -> InvalidArgument
    let empty_holder = encode_forwarded_present("", &valid_bytes);
    peer.send_pipelined(Opcode::GrantPresentForwarded, 0, &empty_holder)
        .unwrap();
    peer.flush().unwrap();
    assert!(matches!(
        peer.recv_raw(),
        Err(DataError::InvalidArgument(_))
    ));

    // (3) Tampered signature -> Unauthorized
    let mut tampered = valid_bytes.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 0xFF;
    let tampered_payload = encode_forwarded_present(&holder, &tampered);
    peer.send_pipelined(Opcode::GrantPresentForwarded, 0, &tampered_payload)
        .unwrap();
    peer.flush().unwrap();
    assert!(matches!(peer.recv_raw(), Err(DataError::Unauthorized(_))));

    // (4) Wrong kid -> Unauthorized
    let other_issuer = DataGrantIssuer::new(DataGrantKeyPair::generate(99).unwrap());
    let wrong_kid_grant = make_grant(99, 21, 1, 1, holder.clone(), now + HOUR_MS, &[]);
    let wrong_kid_payload =
        encode_forwarded_present(&holder, &other_issuer.issue(&wrong_kid_grant).unwrap());
    peer.send_pipelined(Opcode::GrantPresentForwarded, 0, &wrong_kid_payload)
        .unwrap();
    peer.flush().unwrap();
    assert!(matches!(peer.recv_raw(), Err(DataError::Unauthorized(_))));

    // (5) Reserved namespace -> Unauthorized
    let mut reserved = valid_grant.clone();
    reserved.namespace = "rvisor.secret".into();
    let reserved_payload = encode_forwarded_present(&holder, &issuer.issue(&reserved).unwrap());
    peer.send_pipelined(Opcode::GrantPresentForwarded, 0, &reserved_payload)
        .unwrap();
    peer.flush().unwrap();
    assert!(matches!(peer.recv_raw(), Err(DataError::Unauthorized(_))));

    // (6) Wrong audience -> Unauthorized
    let mut wrong_aud = valid_grant.clone();
    wrong_aud.audience = "other.td/data".into();
    let wrong_aud_payload = encode_forwarded_present(&holder, &issuer.issue(&wrong_aud).unwrap());
    peer.send_pipelined(Opcode::GrantPresentForwarded, 0, &wrong_aud_payload)
        .unwrap();
    peer.flush().unwrap();
    assert!(matches!(peer.recv_raw(), Err(DataError::Unauthorized(_))));

    // (7) FLAG_GRANT on GrantPresentForwarded -> InvalidFrame
    peer.send_pipelined(Opcode::GrantPresentForwarded, FLAG_GRANT, &valid_payload)
        .unwrap();
    peer.flush().unwrap();
    assert!(matches!(peer.recv_raw(), Err(DataError::InvalidFrame(_))));

    drop(authority);
}

#[test]
fn home_without_grant_keys_and_plaintext_link_fail_closed() {
    let authority = new_authority();
    let issuer = DataGrantIssuer::new(DataGrantKeyPair::generate(7).unwrap());
    let pub_key = issuer.active_public_key();

    // (1) Home WITHOUT grant keys refuses GrantPresentForwarded (InvalidArgument).
    let home_no_keys = RegionNode::start(
        Arc::clone(&authority),
        None,
        DataServiceConfig {
            region_name: HOME_REGION.into(),
            region_id: 1,
            ..DataServiceConfig::default()
        },
    );
    let proxy = RegionNode::start(
        Arc::clone(&authority),
        Some(DataGrantVerifier::new([pub_key])),
        DataServiceConfig {
            region_name: PROXY_REGION.into(),
            region_id: 2,
            remote_regions: [(HOME_REGION.into(), home_no_keys.addr.to_string())].into(),
            peer_tls_config: Some(client_cfg(
                &authority,
                &SvidRole::log(PROXY_REGION, DEFAULT_DATA_SVID_SHARD, "proxy-nk"),
            )),
            ..DataServiceConfig::default()
        },
    );
    let mut home_api = home_no_keys.api();
    let mut proxy_api = proxy.api();
    let (p_ctr, h_ctr) = create_global(&mut proxy_api, &mut home_api, ObjectKind::Counter, "ctr");
    let grant = make_grant(
        7,
        30,
        1,
        1,
        worker_uri(PROXY_REGION, WORKER_1),
        home_no_keys.clock.now_unix_ms() + HOUR_MS,
        &[(
            h_ctr,
            ObjectKind::Counter,
            DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE,
        )],
    );
    let mut job = proxy.job(WORKER_1, &issuer.issue(&grant).unwrap());
    assert!(matches!(
        job.counter_add(p_ctr, 1, false),
        Err(DataError::InvalidArgument(_))
    ));
    assert_eq!(home_api.counter_get(h_ctr, false).unwrap(), 0);

    // (2) Plaintext proxy->home link (Caller::None on home) refuses GrantPresentForwarded (Unauthorized).
    let plain_svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_name: HOME_REGION.into(),
                region_id: 1,
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    assert!(plain_svc.require_grants(DataGrantVerifier::new([pub_key]), AUDIENCE));
    let plain_handle = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::clone(&plain_svc),
    )
    .unwrap()
    .spawn();
    let plain_addr = plain_handle.bound_addr().to_string();

    let proxy_plain = RegionNode::start(
        Arc::clone(&authority),
        Some(DataGrantVerifier::new([pub_key])),
        DataServiceConfig {
            region_name: PROXY_REGION.into(),
            region_id: 2,
            remote_regions: [(HOME_REGION.into(), plain_addr.clone())].into(),
            peer_tls_config: None,
            ..DataServiceConfig::default()
        },
    );
    let mut plain_direct = DataClient::connect_str(&plain_addr).unwrap();
    let mut proxy_plain_api = proxy_plain.api();
    let (p2_ctr, h2_ctr) = create_global(
        &mut proxy_plain_api,
        &mut plain_direct,
        ObjectKind::Counter,
        "ctr2",
    );
    let grant2 = make_grant(
        7,
        31,
        1,
        1,
        worker_uri(PROXY_REGION, WORKER_1),
        SystemClock::new().now_unix_ms() + HOUR_MS,
        &[(
            h2_ctr,
            ObjectKind::Counter,
            DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE,
        )],
    );
    let mut job2 = proxy_plain.job(WORKER_1, &issuer.issue(&grant2).unwrap());
    assert!(matches!(
        job2.counter_add(p2_ctr, 1, false),
        Err(DataError::Unauthorized(_))
    ));
    assert_eq!(plain_direct.counter_get(h2_ctr, false).unwrap(), 0);
    plain_handle.shutdown();
}

#[test]
fn home_enforces_replicated_fence_and_handoff_read_across_proxies() {
    let (authority, issuer, home, proxy1) = setup_home_and_proxy();
    let pub_key = issuer.active_public_key();
    let proxy2 = RegionNode::start(
        Arc::clone(&authority),
        Some(DataGrantVerifier::new([pub_key])),
        DataServiceConfig {
            region_name: PROXY2_REGION.into(),
            region_id: 3,
            remote_regions: [(HOME_REGION.into(), home.addr.to_string())].into(),
            peer_tls_config: Some(client_cfg(
                &authority,
                &SvidRole::log(PROXY2_REGION, DEFAULT_DATA_SVID_SHARD, "proxy-2"),
            )),
            ..DataServiceConfig::default()
        },
    );

    let mut home_api = home.api();
    let mut p1_api = proxy1.api();
    let mut p2_api = proxy2.api();
    let (p1_ctr, h_ctr) = create_global(&mut p1_api, &mut home_api, ObjectKind::Counter, "ctr");
    let (p1_dict, h_dict) = create_global(&mut p1_api, &mut home_api, ObjectKind::Dict, "dct");
    let (p2_ctr, _) = create_global(&mut p2_api, &mut home_api, ObjectKind::Counter, "ctr");
    let (p2_dict, _) = create_global(&mut p2_api, &mut home_api, ObjectKind::Dict, "dct");

    let all_ops = DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE | DATA_GRANT_OP_DELETE;
    let now = home.clock.now_unix_ms();

    // Placement 1 (epoch 1) writes via proxy 1 -> home fence rises to (1, 1).
    let g1 = make_grant(
        7,
        40,
        1,
        1,
        worker_uri(PROXY_REGION, WORKER_1),
        now + HOUR_MS,
        &[
            (h_ctr, ObjectKind::Counter, all_ops),
            (h_dict, ObjectKind::Dict, all_ops),
        ],
    );
    let g1_bytes = issuer.issue(&g1).unwrap();
    let mut job1 = proxy1.job(WORKER_1, &g1_bytes);
    assert_eq!(job1.counter_add(p1_ctr, 10, false).unwrap(), 10);
    job1.dict_put(p1_dict, &[(b"owner", b"p1")], false).unwrap();

    // Placement 2 (epoch 2) runs via proxy 2 -> home fence rises to (1, 2) while proxy 1 still has (1, 1)!
    let g2 = make_grant(
        7,
        40,
        1,
        2,
        worker_uri(PROXY2_REGION, WORKER_2),
        now + HOUR_MS,
        &[
            (h_ctr, ObjectKind::Counter, all_ops),
            (h_dict, ObjectKind::Dict, all_ops),
        ],
    );
    let mut job2 = proxy2.job(WORKER_2, &issuer.issue(&g2).unwrap());
    // Handoff reads via proxy 2 observe placement 1's committed writes.
    assert_eq!(job2.counter_get(p2_ctr, false).unwrap(), 10);
    assert_eq!(
        job2.dict_get(p2_dict, &[b"owner"], false).unwrap()[0]
            .as_ref()
            .unwrap()
            .value,
        b"p1"
    );

    // Stale placement 1 tries to write and delete via proxy 1 (cached handle) -> FencingTokenStale!
    let fenced_before = home.svc.grant_refusals().fenced;
    assert!(matches!(
        job1.counter_add(p1_ctr, 99, false),
        Err(DataError::FencingTokenStale(_))
    ));
    assert!(matches!(
        job1.delete_object(p1_ctr),
        Err(DataError::FencingTokenStale(_))
    ));
    assert!(home.svc.grant_refusals().fenced >= fenced_before + 2);

    // Stale placement 1 on a fresh worker connection to proxy 1 -> also FencingTokenStale!
    let mut job1_fresh = proxy1.job(WORKER_1, &g1_bytes);
    assert!(matches!(
        job1_fresh.counter_add(p1_ctr, 50, false),
        Err(DataError::FencingTokenStale(_))
    ));

    // Neither home state nor proxy 1's alias was mutated or deleted.
    assert_eq!(home_api.counter_get(h_ctr, false).unwrap(), 10);
    assert_eq!(p1_api.counter_get(p1_ctr, false).unwrap(), 10);
}

#[test]
fn raft_3node_home_cluster_survives_leader_failover_and_keeps_fence() {
    let authority = new_authority();
    let issuer = DataGrantIssuer::new(DataGrantKeyPair::generate(7).unwrap());
    let pub_key = issuer.active_public_key();
    let clock = Arc::new(SystemClock::new());

    let ids: [NodeId; 3] = [1, 2, 3];
    let mut bounds = Vec::with_capacity(3);
    let mut raft_addrs = Vec::with_capacity(3);
    for &id in &ids {
        let b = BoundRaftNode::bind_ephemeral().unwrap();
        raft_addrs.push((id, b.addr));
        bounds.push(b);
    }
    let cluster_cfg = ClusterConfig::voters_only(raft_addrs);

    struct Member {
        raft: Arc<RaftNode<DataRaftStateMachine>>,
        raft_log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
        server: Option<DataServerHandle>,
        addr: SocketAddr,
    }

    let mut members: HashMap<NodeId, Member> = HashMap::new();
    let mut peer_addrs = HashMap::new();
    for (id, b) in ids.into_iter().zip(bounds) {
        let mut rcfg = RaftConfig::new(id, cluster_cfg.clone(), WalDurability::InMemory, None);
        rcfg.heartbeat_interval_ms = 25;
        rcfg.election_timeout_min_ms = 120;
        rcfg.election_timeout_max_ms = 240;
        let sm = DataRaftStateMachine::new(HOME_REGION, 1);
        let raft = Arc::new(RaftNode::spawn(rcfg, sm, Some(b)).unwrap());
        let raft_log = Arc::new(RaftDataLog::from_node(Arc::clone(&raft)));
        let svc = Arc::new(
            DataService::with_raft_log(
                DataServiceConfig {
                    region_name: HOME_REGION.into(),
                    region_id: 1,
                    raft_compact_bytes: 0,
                    ..DataServiceConfig::default()
                },
                Arc::clone(&raft_log),
                Arc::new(MemoryStore::new()),
                Arc::clone(&clock) as Arc<dyn Clock>,
            )
            .unwrap(),
        );
        assert!(svc.require_grants(DataGrantVerifier::new([pub_key]), AUDIENCE));
        let srv = DataServer::bind_tcp_tls(
            "127.0.0.1:0",
            Arc::clone(&svc),
            server_cfg(&authority, HOME_REGION, &format!("raft-{id}")),
        )
        .unwrap()
        .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
        .spawn();
        let addr = match srv.bound_addr() {
            BoundAddress::Tcp(a) => *a,
            #[cfg(unix)]
            BoundAddress::Unix(p) => panic!("expected TCP, got {}", p.display()),
        };
        peer_addrs.insert(id, addr.to_string());
        members.insert(
            id,
            Member {
                raft,
                raft_log,
                server: Some(srv),
                addr,
            },
        );
    }
    for m in members.values() {
        for (&pid, addr) in &peer_addrs {
            m.raft_log.set_peer_addr(pid, addr.clone());
        }
    }

    let wait_leader = |members: &HashMap<NodeId, Member>, exclude: Option<NodeId>| -> NodeId {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            for (&id, m) in members {
                if Some(id) == exclude || m.server.is_none() {
                    continue;
                }
                if m.raft.is_leader() && m.raft.read_index().is_ok() {
                    return id;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out waiting for Raft leader");
    };

    let leader1 = wait_leader(&members, None);
    let leader1_addr = members[&leader1].addr;

    let proxy1 = RegionNode::start(
        Arc::clone(&authority),
        Some(DataGrantVerifier::new([pub_key])),
        DataServiceConfig {
            region_name: PROXY_REGION.into(),
            region_id: 2,
            remote_regions: [(HOME_REGION.into(), leader1_addr.to_string())].into(),
            peer_tls_config: Some(client_cfg(
                &authority,
                &SvidRole::log(PROXY_REGION, DEFAULT_DATA_SVID_SHARD, "proxy-raft-1"),
            )),
            ..DataServiceConfig::default()
        },
    );

    let mut home_api = DataClient::connect_tcp_tls_default_name(
        leader1_addr,
        client_cfg(&authority, &SvidRole::api(HOME_REGION, "api-raft")),
    )
    .unwrap();
    let mut p1_api = proxy1.api();
    let (p1_ctr, h_ctr) =
        create_global(&mut p1_api, &mut home_api, ObjectKind::Counter, "raft-ctr");

    let rw = DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE;
    let now = clock.now_unix_ms();
    let g1 = make_grant(
        7,
        50,
        1,
        1,
        worker_uri(PROXY_REGION, WORKER_1),
        now + HOUR_MS,
        &[(h_ctr, ObjectKind::Counter, rw)],
    );
    let g1_bytes = issuer.issue(&g1).unwrap();
    let mut job1 = proxy1.job(WORKER_1, &g1_bytes);
    assert_eq!(job1.counter_add(p1_ctr, 25, true).unwrap(), 25);

    // Raise fence to epoch 2 on leader 1 via proxy 1.
    let g2 = make_grant(
        7,
        50,
        1,
        2,
        worker_uri(PROXY_REGION, WORKER_1),
        now + HOUR_MS,
        &[(h_ctr, ObjectKind::Counter, rw)],
    );
    let g2_bytes = issuer.issue(&g2).unwrap();
    let mut job2 = proxy1.job(WORKER_1, &g2_bytes);
    assert_eq!(job2.counter_add(p1_ctr, 5, true).unwrap(), 30);

    // Shut down leader 1 to force failover to a new leader.
    if let Some(srv) = members.get_mut(&leader1).unwrap().server.take() {
        srv.shutdown();
    }
    members[&leader1].raft.shutdown();

    let leader2 = wait_leader(&members, Some(leader1));
    let leader2_addr = members[&leader2].addr;

    // A proxy targeting the new home leader opens the global object and forwards with a fresh
    // GrantPresentForwarded on leader 2.
    let proxy2 = RegionNode::start(
        Arc::clone(&authority),
        Some(DataGrantVerifier::new([pub_key])),
        DataServiceConfig {
            region_name: PROXY2_REGION.into(),
            region_id: 3,
            remote_regions: [(HOME_REGION.into(), leader2_addr.to_string())].into(),
            peer_tls_config: Some(client_cfg(
                &authority,
                &SvidRole::log(PROXY2_REGION, DEFAULT_DATA_SVID_SHARD, "proxy-raft-2"),
            )),
            ..DataServiceConfig::default()
        },
    );
    let mut home2_api = DataClient::connect_tcp_tls_default_name(
        leader2_addr,
        client_cfg(&authority, &SvidRole::api(HOME_REGION, "api-raft-2")),
    )
    .unwrap();
    let mut p2_api = proxy2.api();
    let (p2_ctr, h2_ctr) =
        create_global(&mut p2_api, &mut home2_api, ObjectKind::Counter, "raft-ctr");
    assert_eq!(h2_ctr, h_ctr);

    let g2_p2 = make_grant(
        7,
        50,
        1,
        2,
        worker_uri(PROXY2_REGION, WORKER_2),
        now + HOUR_MS,
        &[(h_ctr, ObjectKind::Counter, rw)],
    );
    let mut job2_p2 = proxy2.job(WORKER_2, &issuer.issue(&g2_p2).unwrap());
    assert_eq!(job2_p2.counter_get(p2_ctr, false).unwrap(), 30);
    assert_eq!(job2_p2.counter_add(p2_ctr, 12, true).unwrap(), 42);

    // Stale placement 1 (epoch 1) presented via a fresh proxy3 (which has never seen epoch 2!)
    // is STILL fenced on the new home leader via its Raft-replicated fence!
    let proxy3 = RegionNode::start(
        Arc::clone(&authority),
        Some(DataGrantVerifier::new([pub_key])),
        DataServiceConfig {
            region_name: "ap-south".into(),
            region_id: 4,
            remote_regions: [(HOME_REGION.into(), leader2_addr.to_string())].into(),
            peer_tls_config: Some(client_cfg(
                &authority,
                &SvidRole::log("ap-south", DEFAULT_DATA_SVID_SHARD, "proxy-raft-3"),
            )),
            ..DataServiceConfig::default()
        },
    );
    let mut p3_api = proxy3.api();
    let (p3_ctr, _) = create_global(&mut p3_api, &mut home2_api, ObjectKind::Counter, "raft-ctr");
    let g1_p3 = make_grant(
        7,
        50,
        1,
        1,
        worker_uri("ap-south", WORKER_1),
        now + HOUR_MS,
        &[(h_ctr, ObjectKind::Counter, rw)],
    );
    let mut stale_job = proxy3.job(WORKER_1, &issuer.issue(&g1_p3).unwrap());
    assert!(matches!(
        stale_job.counter_add(p3_ctr, 100, true),
        Err(DataError::FencingTokenStale(_))
    ));
    assert_eq!(home2_api.counter_get(h_ctr, false).unwrap(), 42);

    // Clean shutdown of remaining Raft members.
    drop(proxy1);
    drop(proxy2);
    drop(proxy3);
    for (_, mut m) in members {
        if let Some(srv) = m.server.take() {
            srv.shutdown();
        }
        m.raft.shutdown();
    }
}

#[test]
fn grant_renewal_and_worker_cert_rotation_over_pooled_connection() {
    let (_authority, issuer, home, proxy) = setup_home_and_proxy();
    let mut home_api = home.api();
    let mut proxy_api = proxy.api();
    let (p_ctr, h_ctr) = create_global(&mut proxy_api, &mut home_api, ObjectKind::Counter, "ctr");

    let rw = DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE;
    let now = home.clock.now_unix_ms();

    // Grant v1 expires at now + 60s.
    let g_v1 = make_grant(
        7,
        60,
        1,
        1,
        worker_uri(PROXY_REGION, WORKER_1),
        now + 60_000,
        &[(h_ctr, ObjectKind::Counter, rw)],
    );
    let mut worker = proxy.worker(WORKER_1);
    let h1 = worker.present_grant(&issuer.issue(&g_v1).unwrap()).unwrap();
    worker.act_under_grant(Some(h1));
    assert_eq!(worker.counter_add(p_ctr, 5, false).unwrap(), 5);

    // Renewed grant v2 (same job_id and (incarnation, epoch), later expiry now + 1 hour).
    let g_v2 = make_grant(
        7,
        60,
        1,
        1,
        worker_uri(PROXY_REGION, WORKER_1),
        now + HOUR_MS,
        &[(h_ctr, ObjectKind::Counter, rw)],
    );
    let g_v2_bytes = issuer.issue(&g_v2).unwrap();
    let h2 = worker.present_grant(&g_v2_bytes).unwrap();
    assert_eq!(h2, h1, "same job reuses connection slot");
    worker.act_under_grant(Some(h2));

    // Advance home clock past v1's expiry (still well before v2's expiry).
    // Proxy must detect raw_bytes changed, re-present v2 on the same pooled connection, and succeed!
    home.clock.advance_ms(120_000);
    assert_eq!(worker.counter_add(p_ctr, 7, false).unwrap(), 12);

    // Worker rotates certificate (new leaf SVID with identical SPIFFE URI) on a fresh connection.
    let mut rotated_worker = proxy.job(WORKER_1, &g_v2_bytes);
    assert_eq!(rotated_worker.counter_add(p_ctr, 8, false).unwrap(), 20);
    assert_eq!(home_api.counter_get(h_ctr, false).unwrap(), 20);
}
