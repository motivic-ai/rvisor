#![forbid(unsafe_code)]

//! Parser tests and live Linux `unshare -Urn` TUN end-to-end test for routing
//! `ServiceRouter` traffic to a `replica_pool` member specified as `{"job_id", "port"}`.
//!
//! End-to-end data path (cleartext HTTP/1.1 `ServiceRouter` mode):
//!   HTTP/1.1 client -> `ServiceRouter` (resolves hostname via `ApiIngressDirectory` -> mock HTTP
//!   API returning `{"job_id", "port"}` -> derives `[sandbox_ipv6]:port`) -> kernel
//!   `TcpStream::connect([sandbox_ipv6]:port)` -> `tun0` -> `EdgeTunNode` -> RVTN v2 HMAC
//!   (`TunnelFlags::EDGE_INGRESS`) -> `Switch` (`authenticated_edges`, sandbox registered with
//!   `EgressPolicy::deny_all()` and `CaptureEgressSink`) -> `SharedMemNicPort` -> `NetStack`
//!   HTTP/1.1 responder -> response returns over the same TUN path.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_infra_edge::api_client::{
    ApiClientConfig, ApiClientError, ApiIngressDirectory, ApiIngressDirectoryConfig,
    ApiIngressTarget,
};
use rvisor_infra_edge::blackout::{DEFAULT_DATA_PREFIX_48, derive_sandbox_ipv6};
use rvisor_infra_edge::proxy_tier::{IngressDirectory, IngressResolveError, RequestContext};
use rvisor_protocol::JobId;
use rvisor_worker_switch::AddressConfig;

// ===========================================================================
// Shared Mock HTTP API Server (port 0, wake-on-drop RAII guard)
// ===========================================================================

struct MockHttpRequest {
    method: String,
    path_and_query: String,
}

impl MockHttpRequest {
    fn query_param(&self, key: &str) -> Option<String> {
        let (_, query) = self.path_and_query.split_once('?')?;
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && k == key
            {
                return Some(v.to_owned());
            }
        }
        None
    }
}

struct MockHttpResponse {
    status: u16,
    reason: &'static str,
    body: String,
}

impl MockHttpResponse {
    fn json(status: u16, reason: &'static str, body: impl Into<String>) -> Self {
        Self {
            status,
            reason,
            body: body.into(),
        }
    }
}

type MockApiHandler = Arc<dyn Fn(&MockHttpRequest) -> MockHttpResponse + Send + Sync>;

struct MockApiServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockApiServer {
    fn start(handler: MockApiHandler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock API listener");
        let addr = listener.local_addr().expect("mock API local_addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = incoming else {
                    continue;
                };
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

                let mut head = Vec::with_capacity(1024);
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && head.len() < 16 * 1024 {
                    match stream.read(&mut byte) {
                        Ok(1) => head.push(byte[0]),
                        _ => break,
                    }
                }
                if head.is_empty() {
                    continue;
                }
                let head_text = String::from_utf8_lossy(&head);
                let first_line = head_text.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_owned();
                let path_and_query = parts.next().unwrap_or("").to_owned();

                let req = MockHttpRequest {
                    method,
                    path_and_query,
                };
                let resp = handler(&req);
                let raw = format!(
                    "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp.status,
                    resp.reason,
                    resp.body.len(),
                    resp.body
                );
                let _ = stream.write_all(raw.as_bytes());
                let _ = stream.flush();
            }
        });

        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for MockApiServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn replica_pool_lookup_json(
    hostname: &str,
    service_id: &str,
    tenant_id: u64,
    directory_version: u64,
    replicas_json: &str,
) -> String {
    format!(
        r#"{{
            "routable": true,
            "hostname": "{hostname}",
            "directory_epoch": "0123456789abcdef",
            "directory_version": {directory_version},
            "tenant_id": {tenant_id},
            "domain_kind": "platform_wildcard",
            "exposure_mode": "shared_proxy",
            "cert_id": 1,
            "cert_tenant_id": 0,
            "ownership_state": "platform_wildcard",
            "target": {{
                "kind": "replica_pool",
                "service_id": "{service_id}",
                "tenant_id": {tenant_id},
                "balancing_policy": "round_robin",
                "scale_from_zero": false,
                "drain_timeout_ms": 5000,
                "replicas": [{replicas_json}]
            }}
        }}"#
    )
}

// ===========================================================================
// Parser, Derivation & Cache-Isolation Tests (cross-platform)
// ===========================================================================

#[test]
fn switch_and_edge_sandbox_ipv6_derivation_match() {
    let default_cfg = AddressConfig::default();
    assert_eq!(default_cfg.private_prefix, DEFAULT_DATA_PREFIX_48);

    let custom_prefix: [u8; 6] = [0xfd, 0x00, 0x72, 0x76, 0x00, 0x99];
    let custom_cfg = AddressConfig {
        private_prefix: custom_prefix,
        ..AddressConfig::default()
    };

    let job_ids = [
        JobId::new(0, 0),
        JobId::new(u16::MAX, u64::MAX),
        JobId::new(1, 888),
        JobId::new(42, 0x0123_4567_89ab_cdef),
    ];

    for id in job_ids {
        assert_eq!(
            default_cfg.sandbox_ipv6(id),
            derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, id),
            "default prefix derivation mismatch for {id:?}"
        );
        assert_eq!(
            custom_cfg.sandbox_ipv6(id),
            derive_sandbox_ipv6(custom_prefix, id),
            "custom prefix derivation mismatch for {id:?}"
        );
    }
}

#[test]
fn port_member_accepted_and_address_derived_from_default_and_custom_prefix() {
    let job_a = JobId::new(1, 888);
    let job_min = JobId::new(2, 1);
    let job_max = JobId::new(3, 65535);

    let server = MockApiServer::start(Arc::new(move |req| {
        assert_eq!(req.method, "GET");
        let host = req.query_param("host").expect("host query param");
        let body = replica_pool_lookup_json(
            &host,
            "svc-port-only",
            42,
            10,
            r#"
                {"job_id": "job-000g0000000000vr", "port": 8080, "state": "ready"},
                {"job_id": "job-0010000000000001", "port": 1, "state": "ready"},
                {"job_id": "job-001g000000001zzz", "port": 65535, "state": "ready"}
            "#,
        );
        MockHttpResponse::json(200, "OK", body)
    }));

    // Default prefix (`DEFAULT_DATA_PREFIX_48`).
    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
        server.addr(),
    )));
    let expected_a = SocketAddr::from((derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_a), 8080));
    let expected_min = SocketAddr::from((derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_min), 1));
    let expected_max =
        SocketAddr::from((derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_max), 65535));

    let resolved = dir
        .resolve_hostname("port-only.apps.rvisor.test")
        .expect("port-only member lookup must succeed");
    assert_eq!(resolved.pool.eligible_replica_count(), 3);

    let lookup = dir
        .cached_lookup("port-only.apps.rvisor.test")
        .expect("valid lookup cached");
    match lookup.target {
        ApiIngressTarget::ReplicaPool(pool) => {
            assert_eq!(pool.replicas.len(), 3);
            assert_eq!(pool.replicas[0].job_id, job_a);
            assert_eq!(pool.replicas[0].endpoint, expected_a);
            assert_eq!(pool.replicas[1].job_id, job_min);
            assert_eq!(pool.replicas[1].endpoint, expected_min);
            assert_eq!(pool.replicas[2].job_id, job_max);
            assert_eq!(pool.replicas[2].endpoint, expected_max);
        }
        other => panic!("expected replica_pool, got {other:?}"),
    }

    // Acquire leases from the reconciled ServicePool to verify derived SocketAddrs downstream.
    let ctx = RequestContext::from_client_addr("127.0.0.1:40000".parse().unwrap());
    let mut addrs = Vec::new();
    for _ in 0..3 {
        let lease = resolved
            .pool
            .acquire_replica(&ctx)
            .expect("acquire derived replica");
        addrs.push(lease.addr());
    }
    assert!(addrs.contains(&expected_a));
    assert!(addrs.contains(&expected_min));
    assert!(addrs.contains(&expected_max));

    // Custom `data_prefix_48` on `ApiIngressDirectoryConfig`.
    let custom_prefix: [u8; 6] = [0xfd, 0x00, 0x72, 0x76, 0x00, 0x99];
    let custom_dir = ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(ApiClientConfig::new(server.addr()))
            .with_data_prefix_48(custom_prefix),
    );
    let custom_lookup = custom_dir
        .lookup_raw("port-only.apps.rvisor.test")
        .expect("custom prefix lookup");
    match custom_lookup.target {
        ApiIngressTarget::ReplicaPool(pool) => {
            assert_eq!(
                pool.replicas[0].endpoint,
                SocketAddr::from((derive_sandbox_ipv6(custom_prefix, job_a), 8080))
            );
        }
        other => panic!("expected replica_pool, got {other:?}"),
    }
}

#[test]
fn endpoint_member_unchanged_and_mixed_pool_accepted() {
    let endpoint_job = JobId::new(1, 10);
    let sandbox_job = JobId::new(2, 42);
    let literal_ep: SocketAddr = "127.0.0.1:18080".parse().unwrap();
    let derived_ep = SocketAddr::from((
        derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, sandbox_job),
        9090,
    ));

    let server = MockApiServer::start(Arc::new(move |req| {
        let host = req.query_param("host").expect("host query param");
        let replicas = match host.as_str() {
            "endpoint-only.apps.rvisor.test" => {
                r#"{"job_id": "job-000g00000000000a", "endpoint": "127.0.0.1:18080", "state": "ready"}"#
            }
            "mixed.apps.rvisor.test" => {
                r#"
                    {"job_id": "job-000g00000000000a", "endpoint": "127.0.0.1:18080", "state": "ready"},
                    {"job_id": "job-001000000000001a", "port": 9090, "state": "ready"}
                "#
            }
            _ => return MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        };
        let service_id = if host.starts_with("mixed") {
            "svc-mixed"
        } else {
            "svc-endpoint"
        };
        MockHttpResponse::json(
            200,
            "OK",
            replica_pool_lookup_json(&host, service_id, 42, 11, replicas),
        )
    }));

    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
        server.addr(),
    )));

    let ep_resolved = dir
        .resolve_hostname("endpoint-only.apps.rvisor.test")
        .expect("endpoint-only member must still work");
    let ctx = RequestContext::from_client_addr("127.0.0.1:40000".parse().unwrap());
    assert_eq!(
        ep_resolved.pool.acquire_replica(&ctx).unwrap().addr(),
        literal_ep
    );

    let mixed_resolved = dir
        .resolve_hostname("mixed.apps.rvisor.test")
        .expect("mixed endpoint + port pool must be accepted");
    assert_eq!(mixed_resolved.pool.eligible_replica_count(), 2);

    let mixed_lookup = dir
        .cached_lookup("mixed.apps.rvisor.test")
        .expect("mixed lookup cached");
    match mixed_lookup.target {
        ApiIngressTarget::ReplicaPool(pool) => {
            assert_eq!(pool.replicas.len(), 2);
            assert_eq!(pool.replicas[0].job_id, endpoint_job);
            assert_eq!(pool.replicas[0].endpoint, literal_ep);
            assert_eq!(pool.replicas[1].job_id, sandbox_job);
            assert_eq!(pool.replicas[1].endpoint, derived_ep);
        }
        other => panic!("expected replica_pool, got {other:?}"),
    }
}

#[test]
fn invalid_replica_members_rejected_and_not_cached_as_routable() {
    let cases: &[(&str, &str)] = &[
        (
            "both.apps.rvisor.test",
            r#"{"job_id": "job-000g00000000000a", "endpoint": "127.0.0.1:8080", "port": 8080, "state": "ready"}"#,
        ),
        (
            "neither.apps.rvisor.test",
            r#"{"job_id": "job-000g00000000000a", "state": "ready"}"#,
        ),
        (
            "port-zero.apps.rvisor.test",
            r#"{"job_id": "job-000g00000000000a", "port": 0, "state": "ready"}"#,
        ),
        (
            "port-overflow.apps.rvisor.test",
            r#"{"job_id": "job-000g00000000000a", "port": 65536, "state": "ready"}"#,
        ),
        (
            "port-u64-overflow.apps.rvisor.test",
            r#"{"job_id": "job-000g00000000000a", "port": 18446744073709551616, "state": "ready"}"#,
        ),
        (
            "port-string.apps.rvisor.test",
            r#"{"job_id": "job-000g00000000000a", "port": "8080", "state": "ready"}"#,
        ),
        (
            "port-negative.apps.rvisor.test",
            r#"{"job_id": "job-000g00000000000a", "port": -1, "state": "ready"}"#,
        ),
        (
            "port-neg-zero.apps.rvisor.test",
            r#"{"job_id": "job-000g00000000000a", "port": -0, "state": "ready"}"#,
        ),
        (
            "port-float.apps.rvisor.test",
            r#"{"job_id": "job-000g00000000000a", "port": 80.5, "state": "ready"}"#,
        ),
        (
            "port-float-integral.apps.rvisor.test",
            r#"{"job_id": "job-000g00000000000a", "port": 80.0, "state": "ready"}"#,
        ),
        (
            "port-sci-integral.apps.rvisor.test",
            r#"{"job_id": "job-000g00000000000a", "port": 8e1, "state": "ready"}"#,
        ),
        (
            "port-bool.apps.rvisor.test",
            r#"{"job_id": "job-000g00000000000a", "port": true, "state": "ready"}"#,
        ),
        (
            "endpoint-non-string.apps.rvisor.test",
            r#"{"job_id": "job-000g00000000000a", "endpoint": 12345, "state": "ready"}"#,
        ),
        (
            "both-null.apps.rvisor.test",
            r#"{"job_id": "job-000g00000000000a", "endpoint": null, "port": null, "state": "ready"}"#,
        ),
        (
            "one-valid-one-bad.apps.rvisor.test",
            r#"{"job_id": "job-000g00000000000a", "port": 8080, "state": "ready"}, {"job_id": "job-000g00000000000b", "port": 0, "state": "ready"}"#,
        ),
    ];

    let server = MockApiServer::start(Arc::new(move |req| {
        let host = req.query_param("host").expect("host query param");
        let Some((_, member_json)) = cases.iter().find(|(h, _)| *h == host) else {
            return MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#);
        };
        MockHttpResponse::json(
            200,
            "OK",
            replica_pool_lookup_json(&host, "svc-bad", 42, 12, member_json),
        )
    }));

    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
        server.addr(),
    )));

    for &(host, _) in cases {
        let raw_err = dir
            .lookup_raw(host)
            .expect_err(&format!("lookup_raw must reject {host}"));
        assert!(
            matches!(raw_err, ApiClientError::InvalidResponse(_)),
            "expected InvalidResponse for {host}, got {raw_err:?}"
        );

        assert_eq!(
            dir.resolve_hostname(host).err(),
            Some(IngressResolveError::Unavailable),
            "expected fail-closed Unavailable for {host}"
        );
        assert!(
            dir.resolve_hostname_cached(host).is_none(),
            "{host} must not be cached after malformed member"
        );
        assert!(
            dir.cached_lookup(host).is_none(),
            "{host} must not have a cached positive lookup"
        );
    }
    assert_eq!(
        dir.cache_len(),
        0,
        "no malformed member lookup may populate the cache"
    );
    assert!(
        dir.get_service_pool("svc-bad").is_none(),
        "no ServicePool may be created for malformed member lookups"
    );
}

#[test]
fn explicit_null_absent_member_fields_accepted() {
    let port_job = JobId::new(1, 77);
    let endpoint_job = JobId::new(1, 78);
    let expected_derived =
        SocketAddr::from((derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, port_job), 8080));
    let expected_literal: SocketAddr = "127.0.0.1:18080".parse().unwrap();

    let server = MockApiServer::start(Arc::new(move |req| {
        let host = req.query_param("host").expect("host query param");
        let (service_id, replicas) = match host.as_str() {
            "null-endpoint-port.apps.rvisor.test" => (
                "svc-null-endpoint",
                r#"{"job_id": "job-000g00000000002d", "endpoint": null, "port": 8080, "state": "ready"}"#,
            ),
            "endpoint-null-port.apps.rvisor.test" => (
                "svc-null-port",
                r#"{"job_id": "job-000g00000000002e", "endpoint": "127.0.0.1:18080", "port": null, "state": "ready"}"#,
            ),
            _ => return MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        };
        MockHttpResponse::json(
            200,
            "OK",
            replica_pool_lookup_json(&host, service_id, 42, 13, replicas),
        )
    }));

    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
        server.addr(),
    )));
    let ctx = RequestContext::from_client_addr("127.0.0.1:40000".parse().unwrap());

    let port_resolved = dir
        .resolve_hostname("null-endpoint-port.apps.rvisor.test")
        .expect("explicit null endpoint with valid port must be accepted");
    assert_eq!(
        port_resolved.pool.acquire_replica(&ctx).unwrap().addr(),
        expected_derived
    );
    match dir
        .cached_lookup("null-endpoint-port.apps.rvisor.test")
        .expect("cached null-endpoint lookup")
        .target
    {
        ApiIngressTarget::ReplicaPool(pool) => {
            assert_eq!(pool.replicas.len(), 1);
            assert_eq!(pool.replicas[0].job_id, port_job);
            assert_eq!(pool.replicas[0].endpoint, expected_derived);
        }
        other => panic!("expected replica_pool, got {other:?}"),
    }

    let ep_resolved = dir
        .resolve_hostname("endpoint-null-port.apps.rvisor.test")
        .expect("valid endpoint with explicit null port must be accepted");
    assert_eq!(
        ep_resolved.pool.acquire_replica(&ctx).unwrap().addr(),
        expected_literal
    );
    match dir
        .cached_lookup("endpoint-null-port.apps.rvisor.test")
        .expect("cached null-port lookup")
        .target
    {
        ApiIngressTarget::ReplicaPool(pool) => {
            assert_eq!(pool.replicas.len(), 1);
            assert_eq!(pool.replicas[0].job_id, endpoint_job);
            assert_eq!(pool.replicas[0].endpoint, expected_literal);
        }
        other => panic!("expected replica_pool, got {other:?}"),
    }
}

// ===========================================================================
// Live Linux `unshare -Urn` TUN + ServiceRouter End-to-End Test
// ===========================================================================

#[cfg(target_os = "linux")]
#[path = "support/router_process.rs"]
mod router_process;
#[cfg(target_os = "linux")]
mod support;

#[cfg(target_os = "linux")]
mod linux_e2e {
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::net::{Ipv6Addr, SocketAddr, TcpStream, UdpSocket};
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_infra_edge::api_client::{
        ApiClientConfig, ApiIngressDirectory, ApiIngressDirectoryConfig, ApiIngressTarget,
    };
    use rvisor_infra_edge::blackout::{DEFAULT_DATA_PREFIX_48, derive_sandbox_ipv6};
    use rvisor_infra_edge::proxy_tier::IngressDirectory;
    use rvisor_infra_edge::router::{
        EdgeRouter, EdgeRouterConfig, InMemoryDirectory, LookupResult, SandboxLocation,
    };
    use rvisor_infra_edge::service_router::{
        ServiceAuthConfig, ServiceRouter, ServiceRouterConfig,
    };
    use rvisor_infra_edge::tun_uplink::{EdgeTunConfig, EdgeTunNode};
    use rvisor_kernel_net::abi::AF_INET6;
    use rvisor_kernel_net::addr::{JobId as NetJobId, SandboxNetworkIdentity};
    use rvisor_kernel_net::stack::NetStack;
    use rvisor_kernel_net::tcp::{SocketAddr as NetSocketAddr, TcpConfig, TcpSocketId};
    use rvisor_kernel_net::wire::ip::IpAddrBytes;
    use rvisor_kernel_net::wire::nic::{
        CapturedFrame, ChecksumMode, NIC_FLAG_CONTROL_ENDPOINT, NIC_FLAG_DEDICATED_INGRESS,
        NIC_FLAG_RX_CSUM, NicFrameMeta as NetNicMeta, VecTxSink,
    };
    use rvisor_protocol::{JobId, PlacementEpoch};
    use rvisor_ring::NicFrameMeta as RingNicMeta;
    use rvisor_worker_switch::{
        AliasDirectory, CaptureEgressSink, EgressPolicy, EgressSink, InMemoryAliasDirectory,
        InMemoryLocationDirectory, LocationLookup, ManualClock, MockUpstreamResolver,
        MonotonicClock, NicFrame, NicFrameFlags, NicPort, RateLimits, SandboxRegistration,
        SharedMemNicPort, Switch, SwitchConfig, TunnelTransport, UdpTunnelTransport,
        UpstreamResolver, WardenShmNicHandle,
    };

    use super::router_process::{
        ChildGuard, assert_key_absent, command_output, mentions_flag, router_command,
    };
    use super::{MockApiServer, MockHttpResponse, replica_pool_lookup_json};

    const IN_NETNS_ENV: &str = "RVISOR_SERVICE_ROUTER_SANDBOX_MEMBER_IN_NETNS";
    const EDGE_INGRESS_IP: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 1);
    const JOB: JobId = JobId::new(1, 888);
    const WORKER: u64 = 1;
    const REGION: u16 = 1;
    const TENANT: u64 = 42;
    const NETWORK: u64 = 700;
    const SERVICE_ID: &str = "svc-sandbox-port";
    const SERVICE_HOST: &str = "sandbox.apps.rvisor.test";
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

        fn pump_rx(
            &mut self,
            max_frames: usize,
            watched: Option<&[u8]>,
            seen: &AtomicBool,
        ) -> usize {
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
                if Some(frame.payload.as_slice()) == watched {
                    seen.store(true, Ordering::Release);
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

    struct SandboxHttpConn {
        sock: TcpSocketId,
        rx_buf: Vec<u8>,
        tx_buf: VecDeque<u8>,
        peer_eof: bool,
        close_after_tx: bool,
        closed: bool,
    }

    fn find_header_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4).position(|w| w == b"\r\n\r\n")
    }

    fn send_http1_get(addr: SocketAddr, host: &str, path: &str) -> (u16, String) {
        let mut stream =
            TcpStream::connect_timeout(&addr, Duration::from_secs(10)).expect("connect router");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        stream
            .write_all(req.as_bytes())
            .expect("write HTTP request to ServiceRouter");
        stream.flush().expect("flush HTTP request");

        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .expect("read HTTP response from ServiceRouter");
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text
            .split_once("\r\n\r\n")
            .unwrap_or_else(|| panic!("malformed HTTP response: {text:?}"));
        let status = head
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse::<u16>().ok())
            .unwrap_or_else(|| panic!("missing status code in HTTP response: {text:?}"));
        (status, body.to_owned())
    }

    struct Sandbox {
        sw: Arc<Switch>,
        egress_capture: Arc<CaptureEgressSink>,
        port: u16,
        probe_seen: Arc<AtomicBool>,
        sandbox_thread: ThreadGuard<(usize, usize)>,
    }

    fn start_sandbox(
        authenticated_edges: &[SocketAddr],
        transport: Arc<UdpTunnelTransport>,
        intra_key: [u8; 32],
        watched_packet: Option<Vec<u8>>,
    ) -> Sandbox {
        let egress_capture = Arc::new(CaptureEgressSink::new());
        let mut sw_cfg = SwitchConfig::new(WORKER, REGION, [0x5Au8; 32], [0xC3u8; 32]);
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
                job_id: JOB,
                tenant_id: TENANT,
                network_id: NETWORK,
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
        assert_eq!(sandbox_ip, derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, JOB));

        let tcp_cfg = TcpConfig {
            checksum: ChecksumMode::Software,
            gso_enabled: false,
            ..TcpConfig::default()
        };
        let ident = SandboxNetworkIdentity::new_default(to_net_job_id(JOB));
        let stack = NetStack::new(ident, 4, tcp_cfg);
        let listen_sock = stack.tcp_socket(AF_INET6).expect("sandbox tcp_socket");
        let port = stack
            .tcp_bind(
                listen_sock,
                NetSocketAddr::new(IpAddrBytes::from_v6(sandbox_ip), 0),
            )
            .expect("sandbox tcp_bind")
            .port;
        stack
            .tcp_listen(listen_sock, 16)
            .expect("sandbox tcp_listen");

        let mut node = WardenNetNode::new(stack, warden_nic, 1_000_000);
        let stop_sandbox = Arc::new(AtomicBool::new(false));
        let sw_bg = Arc::clone(&sw);
        let stop_bg = Arc::clone(&stop_sandbox);

        let probe_seen = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&probe_seen);
        let sandbox_thread = ThreadGuard::new(
            Arc::clone(&stop_sandbox),
            thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(30);
                let mut conns: Vec<SandboxHttpConn> = Vec::new();
                let mut scratch = [0u8; 16_384];
                let mut conns_accepted = 0usize;
                let mut requests_served = 0usize;
                let mut idle = 0u32;

                while !stop_bg.load(Ordering::Acquire) {
                    let mut work = 0usize;
                    work += node.pump_tx();
                    work += sw_bg.poll_once();
                    work += node.pump_rx(64, watched_packet.as_deref(), &seen);

                    loop {
                        match node.stack.tcp_accept(listen_sock) {
                            Ok((sock, peer)) => {
                                assert_eq!(
                                    peer.ip,
                                    IpAddrBytes::from_v6(EDGE_INGRESS_IP),
                                    "sandbox must observe edge ingress address as peer"
                                );
                                conns.push(SandboxHttpConn {
                                    sock,
                                    rx_buf: Vec::with_capacity(1024),
                                    tx_buf: VecDeque::new(),
                                    peer_eof: false,
                                    close_after_tx: false,
                                    closed: false,
                                });
                                conns_accepted += 1;
                                work += 1;
                            }
                            Err(e) if e.0 == LINUX_EAGAIN => break,
                            Err(e) => panic!("sandbox tcp_accept failed: {e:?}"),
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
                            let wants_close = head.lines().skip(1).any(|line| {
                                let lower = line.to_ascii_lowercase();
                                lower.starts_with("connection:") && lower.contains("close")
                            });
                            conn.rx_buf.drain(..end + 4);

                            let body = format!("sandbox-ok:{path}");
                            let conn_hdr = if wants_close { "close" } else { "keep-alive" };
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: {conn_hdr}\r\n\r\n{body}",
                                body.len()
                            );
                            conn.tx_buf.extend(resp.as_bytes());
                            if wants_close {
                                conn.close_after_tx = true;
                            }
                            requests_served += 1;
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
                            "sandbox HTTP responder timed out (requests_served={requests_served})"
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
                (requests_served, conns_accepted)
            }),
        );

        Sandbox {
            sw,
            egress_capture,
            port,
            sandbox_thread,
            probe_seen,
        }
    }

    #[test]
    fn service_router_routes_sandbox_port_member_via_tun_edge_ingress() {
        run_in_isolated_netns(
            "linux_e2e::service_router_routes_sandbox_port_member_via_tun_edge_ingress",
            || {
                let sandbox_ip = derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, JOB);
                let intra_key = [0x88u8; 32];

                // 1. Spawn EdgeTunNode with edge-ingress enabled and outbound ownership checks on.
                let edge_dir = Arc::new(InMemoryDirectory::new(1024, 64));
                let edge_router = EdgeRouter::new(
                    EdgeRouterConfig {
                        local_region_id: REGION,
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

                let transport =
                    Arc::new(UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap());
                let Sandbox {
                    sw,
                    egress_capture,
                    port,
                    sandbox_thread,
                    ..
                } = start_sandbox(&[edge.tunnel_addr()], transport, intra_key, None);

                edge_dir.set_location(
                    JOB,
                    LookupResult::Found(SandboxLocation {
                        job_id: JOB,
                        worker_id: WORKER,
                        worker_addr: sw.local_tunnel_addr(),
                        epoch: PlacementEpoch(1),
                        network_id: NETWORK,
                        region_id: REGION,
                    }),
                );

                // 4. Mock HTTP API returning `{"job_id", "port"}` (with NO `"endpoint"`) for
                //    `SERVICE_HOST`. Seed the shared `Arc<ServicePool>` with an empty pool first,
                //    then invalidate the cache and enable the member so `ServiceRouter` itself
                //    triggers the HTTP lookup and parser reconciliation on the first request.
                let serve_member = Arc::new(AtomicBool::new(false));
                let lookup_calls = Arc::new(AtomicUsize::new(0));
                let serve_member_bg = Arc::clone(&serve_member);
                let lookup_calls_bg = Arc::clone(&lookup_calls);
                let job_id_str = JOB.to_string();

                let mock_api = MockApiServer::start(Arc::new(move |req| {
                    if req.method != "GET" || !req.path_and_query.starts_with("/v1/ingress/lookup")
                    {
                        return MockHttpResponse::json(
                            404,
                            "Not Found",
                            r#"{"error":"not_found"}"#,
                        );
                    }
                    let Some(host) = req.query_param("host") else {
                        return MockHttpResponse::json(
                            400,
                            "Bad Request",
                            r#"{"error":"missing_host"}"#,
                        );
                    };
                    if host != SERVICE_HOST {
                        return MockHttpResponse::json(
                            404,
                            "Not Found",
                            r#"{"error":"not_found"}"#,
                        );
                    }
                    lookup_calls_bg.fetch_add(1, Ordering::AcqRel);
                    let (ver, replicas_json) = if serve_member_bg.load(Ordering::Acquire) {
                        (
                            2,
                            format!(
                                r#"{{"job_id": "{job_id_str}", "port": {port}, "state": "ready"}}"#
                            ),
                        )
                    } else {
                        (1, String::new())
                    };
                    MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json(&host, SERVICE_ID, TENANT, ver, &replicas_json),
                    )
                }));

                let api_dir = Arc::new(ApiIngressDirectory::new(
                    ApiIngressDirectoryConfig::new(ApiClientConfig::new(mock_api.addr()))
                        .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
                ));
                let shared_pool = api_dir
                    .resolve_hostname(SERVICE_HOST)
                    .expect("seed shared ServicePool from mock API")
                    .pool;
                assert_eq!(shared_pool.eligible_replica_count(), 0);
                api_dir.invalidate_hostname(SERVICE_HOST);
                serve_member.store(true, Ordering::Release);

                // 5. Start `ServiceRouter` in cleartext HTTP/1.1 mode (`tls: None`, `Public` auth)
                //    using the shared `ServicePool` and `service_hosts = Some(api_dir)`.
                let mut router = ServiceRouter::start(
                    ServiceRouterConfig {
                        service_id: SERVICE_ID.to_owned(),
                        tenant_id: TENANT,
                        listen_addr: "127.0.0.1:0".parse().unwrap(),
                        worker_threads: 2,
                        auth: ServiceAuthConfig::Public,
                        upstream_connect_timeout: Duration::from_secs(10),
                        service_hosts: Some(Arc::clone(&api_dir) as Arc<dyn IngressDirectory>),
                        ..ServiceRouterConfig::default()
                    },
                    Arc::clone(&shared_pool),
                )
                .expect("start ServiceRouter");
                let router_addr = router.local_addr();

                // 6. First request: triggers live lookup -> parser derives `[sandbox_ip]:port` ->
                //    kernel TcpStream::connect routes into `tun0` -> Switch -> NetStack responder.
                let (status_1, body_1) = send_http1_get(router_addr, SERVICE_HOST, "/first");
                assert_eq!(status_1, 200, "first request failed: body={body_1:?}");
                assert_eq!(body_1, "sandbox-ok:/first");
                assert!(
                    lookup_calls.load(Ordering::Acquire) >= 2,
                    "ServiceRouter must have resolved hostname via mock HTTP API"
                );

                let expected_ep = SocketAddr::from((sandbox_ip, port));
                let cached = api_dir
                    .cached_lookup(SERVICE_HOST)
                    .expect("lookup cached after first request");
                match cached.target {
                    ApiIngressTarget::ReplicaPool(pool) => {
                        assert_eq!(pool.replicas.len(), 1);
                        assert_eq!(pool.replicas[0].job_id, JOB);
                        assert_eq!(pool.replicas[0].endpoint, expected_ep);
                    }
                    other => panic!("expected replica_pool, got {other:?}"),
                }

                // 7. Second request: reuses the keep-alive upstream connection.
                let (status_2, body_2) = send_http1_get(router_addr, SERVICE_HOST, "/second");
                assert_eq!(status_2, 200, "second request failed: body={body_2:?}");
                assert_eq!(body_2, "sandbox-ok:/second");

                let _ = router.drain_and_shutdown(Duration::from_secs(5));
                let (requests_served, conns_accepted) = sandbox_thread.join();
                assert_eq!(requests_served, 2, "sandbox must have served both requests");
                assert_eq!(
                    conns_accepted, 1,
                    "sandbox must have reused the single keep-alive upstream TCP connection"
                );

                // 8. Verify edge, TUN, switch, and egress-sink counters.
                let sw_stats = sw.stats();
                assert!(
                    sw_stats.edge_ingress_delivered > 0,
                    "expected switch edge_ingress_delivered > 0"
                );
                assert!(
                    sw_stats.edge_ingress_reply_forwarded > 0,
                    "expected switch edge_ingress_reply_forwarded > 0"
                );
                assert_eq!(sw_stats.edge_ingress_unauthenticated_drops, 0);
                assert_eq!(sw_stats.edge_ingress_invalid_drops, 0);
                assert_eq!(sw_stats.edge_ingress_reply_syn_drops, 0);
                assert_eq!(sw_stats.edge_ingress_reply_proto_drops, 0);
                assert_eq!(sw_stats.edge_ingress_reply_unknown_peer_drops, 0);
                assert_eq!(sw_stats.egress_policy_drops, 0);
                assert_eq!(sw_stats.spoofed_egress_drops, 0);

                let egress_pkts = egress_capture.take_all();
                assert!(
                    egress_pkts.is_empty(),
                    "expected zero packets on switch egress uplink, got {}",
                    egress_pkts.len()
                );

                let edge_metrics = edge.router_metrics();
                assert!(
                    edge_metrics.edge_ingress_routed > 0,
                    "expected edge edge_ingress_routed > 0"
                );
                assert!(
                    edge_metrics.edge_ingress_replies_accepted > 0,
                    "expected edge edge_ingress_replies_accepted > 0"
                );
                assert_eq!(edge_metrics.edge_ingress_source_drops, 0);
                assert_eq!(edge_metrics.edge_ingress_reply_drops, 0);

                let tun_stats = edge.stats();
                assert_eq!(tun_stats.spoof_or_unowned_drops, 0);
                assert_eq!(tun_stats.tun_tx_errors, 0);

                println!(
                    "RAN live_service_router_sandbox_member: reqs={} conns={} sw_in={} sw_reply={} edge_in={} edge_reply={} egress_pkts={}",
                    requests_served,
                    conns_accepted,
                    sw_stats.edge_ingress_delivered,
                    sw_stats.edge_ingress_reply_forwarded,
                    edge_metrics.edge_ingress_routed,
                    edge_metrics.edge_ingress_replies_accepted,
                    egress_pkts.len(),
                );
            },
        );
    }
    fn signed_frame(job: JobId, packet: &[u8], key: &[u8; 32]) -> Vec<u8> {
        use rvisor_infra_edge::tunnel::{
            TunnelFlags, TunnelHeader, encode_intra_region_frame_into,
        };
        let header = TunnelHeader::data(
            job,
            NETWORK,
            PlacementEpoch(1),
            REGION,
            REGION,
            TunnelFlags::EDGE_INGRESS,
            packet.len() as u32,
        );
        let mut frame = Vec::new();
        encode_intra_region_frame_into(&header, packet, Some(key), &mut frame).unwrap();
        frame
    }

    fn check_edge_mac(probe: &UdpSocket, edge: SocketAddr, job: JobId, tunnel_key: &[u8; 32]) {
        use rvisor_infra_edge::tunnel::decode_intra_region_frame;
        use rvisor_kernel_net::wire::tcp::parse_ip_tcp;
        use rvisor_worker_switch::{build_ipv6_tcp_packet, tcp_flags};
        // Linux answers an ACK to a listening port with a RST whose sequence is the ACK number.
        let listener = std::net::TcpListener::bind((EDGE_INGRESS_IP, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let ip = derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job);
        let src_port = probe.local_addr().unwrap().port();
        let mac_key = rvisor_worker_switch::intra_region_mac_key(tunnel_key);
        let ack_frame = |marker, key: &[u8; 32]| {
            signed_frame(
                job,
                &build_ipv6_tcp_packet(
                    ip,
                    EDGE_INGRESS_IP,
                    src_port,
                    port,
                    1,
                    marker,
                    tcp_flags::ACK,
                    1024,
                    &[],
                ),
                key,
            )
        };
        let got_reset = |marker, timeout| {
            let deadline = Instant::now() + timeout;
            let mut buf = [0; 2048];
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                probe
                    .set_read_timeout(Some(left.max(Duration::from_millis(1))))
                    .unwrap();
                match probe.recv_from(&mut buf) {
                    Ok((n, peer)) if peer == edge => {
                        let (hdr, inner) =
                            decode_intra_region_frame(&buf[..n], Some(&mac_key)).unwrap();
                        if hdr.job_id == job
                            && parse_ip_tcp(inner, ChecksumMode::Software).is_some_and(|tcp| {
                                tcp.src_ip == IpAddrBytes::from_v6(EDGE_INGRESS_IP)
                                    && tcp.dst_ip == IpAddrBytes::from_v6(ip)
                                    && tcp.src_port == port
                                    && tcp.dst_port == src_port
                                    && tcp.flags & tcp_flags::RST != 0
                                    && tcp.seq == marker
                            })
                        {
                            return true;
                        }
                    }
                    Ok(_) => {}
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::TimedOut
                                | std::io::ErrorKind::Interrupted
                        ) => {}
                    Err(e) => panic!("receive edge probe response: {e}"),
                }
            }
            false
        };
        probe.send_to(&ack_frame(0xabc001, &mac_key), edge).unwrap();
        assert!(
            got_reset(0xabc001, Duration::from_secs(3)),
            "missing tagged reset from edge for signed ACK"
        );
        let mut forged = ack_frame(0xabc002, &mac_key);
        *forged.last_mut().unwrap() ^= 1;
        probe.send_to(&forged, edge).unwrap();
        assert!(
            !got_reset(0xabc002, Duration::from_secs(1)),
            "waited for the edge host's reset for the bad-MAC ACK and received it"
        );
        probe
            .send_to(&ack_frame(0xabc003, tunnel_key), edge)
            .unwrap();
        assert!(
            !got_reset(0xabc003, Duration::from_secs(1)),
            "edge accepted an ACK signed with the raw tunnel key"
        );
    }

    fn binary_command() -> Command {
        let bin = Path::new(env!("CARGO_BIN_EXE_rvisor-infra-edge"));
        if !bin.is_file() {
            let mut build = Command::new(env!("CARGO"));
            build.args([
                "build",
                "-p",
                "rvisor-infra-edge",
                "--bin",
                "rvisor-infra-edge",
            ]);
            if bin
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == "release")
            {
                build.arg("--release");
            }
            assert!(
                command_output(&mut build, Duration::from_secs(50))
                    .unwrap()
                    .status
                    .success()
            );
        }
        let mut cmd = router_command();
        cmd.arg("service-router");
        cmd
    }

    #[test]
    fn service_router_binary_routes_sandbox_port_via_tun() {
        run_in_isolated_netns(
            "linux_e2e::service_router_binary_routes_sandbox_port_via_tun",
            || {
                use super::support::{MockApiServer, MockHttpResponse, temp_dir::TempDir};
                use std::{fs, sync::OnceLock};

                let key = [0xab; 32];
                let secret = "Ab".repeat(32);
                let tmp = TempDir::new();
                let key_file = tmp.0.join("key");
                fs::write(&key_file, format!("{secret}\n")).unwrap();
                let token_file = tmp.0.join("token");
                fs::write(&token_file, "rvrt_test\n").unwrap();
                let log = tmp.0.join("output");
                let transport =
                    Arc::new(UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap());
                let worker = transport.local_addr();
                let probe_job = JobId::new(1, 889);
                let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
                let probe_addr = probe.local_addr().unwrap();
                let member_port = Arc::new(OnceLock::new());
                let port = member_port.clone();
                let api = MockApiServer::start(Arc::new(move |req| {
                    if req.method != "GET"
                        || req.header("Authorization") != Some("Bearer rvrt_test")
                    {
                        return MockHttpResponse::json(403, "Forbidden", "");
                    }
                    let body = match req.path.as_str() {
                        "/v1/internal/ingress/service-auth" => format!(
                            r#"{{"auth_mode":"public","auth_required":false,"directory_epoch":"0123456789abcdef","directory_version":1,"max_age_ms":60000,"service_id":"{SERVICE_ID}","tenant_id":{TENANT},"token_hash":"rvisor-service-token-v1","token_version":1,"tokens":[]}}"#
                        ),
                        "/v1/ingress/lookup"
                            if req.query_param("host").as_deref() == Some(SERVICE_HOST) =>
                        {
                            let port = port.get().expect("sandbox is listening");
                            let member =
                                format!(r#"{{"job_id":"{JOB}","port":{port},"state":"ready"}}"#);
                            replica_pool_lookup_json(SERVICE_HOST, SERVICE_ID, TENANT, 1, &member)
                        }
                        path => {
                            let addr = if path == format!("/v1/internal/locations/{JOB}") {
                                worker
                            } else if path == format!("/v1/internal/locations/{probe_job}") {
                                probe_addr
                            } else {
                                return MockHttpResponse::json(404, "Not Found", "");
                            };
                            format!(
                                r#"{{"worker_id":{WORKER},"tunnel_addr":"{addr}","region_id":{REGION},"epoch":1,"network_id":{NETWORK}}}"#
                            )
                        }
                    };
                    MockHttpResponse::json(200, "OK", body)
                }));
                let command = |name: &str, bind: SocketAddr, run_ms: &str| {
                    let mut cmd = binary_command();
                    cmd.args([
                        "--listen",
                        "127.0.0.1:0",
                        "--service-id",
                        SERVICE_ID,
                        "--tenant-id",
                        &TENANT.to_string(),
                        "--api",
                        &api.addr().to_string(),
                        "--api-token-file",
                    ])
                    .arg(&token_file)
                    .args([
                        "--api-host-check",
                        "--tun",
                        name,
                        "--tunnel-bind",
                        &bind.to_string(),
                        "--region",
                        &REGION.to_string(),
                        "--edge-ingress-addr",
                        &EDGE_INGRESS_IP.to_string(),
                        "--run-ms",
                        run_ms,
                        "--tunnel-key-file",
                    ])
                    .arg(&key_file);
                    cmd
                };

                let file = fs::File::create(&log).unwrap();
                let bind = "127.0.0.1:0".parse().unwrap();
                let mut guard = ChildGuard(
                    command("edge0", bind, "10000")
                        .stdin(Stdio::null())
                        .stderr(file.try_clone().unwrap())
                        .stdout(file)
                        .spawn()
                        .unwrap(),
                );
                let deadline = Instant::now() + Duration::from_secs(10);
                let (listener, tunnel) = loop {
                    let output = fs::read_to_string(&log).unwrap();
                    assert_key_absent(&output, &secret);
                    if let Some(line) = output
                        .lines()
                        .find(|line| line.contains("service-router ready "))
                    {
                        assert!(line.contains(" tun=edge0 "));
                        let address = |prefix| {
                            line.split_whitespace()
                                .find_map(|w| w.strip_prefix(prefix))
                                .unwrap()
                                .parse::<SocketAddr>()
                                .unwrap()
                        };
                        break (address("listen="), address("tunnel="));
                    }
                    assert!(
                        guard.0.try_wait().unwrap().is_none(),
                        "exited before ready: {output}"
                    );
                    assert!(Instant::now() < deadline, "timed out waiting for ready");
                    thread::sleep(Duration::from_millis(5));
                };
                assert_eq!(tunnel.ip(), bind.ip());
                assert_ne!(tunnel.port(), 0);
                for (name, addr, flag) in
                    [("edge0", bind, "--tun"), ("edge1", tunnel, "--tunnel-bind")]
                {
                    let out = command_output(&mut command(name, addr, "0"), Duration::from_secs(5))
                        .unwrap();
                    let output = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
                    assert_key_absent(&output, &secret);
                    assert!(
                        !out.status.success()
                            && !output.contains("service-router ready ")
                            && mentions_flag(&output, flag),
                        "{output}"
                    );
                }
                let addrs = command_output(
                    Command::new("ip").args(["-6", "-o", "addr", "show", "dev", "edge0"]),
                    Duration::from_secs(5),
                )
                .unwrap();
                assert!(addrs.status.success());
                let cidr = format!("{EDGE_INGRESS_IP}/128");
                assert!(
                    String::from_utf8_lossy(&addrs.stdout)
                        .split_whitespace()
                        .any(|field| field == cidr)
                );
                run_cmd(
                    "ip",
                    &[
                        "-6",
                        "route",
                        "add",
                        "fd00:7276::/48",
                        "dev",
                        "edge0",
                        "src",
                        &EDGE_INGRESS_IP.to_string(),
                    ],
                );
                let unlisted = UdpSocket::bind("127.0.0.1:0").unwrap();
                let unlisted_packet = rvisor_kernel_net::wire::icmp::build_icmp_echo_vec(
                    &IpAddrBytes::from_v6(EDGE_INGRESS_IP),
                    &IpAddrBytes::from_v6(derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, JOB)),
                    false,
                    unlisted.local_addr().unwrap().port(),
                    0x1234,
                    0,
                    64,
                    b"unlisted edge probe",
                    ChecksumMode::Software,
                );
                let mac_key = rvisor_worker_switch::intra_region_mac_key(&key);
                let unlisted_frame = signed_frame(JOB, &unlisted_packet, &mac_key);
                let sandbox = start_sandbox(&[tunnel], transport, mac_key, Some(unlisted_packet));
                member_port.set(sandbox.port).unwrap();
                let before = sandbox.sw.stats();
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    let (status, body) = send_http1_get(listener, SERVICE_HOST, "/first");
                    if status == 200 {
                        assert_eq!(body, "sandbox-ok:/first");
                        break;
                    }
                    assert!(
                        status == 401 && Instant::now() < deadline,
                        "first request: {status} {body}"
                    );
                    thread::yield_now();
                }
                let after = sandbox.sw.stats();
                assert!(after.edge_ingress_delivered > before.edge_ingress_delivered);
                assert!(after.edge_ingress_reply_forwarded > before.edge_ingress_reply_forwarded);

                unlisted.send_to(&unlisted_frame, worker).unwrap();
                let deadline = Instant::now() + Duration::from_secs(1);
                while Instant::now() < deadline {
                    assert!(
                        !sandbox.probe_seen.load(Ordering::Acquire),
                        "waited for the tagged unlisted-peer echo at the sandbox NIC and received it"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                assert_eq!(
                    sandbox.sw.stats().edge_ingress_unauthenticated_drops,
                    after.edge_ingress_unauthenticated_drops + 1,
                    "worker switch did not count the unlisted peer's frame"
                );
                check_edge_mac(&probe, tunnel, probe_job, &key);
                assert_eq!(
                    send_http1_get(listener, SERVICE_HOST, "/after-forgery"),
                    (200, "sandbox-ok:/after-forgery".into())
                );
                assert_eq!(sandbox.sandbox_thread.join().0, 2);
                assert!(
                    !sandbox.probe_seen.load(Ordering::Acquire),
                    "tagged unlisted-peer echo reached the sandbox NIC"
                );

                assert!(
                    guard
                        .wait(Duration::from_secs(20))
                        .expect("service-router did not shut down")
                        .success()
                );
                let output = fs::read_to_string(&log).unwrap();
                assert_key_absent(&output, &secret);
                assert!(
                    output
                        .lines()
                        .any(|line| line == "service-router stopped tunnel_auth_drops=2"),
                    "edge did not count both rejected tunnel authentications: {output}"
                );
                for name in ["edge0", "edge1"] {
                    assert!(!tappers::Interface::new(name).unwrap().exists().unwrap());
                }
                let mut short_run = ChildGuard(
                    command("edge0", bind, "500")
                        .stdout(Stdio::piped())
                        .spawn()
                        .unwrap(),
                );
                {
                    use std::io::{BufRead, BufReader};
                    let mut ready = String::new();
                    BufReader::new(short_run.0.stdout.take().unwrap())
                        .read_line(&mut ready)
                        .unwrap();
                    assert!(
                        ready.contains("service-router ready ") && ready.contains(" tun=edge0 ")
                    );
                }
                let status = short_run.wait(Duration::from_secs(5)).unwrap();
                assert!(
                    status.success(),
                    "router with closed stdout exited {status}"
                );
                let (reader, writer) = std::io::pipe().unwrap();
                drop(reader);
                let mut no_launcher = ChildGuard(
                    command("edge0", bind, "60000")
                        .stdout(writer)
                        .stderr(Stdio::piped())
                        .spawn()
                        .unwrap(),
                );
                let status = no_launcher
                    .wait(Duration::from_secs(5))
                    .expect("router held the device after readiness failed");
                let mut stderr = String::new();
                no_launcher
                    .0
                    .stderr
                    .take()
                    .unwrap()
                    .read_to_string(&mut stderr)
                    .unwrap();
                assert_key_absent(&stderr, &secret);
                assert!(!stderr.contains("panicked"), "{stderr}");
                assert_eq!(status.code(), Some(1), "{stderr}");
                assert!(
                    stderr.contains("write service-router ready line"),
                    "{stderr}"
                );
                let interfaces = fs::read_to_string("/proc/net/dev").unwrap();
                assert!(
                    !interfaces
                        .lines()
                        .any(|line| line.trim_start().starts_with("edge0:"))
                );
                println!("RAN service_router_binary_routes_sandbox_port_via_tun");
            },
        );
    }
}
