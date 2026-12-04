use super::*;
use rvisor_infra_log::raft::{ClusterConfig, RaftConfig, WalDurability};
use rvisor_infra_membership::{Locality as MembershipLocality, MembershipConfig, MembershipServer};
use rvisor_protocol::{HostProbe, JoinRequest, PROTOCOL_VERSION, format_worker_id};
use std::time::Instant;

fn sample_join(identity: &str, port: u16, reclaimable: bool) -> JoinRequest {
    JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: identity.into(),
        listen_addr: format!("127.0.0.1:{port}"),
        tunnel_addr: String::new(),
        probe: HostProbe {
            arch: HostArch::X86_64,
            cpu_feature_fingerprint: [0x11; 32],
            total_memory_mib: 32_768,
            total_cpu_millis: 16_000,
            has_kvm: true,
            vivid: false,
            vivid_partial_restore: false,
            reclaimable,
            reclaim_notice_ms: if reclaimable { 120_000 } else { 0 },
            gpu_count: 0,
            kernel_major: 6,
            kernel_minor: 18,
            page_size_bytes: 4096,
            user_va_bits: 47,
            warden_build_digest: [0x22; 32],
            gpu_classes: Vec::new(),
        },
    }
}

#[test]
fn tcp_bridge_discovers_shards_and_lists_workers_with_leader_redirect() {
    // Boot a real 3-node Raft MembershipNode + MembershipServer cluster on 127.0.0.1:0
    // and deliberately configure follower addresses FIRST to verify real leader redirect!
    let mut bound = Vec::new();
    for id in 1u64..=3 {
        bound.push((id, MembershipNode::bind_ephemeral().expect("bind raft")));
    }
    let voters: Vec<(u64, SocketAddr)> = bound.iter().map(|(id, b)| (*id, b.addr)).collect();
    let cluster_cfg = ClusterConfig::voters_only(voters);

    let mut nodes = Vec::new();
    let mut servers = Vec::new();
    for (id, b) in bound {
        let raft_cfg = RaftConfig::new(id, cluster_cfg.clone(), WalDurability::InMemory, None);
        let node = Arc::new(
            MembershipNode::spawn(MembershipConfig::default(), raft_cfg, Some(b))
                .expect("spawn membership"),
        );
        let server = MembershipServer::bind_ephemeral(Arc::clone(&node)).expect("bind server");
        nodes.push(node);
        servers.push(server);
    }

    let dl = Instant::now() + Duration::from_secs(5);
    let leader_idx = loop {
        if let Some(idx) = nodes.iter().position(|n| n.is_leader()) {
            break idx;
        }
        assert!(Instant::now() < dl, "3-node C0 failed to elect a leader");
        thread::sleep(Duration::from_millis(10));
    };
    let leader = &nodes[leader_idx];

    // Put BOTH followers ahead of the leader so the first RPC hits a real follower!
    let mut ordered_addrs = Vec::with_capacity(3);
    for (idx, srv) in servers.iter().enumerate() {
        if idx != leader_idx {
            ordered_addrs.push(srv.local_addr());
        }
    }
    ordered_addrs.push(servers[leader_idx].local_addr());

    // Register SPARSE shard IDs (Shard 0 and Shard 2, leaving Shard 1 absent) to verify
    // sparse shard discovery works identically over TCP and in-process.
    leader
        .set_group_replicas(
            GroupId::log_shard(0),
            vec![
                MembershipReplicaEndpoint {
                    node_id: 1,
                    raft_addr: "127.0.0.1:10001".into(),
                    client_addr: "127.0.0.1:20001".into(),
                    region_id: "us-east-1".into(),
                    az_id: "us-east-1a".into(),
                    role: ReplicaRole::Voter,
                },
                MembershipReplicaEndpoint {
                    node_id: 2,
                    raft_addr: "127.0.0.1:10002".into(),
                    client_addr: "127.0.0.1:20002".into(),
                    region_id: "us-east-1".into(),
                    az_id: "us-east-1b".into(),
                    role: ReplicaRole::Voter,
                },
            ],
        )
        .expect("set shard 0");
    leader
        .set_group_replicas(
            GroupId::log_shard(2),
            vec![MembershipReplicaEndpoint {
                node_id: 3,
                raft_addr: "127.0.0.1:10003".into(),
                client_addr: "127.0.0.1:20003".into(),
                region_id: "us-east-1".into(),
                az_id: "us-east-1c".into(),
                role: ReplicaRole::Voter,
            }],
        )
        .expect("set shard 2");

    // Join 2 workers (1 on-demand, 1 spot).
    let j1 = leader
        .join_with_locality(
            sample_join("w-od", 31001, false),
            MembershipLocality::new("us-east-1", "us-east-1a", "vpc-main"),
        )
        .expect("join w1");
    let j2 = leader
        .join_with_locality(
            sample_join("w-spot", 31002, true),
            MembershipLocality::new("us-east-1", "us-east-1b", "vpc-spot"),
        )
        .expect("join w2");
    leader
        .mark_draining(j2.record.worker_id, j2.record.lease_term, 60_000)
        .expect("cordon w2");

    let bridge = MembershipApiBridge::new(ordered_addrs).expect("build bridge");
    let discovered = bridge.discover_shard_configs().expect("discover shards");
    assert_eq!(discovered.len(), 2);
    assert_eq!(discovered[0].shard_id, 0);
    assert_eq!(discovered[0].addrs.len(), 2);
    assert_eq!(discovered[1].shard_id, 2);
    assert_eq!(discovered[1].addrs.len(), 1);

    let in_proc = MembershipApiBridge::from_node(Arc::clone(leader));
    assert_eq!(
        in_proc.discover_shard_configs().expect("in-process shards"),
        discovered
    );

    let workers = bridge.list_membership_workers().expect("list workers");
    assert_eq!(workers.len(), 2);
    assert_eq!(workers[0].worker_id, j1.record.worker_id);
    assert!(!workers[0].draining);
    assert!(!workers[0].reclaimable);
    assert_eq!(workers[0].region_id, "us-east-1");
    assert_eq!(workers[0].az_id, "us-east-1a");
    assert_eq!(workers[0].vpc_id, "vpc-main");
    assert_eq!(workers[0].cpus, 16);
    assert_eq!(workers[0].mem_mb, 32_768);

    assert_eq!(workers[1].worker_id, j2.record.worker_id);
    assert!(workers[1].draining);
    assert!(workers[1].reclaimable);
    assert_eq!(workers[1].vpc_id, "vpc-spot");

    for srv in servers {
        srv.shutdown();
    }
    for n in nodes {
        n.shutdown();
    }
}

#[test]
fn build_shard_endpoint_rejects_empty_and_malformed_addrs() {
    assert!(matches!(
        build_shard_endpoint(0, &[]),
        Err(MembershipApiError::InvalidGroup(_))
    ));
    let bad = vec![MembershipReplicaEndpoint {
        node_id: 1,
        raft_addr: "127.0.0.1:1".into(),
        client_addr: "not-a-socket-addr".into(),
        region_id: "r1".into(),
        az_id: "az1".into(),
        role: ReplicaRole::Voter,
    }];
    assert!(matches!(
        build_shard_endpoint(0, &bad),
        Err(MembershipApiError::InvalidGroup(_))
    ));
}

#[test]
fn api_server_serves_live_membership_workers_and_preserves_admin_authz() {
    use crate::{ApiBackend, ApiConfig, ApiServer, TenantQuotaMode, TenantRecord, TenantRegistry};
    use rvisor_infra_log::{ShardLog, SharedShardLog};
    use rvisor_protocol::LeaderTerm;
    use std::io::{Read, Write};
    use std::net::TcpStream;

    let bound = MembershipNode::bind_ephemeral().expect("bind raft");
    let cluster_cfg = ClusterConfig::voters_only(vec![(1, bound.addr)]);
    let raft_cfg = RaftConfig::new(1, cluster_cfg, WalDurability::InMemory, None);
    let node = Arc::new(
        MembershipNode::spawn(MembershipConfig::default(), raft_cfg, Some(bound))
            .expect("spawn membership"),
    );
    let dl = Instant::now() + Duration::from_secs(5);
    while !node.is_leader() && Instant::now() < dl {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(node.is_leader());

    let server = MembershipServer::bind_ephemeral(Arc::clone(&node)).expect("bind server");
    let mb_addr = server.local_addr();
    let joined = node
        .join_with_locality(
            sample_join("api-w1", 32001, true),
            MembershipLocality::new("us-west-2", "us-west-2a", "vpc-blue"),
        )
        .expect("join worker");

    let bridge = MembershipApiBridge::new(vec![mb_addr]).expect("bridge");

    // 1. Authenticated mode: admin key + tenant key -> admin gets 200 with C0 fields, tenant gets 403.
    let tenants = TenantRegistry::new();
    tenants
        .upsert_tenant(TenantRecord::new(
            10,
            "tenant-a",
            TenantQuotaMode::HomeShard,
        ))
        .expect("upsert tenant");
    let issued = tenants.issue_api_key(10, "k1").expect("issue key");

    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(log.clone()),
    )
    .with_api_key(Some("admin-secret-token".into()))
    .with_tenants(tenants)
    .with_membership(bridge.clone());
    let mut api = ApiServer::start(cfg).expect("start api");
    let api_addr = api.local_addr();

    let send_get = |addr: SocketAddr, path: &str, token: Option<&str>| -> (u16, String) {
        let mut s = TcpStream::connect(addr).expect("connect api");
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut req =
            format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\n");
        if let Some(t) = token {
            req.push_str(&format!("Authorization: Bearer {t}\r\n"));
        }
        req.push_str("Connection: close\r\n\r\n");
        s.write_all(req.as_bytes()).unwrap();
        let mut raw = String::new();
        s.read_to_string(&mut raw).unwrap();
        let status = raw
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        let body = raw
            .split_once("\r\n\r\n")
            .map(|(_, b)| b.to_owned())
            .unwrap_or_default();
        (status, body)
    };

    for path in ["/v1/workers", "/v1/frontend/workers"] {
        let (t_status, _) = send_get(api_addr, path, Some(&issued.plaintext_key));
        assert_eq!(t_status, 403, "tenant must get 403 on {path}");

        let (a_status, a_body) = send_get(api_addr, path, Some("admin-secret-token"));
        assert_eq!(a_status, 200, "admin must get 200 on {path}: {a_body}");
        assert!(a_body.contains(&format!(
            r#""worker_id":"{}""#,
            format_worker_id(joined.record.worker_id)
        )));
        assert!(a_body.contains(&format!(r#""lease_term":{}"#, joined.record.lease_term.0)));
        assert!(a_body.contains(r#""draining":false"#));
        assert!(a_body.contains(r#""reclaimable":true"#));
        assert!(a_body.contains(r#""region_id":"us-west-2""#));
        assert!(a_body.contains(r#""az_id":"us-west-2a""#));
        assert!(a_body.contains(r#""vpc_id":"vpc-blue""#));
        assert!(a_body.contains(r#""cpus":16"#));
        assert!(a_body.contains(r#""mem_mb":32768"#));
    }
    let mut plain = TcpStream::connect(api_addr).expect("connect api");
    plain
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        plain,
        "GET /v1/workers HTTP/1.1\r\nHost: {api_addr}\r\nAuthorization: Bearer admin-secret-token\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut plain_raw = String::new();
    plain.read_to_string(&mut plain_raw).unwrap();
    assert!(
        plain_raw.contains(&format!(
            "worker_id={} state=ready",
            format_worker_id(joined.record.worker_id)
        )),
        "{plain_raw}"
    );
    api.shutdown();

    // 2. Unauthenticated local mode preserves local-mode compatibility on /v1/workers.
    let unauth_cfg = ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
        .with_membership(bridge);
    let mut unauth_api = ApiServer::start(unauth_cfg).expect("start unauth api");
    let (u_status, u_body) = send_get(unauth_api.local_addr(), "/v1/workers", None);
    assert_eq!(u_status, 200, "unauth local mode must allow /v1/workers");
    assert!(u_body.contains(r#""region_id":"us-west-2""#));
    unauth_api.shutdown();

    server.shutdown();
    node.shutdown();
}

#[test]
fn api_server_returns_503_when_membership_unavailable() {
    use crate::{ApiBackend, ApiConfig, ApiServer};
    use rvisor_infra_log::{ShardLog, SharedShardLog};
    use rvisor_protocol::LeaderTerm;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    // Bind and immediately drop an ephemeral listener to guarantee a closed loopback port.
    let closed_addr = {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        l.local_addr().expect("local_addr")
    };

    let bridge = MembershipApiBridge::with_config(
        MembershipApiBridgeConfig::new(vec![closed_addr])
            .with_rpc_timeout(Duration::from_millis(200))
            .with_max_leader_attempts(2)
            .with_retry_backoff(Duration::from_millis(5)),
    )
    .expect("build unavailable bridge");

    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let cfg = ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
        .with_api_key(Some("admin-token".into()))
        .with_membership(bridge);
    let mut api = ApiServer::start(cfg).expect("start api");
    let api_addr = api.local_addr();

    for path in ["/v1/workers", "/v1/frontend/workers"] {
        let mut s = TcpStream::connect(api_addr).expect("connect api");
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {api_addr}\r\nAuthorization: Bearer admin-token\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut raw = String::new();
        s.read_to_string(&mut raw).unwrap();
        let status = raw
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        assert_eq!(
            status, 503,
            "expected 503 Service Unavailable on {path} when C0 is unreachable, got: {raw}"
        );
    }

    api.shutdown();
}

#[test]
fn exponential_retry_backoff_spans_raft_election_window() {
    let base = DEFAULT_RETRY_BACKOFF;
    assert_eq!(exponential_retry_delay(base, 0), Duration::from_millis(25));
    assert_eq!(exponential_retry_delay(base, 1), Duration::from_millis(50));
    assert_eq!(exponential_retry_delay(base, 2), Duration::from_millis(100));
    assert_eq!(exponential_retry_delay(base, 3), Duration::from_millis(200));
    assert_eq!(exponential_retry_delay(base, 4), Duration::from_millis(250));
    let total: Duration = (0..DEFAULT_MAX_LEADER_ATTEMPTS.saturating_sub(1))
        .map(|p| exponential_retry_delay(base, p))
        .sum();
    assert!(
        total >= Duration::from_secs(2),
        "retry budget {total:?} must cover Raft election + check_quorum window"
    );
}

#[test]
fn worker_listing_routes_surface_tunnel_addr_beside_endpoint() {
    use crate::{ApiBackend, ApiConfig, ApiServer};
    use rvisor_infra_log::{ShardLog, SharedShardLog};
    use rvisor_protocol::LeaderTerm;
    use std::io::{Read, Write};
    use std::net::TcpStream;

    let send_get = |addr: SocketAddr, path: &str, accept: &str| -> (u16, String) {
        let mut s = TcpStream::connect(addr).expect("connect api");
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: {accept}\r\nConnection: close\r\n\r\n"
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut raw = String::new();
        s.read_to_string(&mut raw).unwrap();
        let status = raw
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        let body = raw
            .split_once("\r\n\r\n")
            .map(|(_, b)| b.to_owned())
            .unwrap_or_default();
        (status, body)
    };

    // 1. Membership-backed routes (/v1/workers JSON + text, /v1/frontend/workers JSON).
    let bound = MembershipNode::bind_ephemeral().expect("bind raft");
    let cluster_cfg = ClusterConfig::voters_only(vec![(1, bound.addr)]);
    let raft_cfg = RaftConfig::new(1, cluster_cfg, WalDurability::InMemory, None);
    let node = Arc::new(
        MembershipNode::spawn(MembershipConfig::default(), raft_cfg, Some(bound))
            .expect("spawn membership"),
    );
    let dl = Instant::now() + Duration::from_secs(5);
    while !node.is_leader() && Instant::now() < dl {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(node.is_leader());

    let mut with_tunnel = sample_join("w-with-tunnel", 41001, false);
    with_tunnel.tunnel_addr = "10.0.0.7:45000".into();
    node.join_with_locality(
        with_tunnel,
        MembershipLocality::new("us-west-2", "us-west-2a", "vpc-1"),
    )
    .expect("join with tunnel");

    let without_tunnel = sample_join("w-no-tunnel", 41002, false);
    node.join_with_locality(
        without_tunnel,
        MembershipLocality::new("us-west-2", "us-west-2b", "vpc-1"),
    )
    .expect("join without tunnel");

    let bridge = MembershipApiBridge::from_node(Arc::clone(&node));
    let views = bridge
        .list_membership_workers()
        .expect("list membership views");
    assert_eq!(views.len(), 2);
    assert_eq!(views[0].tunnel_addr, "10.0.0.7:45000");
    assert_eq!(views[0].to_worker_summary().tunnel_addr, "10.0.0.7:45000");
    assert_eq!(views[1].tunnel_addr, "");

    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut mem_api = ApiServer::start(
        ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
            .with_membership(bridge),
    )
    .expect("start mem api");

    for path in ["/v1/workers", "/v1/frontend/workers"] {
        let (status, body) = send_get(mem_api.local_addr(), path, "application/json");
        assert_eq!(status, 200, "membership {path} JSON: {body}");
        let parsed = crate::json::parse_json(&body).expect("parse membership JSON");
        let workers = parsed
            .as_object()
            .and_then(|o| o.get("workers"))
            .and_then(|v| v.as_array())
            .expect("workers array");
        assert_eq!(workers.len(), 2);
        let w0 = workers[0].as_object().expect("worker 0 object");
        let w1 = workers[1].as_object().expect("worker 1 object");
        assert_eq!(
            w0.get("endpoint").and_then(|v| v.as_str()),
            Some("127.0.0.1:41001")
        );
        assert_eq!(
            w0.get("tunnel_addr").and_then(|v| v.as_str()),
            Some("10.0.0.7:45000")
        );
        assert_eq!(
            w1.get("endpoint").and_then(|v| v.as_str()),
            Some("127.0.0.1:41002")
        );
        assert_eq!(w1.get("tunnel_addr"), None);
    }
    let (status, text_body) = send_get(mem_api.local_addr(), "/v1/workers", "text/plain");
    assert_eq!(status, 200, "membership /v1/workers text: {text_body}");
    assert!(
        text_body.contains("endpoint=127.0.0.1:41001 tunnel_addr=10.0.0.7:45000 arch="),
        "expected tunnel_addr beside endpoint in text output: {text_body}"
    );
    assert!(
        text_body.contains("endpoint=127.0.0.1:41002 arch="),
        "empty tunnel_addr must be omitted in text output: {text_body}"
    );
    mem_api.shutdown();

    // 2. Backend (WorkerSummary)-backed routes (/v1/workers JSON + text, /v1/frontend/workers JSON).
    let log2 = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    log2.register_worker(WorkerSummary {
        worker_id: 1,
        identity: "w-sum-tunnel".into(),
        listen_addr: "127.0.0.1:42001".into(),
        tunnel_addr: "[fd00::7]:45000".into(),
        arch: HostArch::X86_64,
        lease_term: LeaseTerm(1),
        total_cpu_millis: 8000,
        free_cpu_millis: 8000,
        total_memory_mib: 16384,
        free_memory_mib: 16384,
        reclaimable: false,
        draining: false,
        active_jobs: 0,
    });
    log2.register_worker(WorkerSummary {
        worker_id: 2,
        identity: "w-sum-none".into(),
        listen_addr: "127.0.0.1:42002".into(),
        tunnel_addr: String::new(),
        arch: HostArch::Arm64,
        lease_term: LeaseTerm(1),
        total_cpu_millis: 4000,
        free_cpu_millis: 4000,
        total_memory_mib: 8192,
        free_memory_mib: 8192,
        reclaimable: true,
        draining: false,
        active_jobs: 0,
    });

    let mut backend_api = ApiServer::start(ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(log2),
    ))
    .expect("start backend api");

    for path in ["/v1/workers", "/v1/frontend/workers"] {
        let (status, body) = send_get(backend_api.local_addr(), path, "application/json");
        assert_eq!(status, 200, "backend {path} JSON: {body}");
        let parsed = crate::json::parse_json(&body).expect("parse backend JSON");
        let workers = parsed
            .as_object()
            .and_then(|o| o.get("workers"))
            .and_then(|v| v.as_array())
            .expect("workers array");
        assert_eq!(workers.len(), 2);
        let w0 = workers[0].as_object().expect("worker 0 object");
        let w1 = workers[1].as_object().expect("worker 1 object");
        assert_eq!(
            w0.get("endpoint").and_then(|v| v.as_str()),
            Some("127.0.0.1:42001")
        );
        assert_eq!(
            w0.get("tunnel_addr").and_then(|v| v.as_str()),
            Some("[fd00::7]:45000")
        );
        assert_eq!(
            w1.get("endpoint").and_then(|v| v.as_str()),
            Some("127.0.0.1:42002")
        );
        assert_eq!(w1.get("tunnel_addr"), None);
    }
    let (status, text_body) = send_get(backend_api.local_addr(), "/v1/workers", "text/plain");
    assert_eq!(status, 200, "backend /v1/workers text: {text_body}");
    assert!(
        text_body.contains("endpoint=127.0.0.1:42001 tunnel_addr=[fd00::7]:45000 arch="),
        "expected tunnel_addr beside endpoint in backend text output: {text_body}"
    );
    assert!(
        text_body.contains("endpoint=127.0.0.1:42002 arch="),
        "empty tunnel_addr must be omitted in backend text output: {text_body}"
    );
    backend_api.shutdown();
}
