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
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustls::client::danger::HandshakeSignatureValid;
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, ServerConfig, SignatureScheme};
use rustls_pki_types::{CertificateDer, UnixTime};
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
use rvisor_infra_svid::pem::{
    PemSvidError, PemSvidReloader, SvidPemPaths, load_svid_from_pem_files, write_svid_pem_files,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, LeafSvid,
    ParsedCert, PeerPolicy, RotatingSvidStore, SvidClientCertVerifier, SvidId, SvidRole,
    SvidRoleKind, TwoLoopAuthority, build_mtls_server_config, now_unix_secs,
};
use rvisor_protocol::JobId;
use rvisor_worker_data::{
    CliParseOutcome, DEFAULT_DATA_SVID_SHARD, DEFAULT_DATA_TLS_SERVER_NAME,
    DEFAULT_SVID_RELOAD_INTERVAL_MS, RVDT_FLAG_RESPONSE, RVDT_HEADER_LEN, RVDT_MAGIC,
    RVDT_STATUS_DRAINING, RVDT_STATUS_NOT_LEADER, RVDT_VERSION, SocketDataUpstreamRelay,
    StatusCode, UpstreamDataRelay, UpstreamEndpoint, WorkerDataConfig, WorkerDataDaemon,
    WorkerDataError, build_data_upstream_client_tls, parse_cli_args, parse_endpoint_list,
    parse_server_name, run_data_relay_main,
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

fn pem_paths(dir: &Path, prefix: &str, trust_domain: &str) -> SvidPemPaths {
    SvidPemPaths::new(
        dir.join(format!("{prefix}-cert.pem")),
        dir.join(format!("{prefix}-key.pem")),
        dir.join(format!("{prefix}-bundle.pem")),
        trust_domain,
    )
}

fn leaf_serial(leaf: &LeafSvid) -> Vec<u8> {
    ParsedCert::from_der(leaf.cert_chain_der[0].as_ref())
        .expect("parse leaf cert")
        .serial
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

    // 6. Full valid mTLS CLI parses with defaults for shard, server_name, and reload_interval_ms.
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
            assert_eq!(tls.reload_interval_ms, DEFAULT_SVID_RELOAD_INTERVAL_MS);
        }
        other => panic!("expected Run, got {other:?}"),
    }

    for (raw, expected) in [("250", 250u64), ("0", 0u64)] {
        let parsed = parse_cli_args(&s(&[
            "--listen=unix:///tmp/ignore.sock",
            "--data-addr=127.0.0.1:7001",
            "--tls-cert=/a.pem",
            "--tls-key=/b.pem",
            "--tls-trust-bundle=/c.pem",
            "--tls-trust-domain=rvisor.test",
            "--tls-region=us-west",
            &format!("--tls-reload-interval-ms={raw}"),
        ]))
        .expect("valid --tls-reload-interval-ms");
        match parsed {
            CliParseOutcome::Run(cli) => {
                assert_eq!(cli.tls.expect("tls").reload_interval_ms, expected);
            }
            other => panic!("expected Run, got {other:?}"),
        }
    }

    for bad in ["not-a-number", "-1", ""] {
        assert!(matches!(
            parse_cli_args(&s(&[
                "--listen=unix:///tmp/ignore.sock",
                "--data-addr=127.0.0.1:7001",
                "--tls-cert=/a.pem",
                "--tls-key=/b.pem",
                "--tls-trust-bundle=/c.pem",
                "--tls-trust-domain=rvisor.test",
                "--tls-region=us-west",
                "--tls-reload-interval-ms",
                bad,
            ])),
            Err(WorkerDataError::InvalidConfig(_))
        ));
    }

    assert!(matches!(
        parse_cli_args(&s(&[
            "--listen=unix:///tmp/ignore.sock",
            "--data-addr=127.0.0.1:7001",
            "--tls-reload-interval-ms=250",
        ])),
        Err(WorkerDataError::InvalidConfig(_))
    ));
    assert!(matches!(
        parse_cli_args(&s(&[
            "--listen=unix:///tmp/ignore.sock",
            "--tls-reload-interval-ms=250",
        ])),
        Err(WorkerDataError::InvalidConfig(_))
    ));

    // 7. Fail-closed canonical PEM loader & SocketDataUpstreamRelay::with_tls_config on unix://.
    let auth = new_authority(TRUST_DOMAIN);
    let other_auth = new_authority(TRUST_DOMAIN);
    let bundle = auth.trust_bundle_store().current();
    let other_bundle = other_auth.trust_bundle_store().current();
    let leaf1 = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "w1"));
    let leaf2 = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "w2"));
    let paths1 = pem_paths(dir.path(), "w1", TRUST_DOMAIN);
    let paths2 = pem_paths(dir.path(), "w2", TRUST_DOMAIN);
    let other_paths = pem_paths(dir.path(), "other", TRUST_DOMAIN);
    write_svid_pem_files(&paths1, &leaf1, &bundle).expect("write w1");
    write_svid_pem_files(&paths2, &leaf2, &bundle).expect("write w2");
    write_svid_pem_files(
        &other_paths,
        &issue_leaf(&other_auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "w3")),
        &other_bundle,
    )
    .expect("write other");

    let loaded = load_svid_from_pem_files(&paths1).expect("valid PEM load");
    assert_eq!(loaded.svid_id.trust_domain, TRUST_DOMAIN);

    assert!(
        load_svid_from_pem_files(&SvidPemPaths::new(
            &paths1.cert_chain,
            &paths2.private_key,
            &paths1.trust_bundle,
            TRUST_DOMAIN,
        ))
        .is_err()
    );
    assert!(
        load_svid_from_pem_files(&SvidPemPaths::new(
            &paths1.cert_chain,
            &paths1.private_key,
            &other_paths.trust_bundle,
            TRUST_DOMAIN,
        ))
        .is_err()
    );
    assert!(
        load_svid_from_pem_files(&SvidPemPaths::new(
            &paths1.cert_chain,
            &paths1.private_key,
            &paths1.trust_bundle,
            "other.test",
        ))
        .is_err()
    );

    let missing_cert = dir.path().join("missing-cert.pem");
    let err = run_data_relay_main(&s(&[
        &format!(
            "--listen=unix://{}",
            dir.path().join("unused.sock").display()
        ),
        "--data-addr=127.0.0.1:7001",
        &format!("--tls-cert={}", missing_cert.display()),
        &format!("--tls-key={}", paths1.private_key.display()),
        &format!("--tls-trust-bundle={}", paths1.trust_bundle.display()),
        "--tls-trust-domain=rvisor.test",
        "--tls-region=us-west",
    ]))
    .expect_err("missing cert must fail closed");
    match err {
        WorkerDataError::InvalidConfig(msg) => {
            assert!(
                msg.contains(&missing_cert.display().to_string()),
                "error message should preserve offending path: {msg}"
            );
        }
        other => panic!("expected InvalidConfig, got {other:?}"),
    }

    // SocketDataUpstreamRelay::with_tls_config rejects unix:// endpoints.
    let client_tls = build_data_upstream_client_tls(
        Arc::clone(&loaded.resolver),
        loaded.trust_bundle.clone(),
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

    let mut client =
        WardenDataClient::connect_unix(&sock_path, JobId::new(0, 42)).expect("connect_unix");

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

fn encode_mock_draining_reply(stream_id: u64, opcode: u16) -> Vec<u8> {
    let msg = b"draining";
    let mut frame = Vec::with_capacity(RVDT_HEADER_LEN + 4 + msg.len());
    frame.extend_from_slice(&RVDT_MAGIC);
    frame.extend_from_slice(&RVDT_VERSION.to_le_bytes());
    frame.extend_from_slice(&(RVDT_FLAG_RESPONSE | FLAG_STREAM_END).to_le_bytes());
    frame.extend_from_slice(&opcode.to_le_bytes());
    frame.extend_from_slice(&RVDT_STATUS_DRAINING.to_le_bytes());
    frame.extend_from_slice(&stream_id.to_le_bytes());
    frame.extend_from_slice(&(4 + msg.len() as u32).to_le_bytes());
    frame.extend_from_slice(&(msg.len() as u32).to_le_bytes());
    frame.extend_from_slice(msg);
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
        let res = relay.forward(JobId::new(0, 1), 0, &build_ping_frame(1, 99));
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
        let res = relay.forward(JobId::new(0, 1), 0, &build_ping_frame(2, 100));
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
        let res = relay.forward(JobId::new(0, 1), 0, &build_ping_frame(3, 101));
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
            .forward(JobId::new(0, 1), 0, &build_ping_frame(4, 123))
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
        let write_res =
            write_relay.forward(JobId::new(0, 1), 7, &build_counter_add_frame(10, 7, 1));
        assert!(
            matches!(write_res, Err(WorkerDataError::UpstreamOutcomeUnknown(_))),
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
            .forward(JobId::new(0, 1), 0, &build_ping_frame(11, 42))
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
            .forward(JobId::new(0, 1), 7, &build_dict_get_frame(12, 7, b"k"))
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

type ObservedClientCerts = Arc<Mutex<Vec<(SvidId, Vec<u8>)>>>;

#[derive(Debug)]
struct RecordingClientCertVerifier {
    inner: SvidClientCertVerifier,
    observed: ObservedClientCerts,
}

impl ClientCertVerifier for RecordingClientCertVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.inner.root_hint_subjects()
    }

    fn offer_client_auth(&self) -> bool {
        self.inner.offer_client_auth()
    }

    fn client_auth_mandatory(&self) -> bool {
        self.inner.client_auth_mandatory()
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        let verified = self
            .inner
            .verify_client_cert(end_entity, intermediates, now)?;
        let parsed = ParsedCert::from_der(end_entity.as_ref()).expect("parse verified client cert");
        let svid_id = parsed.spiffe_id().expect("extract verified client svid");
        self.observed.lock().unwrap().push((svid_id, parsed.serial));
        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// An upstream for one connection: reads one request, counts it, writes `answer` and closes.
fn spawn_upstream_answering(
    answer: Vec<u8>,
) -> (SocketAddr, Arc<AtomicUsize>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind upstream");
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&requests);
    let upstream = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut stream = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("primary accept: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        if read_one_rvdt_request(&mut stream).is_ok() {
            seen.fetch_add(1, Ordering::SeqCst);
        }
        let _ = stream.write_all(&answer);
    });
    (addr, requests, upstream)
}

#[test]
fn a_write_whose_answer_is_lost_is_outcome_unknown_and_one_never_sent_is_not() {
    let job = JobId::new(0, 1);
    let add = build_counter_add_frame(1, 7, 1);
    let relay_to = |endpoint| SocketDataUpstreamRelay::new_cluster(vec![endpoint]).unwrap();

    // The upstream takes the request and closes, or answers with bytes that are no frame.
    for (what, answer) in [
        ("closed", Vec::new()),
        ("no frame", vec![0xAB; RVDT_HEADER_LEN]),
    ] {
        let (addr, requests, upstream) = spawn_upstream_answering(answer);
        let err = relay_to(UpstreamEndpoint::Tcp(addr.to_string()))
            .forward(job, 7, &add)
            .expect_err(what);
        assert!(
            matches!(err, WorkerDataError::UpstreamOutcomeUnknown(_)),
            "{what}: {err:?}"
        );
        assert_eq!(err.to_wire().0, StatusCode::OutcomeUnknown, "{what}");
        upstream.join().unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 1, "{what}: sent once");
    }

    // Nothing listens, so the request was never written.
    let dir = TempTestDir::new("upstream-absent");
    let err = relay_to(UpstreamEndpoint::Unix(dir.path.join("absent.sock")))
        .forward(job, 7, &add)
        .expect_err("no upstream");
    assert!(
        matches!(err, WorkerDataError::UpstreamUnavailable(_)),
        "{err:?}"
    );
    assert_eq!(err.to_wire().0, StatusCode::UpstreamUnavailable);

    // A read whose answer is lost changed nothing and keeps its error.
    let (addr, _requests, upstream) = spawn_upstream_answering(Vec::new());
    let err = relay_to(UpstreamEndpoint::Tcp(addr.to_string()))
        .forward(job, 7, &build_dict_get_frame(2, 7, b"k"))
        .expect_err("read");
    assert!(
        matches!(err, WorkerDataError::UpstreamUnavailable(_)),
        "{err:?}"
    );
    upstream.join().unwrap();
}

/// Keep the backup available until forward returns or its caller unwinds.
fn spawn_backup_upstream(
    answer: Vec<u8>,
) -> (
    SocketAddr,
    std::sync::mpsc::Sender<()>,
    thread::JoinHandle<bool>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind backup");
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let (done, finished) = std::sync::mpsc::channel();
    let backup = thread::spawn(move || {
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    let came = read_one_rvdt_request(&mut stream).is_ok();
                    let _ = stream.write_all(&answer);
                    return came;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    match finished.recv_timeout(Duration::from_millis(5)) {
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        _ => return false,
                    }
                }
                Err(err) => panic!("backup accept: {err}"),
            }
        }
    });
    (addr, done, backup)
}

fn relay_to_pair(first: SocketAddr, second: SocketAddr) -> SocketDataUpstreamRelay {
    SocketDataUpstreamRelay::new_cluster(vec![
        UpstreamEndpoint::Tcp(first.to_string()),
        UpstreamEndpoint::Tcp(second.to_string()),
    ])
    .unwrap()
}

#[test]
fn an_unrelated_not_leader_does_not_resend_a_mutation() {
    let job = JobId::new(0, 1);
    let add = build_counter_add_frame(1, 7, 1);
    let opcode = u16::from_le_bytes([add[8], add[9]]);
    let ok = encode_mock_ok_reply(1, opcode, &1i64.to_le_bytes());

    for (what, stream_id, reply_opcode) in [
        ("another stream", 99, opcode),
        ("another opcode", 1, Opcode::Ping as u16),
    ] {
        let (backup_addr, done, backup) = spawn_backup_upstream(ok.clone());
        let refusal =
            encode_mock_not_leader_reply(stream_id, reply_opcode, &backup_addr.to_string());
        let (addr, requests, upstream) = spawn_upstream_answering(refusal);

        let result = relay_to_pair(addr, backup_addr).forward(job, 7, &add);
        let _ = done.send(());
        upstream.join().unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 1, "{what}");
        assert!(
            !backup.join().unwrap(),
            "{what}: the second endpoint received a copy of the mutation; result={result:?}"
        );
        assert!(
            matches!(result, Err(WorkerDataError::UpstreamOutcomeUnknown(_))),
            "{what}: {result:?}"
        );
    }

    // A read answered for another stream is not handed to the caller as its answer.
    let (backup_addr, done, backup) = spawn_backup_upstream(ok);
    let get = build_dict_get_frame(2, 7, b"k");
    let get_opcode = u16::from_le_bytes([get[8], get[9]]);
    let refusal = encode_mock_not_leader_reply(99, get_opcode, &backup_addr.to_string());
    let (addr, _requests, upstream) = spawn_upstream_answering(refusal);
    let result = relay_to_pair(addr, backup_addr).forward(job, 7, &get);
    let _ = done.send(());
    upstream.join().unwrap();
    backup.join().unwrap();
    assert!(
        matches!(result, Err(WorkerDataError::Protocol(_))),
        "{result:?}"
    );
}

fn encode_mock_refusal(stream_id: u64, opcode: u16, status: u16, payload: &[u8]) -> Vec<u8> {
    let mut frame = encode_mock_ok_reply(stream_id, opcode, payload);
    frame[10..12].copy_from_slice(&status.to_le_bytes());
    frame
}

#[test]
fn a_malformed_refusal_does_not_resend_a_mutation() {
    let job = JobId::new(0, 1);
    let add = build_counter_add_frame(1, 7, 1);
    let opcode = u16::from_le_bytes([add[8], add[9]]);
    let ok = encode_mock_ok_reply(1, opcode, &1i64.to_le_bytes());
    let str_bytes = |s: &[u8]| [&(s.len() as u32).to_le_bytes()[..], s].concat();
    let ping = Opcode::Ping as u16;

    for (what, stream_id, reply_opcode, status, payload) in [
        (
            "NotLeader, no body",
            1,
            opcode,
            RVDT_STATUS_NOT_LEADER,
            vec![],
        ),
        (
            "NotLeader, no message",
            1,
            opcode,
            RVDT_STATUS_NOT_LEADER,
            str_bytes(b""),
        ),
        (
            "NotLeader, trailing byte",
            1,
            opcode,
            RVDT_STATUS_NOT_LEADER,
            [str_bytes(b""), str_bytes(b"not leader"), vec![0]].concat(),
        ),
        (
            "NotLeader, hint not UTF-8",
            1,
            opcode,
            RVDT_STATUS_NOT_LEADER,
            [str_bytes(&[0xff]), str_bytes(b"not leader")].concat(),
        ),
        ("Draining, no body", 1, opcode, RVDT_STATUS_DRAINING, vec![]),
        (
            "Draining, short message",
            1,
            opcode,
            RVDT_STATUS_DRAINING,
            vec![9, 0, 0, 0, b'x'],
        ),
        (
            "drain notice, no body",
            0,
            ping,
            RVDT_STATUS_DRAINING,
            vec![],
        ),
    ] {
        let (backup_addr, done, backup) = spawn_backup_upstream(ok.clone());
        let refusal = encode_mock_refusal(stream_id, reply_opcode, status, &payload);
        let (addr, requests, upstream) = spawn_upstream_answering(refusal);

        let result = relay_to_pair(addr, backup_addr).forward(job, 7, &add);
        let _ = done.send(());
        upstream.join().unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 1, "{what}");
        assert!(
            !backup.join().unwrap(),
            "{what}: the second endpoint received a copy of the mutation; result={result:?}"
        );
        assert!(
            matches!(result, Err(WorkerDataError::UpstreamOutcomeUnknown(_))),
            "{what}: {result:?}"
        );
    }

    // A read is not answered with a refusal the relay could not decode.
    let (backup_addr, done, backup) = spawn_backup_upstream(ok);
    let get = build_dict_get_frame(2, 7, b"k");
    let get_opcode = u16::from_le_bytes([get[8], get[9]]);
    let refusal = encode_mock_refusal(2, get_opcode, RVDT_STATUS_NOT_LEADER, &[]);
    let (addr, _requests, upstream) = spawn_upstream_answering(refusal);
    let result = relay_to_pair(addr, backup_addr).forward(job, 7, &get);
    let _ = done.send(());
    upstream.join().unwrap();
    backup.join().unwrap();
    assert!(
        matches!(result, Err(WorkerDataError::Protocol(_))),
        "{result:?}"
    );
}

#[test]
fn a_drain_notice_resends_a_mutation_and_a_draining_frame_for_another_stream_does_not() {
    let job = JobId::new(0, 1);
    let add = build_counter_add_frame(1, 7, 1);
    let opcode = u16::from_le_bytes([add[8], add[9]]);
    let ok = encode_mock_ok_reply(1, opcode, &1i64.to_le_bytes());

    // The notice says every request the connection executed was answered: this one did not run.
    let (backup_addr, done, backup) = spawn_backup_upstream(ok.clone());
    let (addr, requests, upstream) =
        spawn_upstream_answering(encode_mock_draining_reply(0, Opcode::Ping as u16));
    let reply = relay_to_pair(addr, backup_addr)
        .forward(job, 7, &add)
        .expect("resent after the drain notice");
    let _ = done.send(());
    upstream.join().unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert!(
        backup.join().unwrap(),
        "the mutation went to the second endpoint"
    );
    assert_eq!(reply, ok);

    for (what, stream_id, reply_opcode) in [
        ("another stream", 99, opcode),
        ("Ping on another stream", 99, Opcode::Ping as u16),
        ("stream 0 and not Ping", 0, opcode),
    ] {
        let (backup_addr, done, backup) = spawn_backup_upstream(ok.clone());
        let (addr, requests, upstream) =
            spawn_upstream_answering(encode_mock_draining_reply(stream_id, reply_opcode));
        let result = relay_to_pair(addr, backup_addr).forward(job, 7, &add);
        let _ = done.send(());
        upstream.join().unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 1, "{what}");
        assert!(
            !backup.join().unwrap(),
            "{what}: the second endpoint received a copy of the mutation; result={result:?}"
        );
        assert!(
            matches!(result, Err(WorkerDataError::UpstreamOutcomeUnknown(_))),
            "{what}: {result:?}"
        );
    }
}

/// What the scripted upstream of the next test does to its first connection once it has answered
/// one request on it.
#[derive(Clone, Copy, Debug)]
enum IdleFate {
    Closed,
    DrainNotice,
}

#[test]
fn a_pooled_connection_the_upstream_gave_up_is_not_used_for_the_next_request() {
    let job = JobId::new(0, 1);
    let add = |stream_id| build_counter_add_frame(stream_id, 7, 1);
    let opcode = Opcode::CounterAdd as u16;

    for fate in [IdleFate::Closed, IdleFate::DrainNotice] {
        let dir = TempTestDir::new("pooled-liveness");
        let socket = dir.path().join("upstream.sock");
        let listener = UnixListener::bind(&socket).expect("bind upstream");
        let (settled_tx, settled_rx) = std::sync::mpsc::channel();

        // A Unix socket: the peer sees a close or a write before the call that made it returns.
        let upstream = thread::spawn(move || {
            let answer_one = |stream: &mut std::os::unix::net::UnixStream| {
                let mut hdr = [0u8; RVDT_HEADER_LEN];
                stream.read_exact(&mut hdr).expect("request header");
                let stream_id = u64::from_le_bytes(hdr[12..20].try_into().unwrap());
                let len = u32::from_le_bytes(hdr[20..24].try_into().unwrap()) as usize;
                stream
                    .read_exact(&mut vec![0u8; len])
                    .expect("request body");
                stream
                    .write_all(&encode_mock_ok_reply(
                        stream_id,
                        opcode,
                        &1i64.to_le_bytes(),
                    ))
                    .expect("answer");
                stream_id
            };
            listener.set_nonblocking(true).unwrap();
            let accept = || {
                let deadline = Instant::now() + Duration::from_secs(5);
                let stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "no connection from the relay");
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(err) => panic!("accept: {err}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
            };
            let mut first = accept();
            assert_eq!(answer_one(&mut first), 1);
            let kept = match fate {
                IdleFate::Closed => {
                    drop(first);
                    None
                }
                IdleFate::DrainNotice => {
                    first
                        .write_all(&encode_mock_draining_reply(0, Opcode::Ping as u16))
                        .expect("drain notice");
                    Some(first)
                }
            };
            settled_tx.send(()).unwrap();

            let mut second = accept();
            assert_eq!(answer_one(&mut second), 2);
            if let Some(mut kept) = kept {
                kept.set_nonblocking(true).unwrap();
                let read = kept.read(&mut [0u8; 1]);
                assert!(
                    !matches!(read, Ok(n) if n > 0),
                    "the notified connection carried another request"
                );
            }
        });

        let relay = SocketDataUpstreamRelay::new_cluster(vec![UpstreamEndpoint::Unix(socket)])
            .unwrap()
            .with_io_timeout(Duration::from_secs(10));
        let first = relay.forward(job, 7, &add(1));
        let settled = settled_rx.recv_timeout(Duration::from_secs(10));
        let reply = relay.forward(job, 7, &add(2));
        upstream
            .join()
            .unwrap_or_else(|_| panic!("{fate:?}: peer failed; first={first:?} reply={reply:?}"));
        settled.expect("peer settled the first connection");
        assert_eq!(
            first.as_ref().ok(),
            Some(&encode_mock_ok_reply(1, opcode, &1i64.to_le_bytes())),
            "{fate:?}: first={first:?}"
        );
        assert_eq!(
            reply.as_ref().ok(),
            Some(&encode_mock_ok_reply(2, opcode, &1i64.to_le_bytes())),
            "{fate:?}: {reply:?}"
        );
    }
}

fn recording_mtls_server_config(
    authority: &TwoLoopAuthority,
) -> (ServerConfig, ObservedClientCerts) {
    let server_role = SvidRole::log(REGION, DEFAULT_DATA_SVID_SHARD, "data-1");
    let leaf = issue_leaf(authority, TRUST_DOMAIN, &server_role);
    let resolver = Arc::new(RotatingSvidStore::new(&leaf).expect("server resolver"));
    let observed = Arc::new(Mutex::new(Vec::new()));
    let inner = SvidClientCertVerifier::new(
        authority.trust_bundle_store(),
        PeerPolicy::roles_in_region(
            TRUST_DOMAIN,
            REGION,
            [SvidRoleKind::Worker, SvidRoleKind::Log],
        ),
    );
    let verifier = Arc::new(RecordingClientCertVerifier {
        inner,
        observed: Arc::clone(&observed),
    });
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("TLS 1.3 server config")
        .with_client_cert_verifier(verifier)
        .with_cert_resolver(resolver);
    cfg.send_tls13_tickets = 0;
    (cfg, observed)
}

fn spawn_recording_mtls_data_server(
    authority: &TwoLoopAuthority,
) -> (DataServerHandle, SocketAddr, ObservedClientCerts) {
    let (cfg, observed) = recording_mtls_server_config(authority);
    let svc = Arc::new(DataService::in_memory());
    let handle = DataServer::bind_tcp_tls("127.0.0.1:0", svc, Arc::new(cfg))
        .expect("bind_tcp_tls")
        .spawn();
    let addr = tcp_addr(handle.bound_addr());
    (handle, addr, observed)
}

fn build_reloading_relay(
    addr: SocketAddr,
    paths: &SvidPemPaths,
) -> (Arc<SocketDataUpstreamRelay>, PemSvidReloader) {
    let loaded = load_svid_from_pem_files(paths).expect("initial load_svid_from_pem_files");
    let reloader = PemSvidReloader::from_loaded(paths.clone(), &loaded);
    let client_tls = build_data_upstream_client_tls(
        Arc::clone(reloader.resolver()),
        reloader.trust_bundle().clone(),
        TRUST_DOMAIN,
        REGION,
        Some(DEFAULT_DATA_SVID_SHARD),
    )
    .expect("build_data_upstream_client_tls");
    let relay = Arc::new(
        SocketDataUpstreamRelay::new_cluster(vec![UpstreamEndpoint::Tcp(addr.to_string())])
            .expect("new_cluster")
            .with_handshake_timeout(Duration::from_secs(3))
            .with_failover_timeout(Duration::from_secs(2))
            .with_tls_config(
                client_tls,
                parse_server_name(DEFAULT_DATA_TLS_SERVER_NAME).unwrap(),
            )
            .expect("with_tls_config"),
    );
    (relay, reloader)
}

/// A drain notice sent in the TLS record of the last answer is decrypted with it, so the socket
/// of the pooled connection shows nothing: only rustls knows the connection was given up.
#[test]
fn a_tls_connection_whose_drain_notice_came_with_the_last_answer_is_not_reused() {
    type Tls = rustls::StreamOwned<rustls::ServerConnection, std::net::TcpStream>;
    fn read_request(tls: &mut Tls) -> std::io::Result<u64> {
        let mut hdr = [0u8; RVDT_HEADER_LEN];
        tls.read_exact(&mut hdr)?;
        let len = u32::from_le_bytes(hdr[20..24].try_into().unwrap()) as usize;
        tls.read_exact(&mut vec![0u8; len])?;
        Ok(u64::from_le_bytes(hdr[12..20].try_into().unwrap()))
    }

    let job = JobId::new(0, 1);
    let opcode = Opcode::CounterAdd as u16;
    let ok = move |stream_id| encode_mock_ok_reply(stream_id, opcode, &1i64.to_le_bytes());
    let dir = TempTestDir::new("tls-buffered-drain");
    let auth = new_authority(TRUST_DOMAIN);
    let leaf = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-a"));
    let paths = pem_paths(dir.path(), "relay", TRUST_DOMAIN);
    write_svid_pem_files(&paths, &leaf, &auth.trust_bundle_store().current()).expect("write leaf");

    for notified in [true, false] {
        let (cfg, handshakes) = recording_mtls_server_config(&auth);
        let cfg = Arc::new(cfg);
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind peer");
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let (settled_tx, settled_rx) = std::sync::mpsc::channel();

        let peer = thread::spawn(move || {
            let accept = || -> Tls {
                let deadline = Instant::now() + Duration::from_secs(5);
                let tcp = loop {
                    match listener.accept() {
                        Ok((tcp, _)) => break tcp,
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "no connection from the relay");
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(err) => panic!("peer accept: {err}"),
                    }
                };
                tcp.set_nonblocking(false).unwrap();
                tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                rustls::StreamOwned::new(
                    rustls::ServerConnection::new(Arc::clone(&cfg)).unwrap(),
                    tcp,
                )
            };
            let mut first = accept();
            assert_eq!(read_request(&mut first).expect("first request"), 1);
            let mut flight = ok(1);
            if notified {
                flight.extend(encode_mock_draining_reply(0, Opcode::Ping as u16));
            }
            first.write_all(&flight).expect("answer");
            first.flush().expect("flush");
            settled_tx.send(()).unwrap();

            if notified {
                let mut second = accept();
                assert_eq!(read_request(&mut second).expect("second request"), 2);
                second.write_all(&ok(2)).expect("second answer");
                second.flush().expect("flush");
                let brief = Some(Duration::from_millis(100));
                first.sock.set_read_timeout(brief).unwrap();
                assert!(
                    read_request(&mut first).is_err(),
                    "the notified connection carried another request"
                );
            } else {
                assert_eq!(read_request(&mut first).expect("reused connection"), 2);
                first.write_all(&ok(2)).expect("second answer");
                first.flush().expect("flush");
            }
        });

        let (relay, _reloader) = build_reloading_relay(addr, &paths);
        let first = relay.forward(job, 7, &build_counter_add_frame(1, 7, 1));
        let settled = settled_rx.recv_timeout(Duration::from_secs(10));
        let second = relay.forward(job, 7, &build_counter_add_frame(2, 7, 1));
        peer.join()
            .unwrap_or_else(|_| panic!("notified={notified}: peer failed; second={second:?}"));
        settled.expect("peer answered the first request");
        assert_eq!(first.ok(), Some(ok(1)), "notified={notified}");
        assert_eq!(second.ok(), Some(ok(2)), "notified={notified}");
        assert_eq!(
            handshakes.lock().unwrap().len(),
            if notified { 2 } else { 1 },
            "notified={notified}"
        );
    }
}

struct ChildGuard {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stderr_path: PathBuf,
}

impl ChildGuard {
    fn spawn_relay(
        sock_path: &Path,
        data_addr: SocketAddr,
        paths: &SvidPemPaths,
        reload_interval_ms: u64,
        stderr_path: PathBuf,
    ) -> Self {
        let stderr_file = fs::File::create(&stderr_path).expect("create stderr file");
        let mut child = Command::new(env!("CARGO_BIN_EXE_rvisor-worker-data"))
            .arg(format!("--listen=unix://{}", sock_path.display()))
            .arg(format!("--data-addr={data_addr}"))
            .arg(format!("--tls-cert={}", paths.cert_chain.display()))
            .arg(format!("--tls-key={}", paths.private_key.display()))
            .arg(format!(
                "--tls-trust-bundle={}",
                paths.trust_bundle.display()
            ))
            .arg(format!("--tls-trust-domain={TRUST_DOMAIN}"))
            .arg(format!("--tls-region={REGION}"))
            .arg(format!("--tls-reload-interval-ms={reload_interval_ms}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .expect("spawn rvisor-worker-data binary");
        let stdin = child.stdin.take();
        Self {
            child: Some(child),
            stdin,
            stderr_path,
        }
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().expect("child running").id()
    }

    #[cfg(unix)]
    fn send_sighup(&self) {
        let status = Command::new("kill")
            .arg("-HUP")
            .arg(self.pid().to_string())
            .status()
            .expect("send SIGHUP to tracked child pid");
        assert!(
            status.success(),
            "kill -HUP {} failed: {status}",
            self.pid()
        );
    }

    fn stderr_contents(&self) -> String {
        fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }

    fn wait_for_stderr(&self, needle: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let content = self.stderr_contents();
            if content.contains(needle) {
                return content;
            }
            thread::sleep(Duration::from_millis(15));
        }
        panic!(
            "timed out waiting for {needle:?} in stderr; got:\n{}",
            self.stderr_contents()
        );
    }

    fn close_stdin_and_wait(&mut self, timeout: Duration) -> ExitStatus {
        let _ = self.stdin.take();
        let child = self.child.as_mut().expect("child running");
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait().expect("try_wait child") {
                self.child = None;
                return status;
            }
            thread::sleep(Duration::from_millis(15));
        }
        panic!(
            "child did not exit cleanly after closing stdin; stderr:\n{}",
            self.stderr_contents()
        );
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.stdin.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn connect_unix_with_retry(sock_path: &Path, job_id: JobId, timeout: Duration) -> WardenDataClient {
    let deadline = Instant::now() + timeout;
    let mut last_err = None;
    while Instant::now() < deadline {
        match WardenDataClient::connect_unix(sock_path, job_id) {
            Ok(client) => return client,
            Err(err) => {
                last_err = Some(err);
                thread::sleep(Duration::from_millis(15));
            }
        }
    }
    panic!(
        "failed to connect to {} within {timeout:?}: {last_err:?}",
        sock_path.display()
    );
}

#[test]
fn svid_rotation_presents_new_leaf_and_evicts_idle_pool() {
    let dir = TempTestDir::new("svid-rotation");
    let auth = new_authority(TRUST_DOMAIN);
    let bundle = auth.trust_bundle_store().current();
    let (server, addr, observed) = spawn_recording_mtls_data_server(&auth);

    let leaf_a = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-a"));
    let leaf_b = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-b"));
    let serial_a = leaf_serial(&leaf_a);
    let serial_b = leaf_serial(&leaf_b);
    assert_ne!(serial_a, serial_b);

    let paths = pem_paths(dir.path(), "relay", TRUST_DOMAIN);
    write_svid_pem_files(&paths, &leaf_a, &bundle).expect("write leaf A");
    let (relay, reloader) = build_reloading_relay(addr, &paths);

    let reply_a = relay
        .forward(JobId::new(0, 1), 0, &build_ping_frame(1, 10))
        .expect("ping A");
    assert_eq!(
        decode_rvdt_response(&reply_a).0.status,
        DataStatusCode::Ok as u16
    );
    {
        let seen = observed.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0], (leaf_a.svid_id.clone(), serial_a.clone()));
    }

    write_svid_pem_files(&paths, &leaf_b, &bundle).expect("write leaf B");
    let reloaded_id = reloader.reload_now().expect("reload leaf B");
    assert_eq!(reloaded_id, leaf_b.svid_id);
    assert_eq!(reloader.reloads_succeeded(), 1);
    relay.evict_idle_connections();

    let reply_b1 = relay
        .forward(JobId::new(0, 1), 0, &build_ping_frame(2, 20))
        .expect("ping B1");
    assert_eq!(
        decode_rvdt_response(&reply_b1).0.status,
        DataStatusCode::Ok as u16
    );
    {
        let seen = observed.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1], (leaf_b.svid_id.clone(), serial_b.clone()));
    }

    let reply_b2 = relay
        .forward(JobId::new(0, 1), 0, &build_ping_frame(3, 30))
        .expect("ping B2");
    assert_eq!(
        decode_rvdt_response(&reply_b2).0.status,
        DataStatusCode::Ok as u16
    );
    assert_eq!(observed.lock().unwrap().len(), 2);

    server.shutdown();
}

#[test]
fn svid_trust_bundle_rotation_fails_closed() {
    let dir = TempTestDir::new("bundle-rotation");
    let ca_a = new_authority(TRUST_DOMAIN);
    let ca_b = new_authority(TRUST_DOMAIN);
    let bundle_a = ca_a.trust_bundle_store().current();
    let bundle_b = ca_b.trust_bundle_store().current();
    let (server, addr, observed) = spawn_recording_mtls_data_server(&ca_a);

    let leaf_a = issue_leaf(&ca_a, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-a"));
    let leaf_b = issue_leaf(&ca_b, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-b"));
    let paths = pem_paths(dir.path(), "relay", TRUST_DOMAIN);
    write_svid_pem_files(&paths, &leaf_a, &bundle_a).expect("write CA A");
    let (relay, reloader) = build_reloading_relay(addr, &paths);

    let create_reply = relay
        .forward(
            JobId::new(0, 1),
            0,
            &build_create_object_frame(1, ObjectKind::Counter, "guard"),
        )
        .expect("create counter");
    let (hdr, body) = decode_rvdt_response(&create_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    let counter_id = BinReader::new(body).read_u64().expect("counter_id");

    let add_reply = relay
        .forward(
            JobId::new(0, 1),
            counter_id,
            &build_counter_add_frame(2, counter_id, 7),
        )
        .expect("initial CounterAdd");
    let (hdr, body) = decode_rvdt_response(&add_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    assert_eq!(BinReader::new(body).read_i64().unwrap(), 7);
    assert_eq!(observed.lock().unwrap().len(), 1);

    write_svid_pem_files(&paths, &leaf_b, &bundle_b).expect("write CA B without CA A");
    reloader.reload_now().expect("reload CA B bundle");
    relay.evict_idle_connections();

    let failed = relay.forward(
        JobId::new(0, 1),
        counter_id,
        &build_counter_add_frame(3, counter_id, 100),
    );
    match failed {
        Err(WorkerDataError::UpstreamUnavailable(msg)) => {
            assert!(
                msg.contains("handshake"),
                "expected TLS handshake refusal, got: {msg}"
            );
        }
        other => panic!("expected handshake UpstreamUnavailable, got {other:?}"),
    }
    assert_eq!(observed.lock().unwrap().len(), 1);

    let checker_paths = pem_paths(dir.path(), "checker", TRUST_DOMAIN);
    write_svid_pem_files(&checker_paths, &leaf_a, &bundle_a).expect("write checker PEMs");
    let (checker_relay, _) = build_reloading_relay(addr, &checker_paths);
    let get_reply = checker_relay
        .forward(
            JobId::new(0, 1),
            counter_id,
            &build_counter_get_frame(4, counter_id),
        )
        .expect("check counter via trusted client");
    let (hdr, body) = decode_rvdt_response(&get_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    assert_eq!(BinReader::new(body).read_i64().unwrap(), 7);

    server.shutdown();
}

#[test]
fn svid_failed_reload_preserves_active_identity() {
    let dir = TempTestDir::new("failed-reload");
    let auth = new_authority(TRUST_DOMAIN);
    let bundle = auth.trust_bundle_store().current();
    let (server, addr, observed) = spawn_recording_mtls_data_server(&auth);

    let leaf_a = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-a"));
    let leaf_b = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-b"));
    let serial_a = leaf_serial(&leaf_a);

    let paths = pem_paths(dir.path(), "relay", TRUST_DOMAIN);
    write_svid_pem_files(&paths, &leaf_a, &bundle).expect("write leaf A");
    let (relay, reloader) = build_reloading_relay(addr, &paths);

    let reply_1 = relay
        .forward(JobId::new(0, 1), 0, &build_ping_frame(1, 1))
        .expect("ping 1");
    assert_eq!(
        decode_rvdt_response(&reply_1).0.status,
        DataStatusCode::Ok as u16
    );
    assert_eq!(
        observed.lock().unwrap().as_slice(),
        &[(leaf_a.svid_id.clone(), serial_a.clone())]
    );

    fs::write(
        &paths.cert_chain,
        b"-----BEGIN CERTIFICATE-----\ncorrupt!!!\n",
    )
    .expect("corrupt cert PEM");
    let err = reloader.reload_now().expect_err("corrupt PEM must fail");
    assert!(matches!(err, PemSvidError::InvalidPem { .. }));
    assert_eq!(reloader.reloads_failed(), 1);
    assert_eq!(reloader.reloads_succeeded(), 0);

    write_svid_pem_files(&paths, &leaf_a, &bundle).expect("restore leaf A");
    fs::write(&paths.private_key, leaf_b.private_key_pem()).expect("write mismatched key");
    let err = reloader.reload_now().expect_err("mismatched key must fail");
    assert!(matches!(err, PemSvidError::KeyCertMismatch { .. }));
    assert_eq!(reloader.reloads_failed(), 2);
    assert_eq!(reloader.reloads_succeeded(), 0);

    relay.evict_idle_connections();
    let reply_2 = relay
        .forward(JobId::new(0, 1), 0, &build_ping_frame(2, 2))
        .expect("ping 2 on old leaf");
    assert_eq!(
        decode_rvdt_response(&reply_2).0.status,
        DataStatusCode::Ok as u16
    );
    let seen = observed.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1], (leaf_a.svid_id, serial_a));

    server.shutdown();
}

#[test]
fn svid_rotation_counter_add_exactly_once() {
    let dir = TempTestDir::new("counter-exactly-once");
    let auth = new_authority(TRUST_DOMAIN);
    let bundle = auth.trust_bundle_store().current();
    let (server, addr, observed) = spawn_recording_mtls_data_server(&auth);

    let leaf_a = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-a"));
    let leaf_b = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-b"));
    let leaf_c = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-c"));
    let paths = pem_paths(dir.path(), "relay", TRUST_DOMAIN);
    write_svid_pem_files(&paths, &leaf_a, &bundle).expect("write leaf A");
    let (relay, reloader) = build_reloading_relay(addr, &paths);

    let sock_path = dir.path().join("worker-data.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default())
        .expect("WorkerDataDaemon::new")
        .with_upstream_relay(Arc::clone(&relay) as Arc<dyn UpstreamDataRelay>);
    let daemon_handle = daemon.start_unix(&sock_path).expect("start_unix");
    let mut client =
        WardenDataClient::connect_unix(&sock_path, JobId::new(0, 7)).expect("connect_unix");

    let create_reply = client
        .upstream_relay(
            0,
            &build_create_object_frame(1, ObjectKind::Counter, "rot-hits"),
        )
        .expect("create counter");
    let (hdr, body) = decode_rvdt_response(&create_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    let counter_id = BinReader::new(body).read_u64().expect("counter_id");

    let mut acked = 0i64;
    let mut stream_id = 2u64;
    for next_leaf in [None, Some(&leaf_b), Some(&leaf_c)] {
        if let Some(leaf) = next_leaf {
            write_svid_pem_files(&paths, leaf, &bundle).expect("write rotated leaf");
            reloader.reload_now().expect("reload rotated leaf");
            relay.evict_idle_connections();
        }
        for _ in 0..5 {
            let reply = client
                .upstream_relay(
                    counter_id,
                    &build_counter_add_frame(stream_id, counter_id, 1),
                )
                .expect("CounterAdd");
            stream_id += 1;
            let (hdr, body) = decode_rvdt_response(&reply);
            assert_eq!(hdr.status, DataStatusCode::Ok as u16);
            acked += 1;
            assert_eq!(BinReader::new(body).read_i64().unwrap(), acked);
        }
    }

    let get_reply = client
        .upstream_relay(counter_id, &build_counter_get_frame(stream_id, counter_id))
        .expect("CounterGet");
    let (hdr, body) = decode_rvdt_response(&get_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    assert_eq!(BinReader::new(body).read_i64().unwrap(), acked);
    assert_eq!(acked, 15);

    let seen: Vec<SvidId> = observed
        .lock()
        .unwrap()
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    assert_eq!(seen, vec![leaf_a.svid_id, leaf_b.svid_id, leaf_c.svid_id]);

    drop(client);
    daemon_handle.shutdown();
    server.shutdown();
}

#[cfg(unix)]
#[test]
fn cli_binary_sighup_hot_rotates_client_svid() {
    let dir = TempTestDir::new("cli-sighup");
    let auth = new_authority(TRUST_DOMAIN);
    let bundle = auth.trust_bundle_store().current();
    let (server, addr, observed) = spawn_recording_mtls_data_server(&auth);

    let leaf_a = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-a"));
    let leaf_b = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-b"));
    let serial_a = leaf_serial(&leaf_a);
    let serial_b = leaf_serial(&leaf_b);
    let paths = pem_paths(dir.path(), "relay", TRUST_DOMAIN);
    write_svid_pem_files(&paths, &leaf_a, &bundle).expect("write leaf A");

    let sock_path = dir.path().join("relay.sock");
    let stderr_path = dir.path().join("relay-stderr.log");
    let mut child = ChildGuard::spawn_relay(&sock_path, addr, &paths, 0, stderr_path);
    let mut client = connect_unix_with_retry(&sock_path, JobId::new(0, 9), Duration::from_secs(10));

    let reply_a = client
        .upstream_relay(0, &build_ping_frame(1, 100))
        .expect("ping A via binary");
    assert_eq!(
        decode_rvdt_response(&reply_a).0.status,
        DataStatusCode::Ok as u16
    );
    assert_eq!(
        observed.lock().unwrap().as_slice(),
        &[(leaf_a.svid_id.clone(), serial_a)]
    );

    fs::write(&paths.cert_chain, b"not valid pem\n").expect("corrupt cert PEM");
    child.send_sighup();
    let stderr_after_fail = child.wait_for_stderr("SVID reload failed", Duration::from_secs(10));
    assert!(
        !stderr_after_fail.contains("BEGIN PRIVATE KEY"),
        "stderr must not leak private key material"
    );

    let reply_still_a = client
        .upstream_relay(0, &build_ping_frame(2, 101))
        .expect("ping after failed reload");
    assert_eq!(
        decode_rvdt_response(&reply_still_a).0.status,
        DataStatusCode::Ok as u16
    );
    assert_eq!(observed.lock().unwrap().len(), 1);

    write_svid_pem_files(&paths, &leaf_b, &bundle).expect("write leaf B");
    child.send_sighup();
    child.wait_for_stderr(&leaf_b.svid_id.to_spiffe_uri(), Duration::from_secs(10));

    let reply_b = client
        .upstream_relay(0, &build_ping_frame(3, 102))
        .expect("ping B via binary after SIGHUP");
    assert_eq!(
        decode_rvdt_response(&reply_b).0.status,
        DataStatusCode::Ok as u16
    );
    {
        let seen = observed.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1], (leaf_b.svid_id.clone(), serial_b));
    }

    drop(client);
    let status = child.close_stdin_and_wait(Duration::from_secs(10));
    assert!(status.success(), "expected clean exit, got {status}");
    server.shutdown();
}

#[test]
fn cli_binary_interval_hot_rotates_client_svid() {
    let dir = TempTestDir::new("cli-interval");
    let auth = new_authority(TRUST_DOMAIN);
    let bundle = auth.trust_bundle_store().current();
    let (server, addr, observed) = spawn_recording_mtls_data_server(&auth);

    let leaf_a = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-a"));
    let leaf_b = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-b"));
    let serial_a = leaf_serial(&leaf_a);
    let serial_b = leaf_serial(&leaf_b);
    let paths = pem_paths(dir.path(), "relay", TRUST_DOMAIN);
    write_svid_pem_files(&paths, &leaf_a, &bundle).expect("write leaf A");

    let sock_path = dir.path().join("relay.sock");
    let stderr_path = dir.path().join("relay-stderr.log");
    let mut child = ChildGuard::spawn_relay(&sock_path, addr, &paths, 50, stderr_path);
    let mut client =
        connect_unix_with_retry(&sock_path, JobId::new(0, 11), Duration::from_secs(10));

    let reply_a = client
        .upstream_relay(0, &build_ping_frame(1, 200))
        .expect("ping A via binary");
    assert_eq!(
        decode_rvdt_response(&reply_a).0.status,
        DataStatusCode::Ok as u16
    );
    assert_eq!(
        observed.lock().unwrap().as_slice(),
        &[(leaf_a.svid_id.clone(), serial_a)]
    );

    thread::sleep(Duration::from_millis(400));
    let reply_unchanged = client
        .upstream_relay(0, &build_ping_frame(2, 201))
        .expect("ping after ticks over unchanged files");
    assert_eq!(
        decode_rvdt_response(&reply_unchanged).0.status,
        DataStatusCode::Ok as u16
    );
    assert_eq!(observed.lock().unwrap().len(), 1);
    assert!(!child.stderr_contents().contains("reloaded SVID"));

    write_svid_pem_files(&paths, &leaf_b, &bundle).expect("write leaf B");
    child.wait_for_stderr(&leaf_b.svid_id.to_spiffe_uri(), Duration::from_secs(10));

    let reply_b = client
        .upstream_relay(0, &build_ping_frame(3, 202))
        .expect("ping B via binary after interval reload");
    assert_eq!(
        decode_rvdt_response(&reply_b).0.status,
        DataStatusCode::Ok as u16
    );
    {
        let seen = observed.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1], (leaf_b.svid_id.clone(), serial_b));
    }

    drop(client);
    let status = child.close_stdin_and_wait(Duration::from_secs(10));
    assert!(status.success(), "expected clean exit, got {status}");
    server.shutdown();
}

#[cfg(unix)]
#[test]
fn cli_binary_sighup_unchanged_reloads_and_long_interval_exits_promptly() {
    let dir = TempTestDir::new("cli-sighup-unchanged");
    let auth = new_authority(TRUST_DOMAIN);
    let bundle = auth.trust_bundle_store().current();
    let (server, addr, observed) = spawn_recording_mtls_data_server(&auth);

    let leaf_a = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-a"));
    let serial_a = leaf_serial(&leaf_a);
    let paths = pem_paths(dir.path(), "relay", TRUST_DOMAIN);
    write_svid_pem_files(&paths, &leaf_a, &bundle).expect("write leaf A");

    let sock_path = dir.path().join("relay.sock");
    let stderr_path = dir.path().join("relay-stderr.log");
    let mut child = ChildGuard::spawn_relay(&sock_path, addr, &paths, 60_000, stderr_path);
    let mut client =
        connect_unix_with_retry(&sock_path, JobId::new(0, 13), Duration::from_secs(10));

    let reply_1 = client
        .upstream_relay(0, &build_ping_frame(1, 300))
        .expect("ping 1");
    assert_eq!(
        decode_rvdt_response(&reply_1).0.status,
        DataStatusCode::Ok as u16
    );
    assert_eq!(
        observed.lock().unwrap().as_slice(),
        &[(leaf_a.svid_id.clone(), serial_a.clone())]
    );

    // SIGHUP always attempts a reload even when files are unchanged, evicting the idle pool.
    child.send_sighup();
    child.wait_for_stderr("reloaded SVID", Duration::from_secs(10));

    let reply_2 = client
        .upstream_relay(0, &build_ping_frame(2, 301))
        .expect("ping 2 after unchanged SIGHUP");
    assert_eq!(
        decode_rvdt_response(&reply_2).0.status,
        DataStatusCode::Ok as u16
    );
    {
        let seen = observed.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1], (leaf_a.svid_id, serial_a));
    }

    // RAII reload handle wakes and joins promptly despite the 60s interval.
    drop(client);
    let status = child.close_stdin_and_wait(Duration::from_secs(10));
    assert!(status.success(), "expected clean exit, got {status}");
    server.shutdown();
}

#[test]
fn malformed_unary_headers_cannot_answer_a_mutation_or_a_read() {
    let mut open = BinWriter::new();
    open.write_str("ns");
    open.write_str("existing");
    open.write_u8(0);
    for (request, mutation) in [
        (build_counter_add_frame(1, 7, 1), true),
        (build_dict_get_frame(1, 7, b"k"), false),
        (
            encode_rvdt_request(Opcode::OpenObject, 1, open.as_slice()),
            false,
        ),
    ] {
        let opcode = u16::from_le_bytes([request[8], request[9]]);
        for (flags, status) in [
            (FLAG_RESPONSE | FLAG_STREAM_END | 0x8000, 0u16),
            (FLAG_RESPONSE, 0),
            (FLAG_RESPONSE | FLAG_STREAM_END, 22),
        ] {
            let mut reply = encode_mock_ok_reply(1, opcode, &[]);
            reply[6..8].copy_from_slice(&flags.to_le_bytes());
            reply[10..12].copy_from_slice(&status.to_le_bytes());
            let (addr, requests, upstream) = spawn_upstream_answering(reply);
            let err =
                SocketDataUpstreamRelay::new_cluster(vec![UpstreamEndpoint::Tcp(addr.to_string())])
                    .unwrap()
                    .forward(JobId::new(0, 1), 7, &request)
                    .unwrap_err();
            upstream.join().unwrap();
            assert_eq!(requests.load(Ordering::SeqCst), 1);
            if mutation {
                assert!(
                    matches!(err, WorkerDataError::UpstreamOutcomeUnknown(_)),
                    "{err}"
                );
            } else {
                assert!(matches!(err, WorkerDataError::Protocol(_)), "{err}");
            }
        }
    }
}
