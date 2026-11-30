#![forbid(unsafe_code)]

//! End-to-end integration tests for `SocketDataUpstreamRelay`, SVID mTLS 1.3 helpers,
//! CLI fail-closed validation, 3-node mTLS 1.3 Raft leader redirect + failover, SSRF guard,
//! and strict non-idempotent write safety.

#[allow(dead_code, unused_imports)]
#[path = "../../rvisor-warden-data/src/lib.rs"]
mod warden_data;

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BinReader, BinWriter, BoundAddress, Consistency, CreateOrOpenReq, DATA_FRAME_MAGIC,
    DATA_PROTO_VERSION, DataRaftPeerMtlsConfig, DataRaftStateMachine, DataServer, DataServerHandle,
    DataService, DataServiceConfig, FLAG_RESPONSE, FLAG_STREAM_END, FRAME_HEADER_LEN, ObjectKind,
    Opcode, RaftDataLog, RawFrameHeader, StatusCode as DataStatusCode, SystemClock,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, LeafSvid,
    PeerPolicy, RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TwoLoopAuthority,
    build_mtls_server_config, now_unix_secs,
};
use rvisor_worker_data::{
    CliParseOutcome, DEFAULT_DATA_SVID_SHARD, DEFAULT_DATA_TLS_SERVER_NAME, RVDT_FLAG_RESPONSE,
    RVDT_HEADER_LEN, RVDT_MAGIC, RVDT_STATUS_NOT_LEADER, RVDT_VERSION, SocketDataUpstreamRelay,
    UpstreamDataRelay, UpstreamEndpoint, WorkerDataConfig, WorkerDataDaemon, WorkerDataError,
    build_data_upstream_client_tls, load_svid_from_pem_files, parse_cli_args, parse_endpoint_list,
    parse_server_name,
};

use warden_data::WardenDataClient;

const TRUST_DOMAIN: &str = "rvisor.test";
const REGION: &str = "us-west";

struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-worker-data-mtls-{label}-{pid}-{n}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create unique test temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn new_authority(trust_domain: &str) -> TwoLoopAuthority {
    TwoLoopAuthority::new(
        trust_domain,
        now_unix_secs(),
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("create TwoLoopAuthority")
}

fn issue_leaf(authority: &TwoLoopAuthority, trust_domain: &str, role: &SvidRole) -> LeafSvid {
    let svid_id = SvidId::from_role(trust_domain, role).expect("SvidId::from_role");
    authority
        .issue_leaf(&svid_id, now_unix_secs(), DEFAULT_LEAF_TTL_SECS)
        .expect("issue_leaf")
}

fn encode_pem(label: &str, der: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = String::with_capacity(der.len().div_ceil(3) * 4);
    for chunk in der.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let n = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
        b64.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        b64.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            b64.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            b64.push('=');
        }
        if chunk.len() > 2 {
            b64.push(TABLE[(n & 0x3F) as usize] as char);
        } else {
            b64.push('=');
        }
    }
    let mut out = format!("-----BEGIN {label}-----\n");
    for line in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(line).unwrap());
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

fn write_svid_pem_files(
    dir: &Path,
    prefix: &str,
    leaf: &LeafSvid,
    authority: &TwoLoopAuthority,
) -> (PathBuf, PathBuf, PathBuf) {
    let cert_path = dir.join(format!("{prefix}-cert.pem"));
    let key_path = dir.join(format!("{prefix}-key.pem"));
    let bundle_path = dir.join(format!("{prefix}-bundle.pem"));

    let mut cert_pem = String::new();
    for der in &leaf.cert_chain_der {
        cert_pem.push_str(&encode_pem("CERTIFICATE", der.as_ref()));
    }
    fs::write(&cert_path, cert_pem).expect("write cert pem");

    let key_pem = encode_pem("PRIVATE KEY", &leaf.private_key_pkcs8_der);
    fs::write(&key_path, key_pem).expect("write key pem");

    let mut bundle_pem = String::new();
    for anchor in authority.trust_bundle_store().current().anchors() {
        bundle_pem.push_str(&encode_pem("CERTIFICATE", &anchor.raw_der));
    }
    fs::write(&bundle_path, bundle_pem).expect("write bundle pem");

    (cert_path, key_path, bundle_path)
}

fn encode_rvdt_request(opcode: Opcode, stream_id: u64, payload: &[u8]) -> Vec<u8> {
    let hdr = RawFrameHeader {
        magic: DATA_FRAME_MAGIC,
        version: DATA_PROTO_VERSION,
        flags: 0,
        opcode: opcode as u16,
        status: 0,
        stream_id,
        payload_len: payload.len() as u32,
    };
    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    frame.extend_from_slice(&hdr.encode());
    frame.extend_from_slice(payload);
    frame
}

fn decode_rvdt_response(frame: &[u8]) -> (RawFrameHeader, &[u8]) {
    assert!(
        frame.len() >= FRAME_HEADER_LEN,
        "response frame shorter than 24 bytes: {}",
        frame.len()
    );
    let hdr_bytes: [u8; FRAME_HEADER_LEN] = frame[..FRAME_HEADER_LEN].try_into().unwrap();
    let hdr = RawFrameHeader::decode(&hdr_bytes);
    assert_eq!(hdr.magic, DATA_FRAME_MAGIC);
    assert_eq!(hdr.version, DATA_PROTO_VERSION);
    assert_ne!(hdr.flags & FLAG_RESPONSE, 0);
    assert_eq!(FRAME_HEADER_LEN + hdr.payload_len as usize, frame.len());
    (hdr, &frame[FRAME_HEADER_LEN..])
}

fn build_hello_frame(stream_id: u64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u16(DATA_PROTO_VERSION);
    w.write_u16(DATA_PROTO_VERSION);
    w.write_str("worker-data-test");
    encode_rvdt_request(Opcode::Hello, stream_id, w.as_slice())
}

fn build_ping_frame(stream_id: u64, nonce: u64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(nonce);
    encode_rvdt_request(Opcode::Ping, stream_id, w.as_slice())
}

fn build_create_object_frame(stream_id: u64, kind: ObjectKind, name: &str) -> Vec<u8> {
    let req = CreateOrOpenReq {
        kind,
        namespace: "default".into(),
        name: name.into(),
        session_id: 0,
        consistency: Consistency::Regional,
        durable_default: true,
        capacity: 0,
        max_bytes: 0,
        ttl_ms: 0,
        obj_flags: 0,
        min_val: None,
        max_val: None,
        home_region: String::new(),
    };
    let mut w = BinWriter::new();
    req.encode(&mut w);
    encode_rvdt_request(Opcode::CreateOrOpenObject, stream_id, w.as_slice())
}

fn build_dict_put_frame(stream_id: u64, object_id: u64, key: &[u8], value: &[u8]) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_u32(1);
    w.write_bytes(key);
    w.write_bytes(value);
    encode_rvdt_request(Opcode::DictPut, stream_id, w.as_slice())
}

fn build_dict_get_frame(stream_id: u64, object_id: u64, key: &[u8]) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_u32(1);
    w.write_bytes(key);
    encode_rvdt_request(Opcode::DictGet, stream_id, w.as_slice())
}

fn build_counter_add_frame(stream_id: u64, object_id: u64, delta: i64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_i64(delta);
    encode_rvdt_request(Opcode::CounterAdd, stream_id, w.as_slice())
}

fn build_counter_get_frame(stream_id: u64, object_id: u64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    encode_rvdt_request(Opcode::CounterGet, stream_id, w.as_slice())
}

fn tcp_addr(bound: &BoundAddress) -> SocketAddr {
    match bound {
        BoundAddress::Tcp(addr) => *addr,
        BoundAddress::Unix(p) => panic!("expected TCP bound address, got unix://{}", p.display()),
    }
}

fn s(args: &[&str]) -> Vec<String> {
    args.iter().map(|v| (*v).to_owned()).collect()
}

#[test]
fn cli_validation_fails_closed() {
    let dir = TempTestDir::new("cli-validation");

    // 1. Multi --data-addr comma + repeated parsing, deduplication preserving order.
    let parsed = parse_cli_args(&s(&[
        "--listen",
        "unix:///tmp/ignore.sock",
        "--data-addr",
        "127.0.0.1:7001, tcp://127.0.0.1:7002",
        "--data-addr=127.0.0.1:7003,127.0.0.1:7001",
    ]))
    .expect("valid multi --data-addr");
    match parsed {
        CliParseOutcome::Run(cli) => {
            assert_eq!(
                cli.data_endpoints,
                vec![
                    UpstreamEndpoint::Tcp("127.0.0.1:7001".into()),
                    UpstreamEndpoint::Tcp("127.0.0.1:7002".into()),
                    UpstreamEndpoint::Tcp("127.0.0.1:7003".into()),
                ]
            );
            assert!(cli.tls.is_none());
        }
        other => panic!("expected Run, got {other:?}"),
    }

    // Empty entry or unsupported scheme in --data-addr rejected.
    assert!(parse_endpoint_list(&s(&["127.0.0.1:7001,,127.0.0.1:7002"])).is_err());
    assert!(parse_endpoint_list(&s(&["http://127.0.0.1:7001"])).is_err());
    assert!(parse_endpoint_list(&s(&["127.0.0.1:0"])).is_err());

    // 2. --tls-* without --data-addr rejected.
    assert!(matches!(
        parse_cli_args(&s(&[
            "--listen",
            "unix:///tmp/ignore.sock",
            "--tls-cert",
            "/a.pem",
            "--tls-key",
            "/b.pem",
            "--tls-trust-bundle",
            "/c.pem",
            "--tls-trust-domain",
            TRUST_DOMAIN,
            "--tls-region",
            REGION,
        ])),
        Err(WorkerDataError::InvalidConfig(_))
    ));

    // 3. Partial --tls-* flags rejected (missing each required flag in turn).
    let full_tls = [
        ("--tls-cert", "/a.pem"),
        ("--tls-key", "/b.pem"),
        ("--tls-trust-bundle", "/c.pem"),
        ("--tls-trust-domain", TRUST_DOMAIN),
        ("--tls-region", REGION),
    ];
    for omit in 0..full_tls.len() {
        let mut argv = s(&[
            "--listen",
            "unix:///tmp/ignore.sock",
            "--data-addr",
            "127.0.0.1:7001",
        ]);
        for (idx, (k, v)) in full_tls.iter().enumerate() {
            if idx != omit {
                argv.push((*k).to_owned());
                argv.push((*v).to_owned());
            }
        }
        assert!(
            matches!(
                parse_cli_args(&argv),
                Err(WorkerDataError::InvalidConfig(_))
            ),
            "omitting {} must fail closed",
            full_tls[omit].0
        );
    }

    // 4. --tls-* with unix:// --data-addr rejected (solo and mixed with TCP).
    for addr in [
        "unix:///var/run/data.sock",
        "127.0.0.1:7001,unix:///var/run/data.sock",
    ] {
        assert!(matches!(
            parse_cli_args(&s(&[
                "--listen",
                "unix:///tmp/ignore.sock",
                "--data-addr",
                addr,
                "--tls-cert",
                "/a.pem",
                "--tls-key",
                "/b.pem",
                "--tls-trust-bundle",
                "/c.pem",
                "--tls-trust-domain",
                TRUST_DOMAIN,
                "--tls-region",
                REGION,
            ])),
            Err(WorkerDataError::InvalidConfig(_))
        ));
    }

    // 5. Empty --tls-shard, --tls-trust-domain, --tls-region, or invalid --tls-server-name rejected.
    assert!(matches!(
        parse_cli_args(&s(&[
            "--listen=unix:///tmp/ignore.sock",
            "--data-addr=127.0.0.1:7001",
            "--tls-cert=/a.pem",
            "--tls-key=/b.pem",
            "--tls-trust-bundle=/c.pem",
            "--tls-trust-domain=rvisor.test",
            "--tls-region=us-west",
            "--tls-shard=   ",
        ])),
        Err(WorkerDataError::InvalidConfig(_))
    ));
    assert!(matches!(
        parse_cli_args(&s(&[
            "--listen=unix:///tmp/ignore.sock",
            "--data-addr=127.0.0.1:7001",
            "--tls-cert=/a.pem",
            "--tls-key=/b.pem",
            "--tls-trust-bundle=/c.pem",
            "--tls-trust-domain=rvisor.test",
            "--tls-region=us-west",
            "--tls-server-name=not a valid host!",
        ])),
        Err(WorkerDataError::InvalidConfig(_))
    ));

    // 6. Full valid mTLS CLI parses with defaults for shard & server_name.
    let valid = parse_cli_args(&s(&[
        "--listen=unix:///tmp/ignore.sock",
        "--data-addr=127.0.0.1:7001,127.0.0.1:7002",
        "--tls-cert=/a.pem",
        "--tls-key=/b.pem",
        "--tls-trust-bundle=/c.pem",
        "--tls-trust-domain=rvisor.test",
        "--tls-region=us-west",
    ]))
    .expect("valid mTLS CLI");
    match valid {
        CliParseOutcome::Run(cli) => {
            let tls = cli.tls.expect("tls present");
            assert_eq!(tls.shard, DEFAULT_DATA_SVID_SHARD);
            assert_eq!(tls.server_name, DEFAULT_DATA_TLS_SERVER_NAME);
        }
        other => panic!("expected Run, got {other:?}"),
    }

    // 7. Fail-closed PEM loader & SocketDataUpstreamRelay::with_tls_config on unix://.
    let auth = new_authority(TRUST_DOMAIN);
    let other_auth = new_authority(TRUST_DOMAIN);
    let leaf1 = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "w1"));
    let leaf2 = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "w2"));
    let (cert1, key1, bundle1) = write_svid_pem_files(dir.path(), "w1", &leaf1, &auth);
    let (_cert2, key2, _bundle2) = write_svid_pem_files(dir.path(), "w2", &leaf2, &auth);
    let (_oc, _ok, other_bundle) = write_svid_pem_files(
        dir.path(),
        "other",
        &issue_leaf(&other_auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "w3")),
        &other_auth,
    );

    let (loaded_leaf, loaded_bundle) =
        load_svid_from_pem_files(&cert1, &key1, &bundle1, TRUST_DOMAIN).expect("valid PEM load");
    assert_eq!(loaded_leaf.svid_id.trust_domain, TRUST_DOMAIN);

    // Mismatched private key rejected.
    assert!(load_svid_from_pem_files(&cert1, &key2, &bundle1, TRUST_DOMAIN).is_err());
    // Untrusted CA bundle rejected.
    assert!(load_svid_from_pem_files(&cert1, &key1, &other_bundle, TRUST_DOMAIN).is_err());
    // Wrong trust domain rejected.
    assert!(load_svid_from_pem_files(&cert1, &key1, &bundle1, "other.test").is_err());

    // SocketDataUpstreamRelay::with_tls_config rejects unix:// endpoints.
    let resolver = Arc::new(RotatingSvidStore::new(&loaded_leaf).expect("store"));
    let client_tls = build_data_upstream_client_tls(
        resolver,
        rvisor_infra_svid::TrustBundleStore::new(loaded_bundle),
        TRUST_DOMAIN,
        REGION,
        Some(DEFAULT_DATA_SVID_SHARD),
    )
    .expect("build_data_upstream_client_tls");
    let unix_relay = SocketDataUpstreamRelay::new_cluster(vec![UpstreamEndpoint::Unix(
        dir.path().join("data.sock"),
    )])
    .expect("unix relay");
    assert!(matches!(
        unix_relay.with_tls_config(
            client_tls,
            parse_server_name(DEFAULT_DATA_TLS_SERVER_NAME).unwrap()
        ),
        Err(WorkerDataError::InvalidConfig(_))
    ));
}

struct RaftNodeSlot {
    raft: Arc<RaftNode<DataRaftStateMachine>>,
    raft_log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
    server: Option<DataServerHandle>,
    client_addr: SocketAddr,
}

struct MtlsRaftCluster {
    authority: TwoLoopAuthority,
    nodes: HashMap<NodeId, RaftNodeSlot>,
}

impl MtlsRaftCluster {
    fn start_3node() -> Self {
        let authority = new_authority(TRUST_DOMAIN);
        let ids: [NodeId; 3] = [1, 2, 3];

        let mut bounds = Vec::with_capacity(3);
        let mut raft_addrs = Vec::with_capacity(3);
        let mut server_cfgs = HashMap::new();

        for &id in &ids {
            let role = SvidRole::log(REGION, DEFAULT_DATA_SVID_SHARD, format!("node-{id}"));
            let leaf = issue_leaf(&authority, TRUST_DOMAIN, &role);
            let resolver = Arc::new(RotatingSvidStore::new(&leaf).expect("resolver"));

            let raft_mtls = DataRaftPeerMtlsConfig::new(
                TRUST_DOMAIN,
                REGION,
                Arc::clone(&resolver),
                authority.trust_bundle_store(),
            )
            .build()
            .expect("build DataRaftPeerMtlsConfig");

            let rvdt_server_cfg = build_mtls_server_config(
                resolver,
                authority.trust_bundle_store(),
                PeerPolicy::roles_in_region(
                    TRUST_DOMAIN,
                    REGION,
                    [SvidRoleKind::Worker, SvidRoleKind::Log],
                ),
            )
            .expect("build RVDT server mTLS config");

            let bound = BoundRaftNode::bind_ephemeral_with_mtls(raft_mtls.clone())
                .expect("bind_ephemeral_with_mtls");
            raft_addrs.push((id, bound.addr));
            bounds.push((id, bound, raft_mtls));
            server_cfgs.insert(id, rvdt_server_cfg);
        }

        let cluster_cfg = ClusterConfig::voters_only(raft_addrs);
        let mut spawned = Vec::with_capacity(3);
        for (id, bound, raft_mtls) in bounds {
            let mut rcfg = RaftConfig::new(id, cluster_cfg.clone(), WalDurability::InMemory, None);
            rcfg.heartbeat_interval_ms = 50;
            rcfg.election_timeout_min_ms = 150;
            rcfg.election_timeout_max_ms = 300;
            rcfg.check_quorum_timeout_ms = 400;
            rcfg.default_timeout = Duration::from_secs(10);
            rcfg.lease_reads = true;
            rcfg = rcfg.with_peer_mtls(raft_mtls);

            let node = Arc::new(
                RaftNode::spawn(rcfg, DataRaftStateMachine::new(REGION, 1), Some(bound))
                    .expect("spawn RaftNode"),
            );
            spawned.push((id, node));
        }

        let mut nodes = HashMap::new();
        let mut peer_client_addrs: HashMap<NodeId, String> = HashMap::new();
        for (id, raft) in spawned {
            let raft_log = Arc::new(RaftDataLog::from_node(Arc::clone(&raft)));
            let svc_cfg = DataServiceConfig {
                region_name: REGION.into(),
                region_id: 1,
                ..DataServiceConfig::default()
            };
            let svc = Arc::new(
                DataService::with_raft_log(
                    svc_cfg,
                    Arc::clone(&raft_log),
                    Arc::new(MemoryStore::new()),
                    Arc::new(SystemClock::new()),
                )
                .expect("DataService::with_raft_log"),
            );
            let server =
                DataServer::bind_tcp_tls("127.0.0.1:0", svc, Arc::clone(&server_cfgs[&id]))
                    .expect("DataServer::bind_tcp_tls")
                    .spawn();
            let client_addr = tcp_addr(server.bound_addr());
            peer_client_addrs.insert(id, client_addr.to_string());
            nodes.insert(
                id,
                RaftNodeSlot {
                    raft,
                    raft_log,
                    server: Some(server),
                    client_addr,
                },
            );
        }

        for slot in nodes.values() {
            for (&pid, addr) in &peer_client_addrs {
                slot.raft_log.set_peer_addr(pid, addr.clone());
            }
        }

        let cluster = Self { authority, nodes };
        cluster
            .wait_for_leader(Duration::from_secs(20), None)
            .expect("initial 3-node mTLS Raft leader elected");
        cluster
    }

    fn wait_for_leader(&self, timeout: Duration, exclude: Option<NodeId>) -> Option<NodeId> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let best = self
                .nodes
                .iter()
                .filter(|&(&id, n)| {
                    Some(id) != exclude && !n.raft.is_stopped() && n.raft.is_leader()
                })
                .max_by_key(|(_, n)| n.raft.leader_term())
                .map(|(&id, _)| id);
            if let Some(lid) = best
                && self.nodes[&lid].raft.read_index().is_ok()
            {
                return Some(lid);
            }
            thread::sleep(Duration::from_millis(15));
        }
        None
    }

    fn stop_node(&mut self, id: NodeId) {
        if let Some(slot) = self.nodes.get_mut(&id) {
            if let Some(server) = slot.server.take() {
                server.shutdown();
            }
            slot.raft.kill();
        }
    }
}

impl Drop for MtlsRaftCluster {
    fn drop(&mut self) {
        for slot in self.nodes.values_mut() {
            if let Some(server) = slot.server.take() {
                server.shutdown();
            }
            slot.raft.shutdown();
        }
    }
}

#[test]
fn upstream_relay_3node_mtls_raft_redirect_and_leader_failover() {
    let dir = TempTestDir::new("raft-failover");
    let mut cluster = MtlsRaftCluster::start_3node();

    let initial_leader = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("initial leader");

    // Put a FOLLOWER first in the endpoint list so the very first write MUST hit NotLeader and
    // redirect to the real leader.
    let mut ordered_ids: Vec<NodeId> = cluster
        .nodes
        .keys()
        .copied()
        .filter(|&id| id != initial_leader)
        .collect();
    ordered_ids.sort_unstable();
    ordered_ids.push(initial_leader);

    let endpoints: Vec<UpstreamEndpoint> = ordered_ids
        .iter()
        .map(|id| UpstreamEndpoint::Tcp(cluster.nodes[id].client_addr.to_string()))
        .collect();
    let expected_leader_idx = ordered_ids.len() - 1;

    let worker_leaf = issue_leaf(
        &cluster.authority,
        TRUST_DOMAIN,
        &SvidRole::worker(REGION, "worker-1"),
    );
    let worker_resolver = Arc::new(RotatingSvidStore::new(&worker_leaf).expect("worker resolver"));
    let client_tls = build_data_upstream_client_tls(
        worker_resolver,
        cluster.authority.trust_bundle_store(),
        TRUST_DOMAIN,
        REGION,
        Some(DEFAULT_DATA_SVID_SHARD),
    )
    .expect("build_data_upstream_client_tls");

    let relay = Arc::new(
        SocketDataUpstreamRelay::new_cluster(endpoints)
            .expect("new_cluster")
            .with_failover_timeout(Duration::from_secs(10))
            .with_max_redirect_hops(24)
            .with_tls_config(
                client_tls,
                parse_server_name(DEFAULT_DATA_TLS_SERVER_NAME).unwrap(),
            )
            .expect("with_tls_config"),
    );
    assert!(relay.is_tls());
    assert_eq!(relay.preferred_leader_index(), 0);

    let sock_path = dir.path().join("worker-data.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default())
        .expect("WorkerDataDaemon::new")
        .with_upstream_relay(Arc::clone(&relay) as Arc<dyn UpstreamDataRelay>);
    let daemon_handle = daemon.start_unix(&sock_path).expect("start_unix");

    let mut client = WardenDataClient::connect_unix(&sock_path, 42).expect("connect_unix");

    // 1. Hello over mTLS 1.3 via WorkerDataDaemon -> SocketDataUpstreamRelay.
    let hello_reply = client
        .upstream_relay(0, &build_hello_frame(1))
        .expect("Hello");
    let (hdr, _) = decode_rvdt_response(&hello_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);

    // 2. CreateOrOpenObject(Dict) — hits follower at index 0 first, redirects via NotLeader to leader!
    let create_dict_reply = client
        .upstream_relay(0, &build_create_object_frame(2, ObjectKind::Dict, "cfg"))
        .expect("CreateOrOpenObject(Dict)");
    let (hdr, body) = decode_rvdt_response(&create_dict_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    let mut r = BinReader::new(body);
    let dict_id = r.read_u64().expect("dict_id");
    assert_eq!(
        relay.preferred_leader_index(),
        expected_leader_idx,
        "relay should have learned the real leader index after NotLeader redirect"
    );

    // 3. DictPut + DictGet.
    let put_reply = client
        .upstream_relay(dict_id, &build_dict_put_frame(3, dict_id, b"k1", b"v1"))
        .expect("DictPut");
    let (hdr, _) = decode_rvdt_response(&put_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);

    let get_reply = client
        .upstream_relay(dict_id, &build_dict_get_frame(4, dict_id, b"k1"))
        .expect("DictGet");
    let (hdr, body) = decode_rvdt_response(&get_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    let mut r = BinReader::new(body);
    assert_eq!(r.read_u32().unwrap(), 1);
    assert_eq!(r.read_u8().unwrap(), 1);
    let _ver = r.read_u64().unwrap();
    assert_eq!(r.read_bytes_vec().unwrap(), b"v1");

    // 4. CreateOrOpenObject(Counter) + CounterAdd(10) + CounterGet.
    let create_cnt_reply = client
        .upstream_relay(
            0,
            &build_create_object_frame(5, ObjectKind::Counter, "hits"),
        )
        .expect("CreateOrOpenObject(Counter)");
    let (hdr, body) = decode_rvdt_response(&create_cnt_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    let counter_id = BinReader::new(body).read_u64().expect("counter_id");

    let add_reply = client
        .upstream_relay(counter_id, &build_counter_add_frame(6, counter_id, 10))
        .expect("CounterAdd(10)");
    let (hdr, body) = decode_rvdt_response(&add_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    assert_eq!(BinReader::new(body).read_i64().unwrap(), 10);

    // 5. Kill the current Raft leader and verify automatic mTLS failover with zero data loss!
    cluster.stop_node(initial_leader);
    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(15), Some(initial_leader))
        .expect("new Raft leader elected after killing initial leader");
    assert_ne!(new_leader, initial_leader);

    // Read previously committed Dict key from the new leader.
    let get_after = client
        .upstream_relay(dict_id, &build_dict_get_frame(7, dict_id, b"k1"))
        .expect("DictGet after leader failover");
    let (hdr, body) = decode_rvdt_response(&get_after);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    let mut r = BinReader::new(body);
    assert_eq!(r.read_u32().unwrap(), 1);
    assert_eq!(r.read_u8().unwrap(), 1);
    let _ver = r.read_u64().unwrap();
    assert_eq!(r.read_bytes_vec().unwrap(), b"v1");

    // Verify relay moved preferred_leader_index off the stopped leader.
    assert_ne!(relay.preferred_leader_index(), expected_leader_idx);

    // Write new data on the new leader and read back both Counter and Dict.
    let add_after = client
        .upstream_relay(counter_id, &build_counter_add_frame(8, counter_id, 5))
        .expect("CounterAdd(5) after failover");
    let (hdr, body) = decode_rvdt_response(&add_after);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    assert_eq!(BinReader::new(body).read_i64().unwrap(), 15);

    let get_cnt = client
        .upstream_relay(counter_id, &build_counter_get_frame(9, counter_id))
        .expect("CounterGet after failover");
    let (hdr, body) = decode_rvdt_response(&get_cnt);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    assert_eq!(BinReader::new(body).read_i64().unwrap(), 15);

    drop(client);
    daemon_handle.shutdown();
}

fn spawn_single_mtls_data_server(
    authority: &TwoLoopAuthority,
    trust_domain: &str,
    server_role: &SvidRole,
    server_region: &str,
) -> (DataServerHandle, SocketAddr) {
    let leaf = issue_leaf(authority, trust_domain, server_role);
    let resolver = Arc::new(RotatingSvidStore::new(&leaf).expect("resolver"));
    let server_cfg = build_mtls_server_config(
        resolver,
        authority.trust_bundle_store(),
        PeerPolicy::roles_in_region(
            trust_domain,
            server_region,
            [SvidRoleKind::Worker, SvidRoleKind::Log],
        ),
    )
    .expect("build_mtls_server_config");

    let svc = Arc::new(DataService::in_memory());
    let handle = DataServer::bind_tcp_tls("127.0.0.1:0", svc, server_cfg)
        .expect("bind_tcp_tls")
        .spawn();
    let addr = tcp_addr(handle.bound_addr());
    (handle, addr)
}

fn encode_mock_not_leader_reply(stream_id: u64, opcode: u16, leader_hint: &str) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&(leader_hint.len() as u32).to_le_bytes());
    payload.extend_from_slice(leader_hint.as_bytes());
    let msg = b"not leader";
    payload.extend_from_slice(&(msg.len() as u32).to_le_bytes());
    payload.extend_from_slice(msg);

    let mut frame = Vec::with_capacity(RVDT_HEADER_LEN + payload.len());
    frame.extend_from_slice(&RVDT_MAGIC);
    frame.extend_from_slice(&RVDT_VERSION.to_le_bytes());
    frame.extend_from_slice(&(RVDT_FLAG_RESPONSE | FLAG_STREAM_END).to_le_bytes());
    frame.extend_from_slice(&opcode.to_le_bytes());
    frame.extend_from_slice(&RVDT_STATUS_NOT_LEADER.to_le_bytes());
    frame.extend_from_slice(&stream_id.to_le_bytes());
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(&payload);
    frame
}

fn encode_mock_ok_reply(stream_id: u64, opcode: u16, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(RVDT_HEADER_LEN + payload.len());
    frame.extend_from_slice(&RVDT_MAGIC);
    frame.extend_from_slice(&RVDT_VERSION.to_le_bytes());
    frame.extend_from_slice(&(RVDT_FLAG_RESPONSE | FLAG_STREAM_END).to_le_bytes());
    frame.extend_from_slice(&opcode.to_le_bytes());
    frame.extend_from_slice(&0u16.to_le_bytes());
    frame.extend_from_slice(&stream_id.to_le_bytes());
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

fn read_one_rvdt_request(stream: &mut std::net::TcpStream) -> std::io::Result<(u16, u64, Vec<u8>)> {
    let mut hdr = [0u8; RVDT_HEADER_LEN];
    stream.read_exact(&mut hdr)?;
    let opcode = u16::from_le_bytes([hdr[8], hdr[9]]);
    let stream_id = u64::from_le_bytes(hdr[12..20].try_into().unwrap());
    let len = u32::from_le_bytes(hdr[20..24].try_into().unwrap()) as usize;
    let mut body = vec![0u8; len];
    if len > 0 {
        stream.read_exact(&mut body)?;
    }
    Ok((opcode, stream_id, body))
}

#[test]
fn upstream_relay_security_and_ssrf_and_idempotency() {
    let auth = new_authority(TRUST_DOMAIN);
    let worker_leaf = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-sec"));
    let worker_resolver = Arc::new(RotatingSvidStore::new(&worker_leaf).expect("resolver"));
    let client_tls = build_data_upstream_client_tls(
        worker_resolver,
        auth.trust_bundle_store(),
        TRUST_DOMAIN,
        REGION,
        Some(DEFAULT_DATA_SVID_SHARD),
    )
    .expect("client_tls");
    let sni = parse_server_name(DEFAULT_DATA_TLS_SERVER_NAME).unwrap();

    // 1. Wrong shard rejected (`shard = "0"` vs expected `"data"`).
    {
        let (srv, addr) = spawn_single_mtls_data_server(
            &auth,
            TRUST_DOMAIN,
            &SvidRole::log(REGION, "0", "n1"),
            REGION,
        );
        let relay =
            SocketDataUpstreamRelay::new_cluster(vec![UpstreamEndpoint::Tcp(addr.to_string())])
                .unwrap()
                .with_handshake_timeout(Duration::from_secs(2))
                .with_failover_timeout(Duration::from_millis(300))
                .with_tls_config(Arc::clone(&client_tls), sni.clone())
                .unwrap();
        let res = relay.forward(1, 0, &build_ping_frame(1, 99));
        assert!(
            matches!(res, Err(WorkerDataError::UpstreamUnavailable(_))),
            "wrong shard must be rejected, got {res:?}"
        );
        srv.shutdown();
    }

    // 2. Untrusted CA rejected.
    {
        let rogue_auth = new_authority(TRUST_DOMAIN);
        let (srv, addr) = spawn_single_mtls_data_server(
            &rogue_auth,
            TRUST_DOMAIN,
            &SvidRole::log(REGION, DEFAULT_DATA_SVID_SHARD, "n1"),
            REGION,
        );
        let relay =
            SocketDataUpstreamRelay::new_cluster(vec![UpstreamEndpoint::Tcp(addr.to_string())])
                .unwrap()
                .with_handshake_timeout(Duration::from_secs(2))
                .with_failover_timeout(Duration::from_millis(300))
                .with_tls_config(Arc::clone(&client_tls), sni.clone())
                .unwrap();
        let res = relay.forward(1, 0, &build_ping_frame(2, 100));
        assert!(
            matches!(res, Err(WorkerDataError::UpstreamUnavailable(_))),
            "untrusted CA must be rejected, got {res:?}"
        );
        srv.shutdown();
    }

    // 3. Wrong region rejected (`"eu-west"` vs expected `"us-west"`).
    {
        let (srv, addr) = spawn_single_mtls_data_server(
            &auth,
            TRUST_DOMAIN,
            &SvidRole::log("eu-west", DEFAULT_DATA_SVID_SHARD, "n1"),
            "eu-west",
        );
        let relay =
            SocketDataUpstreamRelay::new_cluster(vec![UpstreamEndpoint::Tcp(addr.to_string())])
                .unwrap()
                .with_handshake_timeout(Duration::from_secs(2))
                .with_failover_timeout(Duration::from_millis(300))
                .with_tls_config(Arc::clone(&client_tls), sni)
                .unwrap();
        let res = relay.forward(1, 0, &build_ping_frame(3, 101));
        assert!(
            matches!(res, Err(WorkerDataError::UpstreamUnavailable(_))),
            "wrong region must be rejected, got {res:?}"
        );
        srv.shutdown();
    }

    // 4. SSRF guard: NotLeader pointing to an unconfigured canary listener MUST NOT connect to it.
    {
        let canary_listener = TcpListener::bind("127.0.0.1:0").expect("bind canary");
        canary_listener.set_nonblocking(true).unwrap();
        let canary_addr = canary_listener.local_addr().unwrap();
        let canary_hits = Arc::new(AtomicUsize::new(0));
        let stop_canary = Arc::new(AtomicBool::new(false));
        let canary_hits_bg = Arc::clone(&canary_hits);
        let stop_canary_bg = Arc::clone(&stop_canary);
        let canary_thread = thread::spawn(move || {
            while !stop_canary_bg.load(Ordering::Relaxed) {
                match canary_listener.accept() {
                    Ok((_s, _)) => {
                        canary_hits_bg.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let redirect_listener = TcpListener::bind("127.0.0.1:0").expect("bind redirector");
        let redirect_addr = redirect_listener.local_addr().unwrap();
        let canary_hint = canary_addr.to_string();
        let redirect_thread = thread::spawn(move || {
            if let Ok((mut stream, _)) = redirect_listener.accept() {
                while let Ok((opcode, stream_id, _)) = read_one_rvdt_request(&mut stream) {
                    let reply = encode_mock_not_leader_reply(stream_id, opcode, &canary_hint);
                    if stream.write_all(&reply).is_err() {
                        break;
                    }
                }
            }
        });

        let relay = SocketDataUpstreamRelay::new_cluster(vec![UpstreamEndpoint::Tcp(
            redirect_addr.to_string(),
        )])
        .unwrap()
        .with_max_redirect_hops(2)
        .with_failover_timeout(Duration::from_millis(250));

        let reply = relay
            .forward(1, 0, &build_ping_frame(4, 123))
            .expect("returns NotLeader reply after exhausting hops without dialing canary");
        let (hdr, _) = decode_rvdt_response(&reply);
        assert_eq!(hdr.status, RVDT_STATUS_NOT_LEADER);

        stop_canary.store(true, Ordering::Relaxed);
        let _ = canary_thread.join();
        drop(relay);
        let _ = redirect_thread.join();
        assert_eq!(
            canary_hits.load(Ordering::SeqCst),
            0,
            "SSRF guard failed: relay connected to unconfigured canary listener!"
        );
    }

    // 5. Strict non-idempotent write safety vs idempotent read failover.
    {
        // Endpoint 0: reads one RVDT request and immediately drops the TCP connection without replying.
        let drop_listener = TcpListener::bind("127.0.0.1:0").expect("bind dropper");
        drop_listener.set_nonblocking(true).unwrap();
        let drop_addr = drop_listener.local_addr().unwrap();
        let stop_mocks = Arc::new(AtomicBool::new(false));
        let stop_drop = Arc::clone(&stop_mocks);
        let drop_thread = thread::spawn(move || {
            while !stop_drop.load(Ordering::Relaxed) {
                match drop_listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = read_one_rvdt_request(&mut stream);
                        drop(stream); // Drop without replying!
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        // Endpoint 1: healthy backup that counts every request it receives and replies Ok.
        let backup_listener = TcpListener::bind("127.0.0.1:0").expect("bind backup");
        backup_listener.set_nonblocking(true).unwrap();
        let backup_addr = backup_listener.local_addr().unwrap();
        let backup_requests = Arc::new(AtomicUsize::new(0));
        let backup_requests_bg = Arc::clone(&backup_requests);
        let stop_backup = Arc::clone(&stop_mocks);
        let backup_thread = thread::spawn(move || {
            while !stop_backup.load(Ordering::Relaxed) {
                match backup_listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        while let Ok((opcode, stream_id, _)) = read_one_rvdt_request(&mut stream) {
                            backup_requests_bg.fetch_add(1, Ordering::SeqCst);
                            let reply = encode_mock_ok_reply(stream_id, opcode, b"ok-backup");
                            if stream.write_all(&reply).is_err() {
                                break;
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        // 5a. Non-idempotent CounterAdd (0x0401) MUST NOT retry on endpoint 1 after endpoint 0 drops!
        let write_relay = SocketDataUpstreamRelay::new_cluster(vec![
            UpstreamEndpoint::Tcp(drop_addr.to_string()),
            UpstreamEndpoint::Tcp(backup_addr.to_string()),
        ])
        .unwrap();
        let write_res = write_relay.forward(1, 7, &build_counter_add_frame(10, 7, 1));
        assert!(
            matches!(write_res, Err(WorkerDataError::UpstreamUnavailable(_))),
            "non-idempotent CounterAdd must fail immediately after post-write drop, got {write_res:?}"
        );
        assert_eq!(
            backup_requests.load(Ordering::SeqCst),
            0,
            "non-idempotent CounterAdd MUST NOT be retried on backup endpoint!"
        );

        // 5b. Idempotent Ping (0x0002) and DictGet (0x0301) DO fail over cleanly to endpoint 1!
        let ping_relay = SocketDataUpstreamRelay::new_cluster(vec![
            UpstreamEndpoint::Tcp(drop_addr.to_string()),
            UpstreamEndpoint::Tcp(backup_addr.to_string()),
        ])
        .unwrap();
        let ping_reply = ping_relay
            .forward(1, 0, &build_ping_frame(11, 42))
            .expect("idempotent Ping should fail over to backup");
        let (hdr, body) = decode_rvdt_response(&ping_reply);
        assert_eq!(hdr.status, 0);
        assert_eq!(body, b"ok-backup");
        assert_eq!(backup_requests.load(Ordering::SeqCst), 1);

        let dict_get_relay = SocketDataUpstreamRelay::new_cluster(vec![
            UpstreamEndpoint::Tcp(drop_addr.to_string()),
            UpstreamEndpoint::Tcp(backup_addr.to_string()),
        ])
        .unwrap();
        let get_reply = dict_get_relay
            .forward(1, 7, &build_dict_get_frame(12, 7, b"k"))
            .expect("idempotent DictGet should fail over to backup");
        let (hdr, body) = decode_rvdt_response(&get_reply);
        assert_eq!(hdr.status, 0);
        assert_eq!(body, b"ok-backup");
        assert_eq!(backup_requests.load(Ordering::SeqCst), 2);

        stop_mocks.store(true, Ordering::Relaxed);
        drop(write_relay);
        drop(ping_relay);
        drop(dict_get_relay);
        let _ = drop_thread.join();
        let _ = backup_thread.join();
    }
}
