#![forbid(unsafe_code)]

//! End-to-end loopback HTTP/1.1 integration tests for Issue #105:
//! `rvisor-infra-edge` <-> `rvisor-infra-api` ingress directory, ACME HTTP-01 lookup,
//! scale-from-zero replica wakeup, dedicated-pool async remote signer (RFC 8446 §4.4.3
//! + Hazard B:F4.3 per-tenant rate limiter), cert fetch, and private network aliases.
//!
//! Shared-machine isolation: every listener binds `127.0.0.1:0` only, and every background
//! server thread shuts down cleanly via RAII `Drop` guards.

mod support;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_edge::api_client::{
    ApiClientConfig, ApiClientError, ApiDomainKind, ApiIngressDirectory, ApiIngressDirectoryConfig,
    ApiIngressTarget, ApiOwnershipState, ApiReplicaWakeup, ApiTlsMode, AsyncRemoteSignerConfig,
    AsyncRemoteSignerPool, DirectoryVersionWatcher, HttpCertFetchClient, HttpRemoteSignBackend,
    MAX_WAKE_DEMAND_TTL, RemoteSignBackend, RemoteSignScheme, SignPoolError, SignRequest,
    base64_decode, base64_encode, build_tls13_server_cert_verify_payload,
};
use rvisor_infra_edge::proxy_tier::{
    AcmeChallengeLookup, AcmeHttp01Server, BalancingPolicy, ExposureMode, HashKeySource, HoldStats,
    IngressDirectory, IngressResolveError, ProxyTierConfig, ProxyTierServer, ReplicaState,
    ReplicaWakeup, RequestContext, ScaleFromZeroConfig, ScaleFromZeroCoordinator,
    ScaleFromZeroError, ServicePool, TLS_ALERT_FATAL_INTERNAL_ERROR, WakeDemand,
};
use rvisor_infra_edge::sni_proxy::{ProxyV2Header, build_tls_client_hello};
use rvisor_protocol::JobId;
use support::{
    DEFAULT_DIRECTORY_EPOCH, DEFAULT_DIRECTORY_EPOCH_U64, MockApiServer, MockDirectoryEpoch,
    MockHttpResponse, SECOND_DIRECTORY_EPOCH, SECOND_DIRECTORY_EPOCH_U64,
};

/// Lightweight RAII mock PROXY v2 backend replica for scale-from-zero ClientHello replay tests.
struct MockProxyV2Backend {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    hits: Arc<AtomicUsize>,
    authorities: Arc<Mutex<Vec<Option<String>>>>,
    thread: Option<JoinHandle<()>>,
}

impl MockProxyV2Backend {
    fn start(tag: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock backend");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let hits = Arc::new(AtomicUsize::new(0));
        let authorities = Arc::new(Mutex::new(Vec::new()));

        let stop_bg = Arc::clone(&stop);
        let hits_bg = Arc::clone(&hits);
        let auth_bg = Arc::clone(&authorities);

        let thread = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let hits_c = Arc::clone(&hits_bg);
                        let auth_c = Arc::clone(&auth_bg);
                        thread::spawn(move || {
                            let Ok(hdr) = ProxyV2Header::read_from(&mut stream) else {
                                return;
                            };
                            let mut payload = [0u8; 4096];
                            let Ok(n) = stream.read(&mut payload) else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            hits_c.fetch_add(1, Ordering::AcqRel);
                            auth_c
                                .lock()
                                .unwrap()
                                .push(hdr.authority().map(str::to_owned));
                            let _ = stream.write_all(tag.as_bytes());
                            let _ = stream.flush();
                            let _ = stream.shutdown(Shutdown::Both);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            stop,
            hits,
            authorities,
            thread: Some(thread),
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::Acquire)
    }
}

impl Drop for MockProxyV2Backend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn send_sni_and_read_reply(proxy_addr: SocketAddr, sni: &str) -> Vec<u8> {
    let mut client = TcpStream::connect(proxy_addr).expect("connect proxy");
    let _ = client.set_nodelay(true);
    let _ = client.set_read_timeout(Some(Duration::from_secs(10)));
    let hello = build_tls_client_hello(sni, 1800, 0);
    client.write_all(&hello).expect("write ClientHello");
    let mut reply = Vec::new();
    let _ = client.read_to_end(&mut reply);
    reply
}

fn wait_for(timeout: Duration, what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Deterministic mock version-waiter state matching `GET /v1/internal/ingress/version`.
struct MockVersionHub {
    state: Mutex<(u64, bool)>,
    cv: Condvar,
    calls: AtomicUsize,
    active: AtomicUsize,
    max_concurrent: AtomicUsize,
}

impl MockVersionHub {
    fn new(initial_version: u64) -> Self {
        Self {
            state: Mutex::new((initial_version, false)),
            cv: Condvar::new(),
            calls: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            max_concurrent: AtomicUsize::new(0),
        }
    }

    fn version(&self) -> u64 {
        self.state.lock().unwrap().0
    }

    fn set_version(&self, new_version: u64) {
        let mut st = self.state.lock().unwrap();
        if new_version > st.0 {
            st.0 = new_version;
        }
        self.cv.notify_all();
    }

    fn shutdown(&self) {
        let mut st = self.state.lock().unwrap();
        st.1 = true;
        self.cv.notify_all();
    }

    fn wait_after(&self, after: u64, timeout: Duration) -> u64 {
        struct ActiveGuard<'a>(&'a AtomicUsize);
        impl Drop for ActiveGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }

        self.calls.fetch_add(1, Ordering::AcqRel);
        let cur = self.active.fetch_add(1, Ordering::AcqRel) + 1;
        self.max_concurrent.fetch_max(cur, Ordering::AcqRel);
        let _guard = ActiveGuard(&self.active);

        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock().unwrap();
        while !st.1 && st.0 <= after {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (guard, _) = self.cv.wait_timeout(st, rem).unwrap();
            st = guard;
        }
        st.0
    }
}

struct ShutdownHubOnDrop(Arc<MockVersionHub>);

impl Drop for ShutdownHubOnDrop {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

fn replica_pool_lookup_json(
    hostname: &str,
    service_id: &str,
    version: u64,
    backend_addr: Option<SocketAddr>,
) -> String {
    let replicas = match backend_addr {
        Some(addr) => format!(
            r#"{{ "job_id": "job-000g00000000000a", "endpoint": "{addr}", "state": "healthy", "reported_load_score": 10 }}"#
        ),
        None => String::new(),
    };
    format!(
        r#"{{
            "routable": true,
            "hostname": "{hostname}",
            "directory_epoch": "{DEFAULT_DIRECTORY_EPOCH}",
            "directory_version": {version},
            "tenant_id": 100,
            "domain_kind": "platform_wildcard",
            "exposure_mode": "shared_proxy",
            "cert_id": 1,
            "cert_tenant_id": 0,
            "ownership_state": "platform_wildcard",
            "target": {{
                "kind": "replica_pool",
                "service_id": "{service_id}",
                "tenant_id": 100,
                "network_id": 100,
                "balancing_policy": {{ "kind": "least_in_flight" }},
                "scale_from_zero": true,
                "drain_timeout_ms": 5000,
                "replicas": [{replicas}]
            }}
        }}"#
    )
}

// ===========================================================================
// Test 1: ApiIngressDirectory Cache, directory_version Invalidation & Fail-Closed 4xx
// ===========================================================================

#[test]
fn api_ingress_directory_caching_version_invalidation_and_fail_closed_errors() {
    let lookup_calls = Arc::new(AtomicUsize::new(0));
    let version = Arc::new(AtomicUsize::new(42));
    let calls_bg = Arc::clone(&lookup_calls);
    let ver_bg = Arc::clone(&version);

    let server = MockApiServer::start(Arc::new(move |req| {
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/v1/ingress/lookup");
        assert_eq!(req.header("authorization"), Some("Bearer edge-dir-token"));
        calls_bg.fetch_add(1, Ordering::AcqRel);
        let ver = ver_bg.load(Ordering::Acquire);
        let host = req.query_param("host").unwrap_or_default();

        match host.as_str() {
            "foo.apps.rvisor.local" => {
                let body = format!(
                    r#"{{
                        "routable": true,
                        "hostname": "foo.apps.rvisor.local",
                        "directory_epoch": "{DEFAULT_DIRECTORY_EPOCH}",
                        "directory_version": {ver},
                        "tenant_id": 100,
                        "domain_kind": "platform_wildcard",
                        "exposure_mode": "shared_proxy",
                        "cert_id": 1,
                        "cert_tenant_id": 0,
                        "ownership_state": "platform_wildcard",
                        "target": {{
                            "kind": "single_job",
                            "job_id": "job-000g00000000001a",
                            "network_id": 100,
                            "port": 8080,
                            "tls_mode": "terminate"
                        }}
                    }}"#
                );
                // Exercise chunked transfer decoding on version 43!
                if ver >= 43 {
                    MockHttpResponse::json_chunked(200, "OK", body)
                } else {
                    MockHttpResponse::json(200, "OK", body)
                }
            }
            "passthrough.apps.rvisor.local" => MockHttpResponse::json(
                200,
                "OK",
                format!(
                    r#"{{
                        "routable": true,
                        "hostname": "passthrough.apps.rvisor.local",
                        "directory_epoch": "{DEFAULT_DIRECTORY_EPOCH}",
                        "directory_version": {ver},
                        "tenant_id": 101,
                        "domain_kind": "platform_wildcard",
                        "exposure_mode": "public_ipv6",
                        "cert_id": null,
                        "cert_tenant_id": null,
                        "ownership_state": "platform_wildcard",
                        "target": {{
                            "kind": "single_job",
                            "job_id": "job-0010000000000033",
                            "network_id": 101,
                            "port": 443,
                            "tls_mode": "passthrough",
                            "endpoint": "127.0.0.1:19443"
                        }}
                    }}"#
                ),
            ),
            "api.rvisor.local" => MockHttpResponse::api_error(
                403,
                "Forbidden",
                "reserved_domain",
                DEFAULT_DIRECTORY_EPOCH,
                ver as u64,
            ),
            "pending.example.com" => MockHttpResponse::api_error(
                403,
                "Forbidden",
                "domain_not_verified",
                DEFAULT_DIRECTORY_EPOCH,
                ver as u64,
            ),
            "revoked.example.com" => MockHttpResponse::api_error(
                403,
                "Forbidden",
                "domain_revoked",
                DEFAULT_DIRECTORY_EPOCH,
                ver as u64,
            ),
            "bad..host" => MockHttpResponse::api_error(
                400,
                "Bad Request",
                "invalid_hostname",
                DEFAULT_DIRECTORY_EPOCH,
                ver as u64,
            ),
            _ => MockHttpResponse::api_error(
                404,
                "Not Found",
                "not_found",
                DEFAULT_DIRECTORY_EPOCH,
                ver as u64,
            ),
        }
    }));

    let cfg = ApiIngressDirectoryConfig::new(
        ApiClientConfig::new(server.addr()).with_bearer_token("edge-dir-token"),
    )
    .with_ttls(Duration::from_secs(5), Duration::from_millis(80));
    let dir = ApiIngressDirectory::new(cfg);

    // 1a. Positive cache miss -> hit (case + trailing dot normalized to same key).
    let r1 = dir
        .resolve_hostname("foo.apps.rvisor.local")
        .expect("single_job resolves");
    assert_eq!(r1.service_id, "job:job-000g00000000001a");
    assert_eq!(r1.tenant_id, 100);
    assert_eq!(r1.network_id, 100);
    assert_eq!(r1.exposure, ExposureMode::SharedProxy);
    assert!(!r1.is_custom_domain);
    assert_eq!(dir.directory_version(), 42);
    assert_eq!(lookup_calls.load(Ordering::Acquire), 1);

    let r2 = dir
        .resolve_hostname("FOO.APPS.RVISOR.LOCAL.")
        .expect("normalized cache hit");
    assert_eq!(r2.service_id, "job:job-000g00000000001a");
    assert_eq!(
        lookup_calls.load(Ordering::Acquire),
        1,
        "positive TTL cache hit must not issue another HTTP call"
    );

    // Inspect cached raw single_job metadata (port, tls_mode, cert_id, etc.).
    let cached = dir
        .cached_lookup("foo.apps.rvisor.local")
        .expect("raw lookup cached");
    assert_eq!(cached.directory_version, 42);
    assert_eq!(cached.domain_kind, ApiDomainKind::PlatformWildcard);
    assert_eq!(cached.ownership_state, ApiOwnershipState::PlatformWildcard);
    assert_eq!(cached.cert_id, Some(1));
    assert_eq!(cached.cert_tenant_id, Some(0));
    match cached.target {
        ApiIngressTarget::SingleJob(sj) => {
            assert_eq!(sj.job_id, JobId::new(1, 42));
            assert_eq!(sj.port, 8080);
            assert_eq!(sj.tls_mode, ApiTlsMode::Terminate);
        }
        other => panic!("expected SingleJob target, got {other:?}"),
    }

    // 1b. Explicit refresh fetches the new version (via chunked encoding).
    version.store(43, Ordering::Release);
    let _ = dir
        .refresh_hostname("foo.apps.rvisor.local")
        .expect("refresh via chunked encoding");
    assert_eq!(dir.directory_version(), 43);
    assert_eq!(lookup_calls.load(Ordering::Acquire), 2);

    // Explicit invalidate_hostname also triggers refresh.
    version.store(44, Ordering::Release);
    dir.invalidate_hostname("FOO.apps.rvisor.local.");
    let _ = dir
        .resolve_hostname("foo.apps.rvisor.local")
        .expect("refresh after invalidate_hostname");
    assert_eq!(dir.directory_version(), 44);
    assert_eq!(lookup_calls.load(Ordering::Acquire), 3);

    // 1c. Fail-closed 403 (`reserved_domain`, `domain_not_verified`, `domain_revoked`) + 404 + 400.
    assert_eq!(
        dir.resolve_hostname("api.rvisor.local").err(),
        Some(IngressResolveError::ReservedPlatformDomain)
    );
    assert_eq!(
        dir.resolve_hostname("pending.example.com").err(),
        Some(IngressResolveError::CustomDomainUnverified)
    );
    assert_eq!(
        dir.resolve_hostname("revoked.example.com").err(),
        Some(IngressResolveError::CustomDomainRevoked)
    );
    assert_eq!(
        dir.resolve_hostname("unknown.apps.rvisor.local").err(),
        Some(IngressResolveError::NotFound)
    );
    let calls_after_4xx = lookup_calls.load(Ordering::Acquire);
    assert_eq!(calls_after_4xx, 7);

    // Negative TTL cache prevents repeated HTTP hits for all 403/404 hostnames.
    assert_eq!(
        dir.resolve_hostname("api.rvisor.local").err(),
        Some(IngressResolveError::ReservedPlatformDomain)
    );
    assert_eq!(
        dir.resolve_hostname("pending.example.com").err(),
        Some(IngressResolveError::CustomDomainUnverified)
    );
    assert_eq!(
        dir.resolve_hostname("revoked.example.com").err(),
        Some(IngressResolveError::CustomDomainRevoked)
    );
    assert_eq!(
        dir.resolve_hostname("unknown.apps.rvisor.local").err(),
        Some(IngressResolveError::NotFound)
    );
    assert_eq!(
        lookup_calls.load(Ordering::Acquire),
        calls_after_4xx,
        "negative TTL cache must absorb repeated 403/404 lookups"
    );

    // After negative_ttl expires, re-queries the API.
    thread::sleep(Duration::from_millis(100));
    assert_eq!(
        dir.resolve_hostname("unknown.apps.rvisor.local").err(),
        Some(IngressResolveError::NotFound)
    );
    assert_eq!(lookup_calls.load(Ordering::Acquire), calls_after_4xx + 1);

    // Direct lookup_raw exposes exact 400 `invalid_hostname` and `directory_version`.
    let bad_err = dir
        .lookup_raw("bad..host")
        .expect_err("400 invalid_hostname");
    assert!(
        matches!(
            bad_err,
            ApiClientError::ApiError {
                status: 400,
                ref code,
                directory_version: Some(44),
                ..
            } if code == "invalid_hostname"
        ),
        "expected 400 invalid_hostname at version 44, got {bad_err:?}"
    );

    // Also verify single_job with passthrough + optional endpoint + public_ipv6 exposure.
    let pt_resolved = dir
        .resolve_hostname("passthrough.apps.rvisor.local")
        .expect("passthrough single_job resolves");
    assert_eq!(pt_resolved.service_id, "job:job-0010000000000033");
    assert_eq!(pt_resolved.exposure, ExposureMode::PublicIpv6);
    assert_eq!(pt_resolved.pool.eligible_replica_count(), 1);
    let pt_raw = dir
        .cached_lookup("passthrough.apps.rvisor.local")
        .expect("passthrough raw cached");
    assert_eq!(pt_raw.cert_id, None);
    match pt_raw.target {
        ApiIngressTarget::SingleJob(sj) => {
            assert_eq!(sj.tls_mode, ApiTlsMode::Passthrough);
            assert_eq!(sj.port, 443);
            assert_eq!(sj.endpoint, Some("127.0.0.1:19443".parse().unwrap()));
        }
        other => panic!("expected SingleJob, got {other:?}"),
    }

    // invalidate_all clears every cached entry.
    assert!(dir.cache_len() > 0);
    dir.invalidate_all();
    assert_eq!(dir.cache_len(), 0);
}

// ===========================================================================
// Test 2: Live ReplicaPool Reconciliation Preserving Active InFlightLease
// ===========================================================================

#[test]
fn api_ingress_directory_reconciles_live_replica_pool_preserving_in_flight_leases() {
    let phase = Arc::new(AtomicUsize::new(1));
    let phase_bg = Arc::clone(&phase);

    let server = MockApiServer::start(Arc::new(move |req| {
        assert_eq!(req.path, "/v1/ingress/lookup");
        let p = phase_bg.load(Ordering::Acquire);
        let body = match p {
            1 => {
                r#"{
                "routable": true,
                "hostname": "pool.example.com",
                "directory_epoch": "0123456789abcdef",
                "directory_version": 10,
                "tenant_id": 100,
                "domain_kind": "custom",
                "exposure_mode": "dedicated_url",
                "cert_id": 9,
                "cert_tenant_id": 100,
                "ownership_state": "verified",
                "target": {
                    "kind": "replica_pool",
                    "service_id": "svc-a",
                    "tenant_id": 100,
                    "network_id": 200,
                    "balancing_policy": { "kind": "least_loaded_reported" },
                    "scale_from_zero": false,
                    "drain_timeout_ms": 5000,
                    "replicas": [
                        { "job_id": "job-000g00000000000a", "endpoint": "127.0.0.1:18010", "state": "healthy", "reported_load_score": 100 },
                        { "job_id": "job-000g00000000000b", "endpoint": "127.0.0.1:18011", "state": "healthy", "reported_load_score": 500 }
                    ]
                }
            }"#
            }
            2 => {
                r#"{
                "routable": true,
                "hostname": "pool.example.com",
                "directory_epoch": "0123456789abcdef",
                "directory_version": 11,
                "tenant_id": 100,
                "domain_kind": "custom",
                "exposure_mode": "dedicated_url",
                "cert_id": 9,
                "cert_tenant_id": 100,
                "ownership_state": "verified",
                "target": {
                    "kind": "replica_pool",
                    "service_id": "svc-a",
                    "tenant_id": 100,
                    "network_id": 200,
                    "balancing_policy": { "kind": "least_loaded_reported" },
                    "scale_from_zero": false,
                    "drain_timeout_ms": 5000,
                    "replicas": [
                        { "job_id": "job-000g00000000000a", "endpoint": "127.0.0.1:18010", "state": "draining", "reported_load_score": 9000 },
                        { "job_id": "job-000g00000000000c", "endpoint": "127.0.0.1:18012", "state": "healthy", "reported_load_score": 250 },
                        { "job_id": "job-000g00000000000d", "endpoint": "127.0.0.1:18013", "state": "unhealthy", "reported_load_score": 10 }
                    ]
                }
            }"#
            }
            _ => {
                r#"{
                "routable": true,
                "hostname": "pool.example.com",
                "directory_epoch": "0123456789abcdef",
                "directory_version": 12,
                "tenant_id": 100,
                "domain_kind": "custom",
                "exposure_mode": "dedicated_url",
                "cert_id": 9,
                "cert_tenant_id": 100,
                "ownership_state": "verified",
                "target": {
                    "kind": "replica_pool",
                    "service_id": "svc-a",
                    "tenant_id": 100,
                    "network_id": 200,
                    "balancing_policy": { "kind": "bounded_consistent_hash", "key": "header", "load_bound": 125 },
                    "scale_from_zero": true,
                    "drain_timeout_ms": 5000,
                    "replicas": [
                        { "job_id": "job-000g00000000000c", "endpoint": "127.0.0.1:18012", "state": "healthy", "reported_load_score": 1200 },
                        { "job_id": "job-000g00000000000e", "endpoint": "127.0.0.1:18014", "state": "healthy", "reported_load_score": 50 }
                    ]
                }
            }"#
            }
        };
        MockHttpResponse::json(200, "OK", body)
    }));

    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
        server.addr(),
    )));

    // Phase 1: 1:10 (load 100) and 1:11 (load 500) healthy.
    let res1 = dir
        .resolve_hostname("pool.example.com")
        .expect("phase 1 resolve");
    assert!(res1.is_custom_domain);
    assert_eq!(res1.exposure, ExposureMode::DedicatedUrl);
    assert_eq!(res1.pool.eligible_replica_count(), 2);

    // Acquire an active InFlightLease on the lowest-loaded replica (1:10).
    let ctx = RequestContext::from_client_addr("198.51.100.7:44321".parse().unwrap());
    let lease_r10 = res1
        .pool
        .acquire_replica(&ctx)
        .expect("acquire least loaded replica");
    assert_eq!(lease_r10.replica_id(), JobId::new(1, 10));
    assert_eq!(lease_r10.current_in_flight(), 1);

    // Phase 2: 1:10 -> draining (load 9000), 1:11 -> removed, 1:12 -> added healthy (250),
    //          1:13 -> added unhealthy (10).
    phase.store(2, Ordering::Release);
    dir.invalidate_hostname("pool.example.com");
    let res2 = dir
        .resolve_hostname("pool.example.com")
        .expect("phase 2 resolve");
    assert!(
        Arc::ptr_eq(&res1.pool, &res2.pool),
        "cache refresh must reconcile the exact same live Arc<ServicePool> in place"
    );
    assert_eq!(dir.directory_version(), 11);

    // Verify 1:10 is Draining while preserving its active InFlightLease counter == 1!
    let snap = res2.pool.replica_snapshot();
    assert_eq!(snap.len(), 3, "1:10 draining, 1:12 healthy, 1:13 unhealthy");
    let r10_entry = snap
        .iter()
        .find(|(id, _, _)| *id == JobId::new(1, 10))
        .expect("1:10 still present while draining");
    assert_eq!(r10_entry.1, 1, "active InFlightLease counter preserved!");
    assert!(matches!(r10_entry.2, ReplicaState::Draining { .. }));
    assert!(
        !snap.iter().any(|(id, _, _)| *id == JobId::new(1, 11)),
        "disappeared replica 1:11 must be removed"
    );
    assert_eq!(
        res2.pool
            .replica_reported_load(JobId::new(1, 10))
            .map(|(s, _)| s),
        Some(9000)
    );
    assert_eq!(
        res2.pool
            .replica_reported_load(JobId::new(1, 12))
            .map(|(s, _)| s),
        Some(250)
    );
    assert_eq!(
        res2.pool.eligible_replica_count(),
        1,
        "only 1:12 is eligible (1:10 draining, 1:13 unhealthy)"
    );

    // New traffic MUST route exclusively to 1:12 (never draining 1:10 or unhealthy 1:13).
    for _ in 0..8 {
        let l = res2.pool.acquire_replica(&ctx).expect("acquire 1:12");
        assert_eq!(l.replica_id(), JobId::new(1, 12));
    }

    // Dropping the old lease on draining 1:10 cleanly decrements its preserved counter to 0.
    assert_eq!(lease_r10.current_in_flight(), 1);
    drop(lease_r10);
    let snap_after_drop = res2.pool.replica_snapshot();
    let r10_after = snap_after_drop
        .iter()
        .find(|(id, _, _)| *id == JobId::new(1, 10))
        .unwrap();
    assert_eq!(r10_after.1, 0);

    // Phase 3: policy changes to BoundedConsistentHash(Header, 125), scale_from_zero=true,
    //          1:10 & 1:13 removed, 1:14 added healthy.
    phase.store(3, Ordering::Release);
    dir.invalidate_hostname("pool.example.com");
    let res3 = dir
        .resolve_hostname("pool.example.com")
        .expect("phase 3 resolve");
    assert!(Arc::ptr_eq(&res1.pool, &res3.pool));
    assert_eq!(dir.directory_version(), 12);
    assert!(res3.pool.scale_from_zero());
    assert_eq!(
        res3.pool.policy(),
        BalancingPolicy::BoundedConsistentHash {
            key_source: HashKeySource::Header("x-routing-key".into()),
            load_bound_pct: 125,
        }
    );
    assert_eq!(res3.pool.eligible_replica_count(), 2);
    assert_eq!(
        res3.pool
            .replica_reported_load(JobId::new(1, 12))
            .map(|(s, _)| s),
        Some(1200)
    );
    assert_eq!(
        res3.pool
            .replica_reported_load(JobId::new(1, 14))
            .map(|(s, _)| s),
        Some(50)
    );
}

// ===========================================================================
// Test 3: End-to-End ScaleFromZeroCoordinator + ApiIngressDirectory + ApiReplicaWakeup
//         (non-blocking POST wake + GET /v1/internal/ingress/version long-poll)
// ===========================================================================

#[test]
fn end_to_end_scale_from_zero_holds_client_hello_wakes_via_api_and_replays() {
    let backend = MockProxyV2Backend::start("API_WOKEN_OK");
    let backend_addr = backend.addr;

    let woken = Arc::new(AtomicBool::new(false));
    let hub = Arc::new(MockVersionHub::new(20));
    let wakeup_calls = Arc::new(AtomicUsize::new(0));
    let wakeup_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let lookup_calls = Arc::new(AtomicUsize::new(0));

    let woken_bg = Arc::clone(&woken);
    let hub_bg = Arc::clone(&hub);
    let wake_calls_bg = Arc::clone(&wakeup_calls);
    let wake_bodies_bg = Arc::clone(&wakeup_bodies);
    let lookup_calls_bg = Arc::clone(&lookup_calls);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                lookup_calls_bg.fetch_add(1, Ordering::AcqRel);
                let host = req.query_param("host").unwrap_or_default();
                let ver = hub_bg.version();
                if host == "cold.apps.rvisor.local" {
                    let ep = woken_bg.load(Ordering::Acquire).then_some(backend_addr);
                    MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json("cold.apps.rvisor.local", "svc-cold", ver, ep),
                    )
                } else {
                    MockHttpResponse::json(
                        404,
                        "Not Found",
                        support::error_json("not_found", DEFAULT_DIRECTORY_EPOCH, ver),
                    )
                }
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                assert_eq!(
                    req.header("authorization"),
                    Some("Bearer internal-wake-tok")
                );
                let body_str = String::from_utf8_lossy(&req.body);
                assert!(body_str.contains("svc-cold"));
                assert!(
                    body_str.contains("\"wait\":false"),
                    "wakeup body must set wait=false: {body_str}"
                );
                assert!(
                    body_str.contains("\"queued\":"),
                    "wakeup body must carry queued count: {body_str}"
                );
                assert!(
                    body_str.contains("\"timeout_ms\":"),
                    "wakeup body must carry timeout_ms: {body_str}"
                );
                wake_bodies_bg.lock().unwrap().push(body_str.into_owned());
                wake_calls_bg.fetch_add(1, Ordering::AcqRel);
                let ver = hub_bg.version();
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            ("GET", "/v1/internal/ingress/version") => {
                assert_eq!(
                    req.header("authorization"),
                    Some("Bearer internal-wake-tok")
                );
                let after: u64 = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let timeout_ms: u64 = req
                    .query_param("timeout_ms")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(5_000);
                let ver = hub_bg.wait_after(after, Duration::from_millis(timeout_ms));
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _hub_guard = ShutdownHubOnDrop(Arc::clone(&hub));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("internal-wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(10),
            max_held_connections_per_service: 16,
            max_held_connections_global: 64,
            max_held_bytes_global: 1024 * 1024,
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    let mut proxy = ProxyTierServer::start(
        ProxyTierConfig::default(),
        Arc::clone(&dir) as Arc<dyn IngressDirectory>,
        Arc::clone(&coord),
    )
    .expect("start proxy tier server");
    let proxy_addr = proxy.local_addr();

    // 4 concurrent TLS ClientHellos arrive at cold service -> held -> non-blocking POST wake
    // -> watcher parks on GET /v1/internal/ingress/version -> replica becomes ready and version
    // rises -> watcher refreshes pool -> all 4 replay seamlessly.
    let handles: Vec<_> = (0..4)
        .map(|_| {
            thread::spawn(move || send_sni_and_read_reply(proxy_addr, "cold.apps.rvisor.local"))
        })
        .collect();

    wait_for(
        Duration::from_secs(5),
        "all 4 cold clients held and version long-poll parked",
        || {
            coord.hold_stats().global_held_conns == 4
                && wakeup_calls.load(Ordering::Acquire) >= 1
                && hub.active.load(Ordering::Acquire) == 1
        },
    );

    woken.store(true, Ordering::Release);
    hub.set_version(21);

    for h in handles {
        let reply = h.join().unwrap();
        assert_eq!(reply, b"API_WOKEN_OK");
    }

    assert_eq!(backend.hits(), 4);
    let calls = wakeup_calls.load(Ordering::Acquire);
    assert!(
        (1..=3).contains(&calls),
        "4 concurrent cold clients must trigger doubling wakeup POSTs (1..=3), got {calls}"
    );
    {
        let bodies = wakeup_bodies.lock().unwrap();
        assert_eq!(bodies.len(), calls);
        assert!(
            bodies.iter().any(|b| b.contains("\"queued\":1")),
            "initial wakeup POST must report queued=1, got {bodies:?}"
        );
        assert!(
            bodies.iter().all(|b| b.contains("\"wait\":false")),
            "every wakeup POST must pass wait=false, got {bodies:?}"
        );
    }
    assert_eq!(
        dir.directory_version(),
        21,
        "directory must have refreshed to post-wakeup directory_version 21"
    );
    assert!(
        lookup_calls.load(Ordering::Acquire) >= 2,
        "directory must have been invalidated & refreshed after version bump"
    );
    assert_eq!(coord.hold_stats(), HoldStats::default());
    let auths = backend.authorities.lock().unwrap();
    assert_eq!(auths.len(), 4);
    assert!(
        auths
            .iter()
            .all(|a| a.as_deref() == Some("cold.apps.rvisor.local"))
    );
    drop(auths);

    let _ = proxy.begin_node_drain(Duration::from_secs(1));
}

// ===========================================================================
// Test 4: End-to-End AcmeHttp01Server Backed Live by ApiIngressDirectory
// ===========================================================================

#[test]
fn acme_http01_server_backed_live_by_api_ingress_directory() {
    let api_hits = Arc::new(AtomicUsize::new(0));
    let api_hits_bg = Arc::clone(&api_hits);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        assert_eq!(req.method, "GET");
        api_hits_bg.fetch_add(1, Ordering::AcqRel);
        if req.path == "/v1/ingress/acme/app.custom.example/tok_live_98765" {
            MockHttpResponse::json(
                200,
                "OK",
                r#"{
                    "hostname": "app.custom.example",
                    "token": "tok_live_98765",
                    "key_authorization": "tok_live_98765.thumbprint_abc123",
                    "directory_epoch": "0123456789abcdef",
                    "directory_version": 77
                }"#,
            )
        } else {
            MockHttpResponse::api_error(404, "Not Found", "not_found", DEFAULT_DIRECTORY_EPOCH, 77)
        }
    }));

    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        ApiClientConfig::new(api_server.addr()),
    )));

    let mut acme_srv = AcmeHttp01Server::start_with_lookup(
        "127.0.0.1:0".parse().unwrap(),
        Arc::clone(&dir) as Arc<dyn AcmeChallengeLookup>,
    )
    .expect("start acme http-01 server");
    let acme_addr = acme_srv.local_addr();

    let send_acme = |host_header: &str, path: &str| -> String {
        let mut s = TcpStream::connect(acme_addr).expect("connect acme server");
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let req =
            format!("GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n\r\n");
        s.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    };

    // Valid challenge with uppercase Host + explicit :80 port -> normalized & served 200 OK.
    let ok = send_acme(
        "APP.CUSTOM.EXAMPLE:80",
        "/.well-known/acme-challenge/tok_live_98765",
    );
    assert!(ok.starts_with("HTTP/1.1 200 OK\r\n"), "got: {ok}");
    assert!(
        ok.ends_with("\r\n\r\ntok_live_98765.thumbprint_abc123"),
        "got: {ok}"
    );
    assert_eq!(dir.directory_version(), 77);
    assert_eq!(api_hits.load(Ordering::Acquire), 1);

    // Unknown token -> 404 Not Found.
    let miss = send_acme(
        "app.custom.example",
        "/.well-known/acme-challenge/unknown_token",
    );
    assert!(
        miss.starts_with("HTTP/1.1 404 Not Found\r\n"),
        "got: {miss}"
    );
    assert_eq!(api_hits.load(Ordering::Acquire), 2);

    // Path traversal token MUST be rejected locally without hitting the API server.
    let evil = send_acme(
        "app.custom.example",
        "/.well-known/acme-challenge/../secret",
    );
    assert!(
        evil.starts_with("HTTP/1.1 404 Not Found\r\n"),
        "got: {evil}"
    );
    assert_eq!(
        api_hits.load(Ordering::Acquire),
        2,
        "invalid traversal token must never reach API"
    );

    // Direct API method verification as well.
    assert_eq!(
        dir.lookup_acme_http01("app.custom.example", "tok_live_98765")
            .unwrap(),
        Some("tok_live_98765.thumbprint_abc123".to_owned())
    );
    assert_eq!(
        dir.lookup_acme_http01("app.custom.example", "missing")
            .unwrap(),
        None
    );

    acme_srv.shutdown();
}

// ===========================================================================
// Test 5: AsyncRemoteSignerPool + HttpRemoteSignBackend + HttpCertFetchClient
// ===========================================================================

/// Deterministic gated backend used to verify bounded queue-full backpressure cleanly.
struct GatedSignBackend {
    state: Mutex<(usize, bool)>,
    cv: Condvar,
}

impl GatedSignBackend {
    fn new() -> Self {
        Self {
            state: Mutex::new((0, false)),
            cv: Condvar::new(),
        }
    }

    fn wait_until_entered(&self, min_entered: usize) {
        let mut st = self.state.lock().unwrap();
        while st.0 < min_entered {
            st = self.cv.wait(st).unwrap();
        }
    }

    fn release(&self) {
        let mut st = self.state.lock().unwrap();
        st.1 = true;
        self.cv.notify_all();
    }
}

impl RemoteSignBackend for GatedSignBackend {
    fn sign(&self, request: &SignRequest) -> Result<Vec<u8>, SignPoolError> {
        let mut st = self.state.lock().unwrap();
        st.0 += 1;
        self.cv.notify_all();
        while !st.1 {
            st = self.cv.wait(st).unwrap();
        }
        Ok(vec![0xab; request.payload.len() / 2])
    }
}

#[test]
fn async_remote_signer_pool_parallel_throughput_prefix_validation_backpressure_rate_limit_and_cert_fetch()
 {
    const SIMULATED_RTT: Duration = Duration::from_millis(40);
    const SIGNER_SECRET: &str = "signer-secret-token-99";
    const PRIV_KEY_SECRET: &[u8] = b"PKCS8_DER_SUPER_SECRET_PRIVATE_KEY_MATERIAL_DO_NOT_LOG";

    let active_signs = Arc::new(AtomicUsize::new(0));
    let max_concurrent_signs = Arc::new(AtomicUsize::new(0));
    let total_sign_calls = Arc::new(AtomicUsize::new(0));

    let active_bg = Arc::clone(&active_signs);
    let max_conc_bg = Arc::clone(&max_concurrent_signs);
    let total_bg = Arc::clone(&total_sign_calls);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        if req.header("authorization") != Some(&format!("Bearer {SIGNER_SECRET}")) {
            return MockHttpResponse::json(401, "Unauthorized", r#"{"error":"unauthorized"}"#);
        }

        match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/v1/internal/ingress/sign") => {
                let now_active = active_bg.fetch_add(1, Ordering::AcqRel) + 1;
                max_conc_bg.fetch_max(now_active, Ordering::AcqRel);
                total_bg.fetch_add(1, Ordering::AcqRel);

                // Verify server receives a strictly valid RFC 8446 payload.
                let body_str = String::from_utf8_lossy(&req.body);
                assert!(
                    body_str.contains("ecdsa_p256_sha256") || body_str.contains("ed25519"),
                    "unexpected sign body: {body_str}"
                );
                let payload_b64 = extract_json_string_field(&body_str, "payload_b64")
                    .expect("payload_b64 present");
                let raw_payload = base64_decode(&payload_b64).expect("valid payload_b64");
                assert!(raw_payload.len() == 130 || raw_payload.len() == 146);
                assert_eq!(&raw_payload[..64], &[0x20u8; 64]);
                assert_eq!(&raw_payload[64..98], b"TLS 1.3, server CertificateVerify\0");

                // Simulate remote signer RTT.
                thread::sleep(SIMULATED_RTT);
                active_bg.fetch_sub(1, Ordering::AcqRel);

                // Deterministic synthetic signature tagged with last transcript hash byte.
                let mut sig = vec![0x30, 0x44];
                sig.extend_from_slice(&raw_payload[98..]);
                let sig_b64 = base64_encode(&sig);
                MockHttpResponse::json(200, "OK", format!(r#"{{"signature_b64":"{sig_b64}"}}"#))
            }
            ("POST", "/v1/internal/ingress/certs/fetch") => {
                let priv_b64 = base64_encode(PRIV_KEY_SECRET);
                MockHttpResponse::json(
                    200,
                    "OK",
                    format!(
                        r#"{{"cert_chain_pem":"-----BEGIN CERTIFICATE-----\nMIIBTEST\n-----END CERTIFICATE-----\n","private_key_b64":"{priv_b64}"}}"#
                    ),
                )
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));

    // 5a. 4-worker AsyncRemoteSignerPool over HttpRemoteSignBackend:
    //     Submit 8 requests from a SINGLE reactor thread without blocking and prove
    //     parallel throughput strictly exceeds serial 1/RTT (and max concurrent RPCs >= 2).
    let client_cfg = ApiClientConfig::new(api_server.addr()).with_signer_token(SIGNER_SECRET);
    let http_backend: Arc<dyn RemoteSignBackend> =
        Arc::new(HttpRemoteSignBackend::new(client_cfg.clone()));
    let mut pool = AsyncRemoteSignerPool::start(
        AsyncRemoteSignerConfig {
            worker_threads: 4,
            max_queue_depth: 32,
            per_tenant_rate_per_sec: 0.0, // unlimited for throughput measurement
            per_tenant_burst: 32,
        },
        http_backend,
    )
    .expect("start remote signer pool");

    // First verify RFC 8446 prefix rejections BEFORE queuing (server never touched!).
    let bad_requests = vec![
        vec![0x00; 130],                       // wrong leading spaces
        b"arbitrary non-tls payload".to_vec(), // wrong length
        {
            let mut v = vec![0x20; 64];
            v.extend_from_slice(b"TLS 1.3, client CertificateVerify\0");
            v.extend_from_slice(&[0x55; 32]);
            v
        }, // client context instead of server
        {
            let mut v = build_tls13_server_cert_verify_payload(&[0x11; 32]).unwrap();
            v[97] = b'X';
            v
        }, // missing NUL separator
    ];
    for bad_payload in bad_requests {
        let err = pool
            .submit(SignRequest {
                hostname: "tls.example.com".into(),
                tenant_id: 100,
                cert_id: 1,
                scheme: RemoteSignScheme::EcdsaP256Sha256,
                payload: bad_payload,
            })
            .err()
            .expect("invalid RFC 8446 prefix must be rejected");
        assert!(matches!(
            err,
            SignPoolError::InvalidTls13ContextPrefix { .. }
        ));
    }
    assert_eq!(
        total_sign_calls.load(Ordering::Acquire),
        0,
        "rejected RFC 8446 payloads must never be sent over HTTP"
    );
    assert_eq!(pool.stats().rejected_prefix, 4);

    // Submit 8 valid TLS 1.3 requests (mix of SHA-256/SHA-384 and ECDSA/Ed25519) from ONE thread.
    let wall_start = Instant::now();
    let mut tickets = Vec::with_capacity(8);
    for i in 0..8u8 {
        let payload = if i % 2 == 0 {
            build_tls13_server_cert_verify_payload(&[i; 32]).unwrap()
        } else {
            build_tls13_server_cert_verify_payload(&[i; 48]).unwrap()
        };
        let scheme = if i % 2 == 0 {
            RemoteSignScheme::EcdsaP256Sha256
        } else {
            RemoteSignScheme::Ed25519
        };
        let ticket = pool
            .submit(SignRequest {
                hostname: "tls.example.com".into(),
                tenant_id: 100,
                cert_id: 1,
                scheme,
                payload,
            })
            .expect("non-blocking submit succeeds");
        tickets.push((i, ticket));
    }
    let submit_elapsed = wall_start.elapsed();
    assert!(
        submit_elapsed < SIMULATED_RTT,
        "single-thread submit of 8 requests must be non-blocking (elapsed={submit_elapsed:?}, rtt={SIMULATED_RTT:?})"
    );
    // Immediately after submit, at least the last ticket should still be pending (non-blocking try_recv).
    assert!(
        tickets.last().unwrap().1.try_recv().is_none(),
        "try_recv must return None immediately while RPC is still in flight"
    );

    // Collect all 8 completed signatures.
    for (i, ticket) in tickets {
        let sig = ticket
            .recv_timeout(Duration::from_secs(2))
            .expect("signature completed");
        let expected_hash_len = if i % 2 == 0 { 32 } else { 48 };
        assert_eq!(sig.len(), 2 + expected_hash_len);
        assert_eq!(sig[2], i);
    }
    let total_elapsed = wall_start.elapsed();
    let serial_floor = SIMULATED_RTT * 8; // 320ms if single-threaded sync
    assert!(
        total_elapsed < Duration::from_millis(240),
        "4-worker async pool must beat serial 1/RTT floor ({serial_floor:?}); actual={total_elapsed:?}"
    );
    let throughput_rps = 8.0 / total_elapsed.as_secs_f64();
    let serial_ceiling_rps = 1.0 / SIMULATED_RTT.as_secs_f64();
    assert!(
        throughput_rps > serial_ceiling_rps * 1.5,
        "parallel throughput ({throughput_rps:.1} req/s) must exceed 1.5x serial 1/RTT ({serial_ceiling_rps:.1} req/s)"
    );
    assert!(
        max_concurrent_signs.load(Ordering::Acquire) >= 2,
        "mock signer must observe concurrent in-flight signing RPCs (observed={})",
        max_concurrent_signs.load(Ordering::Acquire)
    );
    assert_eq!(pool.stats().completed, 8);
    pool.shutdown();

    // 5b. Queue-full backpressure + clean shutdown of queued tickets.
    let gated = Arc::new(GatedSignBackend::new());
    let mut bounded_pool = AsyncRemoteSignerPool::start(
        AsyncRemoteSignerConfig {
            worker_threads: 1,
            max_queue_depth: 2,
            per_tenant_rate_per_sec: 0.0,
            per_tenant_burst: 10,
        },
        Arc::clone(&gated) as Arc<dyn RemoteSignBackend>,
    )
    .expect("start bounded pool");

    let valid_payload = build_tls13_server_cert_verify_payload(&[0x42; 32]).unwrap();
    let mk_req = |tenant_id: u64| SignRequest {
        hostname: "q.example.com".into(),
        tenant_id,
        cert_id: 1,
        scheme: RemoteSignScheme::EcdsaP256Sha256,
        payload: valid_payload.clone(),
    };

    let t_worker = bounded_pool.submit(mk_req(1)).unwrap();
    gated.wait_until_entered(1); // Worker 0 is now blocked inside backend.sign().

    let t_q1 = bounded_pool.submit(mk_req(1)).unwrap();
    let t_q2 = bounded_pool.submit(mk_req(1)).unwrap();
    let overflow = bounded_pool.submit(mk_req(1));
    assert_eq!(
        overflow.err(),
        Some(SignPoolError::QueueFull { max_queue_depth: 2 })
    );
    assert_eq!(bounded_pool.stats().rejected_queue_full, 1);

    // Release gate -> all 3 accepted tickets finish cleanly.
    gated.release();
    assert!(t_worker.recv_timeout(Duration::from_secs(2)).is_ok());
    assert!(t_q1.recv_timeout(Duration::from_secs(2)).is_ok());
    assert!(t_q2.recv_timeout(Duration::from_secs(2)).is_ok());
    bounded_pool.shutdown();
    assert_eq!(
        bounded_pool.submit(mk_req(1)).err(),
        Some(SignPoolError::PoolShutdown)
    );

    // Shutdown with unstarted queued tickets resolves them immediately with PoolShutdown.
    let gated_shutdown = Arc::new(GatedSignBackend::new());
    let mut shutdown_pool = AsyncRemoteSignerPool::start(
        AsyncRemoteSignerConfig {
            worker_threads: 1,
            max_queue_depth: 2,
            per_tenant_rate_per_sec: 0.0,
            per_tenant_burst: 10,
        },
        Arc::clone(&gated_shutdown) as Arc<dyn RemoteSignBackend>,
    )
    .expect("start shutdown test pool");
    let t_running = shutdown_pool.submit(mk_req(1)).unwrap();
    gated_shutdown.wait_until_entered(1);
    let t_abandoned = shutdown_pool.submit(mk_req(1)).unwrap();
    // Release the running worker from a helper thread right after shutdown begins draining queue.
    let gs_rel = Arc::clone(&gated_shutdown);
    let rel_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(15));
        gs_rel.release();
    });
    shutdown_pool.shutdown();
    rel_thread.join().unwrap();
    assert!(t_running.recv_timeout(Duration::from_secs(1)).is_ok());
    assert_eq!(
        t_abandoned.recv_timeout(Duration::from_secs(1)),
        Err(SignPoolError::PoolShutdown)
    );

    // 5c. Per-tenant token-bucket rate limit (Hazard B:F4.3) with cross-tenant isolation & refill.
    let instant_backend: Arc<dyn RemoteSignBackend> =
        Arc::new(HttpRemoteSignBackend::new(client_cfg.clone()));
    let rl_pool = AsyncRemoteSignerPool::start(
        AsyncRemoteSignerConfig {
            worker_threads: 2,
            max_queue_depth: 16,
            per_tenant_rate_per_sec: 10.0,
            per_tenant_burst: 2,
        },
        instant_backend,
    )
    .expect("start rate-limited pool");

    let a1 = rl_pool.submit(mk_req(100)).expect("tenant 100 burst #1");
    let a2 = rl_pool.submit(mk_req(100)).expect("tenant 100 burst #2");
    assert_eq!(
        rl_pool.submit(mk_req(100)).err(),
        Some(SignPoolError::RateLimited { tenant_id: 100 }),
        "3rd immediate request for tenant 100 must be rate limited"
    );

    // Independent tenant 200 MUST NOT be starved by tenant 100!
    let b1 = rl_pool
        .submit(mk_req(200))
        .expect("tenant 200 has its own independent token bucket");
    assert!(a1.recv_timeout(Duration::from_secs(2)).is_ok());
    assert!(a2.recv_timeout(Duration::from_secs(2)).is_ok());
    assert!(b1.recv_timeout(Duration::from_secs(2)).is_ok());

    // After 120ms (>= 1/10s refill interval), tenant 100 refills 1 token and succeeds again.
    thread::sleep(Duration::from_millis(120));
    let a3 = rl_pool
        .submit(mk_req(100))
        .expect("tenant 100 bucket refilled");
    assert!(a3.recv_timeout(Duration::from_secs(2)).is_ok());
    assert_eq!(rl_pool.stats().rejected_rate_limited, 1);
    drop(rl_pool); // Exercises clean RAII Drop shutdown!

    // 5d. HttpCertFetchClient auth enforcement + Debug private key redaction.
    let unauth_cert_client = HttpCertFetchClient::new(ApiClientConfig::new(api_server.addr()));
    assert!(matches!(
        unauth_cert_client.fetch_cert("tls.example.com", 100, 1),
        Err(ApiClientError::ApiError { status: 401, .. })
    ));

    let cert_client = HttpCertFetchClient::new(client_cfg);
    let cert = cert_client
        .fetch_cert("TLS.EXAMPLE.COM.", 100, 1)
        .expect("authorized cert fetch succeeds");
    assert_eq!(cert.hostname, "tls.example.com");
    assert_eq!(cert.tenant_id, 100);
    assert_eq!(cert.cert_id, 1);
    assert!(cert.cert_chain_pem.contains("BEGIN CERTIFICATE"));
    assert_eq!(cert.private_key_bytes(), PRIV_KEY_SECRET);

    let dbg = format!("{cert:?}");
    assert!(
        dbg.contains("REDACTED"),
        "Debug output must show redaction: {dbg}"
    );
    assert!(
        !dbg.contains("PKCS8_DER_SUPER_SECRET"),
        "Debug output must NEVER leak private key bytes: {dbg}"
    );
    assert!(
        !dbg.contains(&base64_encode(PRIV_KEY_SECRET)),
        "Debug output must NEVER leak base64 private key: {dbg}"
    );
}

fn extract_json_string_field(json_str: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = json_str.find(&needle)? + needle.len();
    let end = json_str[start..].find('"')? + start;
    Some(json_str[start..end].to_owned())
}

// ===========================================================================
// Test 6: Internal Network Alias Lookup (`GET /v1/internal/aliases`)
// ===========================================================================

#[test]
fn lookup_network_alias_resolves_job_id_and_handles_404_and_auth() {
    let mut table: HashMap<(u64, String), String> = HashMap::new();
    table.insert((100, "db-primary".into()), "job-000g00000000001a".into());
    table.insert((100, "api v2/blue".into()), "job-001g0000000008s9".into());
    let table = Arc::new(table);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/v1/internal/aliases");
        if req.header("authorization") != Some("Bearer alias-secret") {
            return MockHttpResponse::json(401, "Unauthorized", r#"{"error":"unauthorized"}"#);
        }
        let net_id: u64 = req
            .query_param("network_id")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let alias = req.query_param("alias").unwrap_or_default();
        if let Some(job_id) = table.get(&(net_id, alias)) {
            MockHttpResponse::json(200, "OK", format!(r#"{{"job_id":"{job_id}"}}"#))
        } else {
            MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#)
        }
    }));

    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        ApiClientConfig::new(api_server.addr()).with_bearer_token("alias-secret"),
    ));

    assert_eq!(
        dir.lookup_network_alias(100, "db-primary").unwrap(),
        Some(JobId::new(1, 42))
    );
    assert_eq!(
        dir.lookup_network_alias(100, "api v2/blue").unwrap(),
        Some(JobId::new(3, 9001))
    );
    assert_eq!(dir.lookup_network_alias(100, "missing").unwrap(), None);
    assert_eq!(dir.lookup_network_alias(999, "db-primary").unwrap(), None);
    assert!(matches!(
        dir.lookup_network_alias(100, "   "),
        Err(ApiClientError::InvalidInput(_))
    ));

    // Missing bearer token fails with 401.
    let unauth_dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        ApiClientConfig::new(api_server.addr()),
    ));
    assert!(matches!(
        unauth_dir.lookup_network_alias(100, "db-primary"),
        Err(ApiClientError::ApiError { status: 401, .. })
    ));
}

#[test]
fn wakeup_service_serializes_queued_wait_false_and_clamps_timeout_ms() {
    let seen_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_bg = Arc::clone(&seen_bodies);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/v1/internal/ingress/wakeup");
        seen_bg
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(&req.body).into_owned());
        MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, 5)
    }));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        api_cfg.clone(),
    )));
    let wakeup = ApiReplicaWakeup::new(api_cfg, dir);

    // demand.wait <= MAX_WAKE_DEMAND_TTL -> timeout_ms uses demand.wait verbatim.
    let v1 = wakeup
        .wakeup_service(
            "svc-demand",
            WakeDemand {
                queued: 8,
                wait: Duration::from_millis(750),
            },
        )
        .expect("wakeup with shorter demand wait");
    assert_eq!(v1, 5);

    let v2 = wakeup
        .wakeup_service(
            "svc-demand",
            WakeDemand {
                queued: 16,
                wait: Duration::from_millis(5_000),
            },
        )
        .expect("wakeup with longer demand wait");
    assert_eq!(v2, 5);

    // demand.wait > MAX_WAKE_DEMAND_TTL -> clamped to 60s.
    let v3 = wakeup
        .wakeup_service(
            "svc-demand",
            WakeDemand {
                queued: 32,
                wait: Duration::from_secs(120),
            },
        )
        .expect("wakeup clamped to MAX_WAKE_DEMAND_TTL");
    assert_eq!(v3, 5);

    let bodies = seen_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3);
    assert!(
        bodies[0].contains("\"queued\":8")
            && bodies[0].contains("\"in_flight\":0")
            && bodies[0].contains("\"timeout_ms\":750")
            && bodies[0].contains("\"wait\":false"),
        "expected queued=8, in_flight=0, timeout_ms=750, wait=false; got {}",
        bodies[0]
    );
    assert!(
        bodies[1].contains("\"queued\":16")
            && bodies[1].contains("\"in_flight\":0")
            && bodies[1].contains("\"timeout_ms\":5000")
            && bodies[1].contains("\"wait\":false"),
        "expected queued=16, in_flight=0, timeout_ms=5000, wait=false; got {}",
        bodies[1]
    );
    let expected_cap = format!("\"timeout_ms\":{}", MAX_WAKE_DEMAND_TTL.as_millis());
    assert!(
        bodies[2].contains("\"queued\":32")
            && bodies[2].contains("\"in_flight\":0")
            && bodies[2].contains(&expected_cap)
            && bodies[2].contains("\"wait\":false"),
        "expected queued=32, in_flight=0, {expected_cap}, wait=false; got {}",
        bodies[2]
    );
}

// ===========================================================================
// Test 7: Non-Blocking Wakeup Protocol Edge Cases & Response Validation
// ===========================================================================

#[test]
fn wakeup_service_rejects_200_missing_version_and_non_integer_version() {
    let phase = Arc::new(AtomicUsize::new(0));
    let phase_bg = Arc::clone(&phase);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/v1/internal/ingress/wakeup");
        match phase_bg.fetch_add(1, Ordering::AcqRel) {
            0 => MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, 5),
            1 => MockHttpResponse::json(202, "Accepted", r#"{}"#),
            2 => MockHttpResponse::json(
                202,
                "Accepted",
                r#"{"directory_epoch":"0123456789abcdef","directory_version":"5"}"#,
            ),
            3 => MockHttpResponse::json(
                202,
                "Accepted",
                r#"{"directory_epoch":"0123456789abcdef","directory_version":-1}"#,
            ),
            _ => MockHttpResponse::json(
                202,
                "Accepted",
                r#"{"directory_epoch":"0123456789abcdef","directory_version":5.5}"#,
            ),
        }
    }));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        api_cfg.clone(),
    )));
    let wakeup = ApiReplicaWakeup::new(api_cfg, dir);
    let demand = WakeDemand {
        queued: 1,
        wait: Duration::from_secs(5),
    };

    for case in [
        "200 OK",
        "202 without directory_version",
        "202 with string directory_version",
        "202 with negative directory_version",
        "202 with float directory_version",
    ] {
        let err = wakeup
            .wakeup_service("svc-parse", demand)
            .expect_err(&format!("{case} must be rejected"));
        assert!(
            matches!(err, ApiClientError::InvalidResponse(_)),
            "{case}: expected InvalidResponse, got {err:?}"
        );
    }
}

#[test]
fn scale_from_zero_wakeup_202_higher_version_reconciles_without_long_poll() {
    let backend = MockProxyV2Backend::start("RACE_OK");
    let backend_addr = backend.addr;

    let ready = Arc::new(AtomicBool::new(false));
    let hub = Arc::new(MockVersionHub::new(10));

    let ready_bg = Arc::clone(&ready);
    let hub_bg = Arc::clone(&hub);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let ver = hub_bg.version();
                let ep = ready_bg.load(Ordering::Acquire).then_some(backend_addr);
                MockHttpResponse::json(
                    200,
                    "OK",
                    replica_pool_lookup_json("race.apps.rvisor.local", "svc-race", ver, ep),
                )
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                // Replica became ready between the edge's last lookup (v10) and this POST (v11).
                ready_bg.store(true, Ordering::Release);
                hub_bg.set_version(11);
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, 11)
            }
            ("GET", "/v1/internal/ingress/version") => {
                // Never answer during the test (unblocks only when hub shuts down on Drop).
                let _ = hub_bg.wait_after(u64::MAX, Duration::from_secs(30));
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, 11)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _hub_guard = ShutdownHubOnDrop(Arc::clone(&hub));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(10),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    let mut proxy = ProxyTierServer::start(
        ProxyTierConfig::default(),
        Arc::clone(&dir) as Arc<dyn IngressDirectory>,
        Arc::clone(&coord),
    )
    .expect("start proxy");
    let proxy_addr = proxy.local_addr();

    let reply = send_sni_and_read_reply(proxy_addr, "race.apps.rvisor.local");
    assert_eq!(reply, b"RACE_OK");
    assert_eq!(backend.hits(), 1);
    assert_eq!(dir.directory_version(), 11);
    assert_eq!(
        hub.calls.load(Ordering::Acquire),
        0,
        "immediate refresh from higher 202 version must serve without long-poll"
    );
    assert_eq!(wakeup.watcher().watched_count(), 0);
    assert_eq!(coord.hold_stats(), HoldStats::default());

    let _ = proxy.begin_node_drain(Duration::from_secs(1));
}

#[test]
fn scale_from_zero_too_many_waiters_fallback_refreshes_and_serves() {
    let backend = MockProxyV2Backend::start("FALLBACK_OK");
    let backend_addr = backend.addr;

    let ready = Arc::new(AtomicBool::new(false));
    let version_calls = Arc::new(AtomicUsize::new(0));

    let ready_bg = Arc::clone(&ready);
    let version_calls_bg = Arc::clone(&version_calls);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let is_ready = ready_bg.load(Ordering::Acquire);
                let ver = if is_ready { 31 } else { 30 };
                let ep = is_ready.then_some(backend_addr);
                MockHttpResponse::json(
                    200,
                    "OK",
                    replica_pool_lookup_json("tmw.apps.rvisor.local", "svc-tmw", ver, ep),
                )
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, 30)
            }
            ("GET", "/v1/internal/ingress/version") => {
                version_calls_bg.fetch_add(1, Ordering::AcqRel);
                // Make replica ready once the edge hits the waiter cap so the fallback refresh finds it.
                ready_bg.store(true, Ordering::Release);
                MockHttpResponse::api_error(
                    503,
                    "Service Unavailable",
                    "too_many_waiters",
                    DEFAULT_DIRECTORY_EPOCH,
                    30,
                )
                .with_header("Retry-After", "1")
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(10),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    let mut proxy = ProxyTierServer::start(
        ProxyTierConfig::default(),
        Arc::clone(&dir) as Arc<dyn IngressDirectory>,
        Arc::clone(&coord),
    )
    .expect("start proxy");
    let proxy_addr = proxy.local_addr();

    let reply = send_sni_and_read_reply(proxy_addr, "tmw.apps.rvisor.local");
    assert_eq!(reply, b"FALLBACK_OK");
    assert_eq!(backend.hits(), 1);
    assert!(
        version_calls.load(Ordering::Acquire) >= 1,
        "expected at least one too_many_waiters response before fallback refresh"
    );
    assert_eq!(dir.directory_version(), 31);
    assert_eq!(coord.hold_stats(), HoldStats::default());

    let _ = proxy.begin_node_drain(Duration::from_secs(1));
}

#[test]
fn scale_from_zero_wake_post_failure_fails_held_requests_immediately() {
    let version_calls = Arc::new(AtomicUsize::new(0));
    let version_calls_bg = Arc::clone(&version_calls);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => MockHttpResponse::json(
                200,
                "OK",
                replica_pool_lookup_json("fail.apps.rvisor.local", "svc-fail", 50, None),
            ),
            ("POST", "/v1/internal/ingress/wakeup") => MockHttpResponse::api_error(
                503,
                "Service Unavailable",
                "wakeup_rejected",
                DEFAULT_DIRECTORY_EPOCH,
                50,
            ),
            ("GET", "/v1/internal/ingress/version") => {
                version_calls_bg.fetch_add(1, Ordering::AcqRel);
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, 50)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(15),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    let mut proxy = ProxyTierServer::start(
        ProxyTierConfig::default(),
        Arc::clone(&dir) as Arc<dyn IngressDirectory>,
        Arc::clone(&coord),
    )
    .expect("start proxy");
    let proxy_addr = proxy.local_addr();

    // Direct coordinator call verifies the exact WakeupFailed error returned promptly.
    let resolved = dir
        .resolve_hostname("fail.apps.rvisor.local")
        .expect("resolve failing service");
    let ctx = RequestContext::from_client_addr("198.51.100.1:40000".parse().unwrap());
    let started_direct = Instant::now();
    let direct_err = coord
        .acquire_or_hold(&resolved.pool, 64, &ctx)
        .err()
        .expect("wake post failure must return WakeupFailed");
    assert!(
        started_direct.elapsed() < Duration::from_secs(3),
        "direct hold must fail immediately on wake error, elapsed={:?}",
        started_direct.elapsed()
    );
    match direct_err {
        ScaleFromZeroError::WakeupFailed(msg) => {
            assert!(
                msg.contains("wakeup_rejected"),
                "expected wake error code in message, got {msg}"
            );
        }
        other => panic!("expected WakeupFailed, got {other:?}"),
    }

    // End-to-end through ProxyTierServer also fails immediately with TLS alert.
    let started = Instant::now();
    let reply = send_sni_and_read_reply(proxy_addr, "fail.apps.rvisor.local");
    let elapsed = started.elapsed();

    assert_eq!(reply, TLS_ALERT_FATAL_INTERNAL_ERROR);
    assert!(
        elapsed < Duration::from_secs(3),
        "held request must fail immediately on wake error, not at 15s hold deadline (elapsed={elapsed:?})"
    );
    assert_eq!(coord.hold_stats(), HoldStats::default());
    assert_eq!(version_calls.load(Ordering::Acquire), 0);
    assert_eq!(wakeup.watcher().watched_count(), 0);

    let _ = proxy.begin_node_drain(Duration::from_secs(1));
}

#[test]
fn scale_from_zero_two_cold_services_share_single_version_long_poll() {
    let backend_a = MockProxyV2Backend::start("ALPHA_OK");
    let backend_b = MockProxyV2Backend::start("BETA_OK");
    let addr_a = backend_a.addr;
    let addr_b = backend_b.addr;

    let ready_a = Arc::new(AtomicBool::new(false));
    let ready_b = Arc::new(AtomicBool::new(false));
    let hub = Arc::new(MockVersionHub::new(10));
    let wake_count = Arc::new(AtomicUsize::new(0));

    let ready_a_bg = Arc::clone(&ready_a);
    let ready_b_bg = Arc::clone(&ready_b);
    let hub_bg = Arc::clone(&hub);
    let wake_count_bg = Arc::clone(&wake_count);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let host = req.query_param("host").unwrap_or_default();
                let ver = hub_bg.version();
                match host.as_str() {
                    "alpha.apps.rvisor.local" => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json(
                            "alpha.apps.rvisor.local",
                            "svc-alpha",
                            ver,
                            ready_a_bg.load(Ordering::Acquire).then_some(addr_a),
                        ),
                    ),
                    "beta.apps.rvisor.local" => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json(
                            "beta.apps.rvisor.local",
                            "svc-beta",
                            ver,
                            ready_b_bg.load(Ordering::Acquire).then_some(addr_b),
                        ),
                    ),
                    _ => MockHttpResponse::json(
                        404,
                        "Not Found",
                        support::error_json("not_found", DEFAULT_DIRECTORY_EPOCH, ver),
                    ),
                }
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                wake_count_bg.fetch_add(1, Ordering::AcqRel);
                let ver = hub_bg.version();
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            ("GET", "/v1/internal/ingress/version") => {
                let after: u64 = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let timeout_ms: u64 = req
                    .query_param("timeout_ms")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(5_000);
                let ver = hub_bg.wait_after(after, Duration::from_millis(timeout_ms));
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _hub_guard = ShutdownHubOnDrop(Arc::clone(&hub));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let watcher = Arc::new(DirectoryVersionWatcher::new(
        api_cfg.clone(),
        Arc::clone(&dir),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::with_watcher(
        api_cfg,
        Arc::clone(&dir),
        Arc::clone(&watcher),
    ));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(10),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    let mut proxy = ProxyTierServer::start(
        ProxyTierConfig::default(),
        Arc::clone(&dir) as Arc<dyn IngressDirectory>,
        Arc::clone(&coord),
    )
    .expect("start proxy");
    let proxy_addr = proxy.local_addr();

    let h_a = thread::spawn(move || send_sni_and_read_reply(proxy_addr, "alpha.apps.rvisor.local"));
    let h_b = thread::spawn(move || send_sni_and_read_reply(proxy_addr, "beta.apps.rvisor.local"));

    wait_for(
        Duration::from_secs(5),
        "both cold services held and single version poll active",
        || {
            coord.hold_stats().global_held_conns == 2
                && wake_count.load(Ordering::Acquire) == 2
                && watcher.watched_count() == 2
                && hub.active.load(Ordering::Acquire) == 1
        },
    );

    // Wake alpha first while beta stays cold.
    ready_a.store(true, Ordering::Release);
    hub.set_version(11);
    assert_eq!(h_a.join().unwrap(), b"ALPHA_OK");

    // Wait for watcher to park on the next version poll for beta alone.
    wait_for(
        Duration::from_secs(5),
        "alpha unwatched and version poll active for beta",
        || {
            !watcher.is_watching("svc-alpha")
                && watcher.is_watching("svc-beta")
                && hub.calls.load(Ordering::Acquire) >= 2
                && hub.active.load(Ordering::Acquire) == 1
        },
    );

    // Now wake beta.
    ready_b.store(true, Ordering::Release);
    hub.set_version(12);
    assert_eq!(h_b.join().unwrap(), b"BETA_OK");

    assert_eq!(
        hub.max_concurrent.load(Ordering::Acquire),
        1,
        "edge must never issue more than one concurrent version request"
    );
    assert_eq!(backend_a.hits(), 1);
    assert_eq!(backend_b.hits(), 1);
    assert_eq!(coord.hold_stats(), HoldStats::default());

    let _ = proxy.begin_node_drain(Duration::from_secs(1));
}

#[test]
fn scale_from_zero_hold_deadline_times_out_and_unwatches_service() {
    let hub = Arc::new(MockVersionHub::new(40));
    let hub_bg = Arc::clone(&hub);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let ver = hub_bg.version();
                MockHttpResponse::json(
                    200,
                    "OK",
                    replica_pool_lookup_json("timeout.apps.rvisor.local", "svc-timeout", ver, None),
                )
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                let ver = hub_bg.version();
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            ("GET", "/v1/internal/ingress/version") => {
                let after: u64 = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let timeout_ms: u64 = req
                    .query_param("timeout_ms")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(5_000);
                let ver = hub_bg.wait_after(after, Duration::from_millis(timeout_ms));
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _hub_guard = ShutdownHubOnDrop(Arc::clone(&hub));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_millis(150),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    let mut proxy = ProxyTierServer::start(
        ProxyTierConfig::default(),
        Arc::clone(&dir) as Arc<dyn IngressDirectory>,
        Arc::clone(&coord),
    )
    .expect("start proxy");
    let proxy_addr = proxy.local_addr();

    let resolved = dir
        .resolve_hostname("timeout.apps.rvisor.local")
        .expect("resolve timeout service");
    let ctx = RequestContext::from_client_addr("198.51.100.2:40000".parse().unwrap());
    let err = coord
        .acquire_or_hold(&resolved.pool, 64, &ctx)
        .err()
        .expect("hold must time out with ColdStartTimeout");
    assert_eq!(err, ScaleFromZeroError::ColdStartTimeout);

    let reply = send_sni_and_read_reply(proxy_addr, "timeout.apps.rvisor.local");
    assert_eq!(reply, TLS_ALERT_FATAL_INTERNAL_ERROR);
    assert_eq!(coord.hold_stats(), HoldStats::default());

    wait_for(
        Duration::from_secs(2),
        "timed-out service to be removed from watcher",
        || !wakeup.watcher().is_watching("svc-timeout") && wakeup.watcher().watched_count() == 0,
    );

    let _ = proxy.begin_node_drain(Duration::from_secs(1));
}

#[test]
fn idle_edge_stops_sending_version_requests_after_served_and_timed_out_holds() {
    let backend = MockProxyV2Backend::start("SERVED_OK");
    let backend_addr = backend.addr;

    let served_ready = Arc::new(AtomicBool::new(false));
    let hub = Arc::new(MockVersionHub::new(60));

    let served_ready_bg = Arc::clone(&served_ready);
    let hub_bg = Arc::clone(&hub);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let host = req.query_param("host").unwrap_or_default();
                let ver = hub_bg.version();
                match host.as_str() {
                    "served.apps.rvisor.local" => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json(
                            "served.apps.rvisor.local",
                            "svc-served",
                            ver,
                            served_ready_bg
                                .load(Ordering::Acquire)
                                .then_some(backend_addr),
                        ),
                    ),
                    "idle-to.apps.rvisor.local" => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json(
                            "idle-to.apps.rvisor.local",
                            "svc-idle-to",
                            ver,
                            None,
                        ),
                    ),
                    _ => MockHttpResponse::json(
                        404,
                        "Not Found",
                        support::error_json("not_found", DEFAULT_DIRECTORY_EPOCH, ver),
                    ),
                }
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                let ver = hub_bg.version();
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            ("GET", "/v1/internal/ingress/version") => {
                let after: u64 = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let timeout_ms: u64 = req
                    .query_param("timeout_ms")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(5_000);
                let ver = hub_bg.wait_after(after, Duration::from_millis(timeout_ms));
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _hub_guard = ShutdownHubOnDrop(Arc::clone(&hub));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(5),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    let mut proxy = ProxyTierServer::start(
        ProxyTierConfig::default(),
        Arc::clone(&dir) as Arc<dyn IngressDirectory>,
        Arc::clone(&coord),
    )
    .expect("start proxy");
    let proxy_addr = proxy.local_addr();

    // Before any cold hold, no version requests are sent.
    assert_eq!(hub.calls.load(Ordering::Acquire), 0);

    // 1. Served hold: wake -> version bump -> served -> watcher becomes idle.
    let h = thread::spawn(move || send_sni_and_read_reply(proxy_addr, "served.apps.rvisor.local"));
    wait_for(
        Duration::from_secs(5),
        "served hold active and version poll parked",
        || coord.hold_stats().global_held_conns == 1 && hub.active.load(Ordering::Acquire) == 1,
    );
    served_ready.store(true, Ordering::Release);
    hub.set_version(61);
    assert_eq!(h.join().unwrap(), b"SERVED_OK");

    // Once watched_count() == 0 AND active == 0, the watcher loop has finished its last HTTP
    // call and either already parked on its condvar or is about to re-check watched.is_empty()
    // before issuing any request. With no new watch() calls, it is impossible for another
    // /v1/internal/ingress/version request to fire, so observing zero increment over 150ms
    // cannot flake even on a slow scheduler.
    wait_for(
        Duration::from_secs(2),
        "watcher idle after served hold",
        || wakeup.watcher().watched_count() == 0 && hub.active.load(Ordering::Acquire) == 0,
    );
    let calls_after_served = hub.calls.load(Ordering::Acquire);
    assert!(calls_after_served >= 1);
    thread::sleep(Duration::from_millis(150));
    assert_eq!(
        hub.calls.load(Ordering::Acquire),
        calls_after_served,
        "idle edge must send no version requests after served hold"
    );

    // 2. Timed-out hold (direct short watch deadline): expires and watcher returns to idle.
    //    `watch` starts with `refreshed_at = None` so the watcher waits until the initial
    //    refresh records the per-service baseline version before polling.
    wakeup
        .watcher()
        .watch("svc-idle-to", Instant::now() + Duration::from_millis(120));
    wakeup.watcher().refresh_service("svc-idle-to");
    wait_for(
        Duration::from_secs(2),
        "version poll started for short watch",
        || hub.calls.load(Ordering::Acquire) > calls_after_served,
    );
    wait_for(
        Duration::from_secs(2),
        "watcher idle after timed-out watch",
        || wakeup.watcher().watched_count() == 0 && hub.active.load(Ordering::Acquire) == 0,
    );
    let calls_after_timeout = hub.calls.load(Ordering::Acquire);
    thread::sleep(Duration::from_millis(150));
    assert_eq!(
        hub.calls.load(Ordering::Acquire),
        calls_after_timeout,
        "idle edge must send no version requests after timed-out hold"
    );

    let _ = proxy.begin_node_drain(Duration::from_secs(1));
}

#[test]
fn api_ingress_directory_reconciles_and_clears_pool_hold_settings() {
    let phase = Arc::new(AtomicUsize::new(1));
    let phase_bg = Arc::clone(&phase);

    let server = MockApiServer::start(Arc::new(move |_req| {
        let (ver, extra) = match phase_bg.load(Ordering::Acquire) {
            1 => (1, r#""hold_timeout_ms": 2500, "max_held": 12,"#),
            2 => (2, r#""hold_timeout_ms": 9000, "max_held": 3,"#),
            _ => (3, ""),
        };
        let body = format!(
            r#"{{
                "routable": true,
                "hostname": "hold-reconcile.example.com",
                "directory_epoch": "{DEFAULT_DIRECTORY_EPOCH}",
                "directory_version": {ver},
                "tenant_id": 100,
                "domain_kind": "custom",
                "exposure_mode": "dedicated_url",
                "cert_id": 9,
                "cert_tenant_id": 100,
                "ownership_state": "verified",
                "target": {{
                    "kind": "replica_pool",
                    "service_id": "svc-hold-reconcile",
                    "tenant_id": 100,
                    "network_id": 200,
                    "balancing_policy": "least_in_flight",
                    "scale_from_zero": true,
                    "drain_timeout_ms": 5000,
                    {extra}
                    "replicas": []
                }}
            }}"#
        );
        MockHttpResponse::json(200, "OK", body)
    }));

    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
        server.addr(),
    )));

    // Phase 1: new pool gets initial hold settings.
    let res1 = dir
        .resolve_hostname("hold-reconcile.example.com")
        .expect("phase 1 resolve");
    assert_eq!(res1.pool.hold_timeout(), Some(Duration::from_millis(2500)));
    assert_eq!(res1.pool.max_held(), Some(12));

    // Phase 2: existing pool updates hold settings in place.
    phase.store(2, Ordering::Release);
    dir.invalidate_hostname("hold-reconcile.example.com");
    let res2 = dir
        .resolve_hostname("hold-reconcile.example.com")
        .expect("phase 2 resolve");
    assert!(Arc::ptr_eq(&res1.pool, &res2.pool));
    assert_eq!(res2.pool.hold_timeout(), Some(Duration::from_millis(9000)));
    assert_eq!(res2.pool.max_held(), Some(3));

    // Phase 3: omitted fields clear both hold settings back to None.
    phase.store(3, Ordering::Release);
    dir.invalidate_hostname("hold-reconcile.example.com");
    let res3 = dir
        .resolve_hostname("hold-reconcile.example.com")
        .expect("phase 3 resolve");
    assert!(Arc::ptr_eq(&res1.pool, &res3.pool));
    assert_eq!(res3.pool.hold_timeout(), None);
    assert_eq!(res3.pool.max_held(), None);
}

#[test]
fn api_replica_wakeup_clamps_wait_to_max_wake_demand_ttl() {
    assert_eq!(MAX_WAKE_DEMAND_TTL, Duration::from_secs(60));

    let seen_bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_bg = Arc::clone(&seen_bodies);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/v1/internal/ingress/wakeup");
        seen_bg
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(&req.body).into_owned());
        MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, 6)
    }));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        api_cfg.clone(),
    )));
    let wakeup = ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir));

    let ver = wakeup
        .wakeup_service(
            "svc-clamp-wait",
            WakeDemand {
                queued: 4,
                wait: Duration::from_secs(3600),
            },
        )
        .expect("one-hour demand wait must clamp cleanly");
    assert_eq!(ver, 6);
    assert_eq!(dir.directory_version(), 6);

    let bodies = seen_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    assert!(
        bodies[0].contains("\"queued\":4")
            && bodies[0].contains("\"timeout_ms\":60000")
            && bodies[0].contains("\"wait\":false"),
        "expected queued=4, timeout_ms=60000, wait=false; got {}",
        bodies[0]
    );
}

#[test]
fn api_ingress_directory_invalid_hold_settings_does_not_poison_pool_or_cache() {
    let phase = Arc::new(AtomicUsize::new(1));
    let phase_bg = Arc::clone(&phase);

    let server = MockApiServer::start(Arc::new(move |req| {
        let host = req
            .query_param("host")
            .unwrap_or_else(|| "good-hold.example.com".to_owned());
        let (ver, extra) = if host == "bad-hold.example.com" {
            (2, r#""hold_timeout_ms": 0, "max_held": 12,"#)
        } else {
            match phase_bg.load(Ordering::Acquire) {
                1 => (1, r#""hold_timeout_ms": 2500, "max_held": 12,"#),
                2 => (3, r#""hold_timeout_ms": 2500, "max_held": 0,"#),
                _ => (4, r#""hold_timeout_ms": 4000, "max_held": 2048,"#),
            }
        };
        let body = format!(
            r#"{{
                "routable": true,
                "hostname": "{host}",
                "directory_epoch": "{DEFAULT_DIRECTORY_EPOCH}",
                "directory_version": {ver},
                "tenant_id": 100,
                "domain_kind": "custom",
                "exposure_mode": "dedicated_url",
                "cert_id": 9,
                "cert_tenant_id": 100,
                "ownership_state": "verified",
                "target": {{
                    "kind": "replica_pool",
                    "service_id": "svc-hold-iso",
                    "tenant_id": 100,
                    "network_id": 200,
                    "balancing_policy": "least_in_flight",
                    "scale_from_zero": true,
                    "drain_timeout_ms": 5000,
                    {extra}
                    "replicas": []
                }}
            }}"#
        );
        MockHttpResponse::json(200, "OK", body)
    }));

    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
        server.addr(),
    )));

    // Phase 1: valid lookup reconciles pool and populates positive cache.
    let res1 = dir
        .resolve_hostname("good-hold.example.com")
        .expect("phase 1 resolve");
    assert_eq!(res1.pool.hold_timeout(), Some(Duration::from_millis(2500)));
    assert_eq!(res1.pool.max_held(), Some(12));
    assert_eq!(dir.cache_len(), 1);

    // Invalid lookup on another host targeting the same service fails only that lookup,
    // does not write to the negative cache, and leaves the existing pool and cache intact.
    assert_eq!(
        dir.resolve_hostname("bad-hold.example.com").err(),
        Some(IngressResolveError::Unavailable)
    );
    assert_eq!(dir.cache_len(), 1);
    assert!(
        dir.resolve_hostname_cached("bad-hold.example.com")
            .is_none()
    );
    assert!(matches!(
        dir.resolve_hostname_cached("good-hold.example.com"),
        Some(Ok(_))
    ));
    assert_eq!(res1.pool.hold_timeout(), Some(Duration::from_millis(2500)));
    assert_eq!(res1.pool.max_held(), Some(12));

    // Phase 2: invalid refresh for the same host also leaves the pool untouched and uncached.
    phase.store(2, Ordering::Release);
    dir.invalidate_hostname("good-hold.example.com");
    assert_eq!(
        dir.resolve_hostname("good-hold.example.com").err(),
        Some(IngressResolveError::Unavailable)
    );
    assert_eq!(dir.cache_len(), 0);
    assert_eq!(res1.pool.hold_timeout(), Some(Duration::from_millis(2500)));
    assert_eq!(res1.pool.max_held(), Some(12));

    // Phase 3: recovery with a value above max_held_per_service_cap succeeds (accepted, clamped later).
    phase.store(3, Ordering::Release);
    let res3 = dir
        .resolve_hostname("good-hold.example.com")
        .expect("phase 3 recovery");
    assert!(Arc::ptr_eq(&res1.pool, &res3.pool));
    assert_eq!(res3.pool.hold_timeout(), Some(Duration::from_millis(4000)));
    assert_eq!(res3.pool.max_held(), Some(2048));
    assert!(2048 > ScaleFromZeroConfig::default().max_held_per_service_cap);
}

/// Deterministic gate for `GET /v1/internal/ingress/version` polls.
///
/// Each incoming poll records its `after` query value, signals the test thread, and blocks
/// until the test explicitly supplies the answer for that poll index (or shuts the gate down).
struct GatedVersionPolls {
    state: Mutex<GatedVersionPollsState>,
    cv: Condvar,
}

struct GatedVersionPollsState {
    arrived_after: Vec<u64>,
    answers: HashMap<usize, u64>,
    shutdown: bool,
}

impl GatedVersionPolls {
    fn new() -> Self {
        Self {
            state: Mutex::new(GatedVersionPollsState {
                arrived_after: Vec::new(),
                answers: HashMap::new(),
                shutdown: false,
            }),
            cv: Condvar::new(),
        }
    }

    fn handle_poll(&self, after: u64) -> u64 {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let idx = st.arrived_after.len();
        st.arrived_after.push(after);
        self.cv.notify_all();
        while !st.shutdown && !st.answers.contains_key(&idx) {
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.answers.get(&idx).copied().unwrap_or(after)
    }

    fn wait_for_poll(&self, idx: usize, timeout: Duration) -> u64 {
        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock().unwrap();
        while st.arrived_after.len() <= idx {
            let rem = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or_else(|| {
                    panic!(
                        "timed out waiting for version poll #{idx}; arrived={:?}",
                        st.arrived_after
                    )
                });
            let (next, _) = self.cv.wait_timeout(st, rem).unwrap();
            st = next;
        }
        st.arrived_after[idx]
    }

    fn answer_poll(&self, idx: usize, version: u64) {
        let mut st = self.state.lock().unwrap();
        st.answers.insert(idx, version);
        self.cv.notify_all();
    }

    fn arrived_after(&self) -> Vec<u64> {
        self.state.lock().unwrap().arrived_after.clone()
    }

    fn shutdown(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.shutdown = true;
        self.cv.notify_all();
    }
}

struct ShutdownGatedPollsOnDrop(Arc<GatedVersionPolls>);

impl Drop for ShutdownGatedPollsOnDrop {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

#[test]
fn watcher_per_service_refreshed_at_survives_unrelated_lookup_version_bump() {
    // Regression test for the lost-update race where an unrelated lookup raises the
    // process-wide `directory_version` while a watched cold service is still at an older
    // version. Every transition is ordered by an explicit synchronous call or Condvar gate
    // rather than wall-clock timing:
    //
    // - Gate 0: synchronous `resolve_hostname("alpha...")` populates `svc-alpha` at version 1.
    // - Gate 1: synchronous `ensure_replica("svc-alpha", ...)` posts the wake (202, v1),
    //   registers the watch, and runs the inline refresh (recording `refreshed_at = Some(1)`).
    //   `polls.wait_for_poll(0, ...)` then blocks until poll #0 arrives at the mock and parks
    //   inside `GatedVersionPolls::handle_poll`.
    // - Gate 2: because poll #0 cannot return until `polls.answer_poll(0, ...)` is called,
    //   making `svc-alpha` ready at version 2 and synchronously resolving `"beta..."` through
    //   the same `ApiIngressDirectory` is guaranteed to raise `dir.directory_version()` to 2
    //   BEFORE poll #0 finishes.
    // - Gate 3: `polls.answer_poll(0, 1)` releases poll #0 as a timeout (`{"directory_version":1}`),
    //   and `polls.wait_for_poll(1, ...)` blocks until the watcher loops and parks poll #1.
    //   Because Gate 2 already completed, poll #1 is guaranteed to observe `dir.directory_version() == 2`
    //   yet must still send `after=1` from `svc-alpha`'s per-service `refreshed_at`.
    // - Gate 4: `polls.answer_poll(1, 2)` releases poll #1 with version 2, and `refresh_events`
    //   blocks on a Condvar until the refresh callback fires for `svc-alpha` with its ready
    //   replica visible in the pool.
    let backend_a_addr: SocketAddr = "127.0.0.1:41001".parse().unwrap();

    let mock_version = Arc::new(AtomicU64::new(1));
    let a_ready = Arc::new(AtomicBool::new(false));
    let polls = Arc::new(GatedVersionPolls::new());

    let mock_version_bg = Arc::clone(&mock_version);
    let a_ready_bg = Arc::clone(&a_ready);
    let polls_bg = Arc::clone(&polls);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let host = req.query_param("host").unwrap_or_default();
                let ver = mock_version_bg.load(Ordering::Acquire);
                match host.as_str() {
                    "alpha.apps.rvisor.local" => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json(
                            "alpha.apps.rvisor.local",
                            "svc-alpha",
                            ver,
                            a_ready_bg.load(Ordering::Acquire).then_some(backend_a_addr),
                        ),
                    ),
                    "beta.apps.rvisor.local" => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json("beta.apps.rvisor.local", "svc-beta", ver, None),
                    ),
                    _ => MockHttpResponse::json(
                        404,
                        "Not Found",
                        support::error_json("not_found", DEFAULT_DIRECTORY_EPOCH, ver),
                    ),
                }
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                let ver = mock_version_bg.load(Ordering::Acquire);
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            ("GET", "/v1/internal/ingress/version") => {
                let after: u64 = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let answer = polls_bg.handle_poll(after);
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, answer)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    // Declared after `api_server` and before `wakeup` so drop order is:
    // 1. `wakeup` stops and joins the watcher thread;
    // 2. `_polls_guard` unblocks any parked mock handler;
    // 3. `api_server` joins its threads.
    let _polls_guard = ShutdownGatedPollsOnDrop(Arc::clone(&polls));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir));

    let refresh_events = Arc::new((Mutex::new(Vec::<(String, usize)>::new()), Condvar::new()));
    let refresh_events_cb = Arc::clone(&refresh_events);
    let dir_cb = Arc::clone(&dir);
    wakeup.watcher().set_on_refresh(Arc::new(move |svc_id| {
        let ready_count = dir_cb
            .get_service_pool(svc_id)
            .map_or(0, |pool| pool.eligible_replica_count());
        let (lock, cv) = &*refresh_events_cb;
        lock.lock().unwrap().push((svc_id.to_owned(), ready_count));
        cv.notify_all();
    }));

    // Gate 0: Service A is cold at version 1.
    let resolved_a = dir
        .resolve_hostname("alpha.apps.rvisor.local")
        .expect("initial cold lookup for alpha");
    assert_eq!(dir.directory_version(), 1);
    assert_eq!(resolved_a.pool.eligible_replica_count(), 0);

    // Gate 1: Post wake (202, version 1), inline refresh records `refreshed_at = Some(1)`,
    // and wait until the watcher's first version long-poll parks at the mock.
    wakeup
        .ensure_replica(
            "svc-alpha",
            WakeDemand {
                queued: 1,
                wait: Duration::from_secs(10),
            },
        )
        .expect("wake for svc-alpha must succeed");
    let first_after = polls.wait_for_poll(0, Duration::from_secs(5));
    assert_eq!(first_after, 1, "first version poll must use after=1");

    // Gate 2: While poll #0 is still parked, make A's replica ready and bump mock version to 2
    // without answering poll #0, then resolve unrelated hostname B so the process observes v2.
    a_ready.store(true, Ordering::Release);
    mock_version.store(2, Ordering::Release);
    let _ = dir
        .resolve_hostname("beta.apps.rvisor.local")
        .expect("unrelated lookup for beta at version 2");
    assert_eq!(
        dir.directory_version(),
        2,
        "unrelated lookup B must raise process-wide observed directory_version to 2"
    );
    assert_eq!(
        resolved_a.pool.eligible_replica_count(),
        0,
        "svc-alpha pool must still be empty before watcher refreshes it"
    );

    // Gate 3: Let parked poll #0 answer as a timeout (version 1) and wait for poll #1 to park.
    polls.answer_poll(0, 1);
    let second_after = polls.wait_for_poll(1, Duration::from_secs(5));
    assert_eq!(
        second_after, 1,
        "next version poll must still use svc-alpha's per-service refreshed_at (1), not process-wide 2"
    );

    // Gate 4: Answer poll #1 with version 2 and wait on the callback gate for svc-alpha's refresh.
    polls.answer_poll(1, 2);
    let (lock, cv) = &*refresh_events;
    let cb_deadline = Instant::now() + Duration::from_secs(5);
    let mut events = lock.lock().unwrap();
    while !events
        .iter()
        .any(|(svc, ready)| svc == "svc-alpha" && *ready > 0)
    {
        let rem = cb_deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_else(|| {
                panic!(
                    "timed out waiting for refresh callback for svc-alpha with ready replica; events={events:?}"
                )
            });
        let (next, _) = cv.wait_timeout(events, rem).unwrap();
        events = next;
    }
    drop(events);

    assert_eq!(resolved_a.pool.eligible_replica_count(), 1);
    assert_eq!(
        resolved_a.pool.eligible_replicas(),
        vec![(JobId::new(1, 10), backend_a_addr)]
    );
    assert!(!wakeup.watcher().is_watching("svc-alpha"));
    assert_eq!(wakeup.watcher().watched_count(), 0);
}

#[test]
fn scale_from_zero_stale_cache_already_ready_replica_reconciles_inline_without_version_poll() {
    let backend = MockProxyV2Backend::start("STALE_CACHE_OK");
    let backend_addr = backend.addr;

    let mock_version = Arc::new(AtomicU64::new(10));
    let ready = Arc::new(AtomicBool::new(false));
    let stale_lookups = Arc::new(AtomicUsize::new(0));
    let version_calls = Arc::new(AtomicUsize::new(0));

    let mock_version_bg = Arc::clone(&mock_version);
    let ready_bg = Arc::clone(&ready);
    let stale_lookups_bg = Arc::clone(&stale_lookups);
    let version_calls_bg = Arc::clone(&version_calls);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let host = req.query_param("host").unwrap_or_default();
                let ver = mock_version_bg.load(Ordering::Acquire);
                match host.as_str() {
                    "stale.apps.rvisor.local" => {
                        stale_lookups_bg.fetch_add(1, Ordering::AcqRel);
                        MockHttpResponse::json(
                            200,
                            "OK",
                            replica_pool_lookup_json(
                                "stale.apps.rvisor.local",
                                "svc-stale",
                                ver,
                                ready_bg.load(Ordering::Acquire).then_some(backend_addr),
                            ),
                        )
                    }
                    "other.apps.rvisor.local" => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json("other.apps.rvisor.local", "svc-other", ver, None),
                    ),
                    _ => MockHttpResponse::json(
                        404,
                        "Not Found",
                        support::error_json("not_found", DEFAULT_DIRECTORY_EPOCH, ver),
                    ),
                }
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                let ver = mock_version_bg.load(Ordering::Acquire);
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            ("GET", "/v1/internal/ingress/version") => {
                version_calls_bg.fetch_add(1, Ordering::AcqRel);
                let ver = mock_version_bg.load(Ordering::Acquire);
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(10),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    // Seed the edge's cache with an old cold lookup for `svc-stale` at version 10.
    let stale_res = dir
        .resolve_hostname("stale.apps.rvisor.local")
        .expect("initial cold lookup for stale service");
    assert_eq!(dir.directory_version(), 10);
    assert_eq!(stale_res.pool.eligible_replica_count(), 0);

    // `svc-stale`'s replica is already listed by the API at version 11, and an unrelated
    // lookup advances the process-wide `directory_version` to 11 while `svc-stale`'s cached
    // copy stays stale (0 replicas).
    ready.store(true, Ordering::Release);
    mock_version.store(11, Ordering::Release);
    let _ = dir
        .resolve_hostname("other.apps.rvisor.local")
        .expect("unrelated lookup advances process-wide directory_version to 11");
    assert_eq!(dir.directory_version(), 11);
    assert_eq!(stale_res.pool.eligible_replica_count(), 0);

    let mut proxy = ProxyTierServer::start(
        ProxyTierConfig::default(),
        Arc::clone(&dir) as Arc<dyn IngressDirectory>,
        Arc::clone(&coord),
    )
    .expect("start proxy");
    let proxy_addr = proxy.local_addr();

    // Wake posts 202 (version 11 == process-wide version); the unconditional inline refresh
    // must still find the already-ready replica, leave `svc-stale` unwatched, and issue zero
    // version long-poll requests.
    let reply = send_sni_and_read_reply(proxy_addr, "stale.apps.rvisor.local");
    assert_eq!(reply, b"STALE_CACHE_OK");
    assert_eq!(backend.hits(), 1);
    assert_eq!(stale_lookups.load(Ordering::Acquire), 2);
    assert!(!wakeup.watcher().is_watching("svc-stale"));
    assert_eq!(wakeup.watcher().watched_count(), 0);
    assert_eq!(
        version_calls.load(Ordering::Acquire),
        0,
        "inline refresh for an already-ready replica must not issue any version request"
    );
    assert_eq!(coord.hold_stats(), HoldStats::default());

    let _ = proxy.begin_node_drain(Duration::from_secs(1));
}

/// Reusable one-shot rendezvous gate for ordering mock HTTP responses deterministically
/// without wall-clock sleeps.
struct OneShotGate {
    state: Mutex<(bool, bool, bool)>, // (arrived, released, shutdown)
    cv: Condvar,
}

impl OneShotGate {
    fn new() -> Self {
        Self {
            state: Mutex::new((false, false, false)),
            cv: Condvar::new(),
        }
    }

    /// Called by the gated thread: mark arrived and block until `release()` or `shutdown()`.
    fn arrive_and_wait(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.0 = true;
        self.cv.notify_all();
        while !st.1 && !st.2 {
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Mark arrived without blocking (for signal-only gates).
    fn signal_arrived(&self) {
        let mut st = self.state.lock().unwrap();
        st.0 = true;
        self.cv.notify_all();
    }

    /// Wait until the gated thread has called `arrive_and_wait()` or `signal_arrived()`.
    fn wait_arrived(&self, timeout: Duration, what: &str) {
        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock().unwrap();
        while !st.0 {
            let rem = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or_else(|| panic!("timed out waiting for gate: {what}"));
            let (next, _) = self.cv.wait_timeout(st, rem).unwrap();
            st = next;
        }
    }

    fn release(&self) {
        let mut st = self.state.lock().unwrap();
        st.1 = true;
        self.cv.notify_all();
    }

    fn shutdown(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.2 = true;
        self.cv.notify_all();
    }
}

struct ShutdownGateOnDrop(Arc<OneShotGate>);

impl Drop for ShutdownGateOnDrop {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

fn replica_pool_lookup_json_with_settings(
    hostname: &str,
    service_id: &str,
    version: u64,
    backend_addr: Option<SocketAddr>,
    policy: &str,
    hold_timeout_ms: u64,
    max_held: u32,
) -> String {
    let replicas = match backend_addr {
        Some(addr) => format!(
            r#"{{ "job_id": "job-000g00000000000a", "endpoint": "{addr}", "state": "healthy", "reported_load_score": 10 }}"#
        ),
        None => String::new(),
    };
    format!(
        r#"{{
            "routable": true,
            "hostname": "{hostname}",
            "directory_epoch": "{DEFAULT_DIRECTORY_EPOCH}",
            "directory_version": {version},
            "tenant_id": 100,
            "domain_kind": "platform_wildcard",
            "exposure_mode": "shared_proxy",
            "cert_id": 1,
            "cert_tenant_id": 100,
            "ownership_state": "platform_wildcard",
            "target": {{
                "kind": "replica_pool",
                "service_id": "{service_id}",
                "tenant_id": 100,
                "network_id": 7,
                "balancing_policy": "{policy}",
                "scale_from_zero": true,
                "drain_timeout_ms": 5000,
                "hold_timeout_ms": {hold_timeout_ms},
                "max_held": {max_held},
                "replicas": [{replicas}]
            }}
        }}"#
    )
}

#[test]
fn stale_lookup_does_not_downgrade_pool_or_cache() {
    // Regression test for Finding 3: a stale v10 lookup arriving after v11 has already been
    // applied must not downgrade the live pool, policy/hold settings, or cache entry, and must
    // not leave a released hold facing an empty pool. Also covers a v10 lookup arriving through
    // a different hostname of the same service.
    //
    // Gate order:
    // - Gate 0: synchronous initial lookup seeds `svc-stale-down` cold at v10.
    // - Gate 1 (`stale_gate.wait_arrived`): lookup #1 (v10, 0 replicas) is parked in flight at
    //   the mock so lookup #2 (v11, ready replica) is guaranteed to overlap it and finish first.
    // - Gate 2 (`refresh_applied_gate.wait_arrived`): lookup #2 has reconciled v11 and removed
    //   `svc-stale-down` from `watched`, and `on_refresh` is paused right before notifying the
    //   coordinator so lookup #1 can land first.
    // - Gate 3 (`stale_gate.release` + thread 1 join): lookup #1 completes its
    //   `apply_lookup_to_cache(v10)` while the hold is still waiting on notification.
    // - Gate 4 (`notify_coord_gate.release`): `on_refresh` notifies the coordinator; the held
    //   request wakes and must see the ready v11 replica in the pool.
    let backend_addr: SocketAddr = "127.0.0.1:41101".parse().unwrap();
    let stale_gate = Arc::new(OneShotGate::new());
    let alt_stale_gate = Arc::new(OneShotGate::new());
    let stale_404_gate = Arc::new(OneShotGate::new());
    let refresh_applied_gate = Arc::new(OneShotGate::new());
    let notify_coord_gate = Arc::new(OneShotGate::new());
    let same_lookup_seq = Arc::new(AtomicUsize::new(0));

    let stale_gate_bg = Arc::clone(&stale_gate);
    let alt_stale_gate_bg = Arc::clone(&alt_stale_gate);
    let stale_404_gate_bg = Arc::clone(&stale_404_gate);
    let same_lookup_seq_bg = Arc::clone(&same_lookup_seq);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let host = req.query_param("host").unwrap_or_default();
                match host.as_str() {
                    "same.apps.rvisor.local" => {
                        let n = same_lookup_seq_bg.fetch_add(1, Ordering::AcqRel);
                        match n {
                            0 => MockHttpResponse::json(
                                200,
                                "OK",
                                replica_pool_lookup_json_with_settings(
                                    "same.apps.rvisor.local",
                                    "svc-stale-down",
                                    10,
                                    None,
                                    "round_robin",
                                    1_000,
                                    2,
                                ),
                            ),
                            1 => {
                                // Park lookup #1 until v11 has been applied by lookup #3.
                                stale_gate_bg.arrive_and_wait();
                                MockHttpResponse::json(
                                    200,
                                    "OK",
                                    replica_pool_lookup_json_with_settings(
                                        "same.apps.rvisor.local",
                                        "svc-stale-down",
                                        10,
                                        None,
                                        "round_robin",
                                        1_000,
                                        2,
                                    ),
                                )
                            }
                            2 => {
                                // Park stale 404 (v10) until v11 has been applied so it is a
                                // genuine in-flight old answer rather than a post-restart answer.
                                stale_404_gate_bg.arrive_and_wait();
                                MockHttpResponse::json(
                                    404,
                                    "Not Found",
                                    r#"{"error":"not_found","directory_epoch":"0123456789abcdef","directory_version":10}"#,
                                )
                            }
                            _ => MockHttpResponse::json(
                                200,
                                "OK",
                                replica_pool_lookup_json_with_settings(
                                    "same.apps.rvisor.local",
                                    "svc-stale-down",
                                    11,
                                    Some(backend_addr),
                                    "least_in_flight",
                                    5_000,
                                    8,
                                ),
                            ),
                        }
                    }
                    "alt.apps.rvisor.local" => {
                        alt_stale_gate_bg.arrive_and_wait();
                        MockHttpResponse::json(
                            200,
                            "OK",
                            replica_pool_lookup_json_with_settings(
                                "alt.apps.rvisor.local",
                                "svc-stale-down",
                                10,
                                None,
                                "round_robin",
                                1_000,
                                2,
                            ),
                        )
                    }
                    _ => MockHttpResponse::json(
                        404,
                        "Not Found",
                        r#"{"error":"not_found","directory_epoch":"0123456789abcdef","directory_version":11}"#,
                    ),
                }
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, 11)
            }
            ("GET", "/v1/internal/ingress/version") => {
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, 11)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _g1 = ShutdownGateOnDrop(Arc::clone(&stale_gate));
    let _g1b = ShutdownGateOnDrop(Arc::clone(&alt_stale_gate));
    let _g1c = ShutdownGateOnDrop(Arc::clone(&stale_404_gate));
    let _g2 = ShutdownGateOnDrop(Arc::clone(&refresh_applied_gate));
    let _g3 = ShutdownGateOnDrop(Arc::clone(&notify_coord_gate));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(2),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));

    let coord_cb = Arc::downgrade(&coord);
    let dir_cb = Arc::clone(&dir);
    let refresh_applied_cb = Arc::clone(&refresh_applied_gate);
    let notify_coord_cb = Arc::clone(&notify_coord_gate);
    wakeup.watcher().set_on_refresh(Arc::new(move |svc_id| {
        if dir_cb
            .get_service_pool(svc_id)
            .is_some_and(|p| p.eligible_replica_count() > 0)
        {
            refresh_applied_cb.signal_arrived();
            notify_coord_cb.arrive_and_wait();
            if let Some(c) = coord_cb.upgrade() {
                c.notify_replica_ready(svc_id);
            }
        }
    }));

    // Gate 0: seed `svc-stale-down` cold at v10.
    let initial = dir
        .resolve_hostname("same.apps.rvisor.local")
        .expect("initial v10 lookup");
    assert_eq!(initial.pool.eligible_replica_count(), 0);
    let pool = Arc::clone(&initial.pool);

    // Gate 1: start three in-flight v10 lookups BEFORE v11 is observed (same host 200, same host
    // 404, and alternate host 200) and park all three at the mock so none looks like a restart.
    dir.invalidate_hostname("same.apps.rvisor.local");
    let dir_t1 = Arc::clone(&dir);
    let t1 = thread::spawn(move || dir_t1.resolve_hostname("same.apps.rvisor.local"));
    stale_gate.wait_arrived(Duration::from_secs(5), "stale v10 lookup #1 in flight");

    let dir_t404 = Arc::clone(&dir);
    let t_stale_404 = thread::spawn(move || dir_t404.refresh_hostname("same.apps.rvisor.local"));
    stale_404_gate.wait_arrived(Duration::from_secs(5), "stale v10 404 lookup in flight");

    let dir_talt = Arc::clone(&dir);
    let t_alt = thread::spawn(move || dir_talt.resolve_hostname("alt.apps.rvisor.local"));
    alt_stale_gate.wait_arrived(Duration::from_secs(5), "stale v10 alt lookup in flight");

    // Gate 2: enter hold; `ensure_replica` runs lookup #3 (v11 with ready replica) and pauses
    // inside `on_refresh` right before notifying the coordinator.
    let coord_hold = Arc::clone(&coord);
    let pool_hold = Arc::clone(&pool);
    let hold_thread = thread::spawn(move || {
        coord_hold.acquire_or_hold(
            &pool_hold,
            64,
            &RequestContext::from_client_addr("127.0.0.1:40000".parse().unwrap()),
        )
    });
    refresh_applied_gate.wait_arrived(Duration::from_secs(5), "v11 lookup reconciled");
    assert_eq!(pool.eligible_replica_count(), 1);
    assert!(!wakeup.watcher().is_watching("svc-stale-down"));

    // Gate 3: release stale v10 lookup #1 and wait for it to finish applying.
    stale_gate.release();
    let stale_res = t1
        .join()
        .expect("join stale lookup thread")
        .expect("stale lookup still returns a ResolvedService");
    assert_eq!(
        stale_res.pool.eligible_replica_count(),
        1,
        "stale v10 lookup must return the live v11 pool with its ready replica"
    );
    assert_eq!(
        dir.directory_restarts_observed(),
        0,
        "an old in-flight answer started before v11 must not trigger a restart"
    );

    // Gate 4: let `on_refresh` notify the coordinator; the held request must acquire the replica.
    notify_coord_gate.release();
    let lease = hold_thread
        .join()
        .expect("join hold thread")
        .expect("held request must acquire v11 replica instead of waking to an empty pool");
    assert_eq!(lease.addr(), backend_addr);
    drop(lease);

    assert_eq!(pool.eligible_replica_count(), 1);
    assert_eq!(pool.hold_timeout(), Some(Duration::from_millis(5_000)));
    assert_eq!(pool.max_held(), Some(8));
    let cached = dir
        .cached_lookup("same.apps.rvisor.local")
        .expect("v11 cache entry must remain present");
    assert_eq!(
        cached.directory_version, 11,
        "stale v10 lookup must not overwrite cached v11 entry"
    );

    // Second case: release the in-flight stale v10 answer arriving through a DIFFERENT hostname.
    alt_stale_gate.release();
    let alt_res = t_alt
        .join()
        .expect("join stale alt lookup thread")
        .expect("stale v10 lookup via alternate hostname still resolves");
    assert_eq!(alt_res.service_id, "svc-stale-down");
    assert_eq!(
        alt_res.pool.eligible_replica_count(),
        1,
        "stale v10 via alternate hostname must not clear the v11 pool"
    );
    assert_eq!(pool.eligible_replica_count(), 1);
    assert_eq!(pool.hold_timeout(), Some(Duration::from_millis(5_000)));
    assert_eq!(pool.max_held(), Some(8));
    assert_eq!(
        dir.cached_lookup("same.apps.rvisor.local")
            .unwrap()
            .directory_version,
        11
    );
    assert_eq!(dir.directory_restarts_observed(), 0);

    // Third case: release the in-flight stale negative (404 at v10); must not overwrite v11 cache.
    stale_404_gate.release();
    assert_eq!(
        t_stale_404.join().expect("join stale 404 thread").err(),
        Some(IngressResolveError::NotFound)
    );
    assert_eq!(
        dir.cached_lookup("same.apps.rvisor.local")
            .expect("v11 positive cache entry must survive a stale v10 negative")
            .directory_version,
        11
    );
    assert_eq!(dir.directory_restarts_observed(), 0);

    let invalidated = dir.invalidate_service("svc-stale-down");
    assert!(
        invalidated.iter().any(|h| h == "alt.apps.rvisor.local"),
        "alternate hostname must still be registered in hostnames_by_service, got {invalidated:?}"
    );
}

#[test]
fn refresh_bypasses_concurrently_written_stale_cache_entry() {
    // Regression test for Finding 3 (second bullet): a stale v10 entry populated into `by_host`
    // concurrently while `refresh_one_service` is running must not be served from cache to the
    // refresh; the refresh must bypass the cache and fetch v11 from the API.
    //
    // Gate order:
    // - Gate 0: seed two hostnames `h1` and `h2` of `svc-bypass` at v10 (0 replicas).
    // - Gate 1 (`first_host_gate.wait_arrived`): `watcher.refresh_service("svc-bypass")` has
    //   started and its first hostname lookup (`first_host`) is parked at the mock.
    // - While `first_host` is parked, the test thread populates `by_host[second_host]` with a
    //   fresh (30s TTL) v10 entry (0 replicas) and then switches the mock to serve v11 with a
    //   ready replica for `second_host`.
    // - Gate 2 (`first_host_gate.release`): `first_host` finishes (v10, 0 replicas) and
    //   `refresh_service` moves on to `second_host`, where it must bypass the fresh v10 cache
    //   entry and fetch v11 from the mock.
    let h1 = "bypass-1.apps.rvisor.local";
    let h2 = "bypass-2.apps.rvisor.local";
    let backend_addr: SocketAddr = "127.0.0.1:41102".parse().unwrap();

    let intercept_active = Arc::new(AtomicBool::new(false));
    let first_host_seen: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let second_host_v11 = Arc::new(AtomicBool::new(false));
    let first_host_gate = Arc::new(OneShotGate::new());

    let intercept_bg = Arc::clone(&intercept_active);
    let first_host_bg = Arc::clone(&first_host_seen);
    let second_v11_bg = Arc::clone(&second_host_v11);
    let first_gate_bg = Arc::clone(&first_host_gate);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let host = req.query_param("host").unwrap_or_default();
                if intercept_bg.load(Ordering::Acquire) {
                    let is_first = {
                        let mut slot = first_host_bg.lock().unwrap();
                        if slot.is_none() {
                            *slot = Some(host.clone());
                            true
                        } else {
                            false
                        }
                    };
                    if is_first {
                        first_gate_bg.arrive_and_wait();
                        return MockHttpResponse::json(
                            200,
                            "OK",
                            replica_pool_lookup_json(&host, "svc-bypass", 10, None),
                        );
                    }
                    if second_v11_bg.load(Ordering::Acquire) {
                        return MockHttpResponse::json(
                            200,
                            "OK",
                            replica_pool_lookup_json(&host, "svc-bypass", 11, Some(backend_addr)),
                        );
                    }
                }
                MockHttpResponse::json(
                    200,
                    "OK",
                    replica_pool_lookup_json(&host, "svc-bypass", 10, None),
                )
            }
            ("GET", "/v1/internal/ingress/version") => {
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, 11)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _g = ShutdownGateOnDrop(Arc::clone(&first_host_gate));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let watcher = Arc::new(DirectoryVersionWatcher::new(api_cfg, Arc::clone(&dir)));

    // Gate 0: register both hostnames for `svc-bypass` at v10.
    let res1 = dir.resolve_hostname(h1).expect("seed h1");
    let _res2 = dir.resolve_hostname(h2).expect("seed h2");
    let pool = Arc::clone(&res1.pool);
    assert_eq!(pool.eligible_replica_count(), 0);

    // Arm interception and start `refresh_service` on a background thread.
    watcher.watch("svc-bypass", Instant::now() + Duration::from_secs(10));
    intercept_active.store(true, Ordering::Release);
    let watcher_bg = Arc::clone(&watcher);
    let refresh_thread = thread::spawn(move || watcher_bg.refresh_service("svc-bypass"));

    // Gate 1: wait until `refresh_service` is parked on its first hostname lookup.
    first_host_gate.wait_arrived(Duration::from_secs(5), "first hostname lookup in refresh");
    let first_host = first_host_seen.lock().unwrap().clone().unwrap();
    let second_host = if first_host == h1 { h2 } else { h1 };

    // Concurrently populate `by_host[second_host]` with a fresh (30s TTL) stale v10 entry.
    dir.invalidate_hostname(second_host);
    let stale_second = dir
        .resolve_hostname(second_host)
        .expect("concurrent stale v10 lookup for second_host");
    assert_eq!(stale_second.pool.eligible_replica_count(), 0);
    assert_eq!(
        dir.cached_lookup(second_host).unwrap().directory_version,
        10
    );

    // Flip the API to v11 with a ready replica for `second_host`, then release `first_host`.
    second_host_v11.store(true, Ordering::Release);
    first_host_gate.release();
    refresh_thread.join().expect("join refresh thread");

    assert_eq!(
        pool.eligible_replica_count(),
        1,
        "refresh_service must bypass the fresh v10 cache entry and reconcile v11 from the API"
    );
    assert_eq!(
        dir.cached_lookup(second_host).unwrap().directory_version,
        11
    );
    assert!(!watcher.is_watching("svc-bypass"));
}

#[test]
fn transient_lookup_failure_after_version_bump_retries_without_advancing_after() {
    // Regression test for Finding 1: when a version poll advances 1 -> 2 and the subsequent
    // lookup fails transiently (503), the watcher must NOT advance `refreshed_at` to 2 or issue
    // `after=2` polls; it must back off, retry the lookup, find the ready replica, and release
    // the hold without entering a request loop.
    //
    // Gate order:
    // - Gate 0: initial cold lookup seeds `svc-transient-bump` at v1.
    // - Gate 1 (`polls.wait_for_poll(0)`): hold is active and poll #0 is parked with `after=1`.
    // - Gate 2: mock flips to v2 with a ready replica and arms a single 503 for the next lookup,
    //   then `polls.answer_poll(0, 2)` releases poll #0.
    // - Gate 3 (`saw_503_gate.wait_arrived`): confirms the post-bump lookup hit the 503.
    // - Watcher backs off, retries the lookup (gets 200 v2 with ready replica), and releases
    //   the hold.
    let backend_addr: SocketAddr = "127.0.0.1:41103".parse().unwrap();
    let mock_version = Arc::new(AtomicU64::new(1));
    let ready = Arc::new(AtomicBool::new(false));
    let fail_next_503 = Arc::new(AtomicBool::new(false));
    let saw_503_gate = Arc::new(OneShotGate::new());
    let lookup_calls = Arc::new(AtomicUsize::new(0));
    let polls = Arc::new(GatedVersionPolls::new());

    let mock_version_bg = Arc::clone(&mock_version);
    let ready_bg = Arc::clone(&ready);
    let fail_503_bg = Arc::clone(&fail_next_503);
    let saw_503_bg = Arc::clone(&saw_503_gate);
    let lookup_calls_bg = Arc::clone(&lookup_calls);
    let polls_bg = Arc::clone(&polls);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                lookup_calls_bg.fetch_add(1, Ordering::AcqRel);
                if fail_503_bg.swap(false, Ordering::AcqRel) {
                    saw_503_bg.signal_arrived();
                    return MockHttpResponse::json(
                        503,
                        "Service Unavailable",
                        r#"{"error":"temporarily_unavailable"}"#,
                    );
                }
                let ver = mock_version_bg.load(Ordering::Acquire);
                MockHttpResponse::json(
                    200,
                    "OK",
                    replica_pool_lookup_json(
                        "bump503.apps.rvisor.local",
                        "svc-transient-bump",
                        ver,
                        ready_bg.load(Ordering::Acquire).then_some(backend_addr),
                    ),
                )
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                let ver = mock_version_bg.load(Ordering::Acquire);
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            ("GET", "/v1/internal/ingress/version") => {
                let after: u64 = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let answer = polls_bg.handle_poll(after);
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, answer)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _polls_guard = ShutdownGatedPollsOnDrop(Arc::clone(&polls));
    let _g503 = ShutdownGateOnDrop(Arc::clone(&saw_503_gate));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(5),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    // Gate 0: seed service cold at v1.
    let res = dir
        .resolve_hostname("bump503.apps.rvisor.local")
        .expect("initial v1 lookup");
    let pool = Arc::clone(&res.pool);
    assert_eq!(pool.eligible_replica_count(), 0);

    // Gate 1: enter hold and wait for poll #0 with `after=1`.
    let coord_h = Arc::clone(&coord);
    let pool_h = Arc::clone(&pool);
    let hold_thread = thread::spawn(move || {
        coord_h.acquire_or_hold(
            &pool_h,
            64,
            &RequestContext::from_client_addr("127.0.0.1:40000".parse().unwrap()),
        )
    });
    let poll0_after = polls.wait_for_poll(0, Duration::from_secs(5));
    assert_eq!(poll0_after, 1);

    // Gate 2: bump to v2 with ready replica, fail the next lookup once with 503, answer poll #0.
    ready.store(true, Ordering::Release);
    mock_version.store(2, Ordering::Release);
    fail_next_503.store(true, Ordering::Release);
    polls.answer_poll(0, 2);

    // Gate 3: confirm the post-bump refresh hit the 503.
    saw_503_gate.wait_arrived(Duration::from_secs(5), "post-bump 503 lookup");

    // Hold must be released after the backoff retry finds the ready replica.
    let lease = hold_thread
        .join()
        .expect("join hold thread")
        .expect("hold must succeed after retry finds ready replica");
    assert_eq!(lease.addr(), backend_addr);
    drop(lease);

    let arrived = polls.arrived_after();
    assert!(
        !arrived.contains(&2),
        "watcher must not poll with after=2 while service is unrefreshed; arrived={arrived:?}"
    );
    assert!(
        arrived.len() <= 2,
        "version request count must stay bounded (no loop); arrived={arrived:?}"
    );
    let total_lookups = lookup_calls.load(Ordering::Acquire);
    assert!(
        total_lookups <= 5,
        "lookup count must stay bounded (no loop); got {total_lookups}"
    );
    assert_eq!(pool.eligible_replica_count(), 1);
    assert_eq!(wakeup.watcher().watched_count(), 0);
}

#[test]
fn inline_refresh_transient_failure_still_retries_and_releases_hold() {
    // Regression test for Finding 1 (inline refresh failure): when the lookup inside
    // `ensure_replica` fails with 503, `ensure_replica` still returns `Ok(())`, the watcher
    // retries the lookup after backoff, then polls for version changes, and releases the hold
    // once the replica becomes ready.
    //
    // Gate order:
    // - Gate 0: initial cold lookup seeds `svc-inline-503` at v1.
    // - Gate 1 (`saw_inline_503.wait_arrived`): confirms the inline refresh inside
    //   `ensure_replica` received 503; `RecordingWakeup` confirms `ensure_replica` returned Ok.
    // - Gate 2 (`saw_retry_200.wait_arrived` + `polls.wait_for_poll(0)`): confirms the watcher
    //   retried the lookup (getting 200 v1 cold) BEFORE sending poll #0 with `after=1`.
    // - Gate 3: replica becomes ready at v2 and `polls.answer_poll(0, 2)` releases the hold.
    struct RecordingWakeup {
        inner: Arc<ApiReplicaWakeup>,
        results: Arc<Mutex<Vec<Result<(), String>>>>,
    }
    impl ReplicaWakeup for RecordingWakeup {
        fn ensure_replica(
            &self,
            service_id: &str,
            demand: WakeDemand,
        ) -> Result<(), rvisor_infra_edge::proxy_tier::WakeupError> {
            let res = self.inner.ensure_replica(service_id, demand);
            self.results
                .lock()
                .unwrap()
                .push(res.as_ref().map(|_| ()).map_err(|e| e.0.clone()));
            res
        }
    }

    let backend_addr: SocketAddr = "127.0.0.1:41104".parse().unwrap();
    let mock_version = Arc::new(AtomicU64::new(1));
    let ready = Arc::new(AtomicBool::new(false));
    let lookup_calls = Arc::new(AtomicUsize::new(0));
    let lookups_at_first_poll = Arc::new(AtomicUsize::new(0));
    let saw_inline_503 = Arc::new(OneShotGate::new());
    let saw_retry_200 = Arc::new(OneShotGate::new());
    let polls = Arc::new(GatedVersionPolls::new());

    let mock_version_bg = Arc::clone(&mock_version);
    let ready_bg = Arc::clone(&ready);
    let lookup_calls_bg = Arc::clone(&lookup_calls);
    let lookups_at_poll_bg = Arc::clone(&lookups_at_first_poll);
    let saw_503_bg = Arc::clone(&saw_inline_503);
    let saw_retry_bg = Arc::clone(&saw_retry_200);
    let polls_bg = Arc::clone(&polls);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let n = lookup_calls_bg.fetch_add(1, Ordering::AcqRel);
                if n == 1 {
                    // Lookup #1 is the inline refresh inside `ensure_replica`.
                    saw_503_bg.signal_arrived();
                    return MockHttpResponse::json(
                        503,
                        "Service Unavailable",
                        r#"{"error":"temporarily_unavailable"}"#,
                    );
                }
                if n == 2 {
                    // Lookup #2 is the watcher's backoff retry.
                    saw_retry_bg.signal_arrived();
                }
                let ver = mock_version_bg.load(Ordering::Acquire);
                MockHttpResponse::json(
                    200,
                    "OK",
                    replica_pool_lookup_json(
                        "inline503.apps.rvisor.local",
                        "svc-inline-503",
                        ver,
                        ready_bg.load(Ordering::Acquire).then_some(backend_addr),
                    ),
                )
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                let ver = mock_version_bg.load(Ordering::Acquire);
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            ("GET", "/v1/internal/ingress/version") => {
                let _ = lookups_at_poll_bg.compare_exchange(
                    0,
                    lookup_calls_bg.load(Ordering::Acquire),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                let after: u64 = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let answer = polls_bg.handle_poll(after);
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, answer)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _polls_guard = ShutdownGatedPollsOnDrop(Arc::clone(&polls));
    let _g1 = ShutdownGateOnDrop(Arc::clone(&saw_inline_503));
    let _g2 = ShutdownGateOnDrop(Arc::clone(&saw_retry_200));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let inner_wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let wake_results = Arc::new(Mutex::new(Vec::new()));
    let recording_wakeup: Arc<dyn ReplicaWakeup> = Arc::new(RecordingWakeup {
        inner: Arc::clone(&inner_wakeup),
        results: Arc::clone(&wake_results),
    });
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(10),
            ..ScaleFromZeroConfig::default()
        },
        recording_wakeup,
    ));
    inner_wakeup.attach_coordinator(Arc::clone(&coord));

    // Gate 0: seed service cold at v1.
    let res = dir
        .resolve_hostname("inline503.apps.rvisor.local")
        .expect("initial cold lookup");
    let pool = Arc::clone(&res.pool);

    // Gate 1: enter hold; inline refresh hits 503, `ensure_replica` still returns Ok(()).
    let coord_h = Arc::clone(&coord);
    let pool_h = Arc::clone(&pool);
    let hold_thread = thread::spawn(move || {
        coord_h.acquire_or_hold(
            &pool_h,
            64,
            &RequestContext::from_client_addr("127.0.0.1:40000".parse().unwrap()),
        )
    });
    saw_inline_503.wait_arrived(Duration::from_secs(5), "inline refresh 503");
    wait_for(
        Duration::from_secs(5),
        "ensure_replica result recorded",
        || !wake_results.lock().unwrap().is_empty(),
    );
    assert_eq!(
        wake_results.lock().unwrap()[0],
        Ok(()),
        "ensure_replica must return Ok(()) when wake POST succeeded and inline refresh got 503"
    );

    // Gate 2: watcher retries the lookup after backoff, then starts polling with `after=1`.
    saw_retry_200.wait_arrived(Duration::from_secs(5), "watcher retry lookup after 503");
    let poll0_after = polls.wait_for_poll(0, Duration::from_secs(5));
    assert_eq!(poll0_after, 1);
    assert!(
        lookups_at_first_poll.load(Ordering::Acquire) >= 3,
        "watcher must retry the failed inline lookup before issuing poll #0; lookups_at_first_poll={}",
        lookups_at_first_poll.load(Ordering::Acquire)
    );

    // Gate 3: replica becomes ready at v2; answering poll #0 releases the hold.
    ready.store(true, Ordering::Release);
    mock_version.store(2, Ordering::Release);
    polls.answer_poll(0, 2);

    let lease = hold_thread
        .join()
        .expect("join hold thread")
        .expect("hold must succeed after retry + poll");
    assert_eq!(lease.addr(), backend_addr);
    drop(lease);
    assert_eq!(inner_wakeup.watcher().watched_count(), 0);
}

#[test]
fn poll_parked_above_later_lower_refreshed_at_restarts_immediately() {
    // Regression test for Finding 2: reproduces the five-step interleaving between two watched
    // services B (at v8) and A (at v9) using explicit Condvar gates:
    //
    // - Gate 0: resolve B cold at v8.
    // - Gate 1 (`b_inline_gate.wait_arrived`): B enters `acquire_or_hold`, posts wake (v8),
    //   registers `watch("svc-b")` with `refreshed_at: None`, and parks its inline lookup at
    //   the mock with `ver_before = 8`.
    // - Step 2: B becomes ready and mock version bumps to 9.
    // - Gate 2: A resolves cold at v9 and runs `ensure_replica("svc-a", ...)`, completing its
    //   inline refresh with `A.refreshed_at = Some(9)`.
    // - Gate 3 (`polls.wait_for_poll(0)`): watcher ignores B (`refreshed_at: None`) and parks
    //   poll #0 with `after=9`.
    // - Gate 4 (`b_inline_gate.release`): B's inline lookup returns v8 (0 replicas) and stores
    //   `B.refreshed_at = Some(8) < active_poll_after (9)`.
    // - Gate 5 (`polls.wait_for_poll(1)`): parked poll #0 MUST be abandoned without being
    //   answered, and poll #1 MUST immediately arrive with `after=8`.
    // - Gate 6 (`polls.answer_poll(1, 9)`): answering poll #1 with v9 refreshes B, finds its
    //   ready replica, and releases B's hold well before its 10 s deadline.
    let backend_b_addr: SocketAddr = "127.0.0.1:41105".parse().unwrap();
    let mock_version = Arc::new(AtomicU64::new(8));
    let b_ready = Arc::new(AtomicBool::new(false));
    let b_lookup_seq = Arc::new(AtomicUsize::new(0));
    let b_inline_gate = Arc::new(OneShotGate::new());
    let polls = Arc::new(GatedVersionPolls::new());

    let mock_version_bg = Arc::clone(&mock_version);
    let b_ready_bg = Arc::clone(&b_ready);
    let b_lookup_seq_bg = Arc::clone(&b_lookup_seq);
    let b_inline_gate_bg = Arc::clone(&b_inline_gate);
    let polls_bg = Arc::clone(&polls);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let host = req.query_param("host").unwrap_or_default();
                match host.as_str() {
                    "b.apps.rvisor.local" => {
                        let n = b_lookup_seq_bg.fetch_add(1, Ordering::AcqRel);
                        if n == 1 {
                            // Hold B's inline lookup at v8 (0 replicas) until poll #0 is parked.
                            b_inline_gate_bg.arrive_and_wait();
                            return MockHttpResponse::json(
                                200,
                                "OK",
                                replica_pool_lookup_json("b.apps.rvisor.local", "svc-b", 8, None),
                            );
                        }
                        let ver = mock_version_bg.load(Ordering::Acquire);
                        MockHttpResponse::json(
                            200,
                            "OK",
                            replica_pool_lookup_json(
                                "b.apps.rvisor.local",
                                "svc-b",
                                ver,
                                b_ready_bg.load(Ordering::Acquire).then_some(backend_b_addr),
                            ),
                        )
                    }
                    "a.apps.rvisor.local" => {
                        let ver = mock_version_bg.load(Ordering::Acquire);
                        MockHttpResponse::json(
                            200,
                            "OK",
                            replica_pool_lookup_json("a.apps.rvisor.local", "svc-a", ver, None),
                        )
                    }
                    _ => MockHttpResponse::json(
                        404,
                        "Not Found",
                        r#"{"error":"not_found","directory_epoch":"0123456789abcdef","directory_version":9}"#,
                    ),
                }
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                let ver = mock_version_bg.load(Ordering::Acquire);
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            ("GET", "/v1/internal/ingress/version") => {
                let after: u64 = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let answer = polls_bg.handle_poll(after);
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, answer)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _polls_guard = ShutdownGatedPollsOnDrop(Arc::clone(&polls));
    let _b_gate_guard = ShutdownGateOnDrop(Arc::clone(&b_inline_gate));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(10),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    // Gate 0: resolve B cold at v8.
    let res_b = dir
        .resolve_hostname("b.apps.rvisor.local")
        .expect("initial v8 lookup for B");
    assert_eq!(dir.directory_version(), 8);
    let pool_b = Arc::clone(&res_b.pool);

    // Gate 1: B enters hold and parks its inline lookup at the mock (ver_before = 8).
    let coord_b = Arc::clone(&coord);
    let pool_b_hold = Arc::clone(&pool_b);
    let hold_b = thread::spawn(move || {
        coord_b.acquire_or_hold(
            &pool_b_hold,
            64,
            &RequestContext::from_client_addr("127.0.0.1:40000".parse().unwrap()),
        )
    });
    b_inline_gate.wait_arrived(Duration::from_secs(5), "B inline lookup parked at v8");

    // Step 2: B becomes ready and API directory version bumps to 9.
    b_ready.store(true, Ordering::Release);
    mock_version.store(9, Ordering::Release);

    // Gate 2: A resolves cold at v9 and completes its inline refresh (refreshed_at = Some(9)).
    let _res_a = dir
        .resolve_hostname("a.apps.rvisor.local")
        .expect("cold v9 lookup for A");
    assert_eq!(dir.directory_version(), 9);
    wakeup
        .ensure_replica(
            "svc-a",
            WakeDemand {
                queued: 1,
                wait: Duration::from_secs(30),
            },
        )
        .expect("wake for A");

    // Gate 3: watcher parks poll #0 with `after=9`.
    let poll0_after = polls.wait_for_poll(0, Duration::from_secs(5));
    assert_eq!(poll0_after, 9, "poll #0 must park on A's refreshed_at=9");

    // Gate 4: release B's inline lookup (v8, 0 replicas).
    let released_at = Instant::now();
    b_inline_gate.release();

    // Gate 5: parked poll #0 must be abandoned and poll #1 must immediately send `after=8`.
    let poll1_after = polls.wait_for_poll(1, Duration::from_secs(3));
    assert_eq!(
        poll1_after, 8,
        "watcher must restart parked after=9 poll and re-poll with B's lower refreshed_at=8"
    );

    // Gate 6: answer poll #1 with v9; B's hold must be released well before its 10s deadline.
    polls.answer_poll(1, 9);
    let lease = hold_b
        .join()
        .expect("join B hold thread")
        .expect("B hold must acquire ready replica");
    let elapsed = released_at.elapsed();
    assert_eq!(lease.addr(), backend_b_addr);
    drop(lease);
    assert!(
        elapsed < Duration::from_secs(4),
        "B's hold must release well before 10s deadline; elapsed={elapsed:?}"
    );
    assert_eq!(pool_b.eligible_replica_count(), 1);
    assert!(!wakeup.watcher().is_watching("svc-b"));
}

#[test]
fn immediate_non_advancing_version_poll_does_not_spin() {
    // Regression test for Finding 4: if the version endpoint answers immediately with
    // `directory_version <= after`, the watcher must sleep `MIN_VERSION_RETRY_AFTER` (50 ms)
    // before polling again rather than spinning in a tight request loop.
    //
    // Gate: `first_poll_gate` waits until the watcher has entered its polling loop before
    // starting the 500 ms measurement window.
    let version_calls = Arc::new(AtomicUsize::new(0));
    let first_poll_gate = Arc::new(OneShotGate::new());

    let calls_bg = Arc::clone(&version_calls);
    let first_gate_bg = Arc::clone(&first_poll_gate);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => MockHttpResponse::json(
                200,
                "OK",
                replica_pool_lookup_json("spin.apps.rvisor.local", "svc-spin", 5, None),
            ),
            ("GET", "/v1/internal/ingress/version") => {
                if calls_bg.fetch_add(1, Ordering::AcqRel) == 0 {
                    first_gate_bg.signal_arrived();
                }
                // Answer immediately with the same version (no progress).
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, 5)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _g = ShutdownGateOnDrop(Arc::clone(&first_poll_gate));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let watcher = DirectoryVersionWatcher::new(api_cfg, Arc::clone(&dir));

    let _ = dir
        .resolve_hostname("spin.apps.rvisor.local")
        .expect("seed cold service at v5");
    watcher.watch("svc-spin", Instant::now() + Duration::from_secs(10));
    watcher.refresh_service("svc-spin");

    first_poll_gate.wait_arrived(Duration::from_secs(5), "first version poll");
    let window_start = Instant::now();
    thread::sleep(Duration::from_millis(500));
    let calls = version_calls.load(Ordering::Acquire);
    let elapsed = window_start.elapsed();
    watcher.stop();

    let max_calls = (elapsed.as_millis() as usize / 50) + 6;
    assert!(
        calls >= 2,
        "expected at least 2 version polls in {elapsed:?} window, got {calls}"
    );
    // With MIN_VERSION_RETRY_AFTER = 50 ms, scale the ceiling by measured elapsed time.
    assert!(
        calls <= max_calls,
        "immediate non-advancing version responses must not spin; got {calls} calls in {elapsed:?} (limit {max_calls})"
    );
}

#[test]
fn watcher_stop_aborts_parked_long_poll_promptly() {
    // Regression test for prompt shutdown: dropping a watcher whose background thread is parked
    // on a 30 s version long-poll must abort the stream, join the thread, and return within 2 s.
    //
    // Gate: `polls.wait_for_poll(0)` confirms the 30 s long-poll is actively parked at the mock
    // before the watcher is dropped (with `_polls_guard` still holding the mock parked).
    let polls = Arc::new(GatedVersionPolls::new());
    let recorded_timeout_ms = Arc::new(AtomicU64::new(0));

    let polls_bg = Arc::clone(&polls);
    let timeout_bg = Arc::clone(&recorded_timeout_ms);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => MockHttpResponse::json(
                200,
                "OK",
                replica_pool_lookup_json("stop.apps.rvisor.local", "svc-stop", 1, None),
            ),
            ("GET", "/v1/internal/ingress/version") => {
                let after: u64 = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let timeout_ms: u64 = req
                    .query_param("timeout_ms")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                timeout_bg.store(timeout_ms, Ordering::Release);
                let answer = polls_bg.handle_poll(after);
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, answer)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    // `_polls_guard` drops AFTER `drop(watcher)`, proving the watcher did not wait on the mock.
    let _polls_guard = ShutdownGatedPollsOnDrop(Arc::clone(&polls));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let watcher = DirectoryVersionWatcher::new(api_cfg, Arc::clone(&dir));

    let _ = dir
        .resolve_hostname("stop.apps.rvisor.local")
        .expect("seed cold service");
    watcher.watch("svc-stop", Instant::now() + Duration::from_secs(30));
    watcher.refresh_service("svc-stop");

    let after = polls.wait_for_poll(0, Duration::from_secs(5));
    assert_eq!(after, 1);
    let timeout_ms = recorded_timeout_ms.load(Ordering::Acquire);
    assert!(
        timeout_ms >= 25_000,
        "expected ~30s poll timeout_ms, got {timeout_ms}"
    );

    let t0 = Instant::now();
    drop(watcher);
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "dropping watcher must abort parked 30s poll and join promptly; elapsed={elapsed:?}"
    );
}

#[test]
fn wakeup_sub_millisecond_wait_rounds_up_to_one_ms() {
    // Regression test for Finding 6: any non-zero sub-millisecond `WakeDemand::wait` must
    // serialize `timeout_ms` as 1 (never truncated to 0, which the API treats as a no-op).
    let bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_bg = Arc::clone(&bodies);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/v1/internal/ingress/wakeup") => {
                bodies_bg
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&req.body).into_owned());
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, 1)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        api_cfg.clone(),
    )));
    let wakeup = ApiReplicaWakeup::new(api_cfg, dir);

    wakeup
        .wakeup_service(
            "svc-subms",
            WakeDemand {
                queued: 1,
                wait: Duration::from_micros(500),
            },
        )
        .expect("500us wake");
    wakeup
        .wakeup_service(
            "svc-subms",
            WakeDemand {
                queued: 1,
                wait: Duration::from_nanos(1),
            },
        )
        .expect("1ns wake");
    wakeup
        .wakeup_service(
            "svc-subms",
            WakeDemand {
                queued: 1,
                wait: Duration::ZERO,
            },
        )
        .expect("0ns wake");

    let recorded = bodies.lock().unwrap().clone();
    assert_eq!(recorded.len(), 3);
    assert!(
        recorded[0].contains("\"timeout_ms\":1"),
        "500us wait must serialize timeout_ms=1, got {}",
        recorded[0]
    );
    assert!(
        recorded[1].contains("\"timeout_ms\":1"),
        "1ns wait must serialize timeout_ms=1, got {}",
        recorded[1]
    );
    assert!(
        recorded[2].contains("\"timeout_ms\":0"),
        "zero wait must serialize timeout_ms=0, got {}",
        recorded[2]
    );
}

/// Timeout-respecting version hub that also records every incoming `(after, timeout_ms)` poll
/// and lets tests gate on specific poll arrivals without wall-clock sleeps.
struct TimedGatedVersionHub {
    state: Mutex<TimedGatedVersionHubState>,
    cv: Condvar,
}

struct TimedGatedVersionHubState {
    version: u64,
    arrivals: Vec<(u64, u64)>,
    shutdown: bool,
}

impl TimedGatedVersionHub {
    fn new(initial_version: u64) -> Self {
        Self {
            state: Mutex::new(TimedGatedVersionHubState {
                version: initial_version,
                arrivals: Vec::new(),
                shutdown: false,
            }),
            cv: Condvar::new(),
        }
    }

    fn version(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).version
    }

    fn set_version(&self, new_version: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if new_version > st.version {
            st.version = new_version;
        }
        self.cv.notify_all();
    }

    fn wait_after(&self, after: u64, timeout_ms: u64) -> u64 {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.arrivals.push((after, timeout_ms));
        self.cv.notify_all();
        while !st.shutdown && st.version <= after {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (next, _) = self
                .cv
                .wait_timeout(st, rem)
                .unwrap_or_else(|e| e.into_inner());
            st = next;
        }
        st.version
    }

    fn wait_for_poll(&self, idx: usize, timeout: Duration) -> (u64, u64) {
        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock().unwrap();
        while st.arrivals.len() <= idx {
            let rem = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or_else(|| {
                    panic!(
                        "timed out waiting for version poll #{idx}; arrivals={:?}",
                        st.arrivals
                    )
                });
            let (next, _) = self.cv.wait_timeout(st, rem).unwrap();
            st = next;
        }
        st.arrivals[idx]
    }

    fn arrivals(&self) -> Vec<(u64, u64)> {
        self.state.lock().unwrap().arrivals.clone()
    }

    fn shutdown(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.shutdown = true;
        self.cv.notify_all();
    }
}

struct ShutdownTimedHubOnDrop(Arc<TimedGatedVersionHub>);

impl Drop for ShutdownTimedHubOnDrop {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

#[test]
fn failing_service_does_not_starve_other_watched_service() {
    // Regression test: one watched service (X) whose lookups persistently fail with 503 must not
    // starve another watched cold service (Y) of version polls. Y must be refreshed and released
    // promptly on a version bump, X must remain watched and be retried at roughly the retry delay,
    // and no version request may use an `after` version taken from X.
    //
    // Gate order:
    // - Gate 0: seed X cold at v1, then arm permanent 503 for every subsequent lookup of X.
    // - Gate 1 (`x_inline_503.wait_arrived`): watch X via `ensure_replica` (wake 202 v1); its
    //   inline lookup hits 503 so X enters `needs_retry`.
    // - Gate 2 (`y_wake_done`): bump mock version to 10, seed Y cold at v10, and enter Y's 5 s
    //   hold; wait until `RecordingWakeup` confirms Y's inline refresh completed at v10 (cold).
    // - Gate 3 (`hold_y.join()`): mark Y ready and bump version to 11; Y's hold must release
    //   promptly (well under its 5 s deadline).
    // - Gate 4: confirm X is still watched, align on the next X retry, and count X's retries over
    //   a 2.6 s window (expect >= 2 and <= 4 at ~1 s cadence).
    // - Gate 5: stop watcher and verify every version poll used Y's `after=10`, never X's `1`.
    struct RecordingWakeup {
        inner: Arc<ApiReplicaWakeup>,
        completed: Arc<Mutex<Vec<String>>>,
    }
    impl ReplicaWakeup for RecordingWakeup {
        fn ensure_replica(
            &self,
            service_id: &str,
            demand: WakeDemand,
        ) -> Result<(), rvisor_infra_edge::proxy_tier::WakeupError> {
            let res = self.inner.ensure_replica(service_id, demand);
            if res.is_ok() {
                self.completed.lock().unwrap().push(service_id.to_owned());
            }
            res
        }
    }

    let backend_y_addr: SocketAddr = "127.0.0.1:41106".parse().unwrap();
    let hub = Arc::new(TimedGatedVersionHub::new(1));
    let fail_x_503 = Arc::new(AtomicBool::new(false));
    let y_ready = Arc::new(AtomicBool::new(false));
    let x_lookups = Arc::new(AtomicUsize::new(0));
    let x_inline_503 = Arc::new(OneShotGate::new());

    let hub_bg = Arc::clone(&hub);
    let fail_x_bg = Arc::clone(&fail_x_503);
    let y_ready_bg = Arc::clone(&y_ready);
    let x_lookups_bg = Arc::clone(&x_lookups);
    let x_inline_503_bg = Arc::clone(&x_inline_503);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let host = req.query_param("host").unwrap_or_default();
                match host.as_str() {
                    "x-starve.apps.rvisor.local" => {
                        x_lookups_bg.fetch_add(1, Ordering::AcqRel);
                        if fail_x_bg.load(Ordering::Acquire) {
                            x_inline_503_bg.signal_arrived();
                            return MockHttpResponse::json(
                                503,
                                "Service Unavailable",
                                r#"{"error":"temporarily_unavailable"}"#,
                            );
                        }
                        let ver = hub_bg.version();
                        MockHttpResponse::json(
                            200,
                            "OK",
                            replica_pool_lookup_json(
                                "x-starve.apps.rvisor.local",
                                "svc-x",
                                ver,
                                None,
                            ),
                        )
                    }
                    "y-healthy.apps.rvisor.local" => {
                        let ver = hub_bg.version();
                        MockHttpResponse::json(
                            200,
                            "OK",
                            replica_pool_lookup_json(
                                "y-healthy.apps.rvisor.local",
                                "svc-y",
                                ver,
                                y_ready_bg.load(Ordering::Acquire).then_some(backend_y_addr),
                            ),
                        )
                    }
                    _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
                }
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                let ver = hub_bg.version();
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            ("GET", "/v1/internal/ingress/version") => {
                let after: u64 = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let timeout_ms: u64 = req
                    .query_param("timeout_ms")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(5_000);
                let ver = hub_bg.wait_after(after, timeout_ms);
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _hub_guard = ShutdownTimedHubOnDrop(Arc::clone(&hub));
    let _x_gate_guard = ShutdownGateOnDrop(Arc::clone(&x_inline_503));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let inner_wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let wake_completed = Arc::new(Mutex::new(Vec::new()));
    let recording_wakeup: Arc<dyn ReplicaWakeup> = Arc::new(RecordingWakeup {
        inner: Arc::clone(&inner_wakeup),
        completed: Arc::clone(&wake_completed),
    });
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(5),
            ..ScaleFromZeroConfig::default()
        },
        recording_wakeup,
    ));
    inner_wakeup.attach_coordinator(Arc::clone(&coord));

    // Gate 0: seed X cold at v1, then arm permanent 503 for X for the remainder of the test.
    let res_x = dir
        .resolve_hostname("x-starve.apps.rvisor.local")
        .expect("initial cold lookup for X");
    assert_eq!(res_x.pool.eligible_replica_count(), 0);
    fail_x_503.store(true, Ordering::Release);

    // Gate 1: watch X with a long hold; its inline refresh receives 503.
    inner_wakeup
        .ensure_replica(
            "svc-x",
            WakeDemand {
                queued: 1,
                wait: Duration::from_secs(20),
            },
        )
        .expect("ensure_replica for X must return Ok even when inline refresh gets 503");
    x_inline_503.wait_arrived(Duration::from_secs(5), "X inline refresh 503");
    assert!(inner_wakeup.watcher().is_watching("svc-x"));

    // Gate 2: bump version to 10, seed Y cold at v10, start Y's 5 s hold, and wait until Y's
    // inline refresh completes (confirming Y is held and waiting on a version poll).
    hub.set_version(10);
    let res_y = dir
        .resolve_hostname("y-healthy.apps.rvisor.local")
        .expect("initial cold lookup for Y");
    let pool_y = Arc::clone(&res_y.pool);
    assert_eq!(pool_y.eligible_replica_count(), 0);

    let coord_y = Arc::clone(&coord);
    let pool_y_h = Arc::clone(&pool_y);
    let hold_y = thread::spawn(move || {
        coord_y.acquire_or_hold(
            &pool_y_h,
            64,
            &RequestContext::from_client_addr("127.0.0.1:40000".parse().unwrap()),
        )
    });
    wait_for(
        Duration::from_secs(5),
        "Y ensure_replica inline refresh finished",
        || {
            wake_completed
                .lock()
                .unwrap()
                .iter()
                .any(|svc| svc == "svc-y")
        },
    );

    // Gate 3: make Y ready and bump version to 11; Y's hold must release promptly.
    y_ready.store(true, Ordering::Release);
    let bumped_at = Instant::now();
    hub.set_version(11);

    let lease_y = hold_y
        .join()
        .expect("join Y hold thread")
        .expect("Y hold must be released promptly and not starved by X's 503s");
    let release_elapsed = bumped_at.elapsed();
    assert_eq!(lease_y.addr(), backend_y_addr);
    drop(lease_y);
    assert!(
        release_elapsed < Duration::from_secs(3),
        "Y hold must release well under its 5 s deadline (bounded by retry delay); elapsed={release_elapsed:?}"
    );
    assert!(!inner_wakeup.watcher().is_watching("svc-y"));

    // Gate 4: X is still watched and retried at roughly DEFAULT_VERSION_RETRY_AFTER (~1 s).
    assert!(
        inner_wakeup.watcher().is_watching("svc-x"),
        "X must remain watched after Y is released"
    );
    let align_base = x_lookups.load(Ordering::Acquire);
    wait_for(
        Duration::from_secs(5),
        "align on next X retry lookup",
        || x_lookups.load(Ordering::Acquire) > align_base,
    );
    let win_start = x_lookups.load(Ordering::Acquire);
    let window_started = Instant::now();
    thread::sleep(Duration::from_millis(3200));
    let win_end = x_lookups.load(Ordering::Acquire);
    let elapsed = window_started.elapsed();
    let retries_in_window = win_end - win_start;
    let max_retries = (elapsed.as_millis() as usize / 1000) + 2;
    assert!(
        retries_in_window >= 2,
        "expected at least 2 retries for X in {elapsed:?} window, got {retries_in_window}"
    );
    assert!(
        retries_in_window <= max_retries,
        "expected X retries to stay paced at ~1 s (at most {max_retries} in {elapsed:?}), got {retries_in_window}"
    );

    // Gate 5: stop watcher and verify no version poll used an `after` taken from X.
    inner_wakeup.watcher().stop();
    let arrivals = hub.arrivals();
    assert!(
        !arrivals.is_empty(),
        "watcher must have issued at least one version poll for Y"
    );
    assert!(
        arrivals.iter().all(|&(after, _)| after == 10),
        "no version poll may use an `after` taken from X (expected all 10); arrivals={arrivals:?}"
    );
}

#[test]
fn retry_is_not_delayed_by_parked_poll() {
    // Regression test: when a healthy service Z already has a 30 s version poll parked at the
    // API and another service X suffers a transient 503 on its inline refresh, the watcher must
    // restart the parked poll with a timeout capped by `next_retry_at` so X's retry lookup
    // arrives within roughly `DEFAULT_VERSION_RETRY_AFTER` (~1 s) instead of waiting up to 30 s.
    //
    // Gate order:
    // - Gate 0: seed Z and X cold at v1.
    // - Gate 1 (`hub.wait_for_poll(0)`): watch Z for 30 s and wait until poll #0 is parked at
    //   the mock with `after=1` and `timeout_ms >= 25_000`.
    // - Gate 2 (`x_inline_503.wait_arrived`): arm a single 503 for X's inline refresh, mark X
    //   ready for its retry lookup, enter X's hold, and wait for the inline 503.
    // - Gate 3 (`x_retry_arrived.wait_arrived`): confirm X's retry lookup arrives promptly
    //   (within ~1 s retry delay, well under 30 s) and that any replacement poll sent before
    //   the retry capped its `timeout_ms` to the retry delay.
    // - Gate 4 (`hold_x.join()`): X's retry lookup returns a ready replica at v2 and releases
    //   X's hold while Z remains watched.
    let backend_x_addr: SocketAddr = "127.0.0.1:41107".parse().unwrap();
    let hub = Arc::new(TimedGatedVersionHub::new(1));
    let fail_x_once = Arc::new(AtomicBool::new(false));
    let x_ready = Arc::new(AtomicBool::new(false));
    let x_inline_503 = Arc::new(OneShotGate::new());
    let x_retry_arrived = Arc::new(OneShotGate::new());
    let polls_before_retry: Arc<Mutex<Vec<(u64, u64)>>> = Arc::new(Mutex::new(Vec::new()));

    let hub_bg = Arc::clone(&hub);
    let fail_x_bg = Arc::clone(&fail_x_once);
    let x_ready_bg = Arc::clone(&x_ready);
    let x_503_bg = Arc::clone(&x_inline_503);
    let x_retry_bg = Arc::clone(&x_retry_arrived);
    let polls_before_retry_bg = Arc::clone(&polls_before_retry);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let host = req.query_param("host").unwrap_or_default();
                match host.as_str() {
                    "z-parked.apps.rvisor.local" => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json("z-parked.apps.rvisor.local", "svc-z", 1, None),
                    ),
                    "x-retry-parked.apps.rvisor.local" => {
                        if fail_x_bg.swap(false, Ordering::AcqRel) {
                            x_503_bg.signal_arrived();
                            return MockHttpResponse::json(
                                503,
                                "Service Unavailable",
                                r#"{"error":"temporarily_unavailable"}"#,
                            );
                        }
                        let ready_now = x_ready_bg.load(Ordering::Acquire);
                        if ready_now {
                            *polls_before_retry_bg.lock().unwrap() = hub_bg.arrivals();
                            x_retry_bg.signal_arrived();
                        }
                        let ver = if ready_now { 2 } else { 1 };
                        MockHttpResponse::json(
                            200,
                            "OK",
                            replica_pool_lookup_json(
                                "x-retry-parked.apps.rvisor.local",
                                "svc-x",
                                ver,
                                ready_now.then_some(backend_x_addr),
                            ),
                        )
                    }
                    _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
                }
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, 1)
            }
            ("GET", "/v1/internal/ingress/version") => {
                let after: u64 = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let timeout_ms: u64 = req
                    .query_param("timeout_ms")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(5_000);
                let ver = hub_bg.wait_after(after, timeout_ms);
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _hub_guard = ShutdownTimedHubOnDrop(Arc::clone(&hub));
    let _g503 = ShutdownGateOnDrop(Arc::clone(&x_inline_503));
    let _gretry = ShutdownGateOnDrop(Arc::clone(&x_retry_arrived));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(10),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    // Gate 0: seed Z and X cold at v1.
    let _res_z = dir
        .resolve_hostname("z-parked.apps.rvisor.local")
        .expect("initial cold lookup for Z");
    let res_x = dir
        .resolve_hostname("x-retry-parked.apps.rvisor.local")
        .expect("initial cold lookup for X");
    let pool_x = Arc::clone(&res_x.pool);
    assert_eq!(pool_x.eligible_replica_count(), 0);

    // Gate 1: watch Z for 30 s and wait for poll #0 to park at the mock with ~30 s timeout.
    wakeup
        .watcher()
        .watch("svc-z", Instant::now() + Duration::from_secs(30));
    wakeup.watcher().refresh_service("svc-z");
    let (poll0_after, poll0_timeout_ms) = hub.wait_for_poll(0, Duration::from_secs(5));
    assert_eq!(poll0_after, 1);
    assert!(
        poll0_timeout_ms >= 25_000,
        "expected ~30 s parked poll for Z, got timeout_ms={poll0_timeout_ms}"
    );

    // Gate 2: arm a single 503 for X's inline refresh, mark X ready for the retry, and enter
    // X's hold.
    fail_x_once.store(true, Ordering::Release);
    x_ready.store(true, Ordering::Release);
    let coord_x = Arc::clone(&coord);
    let pool_x_h = Arc::clone(&pool_x);
    let hold_x = thread::spawn(move || {
        coord_x.acquire_or_hold(
            &pool_x_h,
            64,
            &RequestContext::from_client_addr("127.0.0.1:40000".parse().unwrap()),
        )
    });
    x_inline_503.wait_arrived(Duration::from_secs(5), "X inline refresh 503");
    let failed_at = Instant::now();

    // Gate 3: X's retry lookup must arrive within ~1 s retry delay (not blocked by Z's 30 s poll).
    x_retry_arrived.wait_arrived(Duration::from_secs(5), "X retry lookup after 503");
    let retry_elapsed = failed_at.elapsed();
    assert!(
        retry_elapsed < Duration::from_secs(3),
        "X retry must not be delayed by Z's parked 30 s poll; elapsed={retry_elapsed:?}"
    );
    let recorded_before_retry = polls_before_retry.lock().unwrap().clone();
    for &(after, timeout_ms) in recorded_before_retry.iter().skip(1) {
        assert_eq!(after, 1, "replacement poll for Z must keep after=1");
        assert!(
            timeout_ms <= 1_500,
            "replacement poll while retry is pending must cap timeout_ms to retry delay; got {timeout_ms}"
        );
    }

    // Gate 4: X's retry returned a ready replica, releasing X's hold while Z remains watched.
    let lease_x = hold_x
        .join()
        .expect("join X hold thread")
        .expect("X hold must succeed after retry returns ready replica");
    assert_eq!(lease_x.addr(), backend_x_addr);
    drop(lease_x);
    assert!(!wakeup.watcher().is_watching("svc-x"));
    assert!(wakeup.watcher().is_watching("svc-z"));
    wakeup.watcher().stop();
}

#[test]
fn needs_retry_service_excluded_from_poll_after_and_version_bump_refresh() {
    // Regression test for Requirement 2: a watched service X that already recorded an older
    // `refreshed_at = Some(1)` and then entered `needs_retry` after a transient 503 must be
    // excluded from both the poll `after` calculation (so Y polls with `after=10`, not `1`)
    // and `refresh_watched(Some(v))` after a version bump (so bumping 10 -> 11 refreshes Y
    // without issuing an extra lookup for X).
    //
    // Gate order:
    // - Gate 0: seed X cold at v1, watch X, and wait for poll #0 (`after=1`).
    // - Gate 1 (`x_bump_503.wait_arrived`): arm permanent 503 for X, bump to v10, and answer
    //   poll #0 with 10 so X keeps `refreshed_at=Some(1)` and sets `needs_retry=true`.
    // - Gate 2 (`polls.wait_for_poll(1)`): seed Y cold at v10 and start Y's hold; poll #1 must
    //   arrive with `after=10` (excluding X's `1`).
    // - Gate 3 (`hold_y.join()`): mark Y ready, bump to v11, and answer poll #1 with 11; Y's
    //   hold releases promptly without triggering an extra lookup for X on the version bump.
    let backend_y_addr: SocketAddr = "127.0.0.1:41108".parse().unwrap();
    let mock_version = Arc::new(AtomicU64::new(1));
    let fail_x_503 = Arc::new(AtomicBool::new(false));
    let y_ready = Arc::new(AtomicBool::new(false));
    let x_lookups = Arc::new(AtomicUsize::new(0));
    let x_bump_503 = Arc::new(OneShotGate::new());
    let polls = Arc::new(GatedVersionPolls::new());

    let mock_version_bg = Arc::clone(&mock_version);
    let fail_x_bg = Arc::clone(&fail_x_503);
    let y_ready_bg = Arc::clone(&y_ready);
    let x_lookups_bg = Arc::clone(&x_lookups);
    let x_503_bg = Arc::clone(&x_bump_503);
    let polls_bg = Arc::clone(&polls);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let host = req.query_param("host").unwrap_or_default();
                match host.as_str() {
                    "x-oldref.apps.rvisor.local" => {
                        x_lookups_bg.fetch_add(1, Ordering::AcqRel);
                        if fail_x_bg.load(Ordering::Acquire) {
                            x_503_bg.signal_arrived();
                            return MockHttpResponse::json(
                                503,
                                "Service Unavailable",
                                r#"{"error":"temporarily_unavailable"}"#,
                            );
                        }
                        let ver = mock_version_bg.load(Ordering::Acquire);
                        MockHttpResponse::json(
                            200,
                            "OK",
                            replica_pool_lookup_json(
                                "x-oldref.apps.rvisor.local",
                                "svc-x",
                                ver,
                                None,
                            ),
                        )
                    }
                    "y-newref.apps.rvisor.local" => {
                        let ver = mock_version_bg.load(Ordering::Acquire);
                        MockHttpResponse::json(
                            200,
                            "OK",
                            replica_pool_lookup_json(
                                "y-newref.apps.rvisor.local",
                                "svc-y",
                                ver,
                                y_ready_bg.load(Ordering::Acquire).then_some(backend_y_addr),
                            ),
                        )
                    }
                    _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
                }
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                let ver = mock_version_bg.load(Ordering::Acquire);
                MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, ver)
            }
            ("GET", "/v1/internal/ingress/version") => {
                let after: u64 = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let answer = polls_bg.handle_poll(after);
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, answer)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _polls_guard = ShutdownGatedPollsOnDrop(Arc::clone(&polls));
    let _g503 = ShutdownGateOnDrop(Arc::clone(&x_bump_503));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("wake-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(5),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    // Gate 0: seed X cold at v1, watch X (refreshed_at=Some(1)), and wait for poll #0 (after=1).
    let _res_x = dir
        .resolve_hostname("x-oldref.apps.rvisor.local")
        .expect("initial cold lookup for X");
    wakeup
        .ensure_replica(
            "svc-x",
            WakeDemand {
                queued: 1,
                wait: Duration::from_secs(20),
            },
        )
        .expect("wake for X");
    let poll0_after = polls.wait_for_poll(0, Duration::from_secs(5));
    assert_eq!(poll0_after, 1);

    // Gate 1: arm permanent 503 for X, bump version to 10, answer poll #0 with 10 so X's
    // post-bump lookup fails with 503 (leaving refreshed_at=Some(1) and needs_retry=true).
    fail_x_503.store(true, Ordering::Release);
    mock_version.store(10, Ordering::Release);
    polls.answer_poll(0, 10);
    x_bump_503.wait_arrived(Duration::from_secs(5), "X post-bump 503 lookup");
    let failed_at = Instant::now();

    // Gate 2: seed Y cold at v10 and start Y's hold; poll #1 must use Y's after=10 (not X's 1).
    let res_y = dir
        .resolve_hostname("y-newref.apps.rvisor.local")
        .expect("initial cold lookup for Y");
    let pool_y = Arc::clone(&res_y.pool);
    let coord_y = Arc::clone(&coord);
    let pool_y_h = Arc::clone(&pool_y);
    let hold_y = thread::spawn(move || {
        coord_y.acquire_or_hold(
            &pool_y_h,
            64,
            &RequestContext::from_client_addr("127.0.0.1:40000".parse().unwrap()),
        )
    });
    let poll1_after = polls.wait_for_poll(1, Duration::from_secs(5));
    assert_eq!(
        poll1_after, 10,
        "poll #1 must exclude needs_retry X (refreshed_at=1) and poll with Y's after=10"
    );

    // Gate 3: make Y ready at v11 and answer poll #1; Y releases promptly and X is skipped by
    // `refresh_watched(Some(11))`.
    let x_lookups_before_y_bump = x_lookups.load(Ordering::Acquire);
    y_ready.store(true, Ordering::Release);
    mock_version.store(11, Ordering::Release);
    polls.answer_poll(1, 11);

    let lease_y = hold_y
        .join()
        .expect("join Y hold thread")
        .expect("Y hold must release after v11 bump");
    assert_eq!(lease_y.addr(), backend_y_addr);
    drop(lease_y);
    if failed_at.elapsed() < Duration::from_millis(500) {
        assert_eq!(
            x_lookups.load(Ordering::Acquire),
            x_lookups_before_y_bump,
            "refresh_watched(Some(11)) must skip needs_retry X"
        );
    }
    assert!(!wakeup.watcher().is_watching("svc-y"));
    assert!(wakeup.watcher().is_watching("svc-x"));
    wakeup.watcher().stop();
}

fn replica_pool_lookup_json_with_epoch_and_job(
    hostname: &str,
    service_id: &str,
    epoch: &str,
    version: u64,
    replica: Option<(&str, SocketAddr)>,
) -> String {
    let replicas = match replica {
        Some((job_id, addr)) => format!(
            r#"{{ "job_id": "{job_id}", "endpoint": "{addr}", "state": "healthy", "reported_load_score": 10 }}"#
        ),
        None => String::new(),
    };
    format!(
        r#"{{
            "routable": true,
            "hostname": "{hostname}",
            "directory_epoch": "{epoch}",
            "directory_version": {version},
            "tenant_id": 100,
            "domain_kind": "platform_wildcard",
            "exposure_mode": "shared_proxy",
            "cert_id": 1,
            "cert_tenant_id": 100,
            "ownership_state": "platform_wildcard",
            "target": {{
                "kind": "replica_pool",
                "service_id": "{service_id}",
                "tenant_id": 100,
                "network_id": 7,
                "balancing_policy": "least_in_flight",
                "scale_from_zero": true,
                "drain_timeout_ms": 5000,
                "replicas": [{replicas}]
            }}
        }}"#
    )
}

fn replica_pool_lookup_json_with_job(
    hostname: &str,
    service_id: &str,
    version: u64,
    replica: Option<(&str, SocketAddr)>,
) -> String {
    replica_pool_lookup_json_with_epoch_and_job(
        hostname,
        service_id,
        DEFAULT_DIRECTORY_EPOCH,
        version,
        replica,
    )
}

#[test]
fn api_restart_reconciles_cached_service_and_resets_directory() {
    let backend_old: SocketAddr = "127.0.0.1:41201".parse().unwrap();
    let backend_new: SocketAddr = "127.0.0.1:41202".parse().unwrap();
    let epoch = Arc::new(MockDirectoryEpoch::new(DEFAULT_DIRECTORY_EPOCH_U64));
    let epoch_bg = Arc::clone(&epoch);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let host = req.query_param("host").unwrap_or_default();
                let is_restarted = epoch_bg.get() != DEFAULT_DIRECTORY_EPOCH_U64;
                let ep_hex = epoch_bg.hex();
                match host.as_str() {
                    "restart-cached.apps.rvisor.local" => {
                        let (ver, rep) = if is_restarted {
                            (2, Some(("job-000g00000000000m", backend_new)))
                        } else {
                            (40, Some(("job-000g00000000000a", backend_old)))
                        };
                        MockHttpResponse::json(
                            200,
                            "OK",
                            replica_pool_lookup_json_with_epoch_and_job(
                                "restart-cached.apps.rvisor.local",
                                "svc-restart-cached",
                                &ep_hex,
                                ver,
                                rep,
                            ),
                        )
                    }
                    "other-cached.apps.rvisor.local" => {
                        let ver = if is_restarted { 2 } else { 40 };
                        MockHttpResponse::json(
                            200,
                            "OK",
                            replica_pool_lookup_json_with_epoch_and_job(
                                "other-cached.apps.rvisor.local",
                                "svc-other-cached",
                                &ep_hex,
                                ver,
                                None,
                            ),
                        )
                    }
                    _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
                }
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("restart-tok");
    let dir = ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg)
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    );

    // Seed service and an unrelated cached entry in E1 at version 40.
    let res_before = dir
        .resolve_hostname("restart-cached.apps.rvisor.local")
        .expect("initial E1 v40 lookup");
    let _ = dir
        .resolve_hostname("other-cached.apps.rvisor.local")
        .expect("seed other cached host at E1 v40");
    assert_eq!(dir.directory_version(), 40);
    assert_eq!(dir.directory_restarts_observed(), 0);
    assert_eq!(
        res_before.pool.eligible_replicas(),
        vec![(JobId::new(1, 10), backend_old)]
    );

    // Simulate API restart: new epoch E2 with lower version 2 and a different replica set.
    epoch.set(SECOND_DIRECTORY_EPOCH_U64);
    let res_after = dir
        .refresh_hostname("restart-cached.apps.rvisor.local")
        .expect("post-restart E2 v2 lookup");
    assert!(
        Arc::ptr_eq(&res_before.pool, &res_after.pool),
        "live ServicePool must be preserved across epoch change so active leases survive"
    );
    assert_eq!(
        res_after.pool.eligible_replicas(),
        vec![(JobId::new(1, 20), backend_new)],
        "pool must reconcile to the new-epoch replica set"
    );
    assert_eq!(
        dir.cached_lookup("restart-cached.apps.rvisor.local")
            .expect("E2 v2 entry must be cached")
            .directory_version,
        2
    );
    assert!(
        dir.cached_lookup("other-cached.apps.rvisor.local")
            .is_none(),
        "stale old-epoch cache entries for other hosts must be cleared on epoch change"
    );
    assert_eq!(dir.directory_version(), 2);
    assert_eq!(dir.directory_restarts_observed(), 1);
}

#[test]
fn api_restart_releases_watched_cold_service_hold() {
    let backend_addr: SocketAddr = "127.0.0.1:41203".parse().unwrap();
    let epoch = Arc::new(MockDirectoryEpoch::new(DEFAULT_DIRECTORY_EPOCH_U64));
    let ready = Arc::new(AtomicBool::new(false));
    let poll0_gate = Arc::new(OneShotGate::new());
    let post_restart_hub = Arc::new(TimedGatedVersionHub::new(1));
    let post_restart_epochs: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));

    let epoch_bg = Arc::clone(&epoch);
    let ready_bg = Arc::clone(&ready);
    let poll0_gate_bg = Arc::clone(&poll0_gate);
    let hub_bg = Arc::clone(&post_restart_hub);
    let post_epochs_bg = Arc::clone(&post_restart_epochs);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        let is_restarted = epoch_bg.get() != DEFAULT_DIRECTORY_EPOCH_U64;
        let ep_hex = epoch_bg.hex();
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let ver = if is_restarted { hub_bg.version() } else { 40 };
                let rep = (is_restarted && ready_bg.load(Ordering::Acquire))
                    .then_some(("job-000g00000000000y", backend_addr));
                MockHttpResponse::json(
                    200,
                    "OK",
                    replica_pool_lookup_json_with_epoch_and_job(
                        "restart-cold.apps.rvisor.local",
                        "svc-restart-cold",
                        &ep_hex,
                        ver,
                        rep,
                    ),
                )
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                let ver = if is_restarted { hub_bg.version() } else { 40 };
                MockHttpResponse::wakeup_accepted(&ep_hex, ver)
            }
            ("GET", "/v1/internal/ingress/version") => {
                let after: u64 = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let timeout_ms: u64 = req
                    .query_param("timeout_ms")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(5_000);
                let req_epoch = req.query_param("epoch");
                if !is_restarted {
                    assert_eq!(after, 40, "pre-restart parked poll must use after=40");
                    assert_eq!(
                        req_epoch.as_deref(),
                        Some(DEFAULT_DIRECTORY_EPOCH),
                        "pre-restart parked poll must carry epoch=E1"
                    );
                    poll0_gate_bg.arrive_and_wait();
                    return MockHttpResponse::drop_connection();
                }
                post_epochs_bg.lock().unwrap().push(req_epoch);
                let ver = hub_bg.wait_after(after, timeout_ms);
                MockHttpResponse::version_ok(&ep_hex, ver)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _poll0_guard = ShutdownGateOnDrop(Arc::clone(&poll0_gate));
    let _hub_guard = ShutdownTimedHubOnDrop(Arc::clone(&post_restart_hub));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("restart-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(6),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    // Seed cold service at (E1, 40) and enter hold.
    let initial = dir
        .resolve_hostname("restart-cold.apps.rvisor.local")
        .expect("initial E1 v40 cold lookup");
    assert_eq!(dir.directory_version(), 40);
    let pool = Arc::clone(&initial.pool);

    let coord_h = Arc::clone(&coord);
    let pool_h = Arc::clone(&pool);
    let hold_thread = thread::spawn(move || {
        coord_h.acquire_or_hold(
            &pool_h,
            64,
            &RequestContext::from_client_addr("127.0.0.1:40000".parse().unwrap()),
        )
    });

    // Wait until the pre-restart version poll (`epoch=E1&after=40`) is parked at the mock.
    poll0_gate.wait_arrived(Duration::from_secs(5), "pre-restart after=40 poll parked");

    // Simulate API restart: drop the parked poll connection and serve E2 starting at v1.
    epoch.set(SECOND_DIRECTORY_EPOCH_U64);
    let restart_at = Instant::now();
    poll0_gate.release();

    // Wait for the watcher's first post-restart poll, then make the replica ready at (E2, 2).
    let (post_after, _) = post_restart_hub.wait_for_poll(0, Duration::from_secs(5));
    ready.store(true, Ordering::Release);
    post_restart_hub.set_version(2);

    let lease = hold_thread
        .join()
        .expect("join hold thread")
        .expect("hold must release promptly after API restart and E2 v2 readiness");
    let elapsed = restart_at.elapsed();
    assert_eq!(lease.addr(), backend_addr);
    drop(lease);
    assert!(
        elapsed < Duration::from_secs(4),
        "hold must release well before 6 s deadline; elapsed={elapsed:?}"
    );
    wakeup.watcher().stop();

    let arrivals = post_restart_hub.arrivals();
    assert!(
        !arrivals.is_empty(),
        "expected at least one version poll after restart"
    );
    assert!(
        arrivals.iter().all(|&(after, _)| after != 40),
        "no version request after restart may carry after=40; first={post_after}, arrivals={arrivals:?}"
    );
    let epochs = post_restart_epochs.lock().unwrap();
    assert!(
        epochs
            .iter()
            .all(|e| e.as_deref() == Some(SECOND_DIRECTORY_EPOCH)),
        "every post-restart version poll must carry epoch=E2; saw {epochs:?}"
    );
    assert_eq!(dir.directory_version(), 2);
    assert_eq!(dir.directory_restarts_observed(), 1);
}

#[test]
fn api_restart_seen_first_by_version_poll_resets_watcher() {
    let backend_addr: SocketAddr = "127.0.0.1:41204".parse().unwrap();
    let mock_epoch = Arc::new(MockDirectoryEpoch::new(DEFAULT_DIRECTORY_EPOCH_U64));
    let mock_version = Arc::new(AtomicU64::new(40));
    let ready = Arc::new(AtomicBool::new(false));
    let lookup_calls = Arc::new(AtomicUsize::new(0));
    let polls = Arc::new(GatedVersionPolls::new());
    let seen_queries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let epoch_bg = Arc::clone(&mock_epoch);
    let ver_bg = Arc::clone(&mock_version);
    let ready_bg = Arc::clone(&ready);
    let lookups_bg = Arc::clone(&lookup_calls);
    let polls_bg = Arc::clone(&polls);
    let queries_bg = Arc::clone(&seen_queries);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        let ep_hex = epoch_bg.hex();
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                lookups_bg.fetch_add(1, Ordering::AcqRel);
                let ver = ver_bg.load(Ordering::Acquire);
                let rep = ready_bg
                    .load(Ordering::Acquire)
                    .then_some(("job-000g00000000000z", backend_addr));
                MockHttpResponse::json(
                    200,
                    "OK",
                    replica_pool_lookup_json_with_epoch_and_job(
                        "poll-restart.apps.rvisor.local",
                        "svc-poll-restart",
                        &ep_hex,
                        ver,
                        rep,
                    ),
                )
            }
            ("POST", "/v1/internal/ingress/wakeup") => {
                let ver = ver_bg.load(Ordering::Acquire);
                MockHttpResponse::wakeup_accepted(&ep_hex, ver)
            }
            ("GET", "/v1/internal/ingress/version") => {
                queries_bg
                    .lock()
                    .unwrap()
                    .push(req.query.clone().unwrap_or_default());
                let after: u64 = req
                    .query_param("after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let answer = polls_bg.handle_poll(after);
                let answer_epoch = epoch_bg.hex();
                MockHttpResponse::version_ok(&answer_epoch, answer)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _polls_guard = ShutdownGatedPollsOnDrop(Arc::clone(&polls));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("restart-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(8),
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    wakeup.attach_coordinator(Arc::clone(&coord));

    let initial = dir
        .resolve_hostname("poll-restart.apps.rvisor.local")
        .expect("initial E1 v40 lookup");
    assert_eq!(dir.directory_version(), 40);
    let pool = Arc::clone(&initial.pool);

    let coord_h = Arc::clone(&coord);
    let pool_h = Arc::clone(&pool);
    let hold_thread = thread::spawn(move || {
        coord_h.acquire_or_hold(
            &pool_h,
            64,
            &RequestContext::from_client_addr("127.0.0.1:40000".parse().unwrap()),
        )
    });

    // Poll #0 parks with `epoch=E1` and `after=40`.
    let poll0_after = polls.wait_for_poll(0, Duration::from_secs(5));
    assert_eq!(poll0_after, 40);
    let poll0_query = seen_queries.lock().unwrap()[0].clone();
    assert!(
        poll0_query.contains(&format!("epoch={DEFAULT_DIRECTORY_EPOCH}"))
            && poll0_query.contains("after=40"),
        "poll #0 must carry epoch=E1 and after=40; got query={poll0_query:?}"
    );
    let lookups_before_restart = lookup_calls.load(Ordering::Acquire);

    // Restarted mock answers poll #0 at once with E2, version 3.
    let restart_at = Instant::now();
    mock_epoch.set(SECOND_DIRECTORY_EPOCH_U64);
    mock_version.store(3, Ordering::Release);
    polls.answer_poll(0, 3);

    // Watcher must reset, refresh the service in E2, and poll with `epoch=E2` and `after=3`.
    let poll1_after = polls.wait_for_poll(1, Duration::from_secs(5));
    assert_eq!(
        poll1_after, 3,
        "next poll after epoch-change restart must use new-epoch after=3"
    );
    assert!(
        lookup_calls.load(Ordering::Acquire) > lookups_before_restart,
        "watcher must refresh watched service after epoch-change restart"
    );
    assert_eq!(dir.directory_restarts_observed(), 1);
    assert_eq!(dir.directory_version(), 3);

    // Replica becomes ready in E2 at version 4; answering poll #1 releases the hold promptly.
    ready.store(true, Ordering::Release);
    mock_version.store(4, Ordering::Release);
    polls.answer_poll(1, 4);

    let lease = hold_thread
        .join()
        .expect("join hold thread")
        .expect("hold must release after E2 v4 readiness");
    let elapsed = restart_at.elapsed();
    assert_eq!(lease.addr(), backend_addr);
    drop(lease);
    assert!(
        elapsed < Duration::from_secs(4),
        "hold must release well before 8 s deadline; elapsed={elapsed:?}"
    );
    assert_eq!(dir.directory_version(), 4);
    assert_eq!(dir.directory_restarts_observed(), 1);
    wakeup.watcher().stop();

    let queries = seen_queries.lock().unwrap();
    assert!(
        queries.len() >= 2,
        "expected at least 2 version polls; got {queries:?}"
    );
    let e1_param = format!("epoch={DEFAULT_DIRECTORY_EPOCH}");
    let e2_param = format!("epoch={SECOND_DIRECTORY_EPOCH}");
    assert!(
        queries[0].contains(&e1_param) && queries[0].contains("after=40"),
        "poll #0 must carry E1 and after=40; queries={queries:?}"
    );
    for (idx, q) in queries.iter().enumerate().skip(1) {
        assert!(
            !q.contains(&e1_param),
            "later poll #{idx} must not carry old epoch E1; queries={queries:?}"
        );
        assert!(
            q.contains(&e2_param),
            "later poll #{idx} must carry new epoch E2; queries={queries:?}"
        );
    }
}

#[test]
fn out_of_order_answers_in_new_epoch_do_not_trigger_second_restart() {
    let backend_old: SocketAddr = "127.0.0.1:41205".parse().unwrap();
    let backend_v2: SocketAddr = "127.0.0.1:41206".parse().unwrap();
    let backend_v3: SocketAddr = "127.0.0.1:41207".parse().unwrap();
    let lookup_seq = Arc::new(AtomicUsize::new(0));
    let v2_gate = Arc::new(OneShotGate::new());

    let seq_bg = Arc::clone(&lookup_seq);
    let v2_gate_bg = Arc::clone(&v2_gate);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let n = seq_bg.fetch_add(1, Ordering::AcqRel);
                match n {
                    0 => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json_with_epoch_and_job(
                            "new-epoch.apps.rvisor.local",
                            "svc-new-epoch",
                            DEFAULT_DIRECTORY_EPOCH,
                            40,
                            Some(("job-000g00000000000a", backend_old)),
                        ),
                    ),
                    1 => {
                        // Lookup A gets E2 v2 and parks until Lookup B (E2 v3) applies.
                        v2_gate_bg.arrive_and_wait();
                        MockHttpResponse::json(
                            200,
                            "OK",
                            replica_pool_lookup_json_with_epoch_and_job(
                                "new-epoch.apps.rvisor.local",
                                "svc-new-epoch",
                                SECOND_DIRECTORY_EPOCH,
                                2,
                                Some(("job-000g00000000000m", backend_v2)),
                            ),
                        )
                    }
                    _ => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json_with_epoch_and_job(
                            "new-epoch.apps.rvisor.local",
                            "svc-new-epoch",
                            SECOND_DIRECTORY_EPOCH,
                            3,
                            Some(("job-000g00000000000y", backend_v3)),
                        ),
                    ),
                }
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _g = ShutdownGateOnDrop(Arc::clone(&v2_gate));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("restart-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg)
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));

    // Seed old epoch E1 at v40.
    let res_old = dir
        .resolve_hostname("new-epoch.apps.rvisor.local")
        .expect("seed E1 v40");
    assert_eq!(dir.directory_version(), 40);
    assert_eq!(dir.directory_restarts_observed(), 0);
    let pool = Arc::clone(&res_old.pool);

    // Lookup A parks at E2 v2.
    let dir_a = Arc::clone(&dir);
    let t_a = thread::spawn(move || dir_a.refresh_hostname("new-epoch.apps.rvisor.local"));
    v2_gate.wait_arrived(Duration::from_secs(5), "new-epoch v2 lookup parked");

    // Lookup B gets E2 v3, detects the epoch change, and applies v3.
    let res_b = dir
        .refresh_hostname("new-epoch.apps.rvisor.local")
        .expect("new-epoch v3 lookup");
    assert_eq!(dir.directory_restarts_observed(), 1);
    assert_eq!(dir.directory_version(), 3);
    assert_eq!(
        res_b.pool.eligible_replicas(),
        vec![(JobId::new(1, 30), backend_v3)]
    );

    // Release Lookup A (same epoch E2, lower version 2): no second restart, no downgrade.
    v2_gate.release();
    let res_a = t_a
        .join()
        .expect("join lookup A")
        .expect("lookup A still resolves");
    assert_eq!(
        dir.directory_restarts_observed(),
        1,
        "out-of-order same-epoch E2 v2 answer must not trigger a second restart"
    );
    assert_eq!(dir.directory_version(), 3);
    assert_eq!(
        res_a.pool.eligible_replicas(),
        vec![(JobId::new(1, 30), backend_v3)]
    );
    assert_eq!(
        pool.eligible_replicas(),
        vec![(JobId::new(1, 30), backend_v3)]
    );
    assert_eq!(
        dir.cached_lookup("new-epoch.apps.rvisor.local")
            .expect("v3 cache entry preserved")
            .directory_version,
        3
    );
}

#[test]
fn immediate_version_poll_does_not_spin_near_retry_deadline() {
    // Regression test for Finding 2: with one failing service (1 s retry cycle) beside one
    // healthy cold service against a version endpoint that always answers `v <= after`
    // immediately, the last 50 ms before each `next_retry_at` must not spin.
    let version_calls = Arc::new(AtomicUsize::new(0));
    let x_lookups = Arc::new(AtomicUsize::new(0));
    let fail_x = Arc::new(AtomicBool::new(false));
    let x_first_503 = Arc::new(OneShotGate::new());
    let first_poll = Arc::new(OneShotGate::new());

    let version_calls_bg = Arc::clone(&version_calls);
    let x_lookups_bg = Arc::clone(&x_lookups);
    let fail_x_bg = Arc::clone(&fail_x);
    let x_first_503_bg = Arc::clone(&x_first_503);
    let first_poll_bg = Arc::clone(&first_poll);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let host = req.query_param("host").unwrap_or_default();
                match host.as_str() {
                    "x-spin.apps.rvisor.local" => {
                        x_lookups_bg.fetch_add(1, Ordering::AcqRel);
                        if fail_x_bg.load(Ordering::Acquire) {
                            x_first_503_bg.signal_arrived();
                            return MockHttpResponse::json(
                                503,
                                "Service Unavailable",
                                r#"{"error":"temporarily_unavailable"}"#,
                            );
                        }
                        MockHttpResponse::json(
                            200,
                            "OK",
                            replica_pool_lookup_json(
                                "x-spin.apps.rvisor.local",
                                "svc-x-spin",
                                5,
                                None,
                            ),
                        )
                    }
                    "y-spin.apps.rvisor.local" => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json("y-spin.apps.rvisor.local", "svc-y-spin", 5, None),
                    ),
                    _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
                }
            }
            ("GET", "/v1/internal/ingress/version") => {
                if version_calls_bg.fetch_add(1, Ordering::AcqRel) == 0 {
                    first_poll_bg.signal_arrived();
                }
                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, 5)
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _g1 = ShutdownGateOnDrop(Arc::clone(&x_first_503));
    let _g2 = ShutdownGateOnDrop(Arc::clone(&first_poll));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("spin-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg.clone())
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));
    let watcher = DirectoryVersionWatcher::new(api_cfg, Arc::clone(&dir));

    let _ = dir
        .resolve_hostname("x-spin.apps.rvisor.local")
        .expect("seed X");
    let _ = dir
        .resolve_hostname("y-spin.apps.rvisor.local")
        .expect("seed Y");

    fail_x.store(true, Ordering::Release);
    watcher.watch("svc-x-spin", Instant::now() + Duration::from_secs(20));
    watcher.refresh_service("svc-x-spin");
    x_first_503.wait_arrived(Duration::from_secs(5), "X entered needs_retry");

    watcher.watch("svc-y-spin", Instant::now() + Duration::from_secs(20));
    watcher.refresh_service("svc-y-spin");
    first_poll.wait_arrived(Duration::from_secs(5), "Y started polling");

    // Measure over ~3 retry cycles (3.2 s).
    let polls_start = version_calls.load(Ordering::Acquire);
    let x_start = x_lookups.load(Ordering::Acquire);
    let window_start = Instant::now();
    thread::sleep(Duration::from_millis(3200));
    let polls_in_window = version_calls.load(Ordering::Acquire) - polls_start;
    let x_retries = x_lookups.load(Ordering::Acquire) - x_start;
    let elapsed = window_start.elapsed();
    watcher.stop();

    assert!(
        x_retries >= 2,
        "expected X to cross at least 2 retry cycles in {elapsed:?}, got {x_retries}"
    );
    // At <= 1 poll per 50 ms plus at most 1 extra boundary poll per retry cycle, keep a generous
    // slack that still catches any tight spin (~250-500 req per 50 ms window).
    let max_polls = (elapsed.as_millis() as usize / 50) + (x_retries * 2) + 10;
    assert!(
        polls_in_window <= max_polls,
        "version poll spun near retry deadline: {polls_in_window} polls in {elapsed:?} across {x_retries} retries (limit {max_polls})"
    );
}

fn single_job_lookup_json(
    hostname: &str,
    job_id: &str,
    version: u64,
    endpoint: SocketAddr,
) -> String {
    format!(
        r#"{{
            "routable": true,
            "hostname": "{hostname}",
            "directory_epoch": "{DEFAULT_DIRECTORY_EPOCH}",
            "directory_version": {version},
            "tenant_id": 100,
            "domain_kind": "platform_wildcard",
            "exposure_mode": "shared_proxy",
            "cert_id": 1,
            "cert_tenant_id": 100,
            "ownership_state": "platform_wildcard",
            "target": {{
                "kind": "single_job",
                "job_id": "{job_id}",
                "network_id": 7,
                "port": 8080,
                "tls_mode": "terminate",
                "endpoint": "{endpoint}"
            }}
        }}"#
    )
}

#[test]
fn replica_pool_service_ids_leave_out_a_resolved_single_job_route() {
    let endpoint: SocketAddr = "127.0.0.1:41212".parse().unwrap();
    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => MockHttpResponse::json(
                200,
                "OK",
                single_job_lookup_json(
                    "sj.apps.rvisor.local",
                    "job-000g00000000001b",
                    10,
                    endpoint,
                ),
            ),
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        ApiClientConfig::new(api_server.addr()).with_bearer_token("sj-tok"),
    ));
    // A replica pool may carry any name, including one that looks like a single-job key.
    dir.adopt_service_pool(Arc::new(ServicePool::new(
        "job:runner".into(),
        100,
        7,
        BalancingPolicy::RoundRobin,
        false,
    )))
    .expect("adopt");

    let resolved = dir
        .resolve_hostname("sj.apps.rvisor.local")
        .expect("single_job lookup");
    assert_eq!(resolved.service_id, "job:job-000g00000000001b");
    assert_eq!(dir.replica_pool_service_ids(), ["job:runner"]);
}

#[test]
fn stale_single_job_lookup_through_second_hostname_does_not_downgrade() {
    let endpoint_old: SocketAddr = "127.0.0.1:41210".parse().unwrap();
    let endpoint_new: SocketAddr = "127.0.0.1:41211".parse().unwrap();
    let sj1_seq = Arc::new(AtomicUsize::new(0));
    let sj2_gate = Arc::new(OneShotGate::new());

    let sj1_seq_bg = Arc::clone(&sj1_seq);
    let sj2_gate_bg = Arc::clone(&sj2_gate);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let host = req.query_param("host").unwrap_or_default();
                match host.as_str() {
                    "sj1.apps.rvisor.local" => {
                        let n = sj1_seq_bg.fetch_add(1, Ordering::AcqRel);
                        let (ver, ep) = if n == 0 {
                            (10, endpoint_old)
                        } else {
                            (11, endpoint_new)
                        };
                        MockHttpResponse::json(
                            200,
                            "OK",
                            single_job_lookup_json(
                                "sj1.apps.rvisor.local",
                                "job-000g00000000001a",
                                ver,
                                ep,
                            ),
                        )
                    }
                    "sj2.apps.rvisor.local" => {
                        sj2_gate_bg.arrive_and_wait();
                        MockHttpResponse::json(
                            200,
                            "OK",
                            single_job_lookup_json(
                                "sj2.apps.rvisor.local",
                                "job-000g00000000001a",
                                10,
                                endpoint_old,
                            ),
                        )
                    }
                    _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
                }
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _g = ShutdownGateOnDrop(Arc::clone(&sj2_gate));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("sj-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg)
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));

    let initial = dir
        .resolve_hostname("sj1.apps.rvisor.local")
        .expect("initial v10 single_job lookup");
    assert_eq!(initial.service_id, "job:job-000g00000000001a");
    let pool = Arc::clone(&initial.pool);
    assert_eq!(
        pool.eligible_replicas(),
        vec![(JobId::new(1, 42), endpoint_old)]
    );

    // Start stale v10 lookup on a second hostname for the same job BEFORE v11 is observed.
    let dir_bg = Arc::clone(&dir);
    let t_sj2 = thread::spawn(move || dir_bg.resolve_hostname("sj2.apps.rvisor.local"));
    sj2_gate.wait_arrived(Duration::from_secs(5), "stale sj2 v10 lookup parked");

    // Advance `job:job-000g00000000001a` to v11 with `endpoint_new`.
    let updated = dir
        .refresh_hostname("sj1.apps.rvisor.local")
        .expect("v11 single_job refresh");
    assert!(Arc::ptr_eq(&pool, &updated.pool));
    assert_eq!(
        pool.eligible_replicas(),
        vec![(JobId::new(1, 42), endpoint_new)]
    );

    // Release stale v10 lookup on `sj2`; must not downgrade pool or cache v10.
    sj2_gate.release();
    let sj2_res = t_sj2
        .join()
        .expect("join sj2 thread")
        .expect("sj2 resolves");
    assert_eq!(
        sj2_res.pool.eligible_replicas(),
        vec![(JobId::new(1, 42), endpoint_new)]
    );
    assert_eq!(
        pool.eligible_replicas(),
        vec![(JobId::new(1, 42), endpoint_new)],
        "stale v10 SingleJob answer via second hostname must not downgrade live pool"
    );
    assert_eq!(
        dir.cached_lookup("sj1.apps.rvisor.local")
            .unwrap()
            .directory_version,
        11
    );
    assert!(
        dir.cached_lookup("sj2.apps.rvisor.local").is_none(),
        "stale v10 SingleJob answer must not be cached"
    );
    assert_eq!(dir.directory_restarts_observed(), 0);
}

#[test]
fn stale_non_routable_lookup_after_newer_routable_is_not_cached() {
    let backend_addr: SocketAddr = "127.0.0.1:41212".parse().unwrap();
    let seq = Arc::new(AtomicUsize::new(0));
    let stale_neg_gate = Arc::new(OneShotGate::new());

    let seq_bg = Arc::clone(&seq);
    let gate_bg = Arc::clone(&stale_neg_gate);

    let non_routable_json = |version: u64| {
        format!(
            r#"{{
                "routable": false,
                "hostname": "neg.apps.rvisor.local",
                "directory_epoch": "{DEFAULT_DIRECTORY_EPOCH}",
                "directory_version": {version},
                "tenant_id": 100,
                "domain_kind": "platform_wildcard",
                "exposure_mode": "shared_proxy",
                "cert_id": 1,
                "cert_tenant_id": 100,
                "ownership_state": "platform_wildcard",
                "target": {{
                    "kind": "replica_pool",
                    "service_id": "svc-neg-gate",
                    "tenant_id": 100,
                    "network_id": 7,
                    "balancing_policy": "least_in_flight",
                    "scale_from_zero": false,
                    "drain_timeout_ms": 5000,
                    "replicas": []
                }}
            }}"#
        )
    };

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let n = seq_bg.fetch_add(1, Ordering::AcqRel);
                match n {
                    0 => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json(
                            "neg.apps.rvisor.local",
                            "svc-neg-gate",
                            10,
                            Some(backend_addr),
                        ),
                    ),
                    1 => {
                        // Park stale v10 `!routable` answer until v11 routable is applied.
                        gate_bg.arrive_and_wait();
                        MockHttpResponse::json(200, "OK", non_routable_json(10))
                    }
                    2 => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json(
                            "neg.apps.rvisor.local",
                            "svc-neg-gate",
                            11,
                            Some(backend_addr),
                        ),
                    ),
                    _ => MockHttpResponse::json(200, "OK", non_routable_json(12)),
                }
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _g = ShutdownGateOnDrop(Arc::clone(&stale_neg_gate));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("neg-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg)
            .with_ttls(Duration::from_secs(30), Duration::from_secs(30)),
    ));

    // Seed v10 routable.
    let _ = dir
        .resolve_hostname("neg.apps.rvisor.local")
        .expect("seed v10 routable");

    // Start stale v10 `!routable` lookup BEFORE v11 is observed.
    let dir_bg = Arc::clone(&dir);
    let t_neg = thread::spawn(move || dir_bg.refresh_hostname("neg.apps.rvisor.local"));
    stale_neg_gate.wait_arrived(Duration::from_secs(5), "stale v10 !routable lookup parked");

    // Apply v11 routable, then evict the hostname entry from `by_host` to prove the per-service
    // `applied_version_by_service` rule (not just `by_host`) blocks caching the stale `!routable`.
    let _ = dir
        .refresh_hostname("neg.apps.rvisor.local")
        .expect("apply v11 routable");
    assert_eq!(dir.directory_version(), 11);
    dir.invalidate_hostname("neg.apps.rvisor.local");
    assert!(
        dir.resolve_hostname_cached("neg.apps.rvisor.local")
            .is_none()
    );

    // Release stale v10 `!routable` lookup: must NOT populate negative cache.
    stale_neg_gate.release();
    assert_eq!(
        t_neg.join().expect("join stale !routable thread").err(),
        Some(IngressResolveError::NotFound)
    );
    assert!(
        dir.resolve_hostname_cached("neg.apps.rvisor.local")
            .is_none(),
        "stale v10 !routable answer must not be cached when svc-neg-gate is at v11"
    );
    assert_eq!(dir.directory_restarts_observed(), 0);

    // A newer v12 `!routable` answer IS cached normally.
    assert_eq!(
        dir.resolve_hostname("neg.apps.rvisor.local").err(),
        Some(IngressResolveError::NotFound)
    );
    assert!(matches!(
        dir.resolve_hostname_cached("neg.apps.rvisor.local"),
        Some(Err(IngressResolveError::NotFound))
    ));
    assert_eq!(dir.directory_version(), 12);
}

#[test]
fn out_of_order_answers_are_not_a_restart() {
    // Same epoch, lower version: an old in-flight answer arriving after a newer version in the
    // same epoch must not reset the directory or overwrite the pool or cache.
    // 1. R1 starts and parks before the mock reads the directory state.
    // 2. R2 is served immediately at (E1, 10) (no replicas), and its answer is parked.
    // 3. The directory advances in the same epoch E1 to version 11 (ready replica). R1 is
    //    released, answered with (E1, 11), and applied first.
    // 4. R2's parked (E1, 10) answer is released: same epoch, lower version -> no reset, pool and
    //    cache untouched at v11.
    let backend_v11: SocketAddr = "127.0.0.1:41211".parse().unwrap();
    let mock_version = Arc::new(AtomicU64::new(10));
    let lookup_seq = Arc::new(AtomicUsize::new(0));
    let r1_before_serve = Arc::new(OneShotGate::new());
    let r2_answer_parked = Arc::new(OneShotGate::new());

    let ver_bg = Arc::clone(&mock_version);
    let seq_bg = Arc::clone(&lookup_seq);
    let r1_gate_bg = Arc::clone(&r1_before_serve);
    let r2_gate_bg = Arc::clone(&r2_answer_parked);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let n = seq_bg.fetch_add(1, Ordering::AcqRel);
                match n {
                    0 => {
                        // R1: parked before the mock reads the version / answers.
                        r1_gate_bg.arrive_and_wait();
                        let ver = ver_bg.load(Ordering::Acquire);
                        let rep = (ver >= 11).then_some(("job-000g00000000000b", backend_v11));
                        MockHttpResponse::json(
                            200,
                            "OK",
                            replica_pool_lookup_json_with_job(
                                "ooo-restart.apps.rvisor.local",
                                "svc-ooo-restart",
                                ver,
                                rep,
                            ),
                        )
                    }
                    1 => {
                        // R2: served at once at (E1, 10), then its answer is parked.
                        let ver = ver_bg.load(Ordering::Acquire);
                        let body = replica_pool_lookup_json_with_job(
                            "ooo-restart.apps.rvisor.local",
                            "svc-ooo-restart",
                            ver,
                            None,
                        );
                        r2_gate_bg.arrive_and_wait();
                        MockHttpResponse::json(200, "OK", body)
                    }
                    _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
                }
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _g1 = ShutdownGateOnDrop(Arc::clone(&r1_before_serve));
    let _g2 = ShutdownGateOnDrop(Arc::clone(&r2_answer_parked));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("ooo-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg)
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));

    // Step 1: R1 parks before the mock answers it.
    let dir_r1 = Arc::clone(&dir);
    let t_r1 = thread::spawn(move || dir_r1.refresh_hostname("ooo-restart.apps.rvisor.local"));
    r1_before_serve.wait_arrived(Duration::from_secs(5), "R1 arrived and parked before serve");

    // Step 2: R2 is served at (E1, 10), and its answer is parked.
    let dir_r2 = Arc::clone(&dir);
    let t_r2 = thread::spawn(move || dir_r2.refresh_hostname("ooo-restart.apps.rvisor.local"));
    r2_answer_parked.wait_arrived(Duration::from_secs(5), "R2 served at v10 and answer parked");

    // Step 3: Version moves to 11 in the same epoch with a ready replica; R1 applies first.
    mock_version.store(11, Ordering::Release);
    r1_before_serve.release();
    let res_r1 = t_r1
        .join()
        .expect("join R1")
        .expect("R1 must resolve at v11");
    assert_eq!(dir.directory_version(), 11);
    assert_eq!(dir.directory_restarts_observed(), 0);
    assert_eq!(
        res_r1.pool.eligible_replicas(),
        vec![(JobId::new(1, 11), backend_v11)]
    );

    // Step 4: Release R2's parked (E1, 10) answer.
    r2_answer_parked.release();
    let res_r2 = t_r2
        .join()
        .expect("join R2")
        .expect("R2 still resolves against live pool");

    assert_eq!(
        dir.directory_restarts_observed(),
        0,
        "same-epoch lower version must not declare a restart"
    );
    assert_eq!(
        dir.directory_version(),
        11,
        "directory_version must stay 11 after stale R2 v10 answer arrives"
    );
    assert!(Arc::ptr_eq(&res_r1.pool, &res_r2.pool));
    assert_eq!(
        res_r1.pool.eligible_replicas(),
        vec![(JobId::new(1, 11), backend_v11)],
        "pool must keep the v11 ready replica"
    );
    let cached = dir
        .cached_lookup("ooo-restart.apps.rvisor.local")
        .expect("v11 cache entry must remain present");
    assert_eq!(
        cached.directory_version, 11,
        "cache entry must still be the v11 one"
    );
}

#[test]
fn epoch_change_with_higher_version_resets_directory_and_reconciles_service() {
    let backend_old: SocketAddr = "127.0.0.1:41220".parse().unwrap();
    let backend_new: SocketAddr = "127.0.0.1:41221".parse().unwrap();
    let backend_other: SocketAddr = "127.0.0.1:41222".parse().unwrap();
    let epoch = Arc::new(MockDirectoryEpoch::new(DEFAULT_DIRECTORY_EPOCH_U64));
    let epoch_bg = Arc::clone(&epoch);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let host = req.query_param("host").unwrap_or_default();
                let is_e2 = epoch_bg.get() == SECOND_DIRECTORY_EPOCH_U64;
                let ep_hex = epoch_bg.hex();
                match host.as_str() {
                    "higher-epoch.apps.rvisor.local" => {
                        let (ver, rep) = if is_e2 {
                            (50, Some(("job-000g00000000000m", backend_new)))
                        } else {
                            (10, Some(("job-000g00000000000a", backend_old)))
                        };
                        MockHttpResponse::json(
                            200,
                            "OK",
                            replica_pool_lookup_json_with_epoch_and_job(
                                "higher-epoch.apps.rvisor.local",
                                "svc-higher-epoch",
                                &ep_hex,
                                ver,
                                rep,
                            ),
                        )
                    }
                    "other-higher.apps.rvisor.local" => {
                        let (ver, rep) = if is_e2 {
                            // Lower than E1's v10, proving `applied_version_by_service` was cleared.
                            (5, Some(("job-000g00000000000s", backend_other)))
                        } else {
                            (10, None)
                        };
                        MockHttpResponse::json(
                            200,
                            "OK",
                            replica_pool_lookup_json_with_epoch_and_job(
                                "other-higher.apps.rvisor.local",
                                "svc-other-higher",
                                &ep_hex,
                                ver,
                                rep,
                            ),
                        )
                    }
                    _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
                }
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("epoch-tok");
    let dir = ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg)
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    );

    // Seed both hosts in E1 at version 10.
    let res_before = dir
        .resolve_hostname("higher-epoch.apps.rvisor.local")
        .expect("seed E1 v10");
    let other_before = dir
        .resolve_hostname("other-higher.apps.rvisor.local")
        .expect("seed other host at E1 v10");
    assert_eq!(dir.directory_version(), 10);
    assert_eq!(dir.directory_restarts_observed(), 0);
    assert_eq!(
        res_before.pool.eligible_replicas(),
        vec![(JobId::new(1, 10), backend_old)]
    );

    // Switch to E2 with a HIGHER version (50 > 10): must still reset and reconcile.
    epoch.set(SECOND_DIRECTORY_EPOCH_U64);
    let res_after = dir
        .refresh_hostname("higher-epoch.apps.rvisor.local")
        .expect("E2 v50 lookup");
    assert!(
        Arc::ptr_eq(&res_before.pool, &res_after.pool),
        "live ServicePool must survive epoch change"
    );
    assert_eq!(
        res_after.pool.eligible_replicas(),
        vec![(JobId::new(1, 20), backend_new)],
        "cached service must reconcile to E2's replica set"
    );
    assert_eq!(
        dir.cached_lookup("higher-epoch.apps.rvisor.local")
            .expect("E2 v50 entry cached")
            .directory_version,
        50
    );
    assert!(
        dir.cached_lookup("other-higher.apps.rvisor.local")
            .is_none(),
        "stale E1 cache entry for other host must be cleared on higher-version epoch change"
    );
    assert_eq!(dir.directory_version(), 50);
    assert_eq!(dir.directory_restarts_observed(), 1);

    // Confirm `applied_version_by_service` was cleared: E2 v5 (< E1's v10) applies to other host.
    let other_after = dir
        .resolve_hostname("other-higher.apps.rvisor.local")
        .expect("resolve other host in E2 at v5");
    assert!(Arc::ptr_eq(&other_before.pool, &other_after.pool));
    assert_eq!(
        other_after.pool.eligible_replicas(),
        vec![(JobId::new(1, 25), backend_other)]
    );
    assert_eq!(dir.directory_restarts_observed(), 1);
}

#[test]
fn missing_and_malformed_directory_epoch_rejected_at_every_site() {
    const BAD_EPOCHS: [(&str, Option<&str>); 5] = [
        ("missing", None),
        ("15_digits", Some("0123456789abcde")),
        ("17_digits", Some("0123456789abcdef0")),
        ("uppercase", Some("0123456789ABCDEF")),
        ("non_hex", Some("0123456789abcdeg")),
    ];

    let epoch_field = |ep: Option<&str>| -> String {
        match ep {
            Some(s) => format!(r#""directory_epoch":"{s}","#),
            None => String::new(),
        }
    };

    // 1. Lookup 200 answers without / with malformed directory_epoch.
    for (label, bad_ep) in BAD_EPOCHS {
        let ep_part = epoch_field(bad_ep);
        let body = format!(
            r#"{{
                "routable": true,
                "hostname": "bad-lookup.apps.rvisor.local",
                {ep_part}
                "directory_version": 20,
                "tenant_id": 100,
                "domain_kind": "platform_wildcard",
                "exposure_mode": "shared_proxy",
                "cert_id": 1,
                "cert_tenant_id": 100,
                "ownership_state": "platform_wildcard",
                "target": {{
                    "kind": "replica_pool",
                    "service_id": "svc-bad-lookup",
                    "tenant_id": 100,
                    "network_id": 7,
                    "balancing_policy": "least_in_flight",
                    "scale_from_zero": false,
                    "drain_timeout_ms": 5000,
                    "replicas": [{{ "job_id": "job-000g00000000000a", "endpoint": "127.0.0.1:41230", "state": "healthy" }}]
                }}
            }}"#
        );
        let api_server = MockApiServer::start(Arc::new(move |_req| {
            MockHttpResponse::json(200, "OK", body.clone())
        }));
        let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
            api_server.addr(),
        )));

        let raw_err = dir
            .lookup_raw("bad-lookup.apps.rvisor.local")
            .expect_err(&format!("lookup 200 ({label}) must fail"));
        assert!(
            matches!(raw_err, ApiClientError::InvalidResponse(_)),
            "lookup 200 ({label}): expected InvalidResponse, got {raw_err:?}"
        );
        assert_eq!(
            dir.resolve_hostname("bad-lookup.apps.rvisor.local").err(),
            Some(IngressResolveError::Unavailable),
            "lookup 200 ({label}) must map to Unavailable"
        );
        assert!(
            dir.cached_lookup("bad-lookup.apps.rvisor.local").is_none(),
            "lookup 200 ({label}) must not cache a routable entry"
        );
        assert!(
            dir.resolve_hostname_cached("bad-lookup.apps.rvisor.local")
                .is_none(),
            "lookup 200 ({label}) must not populate hostname cache"
        );
        assert_eq!(dir.directory_version(), 0);
    }

    // 2. Lookup error envelopes carrying directory_version without / with malformed directory_epoch.
    for (label, bad_ep) in BAD_EPOCHS {
        let ep_part = epoch_field(bad_ep);
        let body = format!(r#"{{"error":"not_found",{ep_part}"directory_version":20}}"#);
        let api_server = MockApiServer::start(Arc::new(move |_req| {
            MockHttpResponse::json(404, "Not Found", body.clone())
        }));
        let dir = ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(ApiClientConfig::new(
            api_server.addr(),
        )));

        let raw_err = dir
            .lookup_raw("bad-err.apps.rvisor.local")
            .expect_err(&format!("lookup 404 ({label}) must fail"));
        assert!(
            matches!(raw_err, ApiClientError::InvalidResponse(_)),
            "lookup 404 ({label}): expected InvalidResponse, got {raw_err:?}"
        );
        assert_eq!(
            dir.resolve_hostname("bad-err.apps.rvisor.local").err(),
            Some(IngressResolveError::Unavailable),
            "lookup 404 ({label}) must fail closed as Unavailable, not NotFound"
        );
        assert!(
            dir.resolve_hostname_cached("bad-err.apps.rvisor.local")
                .is_none(),
            "lookup 404 ({label}) must not populate negative cache"
        );
        assert_eq!(dir.directory_version(), 0);
    }

    // 3. Wake 202 answers without / with malformed directory_epoch: wakeup_service returns
    //    InvalidResponse and a held request fails immediately with WakeupFailed (matching
    //    malformed directory_version).
    for (label, bad_ep) in BAD_EPOCHS {
        let ep_part = epoch_field(bad_ep);
        let wake_body = format!(r#"{{{ep_part}"directory_version":20}}"#);
        let api_server = MockApiServer::start(Arc::new(move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/v1/ingress/lookup") => MockHttpResponse::json(
                    200,
                    "OK",
                    replica_pool_lookup_json(
                        "bad-wake.apps.rvisor.local",
                        "svc-bad-wake",
                        10,
                        None,
                    ),
                ),
                ("POST", "/v1/internal/ingress/wakeup") => {
                    MockHttpResponse::json(202, "Accepted", wake_body.clone())
                }
                _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
            }
        }));
        let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("bad-wake-tok");
        let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
            api_cfg.clone(),
        )));
        let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(4),
                ..ScaleFromZeroConfig::default()
            },
            wakeup.clone(),
        ));
        wakeup.attach_coordinator(Arc::clone(&coord));

        let initial = dir
            .resolve_hostname("bad-wake.apps.rvisor.local")
            .expect("seed cold service at v10");
        let err = wakeup
            .wakeup_service(
                "svc-bad-wake",
                WakeDemand {
                    queued: 1,
                    wait: Duration::from_secs(2),
                },
            )
            .expect_err(&format!("wake 202 ({label}) must fail"));
        assert!(
            matches!(err, ApiClientError::InvalidResponse(_)),
            "wake 202 ({label}): expected InvalidResponse, got {err:?}"
        );
        assert_eq!(dir.directory_version(), 10);

        let hold_err = match coord.acquire_or_hold(
            &initial.pool,
            64,
            &RequestContext::from_client_addr("127.0.0.1:40000".parse().unwrap()),
        ) {
            Err(e) => e,
            Ok(_) => panic!("held request on bad wake 202 ({label}) must fail"),
        };
        assert!(
            matches!(hold_err, ScaleFromZeroError::WakeupFailed(_)),
            "held request on bad wake 202 ({label}): expected WakeupFailed, got {hold_err:?}"
        );
        assert_eq!(dir.directory_version(), 10);
        wakeup.watcher().stop();
    }

    // 4. Version poll 200 answers without / with malformed directory_epoch: rejected by the
    //    watcher (same path as malformed directory_version), directory_version does not advance,
    //    the held request keeps waiting through backoff, and releases once a valid refresh runs.
    let handles: Vec<_> = BAD_EPOCHS
        .into_iter()
        .enumerate()
        .map(|(idx, (label, bad_ep))| {
            let ep_part = epoch_field(bad_ep);
            thread::spawn(move || {
                let backend_addr: SocketAddr =
                    format!("127.0.0.1:{}", 41240 + idx).parse().unwrap();
                let bad_version_body = format!(r#"{{{ep_part}"directory_version":11}}"#);
                let bad_poll_served = Arc::new(AtomicBool::new(false));
                let poll0_gate = Arc::new(OneShotGate::new());
                let post_backoff_lookup_gate = Arc::new(OneShotGate::new());
                let version_when_lookup_arrived = Arc::new(AtomicU64::new(u64::MAX));
                let restarts_when_lookup_arrived = Arc::new(AtomicU64::new(u64::MAX));

                let dir_slot: Arc<Mutex<Option<Arc<ApiIngressDirectory>>>> =
                    Arc::new(Mutex::new(None));

                let bad_served_bg = Arc::clone(&bad_poll_served);
                let poll0_gate_bg = Arc::clone(&poll0_gate);
                let post_lookup_gate_bg = Arc::clone(&post_backoff_lookup_gate);
                let ver_obs_bg = Arc::clone(&version_when_lookup_arrived);
                let restarts_obs_bg = Arc::clone(&restarts_when_lookup_arrived);
                let dir_slot_bg = Arc::clone(&dir_slot);

                let api_server = MockApiServer::start(Arc::new(move |req| {
                    match (req.method.as_str(), req.path.as_str()) {
                        ("GET", "/v1/ingress/lookup") => {
                            if bad_served_bg.load(Ordering::Acquire) {
                                if let Some(d) = dir_slot_bg.lock().unwrap().as_ref() {
                                    ver_obs_bg.store(d.directory_version(), Ordering::Release);
                                    restarts_obs_bg
                                        .store(d.directory_restarts_observed(), Ordering::Release);
                                }
                                post_lookup_gate_bg.signal_arrived();
                                MockHttpResponse::json(
                                    200,
                                    "OK",
                                    replica_pool_lookup_json(
                                        "bad-ver.apps.rvisor.local",
                                        "svc-bad-ver",
                                        11,
                                        Some(backend_addr),
                                    ),
                                )
                            } else {
                                MockHttpResponse::json(
                                    200,
                                    "OK",
                                    replica_pool_lookup_json(
                                        "bad-ver.apps.rvisor.local",
                                        "svc-bad-ver",
                                        10,
                                        None,
                                    ),
                                )
                            }
                        }
                        ("POST", "/v1/internal/ingress/wakeup") => {
                            MockHttpResponse::wakeup_accepted(DEFAULT_DIRECTORY_EPOCH, 10)
                        }
                        ("GET", "/v1/internal/ingress/version") => {
                            if !bad_served_bg.swap(true, Ordering::AcqRel) {
                                poll0_gate_bg.arrive_and_wait();
                                MockHttpResponse::json(200, "OK", bad_version_body.clone())
                            } else {
                                MockHttpResponse::version_ok(DEFAULT_DIRECTORY_EPOCH, 11)
                            }
                        }
                        _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
                    }
                }));
                let _g1 = ShutdownGateOnDrop(Arc::clone(&poll0_gate));
                let _g2 = ShutdownGateOnDrop(Arc::clone(&post_backoff_lookup_gate));

                let api_cfg =
                    ApiClientConfig::new(api_server.addr()).with_bearer_token("bad-ver-tok");
                let dir = Arc::new(ApiIngressDirectory::new(
                    ApiIngressDirectoryConfig::new(api_cfg.clone())
                        .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
                ));
                *dir_slot.lock().unwrap() = Some(Arc::clone(&dir));
                let wakeup = Arc::new(ApiReplicaWakeup::new(api_cfg, Arc::clone(&dir)));
                let coord = Arc::new(ScaleFromZeroCoordinator::new(
                    ScaleFromZeroConfig {
                        cold_start_timeout: Duration::from_secs(8),
                        ..ScaleFromZeroConfig::default()
                    },
                    wakeup.clone(),
                ));
                wakeup.attach_coordinator(Arc::clone(&coord));

                let initial = dir
                    .resolve_hostname("bad-ver.apps.rvisor.local")
                    .expect("seed cold service at v10");
                let pool = Arc::clone(&initial.pool);
                let coord_h = Arc::clone(&coord);
                let hold_thread = thread::spawn(move || {
                    coord_h.acquire_or_hold(
                        &pool,
                        64,
                        &RequestContext::from_client_addr("127.0.0.1:40000".parse().unwrap()),
                    )
                });

                poll0_gate.wait_arrived(
                    Duration::from_secs(5),
                    &format!("version poll #0 ({label}) parked"),
                );
                poll0_gate.release();

                post_backoff_lookup_gate.wait_arrived(
                    Duration::from_secs(5),
                    &format!("post-backoff refresh lookup ({label})"),
                );
                assert_eq!(
                    version_when_lookup_arrived.load(Ordering::Acquire),
                    10,
                    "version poll ({label}) must be rejected and NOT advance directory_version before refresh"
                );
                assert_eq!(
                    restarts_when_lookup_arrived.load(Ordering::Acquire),
                    0,
                    "version poll ({label}) must not trigger a restart"
                );

                let lease = hold_thread
                    .join()
                    .expect("join hold thread")
                    .unwrap_or_else(|err| {
                        panic!("hold ({label}) must keep waiting and release on valid refresh: {err:?}")
                    });
                assert_eq!(lease.addr(), backend_addr);
                drop(lease);
                wakeup.watcher().stop();
            })
        })
        .collect();

    for h in handles {
        h.join().expect("join bad version poll case");
    }
}

#[test]
fn alternating_epochs_bound_watcher_poll_rate() {
    // Sub-case A: every single HTTP answer (version poll AND lookup) alternates E1 <-> E2.
    // Sub-case B: every version poll alternates E1 <-> E2 and the follow-up lookup answers in the
    // same epoch, so `watcher_loop` loops directly through `WatcherStep::Poll` on every flip and
    // exercises the 50 ms floor on epoch-change polls that bring no ready replica.
    let run_case = |flip_on_lookup: bool| {
        let version_calls = Arc::new(AtomicUsize::new(0));
        let lookup_calls = Arc::new(AtomicUsize::new(0));
        let alternate = Arc::new(AtomicBool::new(false));
        let current_epoch = Arc::new(MockDirectoryEpoch::new(DEFAULT_DIRECTORY_EPOCH_U64));
        let first_poll = Arc::new(OneShotGate::new());

        let version_calls_bg = Arc::clone(&version_calls);
        let lookup_calls_bg = Arc::clone(&lookup_calls);
        let alternate_bg = Arc::clone(&alternate);
        let epoch_bg = Arc::clone(&current_epoch);
        let first_poll_bg = Arc::clone(&first_poll);

        let flip = |ep: &MockDirectoryEpoch| -> String {
            let next = if ep.get() == DEFAULT_DIRECTORY_EPOCH_U64 {
                SECOND_DIRECTORY_EPOCH_U64
            } else {
                DEFAULT_DIRECTORY_EPOCH_U64
            };
            ep.set(next);
            ep.hex()
        };

        let api_server = MockApiServer::start(Arc::new(move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/v1/ingress/lookup") => {
                    lookup_calls_bg.fetch_add(1, Ordering::AcqRel);
                    let ep = if flip_on_lookup && alternate_bg.load(Ordering::Acquire) {
                        flip(&epoch_bg)
                    } else {
                        epoch_bg.hex()
                    };
                    MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json_with_epoch_and_job(
                            "alt-epoch.apps.rvisor.local",
                            "svc-alt-epoch",
                            &ep,
                            10,
                            None,
                        ),
                    )
                }
                ("GET", "/v1/internal/ingress/version") => {
                    if version_calls_bg.fetch_add(1, Ordering::AcqRel) == 0 {
                        first_poll_bg.signal_arrived();
                    }
                    let ep = if alternate_bg.load(Ordering::Acquire) {
                        flip(&epoch_bg)
                    } else {
                        epoch_bg.hex()
                    };
                    MockHttpResponse::version_ok(&ep, 10)
                }
                _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
            }
        }));
        let _g = ShutdownGateOnDrop(Arc::clone(&first_poll));

        let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("alt-tok");
        let dir = Arc::new(ApiIngressDirectory::new(
            ApiIngressDirectoryConfig::new(api_cfg.clone())
                .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
        ));
        let watcher = DirectoryVersionWatcher::new(api_cfg, Arc::clone(&dir));

        let _ = dir
            .resolve_hostname("alt-epoch.apps.rvisor.local")
            .expect("seed cold service");
        watcher.watch("svc-alt-epoch", Instant::now() + Duration::from_secs(20));
        watcher.refresh_service("svc-alt-epoch");
        first_poll.wait_arrived(Duration::from_secs(5), "alternating epoch watcher started");

        alternate.store(true, Ordering::Release);
        let polls_start = version_calls.load(Ordering::Acquire);
        let lookups_start = lookup_calls.load(Ordering::Acquire);
        let restarts_start = dir.directory_restarts_observed();
        let window_start = Instant::now();
        thread::sleep(Duration::from_secs(1));
        let elapsed = window_start.elapsed();
        let polls_in_window = version_calls.load(Ordering::Acquire) - polls_start;
        let lookups_in_window = lookup_calls.load(Ordering::Acquire) - lookups_start;
        let restarts_in_window = dir.directory_restarts_observed() - restarts_start;
        watcher.stop();

        assert!(
            restarts_in_window >= 2,
            "flip_on_lookup={flip_on_lookup}: expected alternating epochs to increment restart counter over {elapsed:?}, got {restarts_in_window}"
        );
        // 50 ms floor per epoch-change cycle without progress -> at most ~20 cycles/s.
        let max_polls = (elapsed.as_millis() as usize / 50) + 10;
        let max_lookups = ((elapsed.as_millis() as usize / 50) * 2) + 12;
        if !flip_on_lookup {
            assert!(
                polls_in_window >= 2,
                "expected multiple epoch-flip version polls in {elapsed:?}, got {polls_in_window}"
            );
        }
        assert!(
            polls_in_window <= max_polls,
            "flip_on_lookup={flip_on_lookup}: alternating epochs spun version polls: {polls_in_window} polls in {elapsed:?} (limit {max_polls})"
        );
        assert!(
            lookups_in_window <= max_lookups,
            "flip_on_lookup={flip_on_lookup}: alternating epochs spun lookups: {lookups_in_window} lookups in {elapsed:?} (limit {max_lookups})"
        );
    };

    let t_both = thread::spawn(move || run_case(true));
    let t_poll = thread::spawn(move || run_case(false));
    t_both.join().expect("join alternating-all case");
    t_poll.join().expect("join alternating-poll case");
}

#[test]
fn late_old_epoch_answer_flips_and_recovers_to_new_epoch() {
    let backend_e1_v10: SocketAddr = "127.0.0.1:41250".parse().unwrap();
    let backend_e1_v11: SocketAddr = "127.0.0.1:41251".parse().unwrap();
    let backend_e2_v2: SocketAddr = "127.0.0.1:41252".parse().unwrap();
    let backend_e2_v3: SocketAddr = "127.0.0.1:41253".parse().unwrap();
    let lookup_seq = Arc::new(AtomicUsize::new(0));
    let late_e1_gate = Arc::new(OneShotGate::new());

    let seq_bg = Arc::clone(&lookup_seq);
    let gate_bg = Arc::clone(&late_e1_gate);

    let api_server = MockApiServer::start(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/ingress/lookup") => {
                let n = seq_bg.fetch_add(1, Ordering::AcqRel);
                match n {
                    0 => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json_with_epoch_and_job(
                            "late-flip.apps.rvisor.local",
                            "svc-late-flip",
                            DEFAULT_DIRECTORY_EPOCH,
                            10,
                            Some(("job-000g00000000000a", backend_e1_v10)),
                        ),
                    ),
                    1 => {
                        // In-flight E1 v11 answer parked until E2 v2 is adopted.
                        gate_bg.arrive_and_wait();
                        MockHttpResponse::json(
                            200,
                            "OK",
                            replica_pool_lookup_json_with_epoch_and_job(
                                "late-flip.apps.rvisor.local",
                                "svc-late-flip",
                                DEFAULT_DIRECTORY_EPOCH,
                                11,
                                Some(("job-000g00000000000b", backend_e1_v11)),
                            ),
                        )
                    }
                    2 => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json_with_epoch_and_job(
                            "late-flip.apps.rvisor.local",
                            "svc-late-flip",
                            SECOND_DIRECTORY_EPOCH,
                            2,
                            Some(("job-000g00000000000m", backend_e2_v2)),
                        ),
                    ),
                    _ => MockHttpResponse::json(
                        200,
                        "OK",
                        replica_pool_lookup_json_with_epoch_and_job(
                            "late-flip.apps.rvisor.local",
                            "svc-late-flip",
                            SECOND_DIRECTORY_EPOCH,
                            3,
                            Some(("job-000g00000000000y", backend_e2_v3)),
                        ),
                    ),
                }
            }
            _ => MockHttpResponse::json(404, "Not Found", r#"{"error":"not_found"}"#),
        }
    }));
    let _g = ShutdownGateOnDrop(Arc::clone(&late_e1_gate));

    let api_cfg = ApiClientConfig::new(api_server.addr()).with_bearer_token("flip-tok");
    let dir = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(api_cfg)
            .with_ttls(Duration::from_secs(30), Duration::from_secs(1)),
    ));

    // Step 1: Seed E1 v10.
    let res0 = dir
        .resolve_hostname("late-flip.apps.rvisor.local")
        .expect("seed E1 v10");
    assert_eq!(dir.directory_version(), 10);
    assert_eq!(dir.directory_restarts_observed(), 0);
    let pool = Arc::clone(&res0.pool);

    // Step 2: Start an E1 v11 lookup and park its answer.
    let dir_bg = Arc::clone(&dir);
    let t_old = thread::spawn(move || dir_bg.refresh_hostname("late-flip.apps.rvisor.local"));
    late_e1_gate.wait_arrived(Duration::from_secs(5), "in-flight E1 v11 answer parked");

    // Step 3: Adopt E2 v2 (counter 1).
    let res_e2 = dir
        .refresh_hostname("late-flip.apps.rvisor.local")
        .expect("adopt E2 v2");
    assert!(Arc::ptr_eq(&pool, &res_e2.pool));
    assert_eq!(dir.directory_restarts_observed(), 1);
    assert_eq!(dir.directory_version(), 2);
    assert_eq!(
        pool.eligible_replicas(),
        vec![(JobId::new(1, 20), backend_e2_v2)]
    );

    // Step 4: Release the parked E1 v11 answer: documented flip back to E1 (counter 2).
    late_e1_gate.release();
    let res_old = t_old
        .join()
        .expect("join late E1 lookup")
        .expect("late E1 lookup resolves");
    assert!(Arc::ptr_eq(&pool, &res_old.pool));
    assert_eq!(dir.directory_restarts_observed(), 2);
    assert_eq!(dir.directory_version(), 11);
    assert_eq!(
        pool.eligible_replicas(),
        vec![(JobId::new(1, 11), backend_e1_v11)]
    );

    // Step 5: Next E2 answer flips forward again (counter 3) and pool ends on E2's replica set.
    let res_e2_next = dir
        .refresh_hostname("late-flip.apps.rvisor.local")
        .expect("recover to E2 v3");
    assert!(Arc::ptr_eq(&pool, &res_e2_next.pool));
    assert_eq!(dir.directory_restarts_observed(), 3);
    assert_eq!(dir.directory_version(), 3);
    assert_eq!(
        pool.eligible_replicas(),
        vec![(JobId::new(1, 30), backend_e2_v3)]
    );
}
