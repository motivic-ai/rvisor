#![forbid(unsafe_code)]

//! End-to-end integration tests for Phase 2 Step 6 (`#685`, `#687`, `#799`):
//! Per-connection mTLS 1.3 X.509-SVIDs (`rvisor-infra-svid`) on `rvisor-infra-edge`
//! internal links:
//! - `ApiIngressDirectory` & `AsyncRemoteSignerPool` (`HttpRemoteSignBackend`)
//! - `ReplicatedPortBlockGroup` 3-node Raft peer links
//! - Framed SVID-authenticated `RvtnKeyRotationChannel` (`RVKR`)
//! - Wrong SPIFFE role / untrusted CA fail-closed rejection (both directions)
//! - Zero-downtime two-loop leaf SVID + intermediate CA rotation

use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_edge::api_client::{
    ApiClientConfig, ApiIngressDirectory, ApiIngressDirectoryConfig, AsyncRemoteSignerConfig,
    AsyncRemoteSignerPool, HttpRemoteSignBackend, RemoteSignScheme, SignRequest, base64_encode,
    build_tls13_server_cert_verify_payload,
};
use rvisor_infra_edge::port_blocks::{PoolConfig, PoolId, ReplicatedPortBlockGroup};
use rvisor_infra_edge::proxy_tier::IngressDirectory;
use rvisor_infra_edge::router::LookupResult;
use rvisor_infra_edge::svid_mtls::{
    RvtnKeyMaterial, RvtnKeyRotationClient, RvtnKeyRotationServer, SvidMtlsClient, SvidMtlsServer,
    SvidMtlsTransportConfig, api_server_peer_policy_in_region, edge_peer_policy_in_region,
    rvtn_key_rotation_peer_policy,
};
use rvisor_infra_log::raft::{ClusterConfig, NodeId, RaftConfig, WalDurability};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, PeerPolicy,
    RotatingSvidStore, SvidId, SvidRole, TwoLoopAuthority, now_unix_secs,
};
use rvisor_protocol::{JobId, RequestId};

const TRUST_DOMAIN: &str = "rvisor.internal";
const REGION: &str = "us-west";

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-edge-svid-{prefix}-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &PathBuf {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct RaftClusterGuard {
    nodes: Vec<ReplicatedPortBlockGroup>,
}

impl RaftClusterGuard {
    fn new(nodes: Vec<ReplicatedPortBlockGroup>) -> Self {
        Self { nodes }
    }

    fn leader(&self) -> Option<&ReplicatedPortBlockGroup> {
        self.nodes.iter().find(|n| n.is_leader())
    }

    fn wait_for_leader(&self, timeout: Duration) -> &ReplicatedPortBlockGroup {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(l) = self.leader() {
                return l;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out waiting for mTLS Raft leader election");
    }

    fn wait_all_applied(&self, target_index: u64, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.nodes.iter().all(|n| n.applied_index() >= target_index) {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let indices: Vec<(NodeId, u64)> = self
            .nodes
            .iter()
            .map(|n| (n.node_id(), n.applied_index()))
            .collect();
        panic!(
            "timed out waiting for all nodes to reach applied_index {target_index}: {indices:?}"
        );
    }
}

impl Drop for RaftClusterGuard {
    fn drop(&mut self) {
        for node in &self.nodes {
            node.shutdown();
        }
    }
}

/// Minimal local mTLS 1.3 HTTP/1.1 mock `rvisor-infra-api` supporting:
/// - `GET /v1/ingress/lookup?host=...`
/// - `POST /v1/internal/ingress/sign`
struct MockMtlsApiServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    observed_clients: Arc<Mutex<Vec<SvidId>>>,
    rejected_handshakes: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl MockMtlsApiServer {
    fn start(server: SvidMtlsServer) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock mTLS API");
        let addr = listener.local_addr().expect("mock API local_addr");
        let stop = Arc::new(AtomicBool::new(false));
        let observed_clients = Arc::new(Mutex::new(Vec::new()));
        let rejected_handshakes = Arc::new(AtomicU64::new(0));

        let stop_bg = Arc::clone(&stop);
        let obs_bg = Arc::clone(&observed_clients);
        let rej_bg = Arc::clone(&rejected_handshakes);

        let thread = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                let Ok(tcp) = incoming else {
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    continue;
                };
                if stop_bg.load(Ordering::Acquire) {
                    let _ = tcp.shutdown(Shutdown::Both);
                    break;
                }
                let srv = server.clone();
                let obs = Arc::clone(&obs_bg);
                let rej = Arc::clone(&rej_bg);
                thread::spawn(move || {
                    let (mut tls, peer_svid) =
                        match srv.accept_stream(tcp, Some(Duration::from_secs(3))) {
                            Ok(pair) => pair,
                            Err(_) => {
                                rej.fetch_add(1, Ordering::Release);
                                return;
                            }
                        };
                    obs.lock().unwrap().push(peer_svid);

                    // Read HTTP request headers (and optional body).
                    const MAX_MOCK_HTTP_HEADER_BYTES: usize = 64 * 1024;
                    const MAX_MOCK_HTTP_BODY_BYTES: usize = 1024 * 1024;
                    let mut req_buf = Vec::with_capacity(1024);
                    let mut chunk = [0u8; 1024];
                    let header_end = loop {
                        let prev_len = req_buf.len();
                        match tls.read(&mut chunk) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                req_buf.extend_from_slice(&chunk[..n]);
                                let search_start = prev_len.saturating_sub(3);
                                if let Some(rel) = req_buf[search_start..]
                                    .windows(4)
                                    .position(|w| w == b"\r\n\r\n")
                                {
                                    let pos = search_start + rel;
                                    if pos > MAX_MOCK_HTTP_HEADER_BYTES {
                                        return;
                                    }
                                    break pos;
                                }
                                if req_buf.len() > MAX_MOCK_HTTP_HEADER_BYTES {
                                    return;
                                }
                            }
                        }
                    };
                    let (first_line, content_len) = {
                        let header_str = String::from_utf8_lossy(&req_buf[..header_end]);
                        let first_line = header_str.lines().next().unwrap_or("").to_owned();
                        let content_len: usize = header_str
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    v.trim().parse().ok()
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(0);
                        (first_line, content_len)
                    };
                    if content_len > MAX_MOCK_HTTP_BODY_BYTES {
                        return;
                    }
                    let target_len = header_end + 4 + content_len;
                    while req_buf.len() < target_len {
                        let to_read = (target_len - req_buf.len()).min(chunk.len());
                        match tls.read(&mut chunk[..to_read]) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => req_buf.extend_from_slice(&chunk[..n]),
                        }
                    }

                    let body = if first_line.starts_with("GET /v1/ingress/lookup") {
                        r#"{"routable":true,"hostname":"app.rvisor.dev","directory_epoch":"0123456789abcdef","directory_version":42,"tenant_id":7,"domain_kind":"platform_wildcard","exposure_mode":"shared_proxy","cert_id":99,"cert_tenant_id":7,"ownership_state":"platform_wildcard","target":{"kind":"replica_pool","service_id":"svc-mtls","tenant_id":7,"network_id":10,"balancing_policy":"least_in_flight","scale_from_zero":false,"drain_timeout_ms":5000,"replicas":[{"job_id":"job-000g000000000035","endpoint":"127.0.0.1:45001","state":"healthy"}]}}"#.to_owned()
                    } else if first_line.starts_with("POST /v1/internal/ingress/sign") {
                        let sig = base64_encode(&[0x5au8; 64]);
                        format!(r#"{{"signature_b64":"{sig}"}}"#)
                    } else {
                        r#"{"error":"not_found"}"#.to_owned()
                    };

                    let status = if first_line.starts_with("GET /v1/ingress/lookup")
                        || first_line.starts_with("POST /v1/internal/ingress/sign")
                    {
                        "200 OK"
                    } else {
                        "404 Not Found"
                    };

                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = tls.write_all(resp.as_bytes());
                    let _ = tls.flush();
                });
            }
        });

        Self {
            addr,
            stop,
            observed_clients,
            rejected_handshakes,
            thread: Some(thread),
        }
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn observed_clients(&self) -> Vec<SvidId> {
        self.observed_clients.lock().unwrap().clone()
    }

    fn rejected_handshakes(&self) -> u64 {
        self.rejected_handshakes.load(Ordering::Acquire)
    }
}

impl Drop for MockMtlsApiServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(50));
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn req_id(n: u64) -> RequestId {
    let mut id = [0u8; 16];
    id[8..].copy_from_slice(&n.to_le_bytes());
    id
}

fn spawn_3node_mtls_raft_cluster(
    auth: &TwoLoopAuthority,
    now: i64,
    dir: &TempDirGuard,
) -> (RaftClusterGuard, Vec<Arc<RotatingSvidStore>>, Vec<SvidId>) {
    let bundle_store = auth.trust_bundle_store();
    let mut bounds = Vec::with_capacity(3);
    let mut addrs = Vec::with_capacity(3);
    let mut resolvers = Vec::with_capacity(3);
    let mut ids = Vec::with_capacity(3);

    for node_id in 1..=3u64 {
        let bound = ReplicatedPortBlockGroup::bind_ephemeral_mtls().expect("bind ephemeral mTLS");
        addrs.push((node_id, bound.local_addr()));
        bounds.push(bound);

        let svid_id = SvidId::from_role(
            TRUST_DOMAIN,
            &SvidRole::edge(REGION, format!("edge-{node_id}")),
        )
        .unwrap();
        let leaf = auth
            .issue_leaf(&svid_id, now - 60, DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        resolvers.push(Arc::new(RotatingSvidStore::new(&leaf).unwrap()));
        ids.push(svid_id);
    }

    let cluster_cfg = ClusterConfig::voters_only(addrs);
    let mut nodes = Vec::with_capacity(3);
    for (idx, bound) in bounds.into_iter().enumerate() {
        let node_id = (idx + 1) as NodeId;
        let node_dir = dir.path().join(format!("node-{node_id}"));
        std::fs::create_dir_all(&node_dir).unwrap();
        let mut rcfg = RaftConfig::new(
            node_id,
            cluster_cfg.clone(),
            WalDurability::InMemory,
            Some(node_dir),
        );
        rcfg.heartbeat_interval_ms = 40;
        rcfg.election_timeout_min_ms = 160;
        rcfg.election_timeout_max_ms = 320;
        rcfg.rng_seed = Some(1000 + node_id);

        let mtls_cfg = SvidMtlsTransportConfig::for_raft_edge_peers(
            Arc::clone(&resolvers[idx]),
            bundle_store.clone(),
            TRUST_DOMAIN,
            Some(REGION),
        )
        .unwrap();

        let group = ReplicatedPortBlockGroup::spawn_with_svid_mtls(
            PoolConfig::default(),
            rcfg,
            Some(bound),
            mtls_cfg,
        )
        .expect("spawn mTLS ReplicatedPortBlockGroup");
        nodes.push(group);
    }

    (RaftClusterGuard::new(nodes), resolvers, ids)
}

// ===========================================================================
// Test (a): ApiIngressDirectory & AsyncRemoteSignerPool over mTLS 1.3 SVIDs
// ===========================================================================

#[test]
fn api_directory_and_remote_signer_succeed_over_mtls_svids() {
    let now = now_unix_secs();
    let auth = TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .unwrap();
    let bundle = auth.trust_bundle_store();

    let api_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::api(REGION, "api-1")).unwrap();
    let edge_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::edge(REGION, "edge-1")).unwrap();

    let api_resolver = Arc::new(
        RotatingSvidStore::new(&auth.issue_leaf(&api_id, now - 60, 3600).unwrap()).unwrap(),
    );
    let edge_resolver = Arc::new(
        RotatingSvidStore::new(&auth.issue_leaf(&edge_id, now - 60, 3600).unwrap()).unwrap(),
    );

    let api_server = SvidMtlsServer::new(
        api_resolver,
        bundle.clone(),
        edge_peer_policy_in_region(TRUST_DOMAIN, REGION),
    )
    .unwrap();
    let mock_api = MockMtlsApiServer::start(api_server);

    let edge_client = SvidMtlsClient::new(
        edge_resolver,
        bundle,
        api_server_peer_policy_in_region(TRUST_DOMAIN, REGION),
    )
    .unwrap();

    let api_cfg = ApiClientConfig::new(mock_api.addr()).with_svid_mtls(edge_client);

    // 1. ApiIngressDirectory lookup over mTLS 1.3
    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(api_cfg.clone()));
    let resolved = dir
        .resolve_hostname("app.rvisor.dev")
        .expect("mTLS ingress lookup should succeed");
    assert_eq!(resolved.service_id, "svc-mtls");
    assert_eq!(resolved.tenant_id, 7);
    assert_eq!(dir.directory_version(), 42);

    // 2. AsyncRemoteSignerPool signing over mTLS 1.3
    let backend = Arc::new(HttpRemoteSignBackend::new(api_cfg));
    let pool = AsyncRemoteSignerPool::start(AsyncRemoteSignerConfig::default(), backend)
        .expect("start remote signer pool");
    let payload = build_tls13_server_cert_verify_payload(&[0x11u8; 32]).unwrap();
    let ticket = pool
        .submit(SignRequest {
            hostname: "app.rvisor.dev".into(),
            tenant_id: 7,
            cert_id: 99,
            scheme: RemoteSignScheme::Ed25519,
            payload,
        })
        .expect("submit sign request");
    let sig = ticket
        .recv_timeout(Duration::from_secs(5))
        .expect("mTLS remote sign should succeed");
    assert_eq!(sig, vec![0x5au8; 64]);

    // Verify mock API observed the exact authenticated edge SPIFFE ID on both requests.
    let clients = mock_api.observed_clients();
    assert_eq!(clients.len(), 2);
    assert!(clients.iter().all(|c| c == &edge_id));
    assert_eq!(mock_api.rejected_handshakes(), 0);
}

// ===========================================================================
// Test (b): Wrong SPIFFE identity & untrusted CA rejection (both directions)
// ===========================================================================

#[test]
fn mtls_rejects_wrong_spiffe_role_and_untrusted_ca_both_directions() {
    let now = now_unix_secs();
    let auth = TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .unwrap();
    let bundle = auth.trust_bundle_store();

    let api_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::api(REGION, "api-1")).unwrap();
    let edge_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::edge(REGION, "edge-1")).unwrap();
    let worker_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "w-rogue")).unwrap();

    let api_resolver = Arc::new(
        RotatingSvidStore::new(&auth.issue_leaf(&api_id, now - 60, 3600).unwrap()).unwrap(),
    );
    let edge_resolver = Arc::new(
        RotatingSvidStore::new(&auth.issue_leaf(&edge_id, now - 60, 3600).unwrap()).unwrap(),
    );
    let worker_resolver = Arc::new(
        RotatingSvidStore::new(&auth.issue_leaf(&worker_id, now - 60, 3600).unwrap()).unwrap(),
    );

    // (i) Server presents a `worker` SVID instead of `api` -> edge client MUST reject fail-closed!
    let rogue_api_server = SvidMtlsServer::new(
        Arc::clone(&worker_resolver),
        bundle.clone(),
        PeerPolicy::any_in_trust_domain(TRUST_DOMAIN),
    )
    .unwrap();
    let rogue_mock = MockMtlsApiServer::start(rogue_api_server);

    let edge_client = SvidMtlsClient::new(
        Arc::clone(&edge_resolver),
        bundle.clone(),
        api_server_peer_policy_in_region(TRUST_DOMAIN, REGION),
    )
    .unwrap();
    let bad_dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        ApiClientConfig::new(rogue_mock.addr()).with_svid_mtls(edge_client.clone()),
    ));
    assert!(
        bad_dir.lookup_raw("app.rvisor.dev").is_err(),
        "edge client must reject server presenting worker SVID instead of api"
    );

    // (ii) Legitimate API server requires `edge` client SVID -> `worker` client MUST be rejected!
    let strict_api_server = SvidMtlsServer::new(
        Arc::clone(&api_resolver),
        bundle.clone(),
        edge_peer_policy_in_region(TRUST_DOMAIN, REGION),
    )
    .unwrap();
    let strict_mock = MockMtlsApiServer::start(strict_api_server);

    let worker_client = SvidMtlsClient::new(
        Arc::clone(&worker_resolver),
        bundle.clone(),
        api_server_peer_policy_in_region(TRUST_DOMAIN, REGION),
    )
    .unwrap();
    let worker_dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        ApiClientConfig::new(strict_mock.addr()).with_svid_mtls(worker_client),
    ));
    assert!(
        worker_dir.lookup_raw("app.rvisor.dev").is_err(),
        "API server must reject client presenting worker SVID instead of edge"
    );
    assert!(strict_mock.observed_clients().is_empty());

    // (iii) Untrusted CA (different Root CA for same trust domain) MUST be rejected fail-closed!
    let rogue_auth = TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .unwrap();
    let untrusted_edge_leaf = rogue_auth.issue_leaf(&edge_id, now - 60, 3600).unwrap();
    let untrusted_edge_resolver = Arc::new(RotatingSvidStore::new(&untrusted_edge_leaf).unwrap());
    let untrusted_client = SvidMtlsClient::new(
        untrusted_edge_resolver,
        bundle,
        api_server_peer_policy_in_region(TRUST_DOMAIN, REGION),
    )
    .unwrap();
    let untrusted_dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        ApiClientConfig::new(strict_mock.addr()).with_svid_mtls(untrusted_client),
    ));
    assert!(
        untrusted_dir.lookup_raw("app.rvisor.dev").is_err(),
        "API server must reject edge SVID signed by untrusted CA"
    );
    assert!(strict_mock.observed_clients().is_empty());

    // Untrusted CA server also rejected by legitimate edge client.
    let untrusted_api_leaf = rogue_auth.issue_leaf(&api_id, now - 60, 3600).unwrap();
    let untrusted_api_server = SvidMtlsServer::new(
        Arc::new(RotatingSvidStore::new(&untrusted_api_leaf).unwrap()),
        rogue_auth.trust_bundle_store(),
        PeerPolicy::any_in_trust_domain(TRUST_DOMAIN),
    )
    .unwrap();
    let untrusted_mock = MockMtlsApiServer::start(untrusted_api_server);
    let legit_vs_untrusted = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        ApiClientConfig::new(untrusted_mock.addr()).with_svid_mtls(edge_client),
    ));
    assert!(
        legit_vs_untrusted.lookup_raw("app.rvisor.dev").is_err(),
        "edge client must reject API server signed by untrusted CA"
    );
}

// ===========================================================================
// Test (c): 3-node ReplicatedPortBlockGroup Raft cluster over mTLS 1.3 SVIDs
//           + rogue 4th peer with wrong SPIFFE role rejected at handshake
// ===========================================================================

#[test]
fn replicated_port_block_3node_raft_mtls_and_rogue_peer_rejection() {
    let now = now_unix_secs();
    let auth = TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .unwrap();
    let bundle = auth.trust_bundle_store();
    let temp = TempDirGuard::new("raft3");

    let (cluster, _resolvers, _ids) = spawn_3node_mtls_raft_cluster(&auth, now, &temp);
    let leader = cluster.wait_for_leader(Duration::from_secs(5));

    // Register public IP and allocate egress port block through mTLS Raft quorum.
    let public_ip = Ipv4Addr::new(198, 51, 100, 77);
    let added = leader
        .register_address(req_id(1), PoolId::Shared, public_ip, 1)
        .expect("register_address over mTLS Raft");
    assert_eq!(added, 1008);

    let job_id = JobId::new(1, 500);
    let grant = leader
        .assign_placement(req_id(2), job_id, PoolId::Shared, 1_000)
        .expect("assign_placement over mTLS Raft");
    assert_eq!(grant.public_ip, public_ip);

    let target_idx = leader.commit_index();
    cluster.wait_all_applied(target_idx, Duration::from_secs(5));
    for node in &cluster.nodes {
        assert_eq!(
            node.lookup_owner(public_ip, grant.first_port()),
            LookupResult::Found(job_id)
        );
        let (accepted, _) = node.mtls_handshake_counts().expect("mTLS enabled");
        assert!(accepted >= 1, "expected accepted mTLS handshakes on node");
    }

    // 4th rogue peer presenting a `worker` SVID (instead of `edge`) attempts to connect to
    // the leader's mTLS Raft listener and inject a raw Raft frame -> MUST be rejected!
    let rogue_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "w-rogue")).unwrap();
    let rogue_leaf = auth.issue_leaf(&rogue_id, now - 60, 3600).unwrap();
    let rogue_client = SvidMtlsClient::new(
        Arc::new(RotatingSvidStore::new(&rogue_leaf).unwrap()),
        bundle,
        PeerPolicy::any_in_trust_domain(TRUST_DOMAIN),
    )
    .unwrap();

    let (_, rej_before) = leader.mtls_handshake_counts().unwrap();
    let rogue_res = (|| -> Result<(), String> {
        let (mut tls, _server_svid) = rogue_client
            .connect(
                leader.local_addr(),
                Duration::from_secs(2),
                Duration::from_secs(2),
            )
            .map_err(|e| format!("connect: {e}"))?;
        // Attempt to send a probe/frame and read back (server must terminate with TLS alert).
        tls.write_all(b"RVCP").map_err(|e| format!("write: {e}"))?;
        tls.flush().map_err(|e| format!("flush: {e}"))?;
        let mut reply = [0u8; 6];
        tls.read_exact(&mut reply)
            .map_err(|e| format!("read: {e}"))?;
        Ok(())
    })();
    assert!(
        rogue_res.is_err(),
        "rogue worker peer must be rejected by Raft mTLS listener"
    );

    // Wait briefly for the server-side rejection counter to increment.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let (_, rej_after) = leader.mtls_handshake_counts().unwrap();
        if rej_after > rej_before {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let (_, rej_after) = leader.mtls_handshake_counts().unwrap();
    assert!(
        rej_after > rej_before,
        "leader must record rejected handshake from rogue worker peer"
    );

    // Cluster remains healthy and continues allocating blocks cleanly.
    let job2 = JobId::new(1, 501);
    let grant2 = leader
        .assign_placement(req_id(3), job2, PoolId::Shared, 2_000)
        .expect("cluster must stay healthy after rogue peer rejection");
    cluster.wait_all_applied(leader.commit_index(), Duration::from_secs(5));
    for node in &cluster.nodes {
        assert_eq!(
            node.lookup_owner(public_ip, grant2.first_port()),
            LookupResult::Found(job2)
        );
    }
}

// ===========================================================================
// Test (d): Zero-downtime two-loop SVID + intermediate CA rotation across
//           API client + Remote Signer + 3-node Raft + RVTN Key Rotation
// ===========================================================================

#[test]
fn zero_downtime_two_loop_rotation_across_api_raft_and_rvtn_key_channel() {
    let now = now_unix_secs();
    let mut auth = TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now - 120,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .unwrap();
    let bundle = auth.trust_bundle_store();
    let temp = TempDirGuard::new("rot2loop");

    // --- 1. Set up API + Remote Signer over mTLS 1.3 (Generation 1) ---
    let api_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::api(REGION, "api-rot")).unwrap();
    let edge_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::edge(REGION, "edge-rot")).unwrap();
    let api_resolver = Arc::new(
        RotatingSvidStore::new(&auth.issue_leaf(&api_id, now - 120, 3600).unwrap()).unwrap(),
    );
    let edge_resolver = Arc::new(
        RotatingSvidStore::new(&auth.issue_leaf(&edge_id, now - 120, 3600).unwrap()).unwrap(),
    );

    let mock_api = MockMtlsApiServer::start(
        SvidMtlsServer::new(
            Arc::clone(&api_resolver),
            bundle.clone(),
            edge_peer_policy_in_region(TRUST_DOMAIN, REGION),
        )
        .unwrap(),
    );
    let api_cfg = ApiClientConfig::new(mock_api.addr()).with_svid_mtls(
        SvidMtlsClient::new(
            Arc::clone(&edge_resolver),
            bundle.clone(),
            api_server_peer_policy_in_region(TRUST_DOMAIN, REGION),
        )
        .unwrap(),
    );
    let dir = ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_millis(1), Duration::from_millis(1)),
    );
    let signer_pool = AsyncRemoteSignerPool::start(
        AsyncRemoteSignerConfig::default(),
        Arc::new(HttpRemoteSignBackend::new(api_cfg)),
    )
    .unwrap();

    // --- 2. Set up 3-node ReplicatedPortBlockGroup Raft over mTLS 1.3 (G1) ---
    let (cluster, raft_resolvers, raft_ids) = spawn_3node_mtls_raft_cluster(&auth, now, &temp);
    let initial_leader_id = cluster.wait_for_leader(Duration::from_secs(5)).node_id();
    let initial_term = cluster.leader().unwrap().leader_term();
    let public_ip = Ipv4Addr::new(203, 0, 113, 10);
    cluster
        .leader()
        .unwrap()
        .register_address(req_id(10), PoolId::Shared, public_ip, 1)
        .unwrap();

    // --- 3. Set up SVID-authenticated RVTN UDP key-rotation channel (G1) ---
    #[derive(Debug, PartialEq, Eq)]
    struct RecordedRvtnKey {
        peer: SvidId,
        region_id: u16,
        key_id: u16,
        epoch: u64,
        tx_key: [u8; 32],
        rx_key: [u8; 32],
    }

    let peer_edge_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::edge("eu-central", "edge-eu-1")).unwrap();
    let peer_edge_resolver = Arc::new(
        RotatingSvidStore::new(&auth.issue_leaf(&peer_edge_id, now - 120, 3600).unwrap()).unwrap(),
    );
    let received_keys: Arc<Mutex<Vec<RecordedRvtnKey>>> = Arc::new(Mutex::new(Vec::new()));
    let rx_keys_bg = Arc::clone(&received_keys);

    let rvtn_server = RvtnKeyRotationServer::start(
        "127.0.0.1:0".parse().unwrap(),
        SvidMtlsServer::new(
            Arc::clone(&peer_edge_resolver),
            bundle.clone(),
            rvtn_key_rotation_peer_policy(TRUST_DOMAIN),
        )
        .unwrap(),
        move |ev| {
            rx_keys_bg.lock().unwrap().push(RecordedRvtnKey {
                peer: ev.peer_svid,
                region_id: ev.key.region_id,
                key_id: ev.key.key_id,
                epoch: ev.key.epoch,
                tx_key: *ev.key.tx_key(),
                rx_key: *ev.key.rx_key(),
            });
            Ok(())
        },
    )
    .expect("start RvtnKeyRotationServer");

    let rvtn_client = RvtnKeyRotationClient::new(
        SvidMtlsClient::new(
            Arc::clone(&edge_resolver),
            bundle.clone(),
            rvtn_key_rotation_peer_policy(TRUST_DOMAIN),
        )
        .unwrap(),
    );

    // Baseline check (G1 <-> G1) across all 3 subsystems:
    assert_eq!(
        dir.lookup_raw("app.rvisor.dev").unwrap().directory_version,
        42
    );
    let sig1 = signer_pool
        .submit(SignRequest {
            hostname: "app.rvisor.dev".into(),
            tenant_id: 7,
            cert_id: 99,
            scheme: RemoteSignScheme::Ed25519,
            payload: build_tls13_server_cert_verify_payload(&[0x21u8; 32]).unwrap(),
        })
        .unwrap()
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    assert_eq!(sig1.len(), 64);

    let key1 = RvtnKeyMaterial::new(1, 2, 100, [0xa1u8; 32], [0xb1u8; 32]);
    // Verify Debug redaction of key material
    let dbg = format!("{key1:?}");
    assert!(dbg.contains("[REDACTED]"));
    assert_eq!(
        rvtn_client
            .push_key(rvtn_server.local_addr(), &key1)
            .unwrap(),
        peer_edge_id
    );

    // Prove unauthorized role (`api` SVID) is rejected by RVTN key-rotation channel!
    let api_as_rvtn_client = RvtnKeyRotationClient::new(
        SvidMtlsClient::new(
            Arc::clone(&api_resolver),
            bundle.clone(),
            rvtn_key_rotation_peer_policy(TRUST_DOMAIN),
        )
        .unwrap(),
    );
    assert!(
        api_as_rvtn_client
            .push_key(rvtn_server.local_addr(), &key1)
            .is_err(),
        "api SVID must not be allowed to push RVTN UDP dataplane keys"
    );

    // --- 4. Loop 1: Rotate Intermediate CA to Generation 2 (overlap window active) ---
    auth.rotate_intermediate(now - 60, DEFAULT_INTERMEDIATE_TTL_SECS)
        .unwrap();

    // Rotate server-side leaves to G2 FIRST while clients are still on G1 ->
    // proves old-CA client <-> new-CA server works seamlessly during overlap!
    api_resolver
        .update(&auth.issue_leaf(&api_id, now - 60, 3600).unwrap())
        .unwrap();
    peer_edge_resolver
        .update(&auth.issue_leaf(&peer_edge_id, now - 60, 3600).unwrap())
        .unwrap();

    // Rotate Raft node 1 to G2 while nodes 2 and 3 are still on G1, then recycle connections!
    raft_resolvers[0]
        .update(&auth.issue_leaf(&raft_ids[0], now - 60, 3600).unwrap())
        .unwrap();
    for node in &cluster.nodes {
        node.recycle_mtls_connections();
    }

    // Overlap checks: zero failures across API, Remote Signer, Raft, and RVTN key channel!
    assert_eq!(
        dir.lookup_raw("app.rvisor.dev").unwrap().directory_version,
        42
    );
    let sig2 = signer_pool
        .submit(SignRequest {
            hostname: "app.rvisor.dev".into(),
            tenant_id: 7,
            cert_id: 99,
            scheme: RemoteSignScheme::Ed25519,
            payload: build_tls13_server_cert_verify_payload(&[0x22u8; 32]).unwrap(),
        })
        .unwrap()
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    assert_eq!(sig2.len(), 64);

    let key2 = RvtnKeyMaterial::new(2, 2, 101, [0xa2u8; 32], [0xb2u8; 32]);
    assert_eq!(
        rvtn_client
            .push_key(rvtn_server.local_addr(), &key2)
            .unwrap(),
        peer_edge_id
    );

    let overlap_job = JobId::new(1, 701);
    let overlap_grant = cluster
        .leader()
        .expect("leader preserved during overlap")
        .assign_placement(req_id(11), overlap_job, PoolId::Shared, 5_000)
        .expect("Raft allocation must succeed during overlap");
    cluster.wait_all_applied(
        cluster.leader().unwrap().commit_index(),
        Duration::from_secs(5),
    );
    for node in &cluster.nodes {
        assert_eq!(
            node.lookup_owner(public_ip, overlap_grant.first_port()),
            LookupResult::Found(overlap_job)
        );
    }

    // --- 5. Loop 2: Rotate all remaining client & Raft leaf SVIDs to G2 ---
    edge_resolver
        .update(&auth.issue_leaf(&edge_id, now - 30, 3600).unwrap())
        .unwrap();
    for i in 1..3 {
        raft_resolvers[i]
            .update(&auth.issue_leaf(&raft_ids[i], now - 30, 3600).unwrap())
            .unwrap();
    }

    // Retire previous Intermediate CA (G1) — only G2 leaves are now valid!
    auth.retire_previous_intermediate();

    // Recycle Raft mTLS connections so every inter-node link handshakes strictly under G2!
    let accepted_before: Vec<u64> = cluster
        .nodes
        .iter()
        .map(|n| n.mtls_handshake_counts().unwrap().0)
        .collect();
    for node in &cluster.nodes {
        node.recycle_mtls_connections();
    }

    // Post-retirement checks: zero failures, zero leadership loss, fresh G2 handshakes!
    assert_eq!(
        dir.lookup_raw("app.rvisor.dev").unwrap().directory_version,
        42
    );
    let sig3 = signer_pool
        .submit(SignRequest {
            hostname: "app.rvisor.dev".into(),
            tenant_id: 7,
            cert_id: 99,
            scheme: RemoteSignScheme::Ed25519,
            payload: build_tls13_server_cert_verify_payload(&[0x23u8; 32]).unwrap(),
        })
        .unwrap()
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    assert_eq!(sig3.len(), 64);

    let key3 = RvtnKeyMaterial::new(3, 2, 102, [0xa3u8; 32], [0xb3u8; 32]);
    assert_eq!(
        rvtn_client
            .push_key(rvtn_server.local_addr(), &key3)
            .unwrap(),
        peer_edge_id
    );

    let post_job = JobId::new(1, 702);
    let leader_after = cluster
        .leader()
        .expect("Raft leader must survive two-loop rotation without leadership loss");
    assert_eq!(
        leader_after.node_id(),
        initial_leader_id,
        "zero Raft leadership loss expected during two-loop rotation"
    );
    assert_eq!(
        leader_after.leader_term(),
        initial_term,
        "Raft term must remain stable during two-loop rotation"
    );
    let post_grant = leader_after
        .assign_placement(req_id(12), post_job, PoolId::Shared, 6_000)
        .expect("Raft allocation after G1 retirement must succeed");
    cluster.wait_all_applied(leader_after.commit_index(), Duration::from_secs(5));
    for (idx, node) in cluster.nodes.iter().enumerate() {
        assert_eq!(
            node.lookup_owner(public_ip, post_grant.first_port()),
            LookupResult::Found(post_job)
        );
        let (acc_after, rej_after) = node.mtls_handshake_counts().unwrap();
        assert!(
            acc_after > accepted_before[idx],
            "node {} must complete fresh G2 mTLS handshakes after connection recycle",
            node.node_id()
        );
        assert_eq!(
            rej_after, 0,
            "zero rejected handshakes among valid G2 peers"
        );
    }

    // Verify all 3 rotated RVTN keys arrived intact with authenticated edge SVID.
    let keys = received_keys.lock().unwrap();
    assert_eq!(keys.len(), 3);
    assert_eq!(
        keys[0],
        RecordedRvtnKey {
            peer: edge_id.clone(),
            region_id: 2,
            key_id: 1,
            epoch: 100,
            tx_key: [0xa1u8; 32],
            rx_key: [0xb1u8; 32],
        }
    );
    assert_eq!(
        keys[1],
        RecordedRvtnKey {
            peer: edge_id.clone(),
            region_id: 2,
            key_id: 2,
            epoch: 101,
            tx_key: [0xa2u8; 32],
            rx_key: [0xb2u8; 32],
        }
    );
    assert_eq!(
        keys[2],
        RecordedRvtnKey {
            peer: edge_id,
            region_id: 2,
            key_id: 3,
            epoch: 102,
            tx_key: [0xa3u8; 32],
            rx_key: [0xb3u8; 32],
        }
    );
    let rvtn_stats = rvtn_server.stats();
    assert_eq!(rvtn_stats.accepted_rotations, 3);
    assert!(rvtn_stats.rejected_handshakes >= 1);
    assert_eq!(rvtn_stats.protocol_errors, 0);
}
