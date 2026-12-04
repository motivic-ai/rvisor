#![forbid(unsafe_code)]

//! Live cross-process integration tests for job-owned tunnels (#1478 / #1616):
//! a real `LogServer` + real `rvisor-infra-api` binary serves `PUT`/`POST rotate`
//! `/v1/sandboxes/<id>/tunnels/<port>`, `GET /v1/ingress/lookup`, and
//! `GET /v1/internal/ingress/service-auth`, while `ApiIngressDirectory`,
//! `ServiceAuthFeed`, and `ServiceRouter` enforce lookup derivation, bearer-token
//! vs public auth, token rotation, and terminal-exit cleanup.
//!
//! Includes:
//! 1. Portable live-API test (`live_api_job_tunnel_lookup_auth_rotation_and_exit_cleanup`).
//! 2. Full Linux `unshare -Urn` TUN dataplane end-to-end test
//!    (`live_api_job_tunnel_tun_e2e_auth_rotation_and_exit`) routing through `EdgeTunNode` ->
//!    `Switch` -> `SharedMemNicPort` -> `NetStack` HTTP/1.1 responder.

#[allow(dead_code)]
#[path = "support/live_api.rs"]
mod live_api;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use live_api::{ADMIN, LiveApi};
use rvisor_infra_edge::api_client::{
    ApiClientConfig, ApiIngressDirectory, ApiIngressDirectoryConfig, ApiIngressTarget,
    ServiceAuthFeed, ServiceAuthFeedConfig,
};
use rvisor_infra_edge::blackout::{DEFAULT_DATA_PREFIX_48, derive_sandbox_ipv6};
use rvisor_infra_edge::proxy_tier::{
    BalancingPolicy, IngressDirectory, IngressResolveError, ServicePool,
};
use rvisor_infra_edge::service_router::{ServiceRouter, ServiceRouterConfig};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{LogServer, ShardLog, SharedShardLog};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, ExitReason, ExitRecord,
    HashAlgorithm, HostArch, JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, LeaderTerm,
    LeaseTerm, PlacementEpoch, PlacementRecord, PreemptionOutcome, RECORD_VERSION, WorkerId,
    pack_shard_id,
};

const TERM: LeaderTerm = LeaderTerm(1);
const TENANT_ID: u64 = 100;
const WORKER_ID: WorkerId = 77;
const LOOKUP_TTL: Duration = Duration::from_millis(150);
const AUTH_POLL_INTERVAL: Duration = Duration::from_millis(100);
const AUTH_DEADLINE: Duration = Duration::from_secs(5);
const CLEANUP_DEADLINE: Duration = Duration::from_secs(10);

struct HttpResp {
    status: u16,
    headers: String,
    body: String,
}

impl HttpResp {
    fn header(&self, name: &str) -> Option<&str> {
        for line in self.headers.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':')
                && k.trim().eq_ignore_ascii_case(name)
            {
                return Some(v.trim());
            }
        }
        None
    }
}

fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> HttpResp {
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect HTTP peer");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        req.push_str(&format!("Host: {addr}\r\n"));
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() || matches!(method, "POST" | "PUT") {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    req.push_str("\r\n");
    req.push_str(body);
    stream
        .write_all(req.as_bytes())
        .expect("write HTTP request");
    stream.flush().expect("flush HTTP request");

    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, resp_body) = text
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("malformed HTTP response: {text:?}"));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("missing status code in HTTP response: {text:?}"));
    HttpResp {
        status,
        headers: head.to_owned(),
        body: resp_body.to_owned(),
    }
}

fn router_get(addr: SocketAddr, host: &str, path: &str, bearer: Option<&str>) -> HttpResp {
    let auth_val = bearer.map(|t| format!("Bearer {t}"));
    let mut hdrs = vec![("Host", host)];
    if let Some(ref val) = auth_val {
        hdrs.push(("Authorization", val.as_str()));
    }
    http_request(addr, "GET", path, &hdrs, "")
}

fn json_str(body: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = body.find(&needle)? + needle.len();
    let end = body[start..].find('"')?;
    Some(body[start..start + end].to_owned())
}

fn json_u64(body: &str, key: &str) -> Option<u64> {
    let needle = format!("\"{key}\":");
    let start = body.find(&needle)? + needle.len();
    let rest = body[start..].trim_start();
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse().ok()
}

fn json_is_null(body: &str, key: &str) -> bool {
    let needle = format!("\"{key}\":");
    let Some(pos) = body.find(&needle) else {
        return false;
    };
    body[pos + needle.len()..].trim_start().starts_with("null")
}

fn mutate_token(token: &str) -> String {
    let last = if token.ends_with('0') { '1' } else { '0' };
    format!("{}{last}", &token[..token.len() - 1])
}

fn wait_until(limit: Duration, poll: Duration, what: &str, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !pred() {
        assert!(
            Instant::now() < deadline,
            "{what}: timed out after {limit:?}"
        );
        thread::sleep(poll);
    }
}

fn create_sandbox_job(log: &SharedShardLog, tenant_id: u64, req_byte: u8) -> JobId {
    let create = JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        shape_class: 0,
        tenant_id,
        request_id: [req_byte; 16],
        manifest_digest: [0; 32],
        spec_digest: [1; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        deadline_unix_ms: u64::MAX,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    };
    log.append_create(Some(TERM), create, 1000).unwrap().job_id
}

fn register_and_place_job(
    log: &SharedShardLog,
    job_id: JobId,
    worker_id: WorkerId,
    worker_tunnel_addr: SocketAddr,
    epoch: PlacementEpoch,
) -> u64 {
    log.register_worker(WorkerSummary {
        worker_id,
        identity: format!("worker-{worker_id}"),
        tunnel_addr: worker_tunnel_addr.to_string(),
        listen_addr: String::new(),
        arch: HostArch::X86_64,
        lease_term: LeaseTerm(1),
        total_cpu_millis: 1000,
        free_cpu_millis: 1000,
        total_memory_mib: 512,
        free_memory_mib: 512,
        reclaimable: false,
        draining: false,
        active_jobs: 0,
    });
    let network_id = job_id.private_network_id().unwrap();
    log.append_placement(
        TERM,
        PlacementRecord::assigned(job_id, worker_id, Attempt(1), epoch, network_id, 0, 1000),
    )
    .unwrap();
    network_id
}

fn append_terminal_exit(
    log: &SharedShardLog,
    job_id: JobId,
    worker_id: WorkerId,
    epoch: PlacementEpoch,
) {
    log.append_exit(
        TERM,
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            reason: ExitReason::Exited,
            worker_id,
            epoch,
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 2000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
    )
    .unwrap();
}

/// Minimal local HTTP/1.1 stub replica for the portable (non-TUN) test.
struct LocalStubReplica {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
    saw_authorization: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LocalStubReplica {
    fn start(tag: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub replica");
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let saw_authorization = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (h, a, st) = (
            Arc::clone(&hits),
            Arc::clone(&saw_authorization),
            Arc::clone(&stop),
        );
        let handle = thread::spawn(move || {
            while !st.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(2));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut buf = Vec::new();
                let mut byte = [0u8; 1];
                while !buf.ends_with(b"\r\n\r\n") && stream.read(&mut byte).ok() == Some(1) {
                    buf.push(byte[0]);
                }
                if buf.is_empty() {
                    continue;
                }
                h.fetch_add(1, Ordering::AcqRel);
                if String::from_utf8_lossy(&buf)
                    .to_ascii_lowercase()
                    .contains("\r\nauthorization:")
                {
                    a.fetch_add(1, Ordering::AcqRel);
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{tag}",
                    tag.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        Self {
            addr,
            hits,
            saw_authorization,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for LocalStubReplica {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn live_api_job_tunnel_lookup_auth_rotation_and_exit_cleanup() {
    let shard = pack_shard_id(3, 0).unwrap();
    let log = SharedShardLog::new(ShardLog::in_memory(shard, TERM));
    let log_server = LogServer::bind("127.0.0.1:0", log.clone()).unwrap();
    let api = LiveApi::start(log_server.local_addr(), None);

    let tenant_key = api.tenant_key();
    let tenant_auth = format!("Bearer {tenant_key}");
    let tenant_hdrs = [("Authorization", tenant_auth.as_str())];

    let job_id = create_sandbox_job(&log, TENANT_ID, 1);
    let dummy_worker_addr = UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    register_and_place_job(
        &log,
        job_id,
        WORKER_ID,
        dummy_worker_addr,
        PlacementEpoch(1),
    );

    // 1. Create default token-auth tunnel on port 8080 and public tunnel on port 8081.
    let put_tok = http_request(
        api.addr,
        "PUT",
        &format!("/v1/sandboxes/{job_id}/tunnels/8080"),
        &tenant_hdrs,
        "",
    );
    assert_eq!(put_tok.status, 201, "PUT token tunnel: {}", put_tok.body);
    assert_eq!(
        put_tok.header("cache-control"),
        Some("no-store"),
        "token tunnel PUT must carry Cache-Control: no-store, headers={}",
        put_tok.headers
    );
    assert_eq!(json_str(&put_tok.body, "auth").as_deref(), Some("token"));
    assert_eq!(json_u64(&put_tok.body, "generation"), Some(1));
    let tunnel_id = json_str(&put_tok.body, "tunnel_id").expect("tunnel_id");
    assert!(!tunnel_id.is_empty());
    let token1 = json_str(&put_tok.body, "token").expect("token1");
    assert!(
        token1.starts_with("rvst_"),
        "expected rvst_ prefix, got {token1}"
    );
    let host_token = json_str(&put_tok.body, "hostname").expect("token hostname");
    assert!(!host_token.is_empty());

    let put_pub = http_request(
        api.addr,
        "PUT",
        &format!("/v1/sandboxes/{job_id}/tunnels/8081"),
        &tenant_hdrs,
        r#"{"auth":"public"}"#,
    );
    assert_eq!(put_pub.status, 201, "PUT public tunnel: {}", put_pub.body);
    assert_eq!(json_str(&put_pub.body, "auth").as_deref(), Some("public"));
    assert_eq!(json_u64(&put_pub.body, "generation"), Some(1));
    assert!(
        json_is_null(&put_pub.body, "token"),
        "public tunnel token must be null: {}",
        put_pub.body
    );
    let host_public = json_str(&put_pub.body, "hostname").expect("public hostname");
    assert!(!host_public.is_empty());
    assert_ne!(host_token, host_public);

    // 2. Verify ApiIngressDirectory resolves both hostnames to one-member ReplicaPool targets
    //    with service_id = "tunnel-<label>" and derived [sandbox_ipv6]:port endpoints.
    let admin_client = ApiClientConfig::new(api.addr).with_bearer_token(ADMIN);
    let api_dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(admin_client.clone()).with_ttls(LOOKUP_TTL, LOOKUP_TTL),
    ));

    let label_token = host_token.split('.').next().expect("token hostname label");
    let expected_svc_token = format!("tunnel-{label_token}");
    let expected_ep_token =
        SocketAddr::from((derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_id), 8080));

    let resolved_tok = api_dir
        .resolve_hostname(&host_token)
        .expect("resolve token tunnel hostname");
    assert_eq!(resolved_tok.service_id, expected_svc_token);
    assert_eq!(resolved_tok.tenant_id, TENANT_ID);
    assert_eq!(resolved_tok.pool.eligible_replica_count(), 1);
    let cached_tok = api_dir
        .cached_lookup(&host_token)
        .expect("cached token lookup");
    match cached_tok.target {
        ApiIngressTarget::ReplicaPool(pool) => {
            assert_eq!(pool.service_id, expected_svc_token);
            assert_eq!(pool.replicas.len(), 1);
            assert_eq!(pool.replicas[0].job_id, job_id);
            assert_eq!(pool.replicas[0].endpoint, expected_ep_token);
        }
        other => panic!("expected ReplicaPool for token tunnel, got {other:?}"),
    }

    let label_public = host_public
        .split('.')
        .next()
        .expect("public hostname label");
    let expected_svc_public = format!("tunnel-{label_public}");
    let expected_ep_public =
        SocketAddr::from((derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_id), 8081));

    let resolved_pub = api_dir
        .resolve_hostname(&host_public)
        .expect("resolve public tunnel hostname");
    assert_eq!(resolved_pub.service_id, expected_svc_public);
    assert_eq!(resolved_pub.tenant_id, TENANT_ID);
    assert_eq!(resolved_pub.pool.eligible_replica_count(), 1);
    let cached_pub = api_dir
        .cached_lookup(&host_public)
        .expect("cached public lookup");
    match cached_pub.target {
        ApiIngressTarget::ReplicaPool(pool) => {
            assert_eq!(pool.service_id, expected_svc_public);
            assert_eq!(pool.replicas.len(), 1);
            assert_eq!(pool.replicas[0].job_id, job_id);
            assert_eq!(pool.replicas[0].endpoint, expected_ep_public);
        }
        other => panic!("expected ReplicaPool for public tunnel, got {other:?}"),
    }

    // 3. Start ServiceAuthFeed for both tunnels and verify BearerToken vs Public auth modes.
    let token_feed = ServiceAuthFeed::start(ServiceAuthFeedConfig {
        poll_interval: AUTH_POLL_INTERVAL,
        ..ServiceAuthFeedConfig::new(admin_client.clone(), &expected_svc_token, TENANT_ID)
    })
    .expect("start token ServiceAuthFeed");
    let public_feed = ServiceAuthFeed::start(ServiceAuthFeedConfig {
        poll_interval: AUTH_POLL_INTERVAL,
        ..ServiceAuthFeedConfig::new(admin_client, &expected_svc_public, TENANT_ID)
    })
    .expect("start public ServiceAuthFeed");

    wait_until(
        AUTH_DEADLINE,
        Duration::from_millis(25),
        "token_feed loads token1",
        || {
            token_feed
                .auth()
                .allows(Some(token1.as_bytes()), Instant::now())
        },
    );
    assert!(
        !token_feed.auth().allows(None, Instant::now()),
        "token tunnel feed must reject unauthenticated requests"
    );
    wait_until(
        AUTH_DEADLINE,
        Duration::from_millis(25),
        "public_feed loads public mode",
        || public_feed.auth().allows(None, Instant::now()),
    );

    // 4. Start ServiceRouter for both tunnels backed by local loopback stubs (portable across OSes)
    //    with service_hosts = Some(api_dir).
    let stub_tok = LocalStubReplica::start("tok-ok");
    let tok_pool = Arc::new(ServicePool::new(
        expected_svc_token.clone(),
        TENANT_ID,
        BalancingPolicy::RoundRobin,
        false,
    ));
    tok_pool.add_replica(job_id, stub_tok.addr);
    let mut tok_router = ServiceRouter::start(
        ServiceRouterConfig {
            service_id: expected_svc_token.clone(),
            tenant_id: TENANT_ID,
            auth: token_feed.auth_config(),
            ..ServiceRouterConfig::default()
        }
        .with_service_hosts(Arc::clone(&api_dir) as Arc<dyn IngressDirectory>),
        tok_pool,
    )
    .expect("start token ServiceRouter");

    let stub_pub = LocalStubReplica::start("pub-ok");
    let pub_pool = Arc::new(ServicePool::new(
        expected_svc_public.clone(),
        TENANT_ID,
        BalancingPolicy::RoundRobin,
        false,
    ));
    pub_pool.add_replica(job_id, stub_pub.addr);
    let mut pub_router = ServiceRouter::start(
        ServiceRouterConfig {
            service_id: expected_svc_public.clone(),
            tenant_id: TENANT_ID,
            auth: public_feed.auth_config(),
            ..ServiceRouterConfig::default()
        }
        .with_service_hosts(Arc::clone(&api_dir) as Arc<dyn IngressDirectory>),
        pub_pool,
    )
    .expect("start public ServiceRouter");

    // Token tunnel rejects missing & wrong tokens with 401 and forwards zero requests to replica.
    let wrong_tok = mutate_token(&token1);
    assert_eq!(
        router_get(tok_router.local_addr(), &host_token, "/", None).status,
        401
    );
    assert_eq!(
        router_get(tok_router.local_addr(), &host_token, "/", Some(&wrong_tok)).status,
        401
    );
    assert_eq!(stub_tok.hits.load(Ordering::Acquire), 0);

    // Valid token1 succeeds and Authorization header is stripped.
    let ok1 = router_get(tok_router.local_addr(), &host_token, "/", Some(&token1));
    assert_eq!(ok1.status, 200, "token1 request failed: {}", ok1.body);
    assert_eq!(ok1.body, "tok-ok");
    assert_eq!(stub_tok.hits.load(Ordering::Acquire), 1);
    assert_eq!(stub_tok.saw_authorization.load(Ordering::Acquire), 0);

    // Public tunnel succeeds without Authorization header.
    let ok_pub = router_get(pub_router.local_addr(), &host_public, "/", None);
    assert_eq!(ok_pub.status, 200, "public request failed: {}", ok_pub.body);
    assert_eq!(ok_pub.body, "pub-ok");

    // 5. Rotate token on port 8080 and verify token1 -> 401, token2 -> 200.
    let rot_body = format!(r#"{{"tunnel_id":"{tunnel_id}","from_generation":1}}"#);
    let rot = http_request(
        api.addr,
        "POST",
        &format!("/v1/sandboxes/{job_id}/tunnels/8080/rotate"),
        &tenant_hdrs,
        &rot_body,
    );
    assert_eq!(rot.status, 200, "POST rotate: {}", rot.body);
    assert_eq!(rot.header("cache-control"), Some("no-store"));
    assert_eq!(json_u64(&rot.body, "generation"), Some(2));
    let token2 = json_str(&rot.body, "token").expect("token2");
    assert!(token2.starts_with("rvst_"));
    assert_ne!(token2, token1);

    wait_until(
        AUTH_DEADLINE,
        Duration::from_millis(25),
        "token_feed rotates from token1 to token2",
        || {
            !token_feed
                .auth()
                .allows(Some(token1.as_bytes()), Instant::now())
                && token_feed
                    .auth()
                    .allows(Some(token2.as_bytes()), Instant::now())
        },
    );
    assert_eq!(
        router_get(tok_router.local_addr(), &host_token, "/", Some(&token1)).status,
        401,
        "old token1 must be rejected after rotation"
    );
    let ok2 = router_get(tok_router.local_addr(), &host_token, "/", Some(&token2));
    assert_eq!(ok2.status, 200, "new token2 must be accepted: {}", ok2.body);
    assert_eq!(ok2.body, "tok-ok");
    assert_eq!(stub_tok.hits.load(Ordering::Acquire), 2);
    assert_eq!(stub_tok.saw_authorization.load(Ordering::Acquire), 0);

    // 6. Append terminal ExitRecord and verify watcher + TTL expiry removes both tunnels.
    append_terminal_exit(&log, job_id, WORKER_ID, PlacementEpoch(1));

    wait_until(
        CLEANUP_DEADLINE,
        Duration::from_millis(50),
        "both tunnels disappear after terminal job exit",
        || {
            api_dir.resolve_hostname(&host_token).err() == Some(IngressResolveError::NotFound)
                && api_dir.resolve_hostname(&host_public).err()
                    == Some(IngressResolveError::NotFound)
        },
    );
    assert_eq!(
        router_get(tok_router.local_addr(), &host_token, "/", Some(&token2)).status,
        404,
        "token tunnel router must return 404 after job exit"
    );
    assert_eq!(
        router_get(pub_router.local_addr(), &host_public, "/", None).status,
        404,
        "public tunnel router must return 404 after job exit"
    );

    let _ = tok_router.drain_and_shutdown(Duration::from_secs(5));
    let _ = pub_router.drain_and_shutdown(Duration::from_secs(5));
    drop((token_feed, public_feed));
}

// ===========================================================================
// Full Linux `unshare -Urn` TUN Dataplane End-to-End Test
// ===========================================================================

#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "support/router_process.rs"]
mod router_process;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
mod support;

#[cfg(target_os = "linux")]
mod linux_e2e {
    use std::collections::VecDeque;
    use std::net::{Ipv6Addr, SocketAddr};
    use std::path::Path;
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_infra_edge::api_client::{
        ApiClientConfig, ApiIngressDirectory, ApiIngressDirectoryConfig, ServiceAuthFeed,
        ServiceAuthFeedConfig,
    };
    use rvisor_infra_edge::blackout::{DEFAULT_DATA_PREFIX_48, derive_sandbox_ipv6};
    use rvisor_infra_edge::proxy_tier::{IngressDirectory, IngressResolveError};
    use rvisor_infra_edge::router::{
        EdgeRouter, EdgeRouterConfig, InMemoryDirectory, LookupResult, SandboxLocation,
    };
    use rvisor_infra_edge::service_router::{ServiceRouter, ServiceRouterConfig};
    use rvisor_infra_edge::tun_uplink::{EdgeTunConfig, EdgeTunNode};
    use rvisor_infra_log::{LogServer, ShardLog, SharedShardLog};
    use rvisor_kernel_net::abi::AF_INET6;
    use rvisor_kernel_net::addr::{JobId as NetJobId, SandboxNetworkIdentity};
    use rvisor_kernel_net::stack::NetStack;
    use rvisor_kernel_net::tcp::{SocketAddr as NetSocketAddr, TcpConfig, TcpSocketId};
    use rvisor_kernel_net::wire::ip::IpAddrBytes;
    use rvisor_kernel_net::wire::nic::{
        CapturedFrame, ChecksumMode, NIC_FLAG_CONTROL_ENDPOINT, NIC_FLAG_DEDICATED_INGRESS,
        NIC_FLAG_RX_CSUM, NicFrameMeta as NetNicMeta, VecTxSink,
    };
    use rvisor_protocol::{JobId, PlacementEpoch, pack_shard_id};
    use rvisor_ring::NicFrameMeta as RingNicMeta;
    use rvisor_worker_switch::{
        AliasDirectory, CaptureEgressSink, EgressPolicy, EgressSink, InMemoryAliasDirectory,
        InMemoryLocationDirectory, LocationLookup, ManualClock, MockUpstreamResolver,
        MonotonicClock, NicFrame, NicFrameFlags, NicPort, RateLimits, SandboxRegistration,
        SharedMemNicPort, Switch, SwitchConfig, UdpTunnelTransport, UpstreamResolver,
        WardenShmNicHandle,
    };

    use super::live_api::{ADMIN, LiveApi};
    use super::router_process::command_output;
    use super::{
        AUTH_DEADLINE, AUTH_POLL_INTERVAL, CLEANUP_DEADLINE, LOOKUP_TTL, TENANT_ID, TERM,
        WORKER_ID, append_terminal_exit, create_sandbox_job, http_request, json_is_null, json_str,
        json_u64, mutate_token, register_and_place_job, router_get, wait_until,
    };

    const IN_NETNS_ENV: &str = "RVISOR_LIVE_JOB_TUNNEL_E2E_IN_NETNS";
    const EDGE_INGRESS_IP: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 1);
    const LINUX_EAGAIN: i32 = 11;

    struct ThreadGuard<T> {
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<T>>,
    }

    impl<T> ThreadGuard<T> {
        fn new(stop: Arc<AtomicBool>, handle: thread::JoinHandle<T>) -> Self {
            Self {
                stop,
                handle: Some(handle),
            }
        }

        fn join(mut self) -> T {
            self.stop.store(true, Ordering::Release);
            self.handle
                .take()
                .expect("handle present")
                .join()
                .expect("background thread panicked")
        }
    }

    impl<T> Drop for ThreadGuard<T> {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn netns_unavailable() -> Option<&'static str> {
        if !command_output(
            Command::new("unshare").args(["-Urn", "--", "true"]),
            Duration::from_secs(5),
        )
        .is_ok_and(|out| out.status.success())
        {
            Some("unshare -Urn")
        } else if !Path::new("/dev/net/tun").exists() {
            Some("/dev/net/tun")
        } else {
            None
        }
    }

    fn run_cmd(prog: &str, args: &[&str]) {
        let out = command_output(Command::new(prog).args(args), Duration::from_secs(5)).unwrap();
        assert!(
            out.status.success(),
            "{prog} {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Pre-build `rvisor-infra-api` in the parent process before entering `unshare -Urn`
    /// so the isolated child's `LiveApi::start` hits a warm cache and never spends its
    /// timeout compiling.
    fn prebuild_rvisor_infra_api() {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("workspace root");
        let exe = std::env::current_exe().expect("current_exe");
        let mut cmd = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        cmd.current_dir(workspace).args([
            "build",
            "-q",
            "-p",
            "rvisor-infra-api",
            "--bin",
            "rvisor-infra-api",
        ]);
        if exe.ancestors().any(|dir| dir.ends_with("release")) {
            cmd.arg("--release");
        }
        let out =
            command_output(&mut cmd, Duration::from_secs(120)).expect("prebuild rvisor-infra-api");
        assert!(
            out.status.success(),
            "prebuild rvisor-infra-api failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn run_in_isolated_netns(test_name: &str, body: impl FnOnce()) {
        if std::env::var_os(IN_NETNS_ENV).is_some() {
            run_cmd("ip", &["link", "set", "lo", "up"]);
            body();
            return;
        }

        if let Some(missing) = netns_unavailable() {
            assert!(
                std::env::var("RVISOR_REQUIRE_EDGE_NETNS").as_deref() != Ok("1"),
                "{test_name} requires {missing}, which is unavailable"
            );
            eprintln!("SKIP {test_name}: {missing} unavailable");
            return;
        }

        prebuild_rvisor_infra_api();

        let exe = std::env::current_exe().expect("resolve current test executable");
        let mut cmd = Command::new("unshare");
        cmd.args(["-Urn", "--"])
            .arg(&exe)
            .args(["--exact", test_name, "--nocapture"])
            .env(IN_NETNS_ENV, "1");

        let output =
            command_output(&mut cmd, Duration::from_secs(60)).expect("wait for unshare child test");

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        print!("{stdout}");
        assert!(
            output.status.success(),
            "unshare -Urn child failed for {test_name} ({}): {stderr}",
            output.status
        );
    }

    #[inline]
    const fn to_net_job_id(id: JobId) -> NetJobId {
        NetJobId::new(id.shard, id.sequence)
    }

    #[inline]
    fn net_meta_to_ring_meta(m: NetNicMeta) -> RingNicMeta {
        RingNicMeta::new(m.flags, m.gso_mss, m.payload_len)
    }

    #[inline]
    fn switch_frame_to_net_meta(frame: &NicFrame) -> NetNicMeta {
        let mut flags = 0u16;
        if frame.header.flags.contains(NicFrameFlags::CSUM_RX_VERIFIED) {
            flags |= NIC_FLAG_RX_CSUM;
        }
        if frame
            .header
            .flags
            .contains(NicFrameFlags::DEDICATED_INGRESS)
        {
            flags |= NIC_FLAG_DEDICATED_INGRESS;
        }
        if frame.header.flags.contains(NicFrameFlags::CONTROL_ENDPOINT) {
            flags |= NIC_FLAG_CONTROL_ENDPOINT;
        }
        NetNicMeta::new(flags, 0, frame.payload.len() as u32)
    }

    struct WardenNetNode {
        stack: NetStack,
        warden_nic: WardenShmNicHandle,
        pending_tx: VecDeque<CapturedFrame>,
        now_us: u64,
    }

    impl WardenNetNode {
        fn new(stack: NetStack, warden_nic: WardenShmNicHandle, start_us: u64) -> Self {
            Self {
                stack,
                warden_nic,
                pending_tx: VecDeque::new(),
                now_us: start_us,
            }
        }

        fn pump_tx(&mut self) -> usize {
            let mut sink = VecTxSink::new();
            let _ = self.stack.drain_tx_batch(&mut sink, self.now_us);
            for frame in sink.frames {
                self.pending_tx.push_back(frame);
            }

            let mut sent = 0usize;
            while let Some(frame) = self.pending_tx.pop_front() {
                let meta = net_meta_to_ring_meta(frame.meta);
                match self.warden_nic.tx_send_meta(meta, &frame.bytes) {
                    Ok(_) => sent += 1,
                    Err(e) if e.is_would_block() => {
                        self.pending_tx.push_front(frame);
                        break;
                    }
                    Err(e) => panic!("warden_nic.tx_send_meta failed: {e}"),
                }
            }
            sent
        }

        fn pump_rx(&mut self, max_frames: usize) -> usize {
            let mut raw_batch = Vec::with_capacity(max_frames.min(64));
            for _ in 0..max_frames {
                match self.warden_nic.try_recv() {
                    Ok(frame) => raw_batch.push(frame),
                    Err(e) if e.is_would_block() => break,
                    Err(e) => panic!("warden_nic.try_recv failed: {e}"),
                }
            }
            if raw_batch.is_empty() {
                return 0;
            }
            let count = raw_batch.len();
            let mut data_frames = Vec::with_capacity(count);
            for frame in raw_batch {
                if frame.header.flags.contains(NicFrameFlags::CONTROL_ENDPOINT) {
                    continue;
                }
                let meta = switch_frame_to_net_meta(&frame);
                data_frames.push((meta, frame.payload));
            }
            if !data_frames.is_empty() {
                let refs: Vec<(NetNicMeta, &[u8])> = data_frames
                    .iter()
                    .map(|(m, b)| (*m, b.as_slice()))
                    .collect();
                let _ = self.stack.process_rx_batch(&refs, self.now_us);
            }
            self.stack
                .set_rx_consumer_idx(self.warden_nic.rx_consumer_idx());
            count
        }
    }

    #[derive(Copy, Clone, Eq, PartialEq)]
    enum ListenerKind {
        Token,
        Public,
    }

    struct SandboxHttpConn {
        sock: TcpSocketId,
        kind: ListenerKind,
        rx_buf: Vec<u8>,
        tx_buf: VecDeque<u8>,
        peer_eof: bool,
        close_after_tx: bool,
        closed: bool,
    }

    struct SandboxCounters {
        token_conns: AtomicUsize,
        token_reqs: AtomicUsize,
        token_saw_auth: AtomicUsize,
        public_conns: AtomicUsize,
        public_reqs: AtomicUsize,
    }

    impl SandboxCounters {
        fn new() -> Self {
            Self {
                token_conns: AtomicUsize::new(0),
                token_reqs: AtomicUsize::new(0),
                token_saw_auth: AtomicUsize::new(0),
                public_conns: AtomicUsize::new(0),
                public_reqs: AtomicUsize::new(0),
            }
        }
    }

    fn find_header_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4).position(|w| w == b"\r\n\r\n")
    }

    struct DualPortSandbox {
        sw: Arc<Switch>,
        egress_capture: Arc<CaptureEgressSink>,
        port_token: u16,
        port_public: u16,
        counters: Arc<SandboxCounters>,
        sandbox_thread: ThreadGuard<()>,
    }

    fn start_dual_port_sandbox(
        job_id: JobId,
        network_id: u64,
        region_id: u16,
        authenticated_edges: &[SocketAddr],
        intra_key: [u8; 32],
    ) -> DualPortSandbox {
        let transport = Arc::new(UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap());
        let egress_capture = Arc::new(CaptureEgressSink::new());
        let mut sw_cfg = SwitchConfig::new(WORKER_ID, region_id, [0x5Au8; 32], [0xC3u8; 32]);
        sw_cfg.tunnel_crypto.intra_region_key = Some(intra_key);
        sw_cfg.authenticated_edges.extend(authenticated_edges);
        let sw = Arc::new(
            Switch::new(
                sw_cfg,
                transport,
                Arc::new(InMemoryLocationDirectory::new()) as Arc<dyn LocationLookup>,
                Arc::new(InMemoryAliasDirectory::new()) as Arc<dyn AliasDirectory>,
                Arc::new(MockUpstreamResolver::new()) as Arc<dyn UpstreamResolver>,
                Arc::new(ManualClock::new(10_000)) as Arc<dyn MonotonicClock>,
                Some(Arc::clone(&egress_capture) as Arc<dyn EgressSink>),
            )
            .expect("spawn switch"),
        );

        let (nic_port, warden_nic) = SharedMemNicPort::pair().expect("shm nic pair");
        let sandbox_ip = sw
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id: TENANT_ID,
                network_id,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: Vec::new(),
                dedicated_ingress_ips: Vec::new(),
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(nic_port) as Arc<dyn NicPort>,
                imported_state: None,
            })
            .expect("register sandbox");
        assert_eq!(
            sandbox_ip,
            derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_id)
        );

        let tcp_cfg = TcpConfig {
            checksum: ChecksumMode::Software,
            gso_enabled: false,
            ..TcpConfig::default()
        };
        let ident = SandboxNetworkIdentity::new_default(to_net_job_id(job_id));
        let stack = NetStack::new(ident, 4, tcp_cfg);

        let listen_token = stack.tcp_socket(AF_INET6).expect("token tcp_socket");
        let port_token = stack
            .tcp_bind(
                listen_token,
                NetSocketAddr::new(IpAddrBytes::from_v6(sandbox_ip), 0),
            )
            .expect("token tcp_bind")
            .port;
        stack
            .tcp_listen(listen_token, 16)
            .expect("token tcp_listen");

        let listen_public = stack.tcp_socket(AF_INET6).expect("public tcp_socket");
        let port_public = stack
            .tcp_bind(
                listen_public,
                NetSocketAddr::new(IpAddrBytes::from_v6(sandbox_ip), 0),
            )
            .expect("public tcp_bind")
            .port;
        stack
            .tcp_listen(listen_public, 16)
            .expect("public tcp_listen");
        assert_ne!(port_token, port_public);

        let mut node = WardenNetNode::new(stack, warden_nic, 1_000_000);
        let stop_sandbox = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(SandboxCounters::new());
        let sw_bg = Arc::clone(&sw);
        let stop_bg = Arc::clone(&stop_sandbox);
        let counters_bg = Arc::clone(&counters);

        let sandbox_thread = ThreadGuard::new(
            Arc::clone(&stop_sandbox),
            thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(45);
                let mut conns: Vec<SandboxHttpConn> = Vec::new();
                let mut scratch = [0u8; 16_384];
                let mut idle = 0u32;

                while !stop_bg.load(Ordering::Acquire) {
                    let mut work = 0usize;
                    work += node.pump_tx();
                    work += sw_bg.poll_once();
                    work += node.pump_rx(64);

                    for (lsock, kind) in [
                        (listen_token, ListenerKind::Token),
                        (listen_public, ListenerKind::Public),
                    ] {
                        loop {
                            match node.stack.tcp_accept(lsock) {
                                Ok((sock, peer)) => {
                                    assert_eq!(
                                        peer.ip,
                                        IpAddrBytes::from_v6(EDGE_INGRESS_IP),
                                        "sandbox must observe edge ingress address as peer"
                                    );
                                    conns.push(SandboxHttpConn {
                                        sock,
                                        kind,
                                        rx_buf: Vec::with_capacity(1024),
                                        tx_buf: VecDeque::new(),
                                        peer_eof: false,
                                        close_after_tx: false,
                                        closed: false,
                                    });
                                    match kind {
                                        ListenerKind::Token => {
                                            counters_bg.token_conns.fetch_add(1, Ordering::AcqRel);
                                        }
                                        ListenerKind::Public => {
                                            counters_bg.public_conns.fetch_add(1, Ordering::AcqRel);
                                        }
                                    }
                                    work += 1;
                                }
                                Err(e) if e.0 == LINUX_EAGAIN => break,
                                Err(e) => panic!("sandbox tcp_accept failed: {e:?}"),
                            }
                        }
                    }

                    for conn in &mut conns {
                        if !conn.peer_eof && !conn.closed {
                            loop {
                                match node.stack.tcp_recv(
                                    conn.sock,
                                    &mut scratch,
                                    false,
                                    node.now_us,
                                ) {
                                    Ok((0, _)) => {
                                        conn.peer_eof = true;
                                        work += 1;
                                        break;
                                    }
                                    Ok((n, _)) => {
                                        conn.rx_buf.extend_from_slice(&scratch[..n]);
                                        work += 1;
                                    }
                                    Err(e) if e.0 == LINUX_EAGAIN => break,
                                    Err(_) => {
                                        conn.peer_eof = true;
                                        work += 1;
                                        break;
                                    }
                                }
                            }
                        }

                        while let Some(end) = find_header_end(&conn.rx_buf) {
                            let head = String::from_utf8_lossy(&conn.rx_buf[..end]);
                            let path = head
                                .lines()
                                .next()
                                .and_then(|l| l.split_whitespace().nth(1))
                                .unwrap_or("/")
                                .to_owned();
                            let saw_auth = head.lines().skip(1).any(|line| {
                                line.to_ascii_lowercase().starts_with("authorization:")
                            });
                            let wants_close = head.lines().skip(1).any(|line| {
                                let lower = line.to_ascii_lowercase();
                                lower.starts_with("connection:") && lower.contains("close")
                            });
                            conn.rx_buf.drain(..end + 4);

                            let prefix = match conn.kind {
                                ListenerKind::Token => {
                                    counters_bg.token_reqs.fetch_add(1, Ordering::AcqRel);
                                    if saw_auth {
                                        counters_bg.token_saw_auth.fetch_add(1, Ordering::AcqRel);
                                    }
                                    "sandbox-token"
                                }
                                ListenerKind::Public => {
                                    counters_bg.public_reqs.fetch_add(1, Ordering::AcqRel);
                                    "sandbox-public"
                                }
                            };
                            let body = format!("{prefix}:{path}");
                            let conn_hdr = if wants_close { "close" } else { "keep-alive" };
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: {conn_hdr}\r\n\r\n{body}",
                                body.len()
                            );
                            conn.tx_buf.extend(resp.as_bytes());
                            if wants_close {
                                conn.close_after_tx = true;
                            }
                            work += 1;
                        }

                        while !conn.tx_buf.is_empty() && !conn.closed {
                            let slice = conn.tx_buf.as_slices().0;
                            let n = slice.len().min(16_384);
                            match node.stack.tcp_send(conn.sock, &slice[..n], node.now_us) {
                                Ok((k, _)) if k > 0 => {
                                    conn.tx_buf.drain(..k);
                                    work += 1;
                                }
                                Ok(_) => break,
                                Err(e) if e.0 == LINUX_EAGAIN => break,
                                Err(_) => {
                                    conn.closed = true;
                                    break;
                                }
                            }
                        }

                        if (conn.peer_eof || conn.close_after_tx)
                            && conn.tx_buf.is_empty()
                            && !conn.closed
                        {
                            let _ = node.stack.tcp_close(conn.sock, node.now_us);
                            conn.closed = true;
                            work += 1;
                        }
                    }
                    conns.retain(|c| !c.closed);

                    work += node.pump_tx();
                    work += sw_bg.poll_once();

                    if work == 0 {
                        assert!(
                            Instant::now() < deadline,
                            "sandbox HTTP responder timed out"
                        );
                        idle += 1;
                        if idle.is_multiple_of(8) {
                            node.now_us += 1_000;
                            let _ = node.stack.poll_timers(node.now_us);
                        }
                        thread::sleep(Duration::from_micros(250));
                    } else {
                        idle = 0;
                    }
                }
            }),
        );

        DualPortSandbox {
            sw,
            egress_capture,
            port_token,
            port_public,
            counters,
            sandbox_thread,
        }
    }

    #[test]
    fn live_api_job_tunnel_tun_e2e_auth_rotation_and_exit() {
        run_in_isolated_netns(
            "linux_e2e::live_api_job_tunnel_tun_e2e_auth_rotation_and_exit",
            || {
                let shard = pack_shard_id(3, 0).unwrap();
                let log = SharedShardLog::new(ShardLog::in_memory(shard, TERM));
                let log_server = LogServer::bind("127.0.0.1:0", log.clone()).unwrap();
                let api = LiveApi::start(log_server.local_addr(), None);

                let tenant_key = api.tenant_key();
                let tenant_auth = format!("Bearer {tenant_key}");
                let tenant_hdrs = [("Authorization", tenant_auth.as_str())];

                let job_id = create_sandbox_job(&log, TENANT_ID, 2);
                let region_id: u16 = job_id.region_id().into();
                let network_id = job_id.private_network_id().unwrap();
                let intra_key = [0x88u8; 32];

                // 1. Spawn EdgeTunNode (`tun0`) with edge-ingress enabled.
                let edge_dir = Arc::new(InMemoryDirectory::new(1024, 64));
                let edge_router = EdgeRouter::new(
                    EdgeRouterConfig {
                        local_region_id: region_id,
                        edge_ingress_addr: Some(EDGE_INGRESS_IP),
                        intra_region_key: Some(intra_key),
                        ..EdgeRouterConfig::default()
                    },
                    edge_dir.clone(),
                    edge_dir.clone(),
                    edge_dir.clone(),
                );
                let mut tun_cfg = EdgeTunConfig::loopback_ephemeral();
                tun_cfg.tun_name = Some("tun0".to_owned());
                tun_cfg.outbound_port_block_lookup = Some(edge_dir.clone());
                tun_cfg.outbound_dedicated_ip_lookup = Some(edge_dir.clone());
                let edge = EdgeTunNode::spawn(edge_router, tun_cfg).expect("spawn EdgeTunNode");
                assert_eq!(edge.tun_name(), "tun0");

                let ingress_addr_str = EDGE_INGRESS_IP.to_string();
                let ingress_cidr = format!("{ingress_addr_str}/128");
                run_cmd(
                    "ip",
                    &["-6", "addr", "add", &ingress_cidr, "dev", "tun0", "nodad"],
                );
                run_cmd(
                    "ip",
                    &[
                        "-6",
                        "route",
                        "add",
                        "fd00:7276::/48",
                        "dev",
                        "tun0",
                        "src",
                        &ingress_addr_str,
                    ],
                );

                // 2. Start dual-port Switch + NetStack HTTP/1.1 sandbox responder.
                let DualPortSandbox {
                    sw,
                    egress_capture,
                    port_token,
                    port_public,
                    counters,
                    sandbox_thread,
                } = start_dual_port_sandbox(
                    job_id,
                    network_id,
                    region_id,
                    &[edge.tunnel_addr()],
                    intra_key,
                );

                register_and_place_job(
                    &log,
                    job_id,
                    WORKER_ID,
                    sw.local_tunnel_addr(),
                    PlacementEpoch(1),
                );
                edge_dir.set_location(
                    job_id,
                    LookupResult::Found(SandboxLocation {
                        job_id,
                        worker_id: WORKER_ID,
                        worker_addr: sw.local_tunnel_addr(),
                        epoch: PlacementEpoch(1),
                        network_id,
                        region_id,
                    }),
                );

                // 3. Create both tunnels on the live rvisor-infra-api.
                let put_tok = http_request(
                    api.addr,
                    "PUT",
                    &format!("/v1/sandboxes/{job_id}/tunnels/{port_token}"),
                    &tenant_hdrs,
                    "",
                );
                assert_eq!(put_tok.status, 201, "PUT token tunnel: {}", put_tok.body);
                assert_eq!(put_tok.header("cache-control"), Some("no-store"));
                let tunnel_id = json_str(&put_tok.body, "tunnel_id").expect("tunnel_id");
                let token1 = json_str(&put_tok.body, "token").expect("token1");
                let host_token = json_str(&put_tok.body, "hostname").expect("host_token");

                let put_pub = http_request(
                    api.addr,
                    "PUT",
                    &format!("/v1/sandboxes/{job_id}/tunnels/{port_public}"),
                    &tenant_hdrs,
                    r#"{"auth":"public"}"#,
                );
                assert_eq!(put_pub.status, 201, "PUT public tunnel: {}", put_pub.body);
                assert!(json_is_null(&put_pub.body, "token"));
                let host_public = json_str(&put_pub.body, "hostname").expect("host_public");

                // 4. Resolve both hostnames via ApiIngressDirectory so each ServiceRouter uses the
                //    derived `[sandbox_ipv6]:port` pool routed through `tun0`.
                let admin_client = ApiClientConfig::new(api.addr).with_bearer_token(ADMIN);
                let api_dir = Arc::new(ApiIngressDirectory::new(
                    ApiIngressDirectoryConfig::new(admin_client.clone())
                        .with_ttls(LOOKUP_TTL, LOOKUP_TTL),
                ));
                let resolved_tok = api_dir
                    .resolve_hostname(&host_token)
                    .expect("resolve token tunnel");
                let resolved_pub = api_dir
                    .resolve_hostname(&host_public)
                    .expect("resolve public tunnel");

                let token_feed = ServiceAuthFeed::start(ServiceAuthFeedConfig {
                    poll_interval: AUTH_POLL_INTERVAL,
                    ..ServiceAuthFeedConfig::new(
                        admin_client.clone(),
                        &resolved_tok.service_id,
                        TENANT_ID,
                    )
                })
                .expect("start token ServiceAuthFeed");
                let public_feed = ServiceAuthFeed::start(ServiceAuthFeedConfig {
                    poll_interval: AUTH_POLL_INTERVAL,
                    ..ServiceAuthFeedConfig::new(admin_client, &resolved_pub.service_id, TENANT_ID)
                })
                .expect("start public ServiceAuthFeed");

                wait_until(
                    AUTH_DEADLINE,
                    Duration::from_millis(25),
                    "token_feed loads token1",
                    || {
                        token_feed
                            .auth()
                            .allows(Some(token1.as_bytes()), Instant::now())
                    },
                );
                wait_until(
                    AUTH_DEADLINE,
                    Duration::from_millis(25),
                    "public_feed loads public mode",
                    || public_feed.auth().allows(None, Instant::now()),
                );

                let mut tok_router = ServiceRouter::start(
                    ServiceRouterConfig {
                        service_id: resolved_tok.service_id.clone(),
                        tenant_id: TENANT_ID,
                        worker_threads: 2,
                        auth: token_feed.auth_config(),
                        upstream_connect_timeout: Duration::from_secs(10),
                        ..ServiceRouterConfig::default()
                    }
                    .with_service_hosts(Arc::clone(&api_dir) as Arc<dyn IngressDirectory>),
                    Arc::clone(&resolved_tok.pool),
                )
                .expect("start token ServiceRouter");

                let mut pub_router = ServiceRouter::start(
                    ServiceRouterConfig {
                        service_id: resolved_pub.service_id.clone(),
                        tenant_id: TENANT_ID,
                        worker_threads: 2,
                        auth: public_feed.auth_config(),
                        upstream_connect_timeout: Duration::from_secs(10),
                        ..ServiceRouterConfig::default()
                    }
                    .with_service_hosts(Arc::clone(&api_dir) as Arc<dyn IngressDirectory>),
                    Arc::clone(&resolved_pub.pool),
                )
                .expect("start public ServiceRouter");

                // (a) No token -> 401 and ZERO connections/requests reach the sandbox.
                assert_eq!(
                    router_get(tok_router.local_addr(), &host_token, "/no-auth", None).status,
                    401
                );
                assert_eq!(counters.token_conns.load(Ordering::Acquire), 0);
                assert_eq!(counters.token_reqs.load(Ordering::Acquire), 0);

                // (b) Wrong Bearer token -> 401 and ZERO connections/requests reach the sandbox.
                let wrong_tok = mutate_token(&token1);
                assert_eq!(
                    router_get(
                        tok_router.local_addr(),
                        &host_token,
                        "/wrong-auth",
                        Some(&wrong_tok),
                    )
                    .status,
                    401
                );
                assert_eq!(counters.token_conns.load(Ordering::Acquire), 0);
                assert_eq!(counters.token_reqs.load(Ordering::Acquire), 0);

                // (c) Valid token1 -> 200 OK from sandbox NetStack over TUN, Authorization stripped.
                let resp1 = router_get(
                    tok_router.local_addr(),
                    &host_token,
                    "/hello",
                    Some(&token1),
                );
                assert_eq!(resp1.status, 200, "token1 request failed: {}", resp1.body);
                assert_eq!(resp1.body, "sandbox-token:/hello");
                assert_eq!(counters.token_reqs.load(Ordering::Acquire), 1);
                assert_eq!(
                    counters.token_saw_auth.load(Ordering::Acquire),
                    0,
                    "ServiceRouter must strip Authorization header before forwarding to sandbox"
                );

                // (d) Rotate token -> old token1 gets 401 (sandbox count unchanged), new token2 gets 200 OK.
                let rot_body = format!(r#"{{"tunnel_id":"{tunnel_id}","from_generation":1}}"#);
                let rot = http_request(
                    api.addr,
                    "POST",
                    &format!("/v1/sandboxes/{job_id}/tunnels/{port_token}/rotate"),
                    &tenant_hdrs,
                    &rot_body,
                );
                assert_eq!(rot.status, 200, "POST rotate: {}", rot.body);
                assert_eq!(json_u64(&rot.body, "generation"), Some(2));
                let token2 = json_str(&rot.body, "token").expect("token2");
                assert_ne!(token2, token1);

                wait_until(
                    AUTH_DEADLINE,
                    Duration::from_millis(25),
                    "token_feed rotates to token2",
                    || {
                        !token_feed
                            .auth()
                            .allows(Some(token1.as_bytes()), Instant::now())
                            && token_feed
                                .auth()
                                .allows(Some(token2.as_bytes()), Instant::now())
                    },
                );

                assert_eq!(
                    router_get(
                        tok_router.local_addr(),
                        &host_token,
                        "/stale-token",
                        Some(&token1),
                    )
                    .status,
                    401
                );
                assert_eq!(
                    counters.token_reqs.load(Ordering::Acquire),
                    1,
                    "rejected rotated-out token1 must not reach sandbox"
                );

                let resp2 = router_get(
                    tok_router.local_addr(),
                    &host_token,
                    "/after-rotate",
                    Some(&token2),
                );
                assert_eq!(resp2.status, 200, "token2 request failed: {}", resp2.body);
                assert_eq!(resp2.body, "sandbox-token:/after-rotate");
                assert_eq!(counters.token_reqs.load(Ordering::Acquire), 2);
                assert_eq!(counters.token_saw_auth.load(Ordering::Acquire), 0);

                // (e) Public tunnel serves 200 OK without any Authorization header.
                let resp_pub = router_get(pub_router.local_addr(), &host_public, "/open", None);
                assert_eq!(
                    resp_pub.status, 200,
                    "public tunnel request failed: {}",
                    resp_pub.body
                );
                assert_eq!(resp_pub.body, "sandbox-public:/open");
                assert_eq!(counters.public_reqs.load(Ordering::Acquire), 1);

                // (f) Append terminal ExitRecord -> both hostnames return 404 and NotFound.
                append_terminal_exit(&log, job_id, WORKER_ID, PlacementEpoch(1));

                wait_until(
                    CLEANUP_DEADLINE,
                    Duration::from_millis(50),
                    "both TUN tunnels removed after terminal job exit",
                    || {
                        api_dir.resolve_hostname(&host_token).err()
                            == Some(IngressResolveError::NotFound)
                            && api_dir.resolve_hostname(&host_public).err()
                                == Some(IngressResolveError::NotFound)
                    },
                );
                assert_eq!(
                    router_get(
                        tok_router.local_addr(),
                        &host_token,
                        "/after-exit",
                        Some(&token2),
                    )
                    .status,
                    404
                );
                assert_eq!(
                    router_get(pub_router.local_addr(), &host_public, "/after-exit", None).status,
                    404
                );
                assert_eq!(counters.token_reqs.load(Ordering::Acquire), 2);
                assert_eq!(counters.public_reqs.load(Ordering::Acquire), 1);

                let _ = tok_router.drain_and_shutdown(Duration::from_secs(5));
                let _ = pub_router.drain_and_shutdown(Duration::from_secs(5));
                drop((token_feed, public_feed));
                sandbox_thread.join();

                let sw_stats = sw.stats();
                assert!(sw_stats.edge_ingress_delivered > 0);
                assert!(sw_stats.edge_ingress_reply_forwarded > 0);
                assert_eq!(sw_stats.edge_ingress_unauthenticated_drops, 0);
                assert_eq!(sw_stats.edge_ingress_invalid_drops, 0);
                assert_eq!(sw_stats.egress_policy_drops, 0);
                assert!(egress_capture.take_all().is_empty());

                let edge_metrics = edge.router_metrics();
                assert!(edge_metrics.edge_ingress_routed > 0);
                assert!(edge_metrics.edge_ingress_replies_accepted > 0);
                assert_eq!(edge_metrics.edge_ingress_source_drops, 0);
                assert_eq!(edge_metrics.edge_ingress_reply_drops, 0);

                println!(
                    "RAN live_api_job_tunnel_tun_e2e_auth_rotation_and_exit: token_reqs={} public_reqs={} sw_in={} edge_in={}",
                    counters.token_reqs.load(Ordering::Acquire),
                    counters.public_reqs.load(Ordering::Acquire),
                    sw_stats.edge_ingress_delivered,
                    edge_metrics.edge_ingress_routed,
                );
            },
        );
    }
}
