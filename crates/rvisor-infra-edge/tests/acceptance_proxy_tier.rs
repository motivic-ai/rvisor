#![forbid(unsafe_code)]

//! Permanent acceptance test suite for Issue #101:
//! Shared-address port-443 proxy tier, replica-pool balancing policies, scale-from-zero
//! first-bytes hold, departing-replica and departing-proxy-node draining (Hazard B:F4.1),
//! domain isolation / custom domain ownership / ACME HTTP-01 / dangling-CNAME anti-takeover,
//! and end-to-end client IP preservation on every path.
//!
//! Shared-machine isolation: every listener binds `127.0.0.1:0`, and every background
//! thread/server shuts down deterministically via RAII drop guards.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_edge::packet::{build_ipv6_packet, parse_ip_packet};
use rvisor_infra_edge::proxy_tier::{
    AcmeHttp01Registry, AcmeHttp01Server, BalancingPolicy, ClientIpForwardingConfig,
    CustomDomainState, DomainConfig, DomainError, ExposureMode, FlowTuple, HashKeySource,
    HoldStats, InMemoryIngressDirectory, IngressDirectory, IngressResolveError, NoopReplicaWakeup,
    PerServiceTenantRouter, ProxyNodeState, ProxyTierConfig, ProxyTierServer, ReplicaHealth,
    ReplicaWakeup, RequestContext, ScaleFromZeroConfig, ScaleFromZeroCoordinator, ServicePool,
    ServiceSpec, StickyFrontBalancer, StickyTcpFrontBalancer, TLS_ALERT_FATAL_INTERNAL_ERROR,
    TLS_ALERT_FATAL_UNRECOGNIZED_NAME, TenantRouterMode, WakeDemand, WakeupError,
    derive_service_label, is_valid_dns_label,
};
use rvisor_infra_edge::router::{
    EdgeRouter, EdgeRouterConfig, InMemoryDirectory, LookupResult, RouteAction, SandboxLocation,
};
use rvisor_infra_edge::service_domains::{ServiceUrlSpec, format_service_label};
use rvisor_infra_edge::sni_proxy::{ProxyV2Header, build_tls_client_hello};
use rvisor_infra_edge::tunnel::decode_intra_region_frame;
use rvisor_protocol::{JobId, PlacementEpoch};

type ObservedHit = (Option<SocketAddr>, Option<String>, Vec<u8>);

/// Lightweight mock backend replica that reads a PROXY v2 preamble + TLS ClientHello,
/// records the decoded `(client_addr, authority)`, and echoes a tag back to the client.
struct MockProxyV2Replica {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    hits: Arc<AtomicUsize>,
    observed: Arc<Mutex<Vec<ObservedHit>>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl MockProxyV2Replica {
    fn start(tag: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock replica");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let hits = Arc::new(AtomicUsize::new(0));
        let observed = Arc::new(Mutex::new(Vec::new()));

        let stop_bg = Arc::clone(&stop);
        let hits_bg = Arc::clone(&hits);
        let obs_bg = Arc::clone(&observed);

        let thread = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let hits_c = Arc::clone(&hits_bg);
                        let obs_c = Arc::clone(&obs_bg);
                        thread::spawn(move || {
                            let Ok(hdr) = ProxyV2Header::read_from(&mut stream) else {
                                return;
                            };
                            let mut payload = [0u8; 4096];
                            let Ok(n) = stream.read(&mut payload) else {
                                return;
                            };
                            hits_c.fetch_add(1, Ordering::AcqRel);
                            obs_c.lock().unwrap().push((
                                hdr.src_addr,
                                hdr.authority().map(str::to_owned),
                                payload[..n].to_vec(),
                            ));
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
            observed,
            thread: Some(thread),
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::Acquire)
    }
}

impl Drop for MockProxyV2Replica {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn send_sni_and_read_reply(proxy_addr: SocketAddr, sni: &str) -> (SocketAddr, Vec<u8>) {
    let mut client = TcpStream::connect(proxy_addr).expect("connect proxy");
    let _ = client.set_nodelay(true);
    let _ = client.set_read_timeout(Some(Duration::from_secs(3)));
    let local = client.local_addr().unwrap();
    let hello = build_tls_client_hello(sni, 1800, 0);
    client.write_all(&hello).expect("write hello");
    let mut reply = Vec::new();
    let _ = client.read_to_end(&mut reply);
    (local, reply)
}

// ===========================================================================
// 1. Domain Isolation, Single-Label Wildcard, Custom Domains, ACME & Anti-Takeover
// ===========================================================================

#[test]
fn issue101_domain_isolation_wildcard_custom_ownership_acme_and_dangling_cname_defense() {
    let domains =
        DomainConfig::new("rvisorapps.dev", "api.rvisor.dev", "console.rvisor.dev").unwrap();

    // 1a. Reject domain configs where apps_domain overlaps API or console domain.
    assert!(matches!(
        DomainConfig::new("sub.api.rvisor.dev", "api.rvisor.dev", "console.rvisor.dev"),
        Err(DomainError::DomainOverlapWithPlatform { .. })
    ));
    assert!(matches!(
        DomainConfig::new("rvisor.dev", "api.rvisor.dev", "console.rvisor.dev"),
        Err(DomainError::DomainOverlapWithPlatform { .. })
    ));

    // 1b. Single-label wildcard validation and >63-byte deterministic SHA-256 truncation rule
    // (unified with `service_domains::format_service_label`: `tenant--[env--]app[--member]`).
    let short_host = domains
        .wildcard_hostname_for(Some("chat"), "llm", "acme")
        .unwrap();
    assert_eq!(short_host, "acme--llm--chat.rvisorapps.dev");
    assert_eq!(
        derive_service_label(Some("chat"), "llm", "acme").unwrap(),
        format_service_label(&ServiceUrlSpec::new("acme", None, "llm", "chat")).unwrap(),
    );
    assert_eq!(
        domains.wildcard_hostname_for(None, "llm", "acme").unwrap(),
        "acme--llm.rvisorapps.dev",
    );

    let long_label_1 = derive_service_label(
        Some("streaming-inference-middleware-endpoint"),
        "flagship-customer-assistant",
        "very-long-tenant-org-identifier-001",
    )
    .unwrap();
    let long_label_2 = derive_service_label(
        Some("streaming-inference-middleware-endpoint"),
        "flagship-customer-assistant",
        "very-long-tenant-org-identifier-002",
    )
    .unwrap();
    assert!(long_label_1.len() <= 63 && is_valid_dns_label(&long_label_1));
    assert!(long_label_2.len() <= 63 && is_valid_dns_label(&long_label_2));
    assert_ne!(long_label_1, long_label_2);
    assert_eq!(
        long_label_1,
        format_service_label(&ServiceUrlSpec::new(
            "very-long-tenant-org-identifier-001",
            None,
            "flagship-customer-assistant",
            "streaming-inference-middleware-endpoint",
        ))
        .unwrap(),
    );
    assert_eq!(
        long_label_2,
        format_service_label(&ServiceUrlSpec::new(
            "very-long-tenant-org-identifier-002",
            None,
            "flagship-customer-assistant",
            "streaming-inference-middleware-endpoint",
        ))
        .unwrap(),
    );

    assert!(matches!(
        domains.validate_wildcard_hostname("two.labels.rvisorapps.dev"),
        Err(DomainError::MultiLabelNotCoveredByWildcard(_))
    ));
    assert!(matches!(
        domains.validate_wildcard_hostname("api.rvisor.dev"),
        Err(DomainError::ReservedPlatformDomain(_))
    ));
    assert!(matches!(
        domains.validate_wildcard_hostname("login.console.rvisor.dev"),
        Err(DomainError::ReservedPlatformDomain(_))
    ));

    let dir = Arc::new(InMemoryIngressDirectory::new(domains));

    // Reject registering a service directly on API/console domains.
    assert!(matches!(
        dir.register_service(ServiceSpec {
            service_id: "bad-svc".into(),
            tenant_id: 1,
            network_id: 100,
            exposure: ExposureMode::SharedProxy,
            wildcard_hostname: Some("api.rvisor.dev".into()),
            public_ipv6: None,
            policy: BalancingPolicy::LeastInFlight,
            scale_from_zero: false,
        }),
        Err(DomainError::ReservedPlatformDomain(_))
    ));

    // Register Tenant 1 and Tenant 2 services under wildcard domain (0 DNS writes, 0 ACME certs).
    let replica_t1 = MockProxyV2Replica::start("TENANT1_OK");
    let replica_t2 = MockProxyV2Replica::start("TENANT2_OK");

    let pool_t1 = dir
        .register_service(ServiceSpec {
            service_id: "svc-t1".into(),
            tenant_id: 1,
            network_id: 101,
            exposure: ExposureMode::SharedProxy,
            wildcard_hostname: Some(short_host.clone()),
            public_ipv6: None,
            policy: BalancingPolicy::LeastInFlight,
            scale_from_zero: false,
        })
        .unwrap();
    pool_t1.add_replica(JobId::new(1, 1), replica_t1.addr);

    let pool_t2 = dir
        .register_service(ServiceSpec {
            service_id: "svc-t2".into(),
            tenant_id: 2,
            network_id: 102,
            exposure: ExposureMode::SharedProxy,
            wildcard_hostname: Some("other--app--beta.rvisorapps.dev".into()),
            public_ipv6: None,
            policy: BalancingPolicy::LeastInFlight,
            scale_from_zero: false,
        })
        .unwrap();
    pool_t2.add_replica(JobId::new(1, 2), replica_t2.addr);

    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig::default(),
        Arc::new(NoopReplicaWakeup),
    ));
    let mut proxy = ProxyTierServer::start(ProxyTierConfig::default(), dir.clone(), coord).unwrap();

    // Wildcard service works immediately; API/console domains are refused with TLS unrecognized_name!
    let (_, reply) = send_sni_and_read_reply(proxy.local_addr(), &short_host);
    assert_eq!(reply, b"TENANT1_OK");

    let (_, api_reply) = send_sni_and_read_reply(proxy.local_addr(), "api.rvisor.dev");
    assert_eq!(api_reply, TLS_ALERT_FATAL_UNRECOGNIZED_NAME);
    let (_, console_reply) = send_sni_and_read_reply(proxy.local_addr(), "console.rvisor.dev");
    assert_eq!(console_reply, TLS_ALERT_FATAL_UNRECOGNIZED_NAME);

    // 1c. Custom domain ownership state machine (fail-closed before TXT proof!).
    let custom_host = "infer.acme-corp.example";
    let pending = dir
        .request_custom_domain(custom_host, "svc-t1", 1, 10_000)
        .unwrap();
    let expected_txt = match pending.state {
        CustomDomainState::PendingOwnership {
            txt_record_name,
            expected_txt_value,
            ..
        } => {
            assert_eq!(txt_record_name, "_rvisor-verify.infer.acme-corp.example");
            expected_txt_value
        }
        other => panic!("expected PendingOwnership, got {other:?}"),
    };

    // Fail-closed: proxy MUST refuse before TXT verification!
    assert_eq!(
        dir.resolve_hostname(custom_host).err(),
        Some(IngressResolveError::CustomDomainUnverified)
    );
    let (_, unverified_reply) = send_sni_and_read_reply(proxy.local_addr(), custom_host);
    assert_eq!(unverified_reply, TLS_ALERT_FATAL_UNRECOGNIZED_NAME);

    // Wrong TXT record fails verification.
    assert!(matches!(
        dir.verify_custom_domain_txt(custom_host, 1, &["rvisor-verify=wrong"], 10_500),
        Err(DomainError::OwnershipProofMismatch(_))
    ));

    // Correct TXT record transitions to Verified -> proxy now serves live traffic!
    let verified = dir
        .verify_custom_domain_txt(custom_host, 1, &["unrelated", &expected_txt], 11_000)
        .unwrap();
    assert!(matches!(
        verified.state,
        CustomDomainState::Verified { tenant_id: 1, .. }
    ));
    let (_, verified_reply) = send_sni_and_read_reply(proxy.local_addr(), custom_host);
    assert_eq!(verified_reply, b"TENANT1_OK");

    // 1d. ACME HTTP-01 challenge responder on real loopback TCP socket.
    let acme_reg = Arc::new(AcmeHttp01Registry::default());
    acme_reg
        .insert_challenge("tok_acme_12345", "tok_acme_12345.thumbprint_xyz")
        .unwrap();
    assert!(acme_reg.insert_challenge("../evil", "nope").is_err());
    let mut acme_srv =
        AcmeHttp01Server::start("127.0.0.1:0".parse().unwrap(), Arc::clone(&acme_reg)).unwrap();

    let acme_get = |path: &str| -> String {
        let mut s = TcpStream::connect(acme_srv.local_addr()).unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: {custom_host}\r\n\r\n");
        s.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    };
    let ok_resp = acme_get("/.well-known/acme-challenge/tok_acme_12345");
    assert!(ok_resp.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(ok_resp.ends_with("\r\n\r\ntok_acme_12345.thumbprint_xyz"));

    let missing_resp = acme_get("/.well-known/acme-challenge/unknown");
    assert!(missing_resp.starts_with("HTTP/1.1 404 Not Found\r\n"));
    let traversal_resp = acme_get("/.well-known/acme-challenge/../etc/passwd");
    assert!(traversal_resp.starts_with("HTTP/1.1 404 Not Found\r\n"));
    acme_srv.shutdown();

    // 1e. Dangling-CNAME anti-takeover: Tenant 1 revokes custom domain with quarantine.
    let quarantine_ms = 60_000;
    dir.revoke_custom_domain(custom_host, 1, 20_000, quarantine_ms)
        .unwrap();
    // Proxy immediately refuses revoked domain (fail-closed!).
    assert_eq!(
        dir.resolve_hostname(custom_host).err(),
        Some(IngressResolveError::CustomDomainRevoked)
    );
    let (_, revoked_reply) = send_sni_and_read_reply(proxy.local_addr(), custom_host);
    assert_eq!(revoked_reply, TLS_ALERT_FATAL_UNRECOGNIZED_NAME);

    // Tenant 2 attempting to hijack the dangling CNAME during quarantine MUST be rejected!
    assert!(matches!(
        dir.request_custom_domain(custom_host, "svc-t2", 2, 50_000),
        Err(DomainError::DomainQuarantined {
            quarantine_until_ms: 80_000,
            ..
        })
    ));

    // Even AFTER quarantine expires, Tenant 2 MUST complete fresh TXT ownership proof!
    let t2_pending = dir
        .request_custom_domain(custom_host, "svc-t2", 2, 85_000)
        .unwrap();
    let t2_txt = match t2_pending.state {
        CustomDomainState::PendingOwnership {
            tenant_id: 2,
            expected_txt_value,
            ..
        } => {
            assert_ne!(expected_txt_value, expected_txt);
            expected_txt_value
        }
        other => panic!("expected fresh PendingOwnership for tenant 2, got {other:?}"),
    };
    // Still refused until verified!
    let (_, still_unverified) = send_sni_and_read_reply(proxy.local_addr(), custom_host);
    assert_eq!(still_unverified, TLS_ALERT_FATAL_UNRECOGNIZED_NAME);

    // Once Tenant 2 proves fresh TXT ownership, traffic routes to Tenant 2!
    dir.verify_custom_domain_txt(custom_host, 2, &[&t2_txt], 86_000)
        .unwrap();
    let (_, t2_reply) = send_sni_and_read_reply(proxy.local_addr(), custom_host);
    assert_eq!(t2_reply, b"TENANT2_OK");

    let _ = proxy.begin_node_drain(Duration::from_secs(1));
}

// ===========================================================================
// 2. All 4 Named Balancing Policies (Zero Tenant Code in Proxy!)
// ===========================================================================

#[test]
fn issue101_all_four_balancing_policies_and_bounded_hash_hot_key_spill() {
    let r_ids = [
        JobId::new(1, 10),
        JobId::new(1, 20),
        JobId::new(1, 30),
        JobId::new(1, 40),
    ];
    let addrs: Vec<SocketAddr> = (0..4)
        .map(|i| format!("127.0.0.1:{}", 20_000 + i).parse().unwrap())
        .collect();

    let make_pool = |policy: BalancingPolicy| -> ServicePool {
        let pool = ServicePool::new("svc-bal".into(), 1, 100, policy, false);
        for (id, addr) in r_ids.iter().zip(addrs.iter()) {
            pool.add_replica(*id, *addr);
        }
        pool
    };

    let ctx_base =
        RequestContext::from_client_addr("203.0.113.5:50000".parse().unwrap()).with_now_ms(10_000);

    // 2a. RoundRobin cycles across all 4 active replicas, skipping draining & unhealthy.
    let rr_pool = make_pool(BalancingPolicy::RoundRobin);
    let seq: Vec<JobId> = (0..8)
        .map(|_| rr_pool.acquire_replica(&ctx_base).unwrap().replica_id())
        .collect();
    assert_eq!(&seq[0..4], &r_ids);
    assert_eq!(&seq[4..8], &r_ids);

    rr_pool.set_replica_health(r_ids[1], ReplicaHealth::Unhealthy);
    rr_pool.mark_replica_draining(r_ids[2], Instant::now() + Duration::from_secs(10));
    for _ in 0..8 {
        let picked = rr_pool.acquire_replica(&ctx_base).unwrap().replica_id();
        assert!(picked == r_ids[0] || picked == r_ids[3]);
    }

    // 2b. LeastInFlight tracks exact active leases and routes to least loaded replica.
    let lif_pool = make_pool(BalancingPolicy::LeastInFlight);
    let _l0 = lif_pool.acquire_replica(&ctx_base).unwrap();
    let _l1 = lif_pool.acquire_replica(&ctx_base).unwrap();
    let _l2 = lif_pool.acquire_replica(&ctx_base).unwrap();
    let l3 = lif_pool.acquire_replica(&ctx_base).unwrap();
    let distinct: HashSet<JobId> = [
        _l0.replica_id(),
        _l1.replica_id(),
        _l2.replica_id(),
        l3.replica_id(),
    ]
    .into_iter()
    .collect();
    assert_eq!(distinct.len(), 4, "first 4 leases must hit all 4 replicas");
    let freed_id = l3.replica_id();
    drop(l3);
    // Dropping l3 reduces its in-flight to 0 -> next acquire MUST select freed_id!
    let next = lif_pool.acquire_replica(&ctx_base).unwrap();
    assert_eq!(next.replica_id(), freed_id);

    // 2c. BoundedConsistentHash (load_bound_pct = 125 => 1.25x average load) across
    //     ClientAddr, Header, and Cookie key sources.
    for key_source in [
        HashKeySource::ClientAddr,
        HashKeySource::Header("X-Session-Id".into()),
        HashKeySource::Cookie("rv_affinity".into()),
    ] {
        let bch_pool = make_pool(BalancingPolicy::BoundedConsistentHash {
            key_source: key_source.clone(),
            load_bound_pct: 125,
        });
        let hot_ctx = RequestContext::from_client_addr("198.51.100.77:4321".parse().unwrap())
            .with_header("x-session-id", "hot-tenant-session-99")
            .with_header("Cookie", "theme=dark; rv_affinity=user-hot-42; lang=en")
            .with_now_ms(10_000);

        // Steady-state affinity when unloaded: 5 sequential single requests hit the EXACT same primary.
        let primary = bch_pool.acquire_replica(&hot_ctx).unwrap().replica_id();
        for _ in 0..5 {
            assert_eq!(
                bch_pool.acquire_replica(&hot_ctx).unwrap().replica_id(),
                primary,
                "unloaded key must stay pinned to its consistent-hash primary for {key_source:?}"
            );
        }

        // Hot-key spill under concurrency: hold 16 concurrent leases for the EXACT SAME hot key!
        let mut held = Vec::new();
        let mut counts: HashMap<JobId, usize> = HashMap::new();
        for _ in 0..16 {
            let lease = bch_pool.acquire_replica(&hot_ctx).unwrap();
            *counts.entry(lease.replica_id()).or_insert(0) += 1;
            held.push(lease);
        }
        let max_on_one = counts.values().copied().max().unwrap_or(0);
        let min_on_one = counts.values().copied().min().unwrap_or(0);
        assert_eq!(
            counts.len(),
            4,
            "hot key MUST spill across all 4 replicas under 1.25x load bound for {key_source:?}, got {counts:?}"
        );
        assert!(
            max_on_one <= 5 && min_on_one >= 1,
            "bounded-load cap violated (expected max <= ceil(1.25 * 4) = 5 and spill to all 4 replicas for {key_source:?}): {counts:?}"
        );
        drop(held);
    }

    // 2d. LeastLoadedReported honors guest-published `/run/rvisor` load scores, breaks ties
    //     by least in-flight, and falls back safely when scores become stale.
    let llr_pool = make_pool(BalancingPolicy::LeastLoadedReported {
        max_staleness_ms: 5_000,
    });
    llr_pool.update_reported_load(r_ids[0], 90, 10_000);
    llr_pool.update_reported_load(r_ids[1], 40, 10_000);
    llr_pool.update_reported_load(r_ids[2], 15, 10_000);
    llr_pool.update_reported_load(r_ids[3], 15, 10_000);

    let l_a = llr_pool.acquire_replica(&ctx_base).unwrap();
    assert!(l_a.replica_id() == r_ids[2] || l_a.replica_id() == r_ids[3]);
    let l_b = llr_pool.acquire_replica(&ctx_base).unwrap();
    // Tie between r_ids[2] and r_ids[3] (both score=15) MUST break by least in-flight!
    assert_ne!(l_a.replica_id(), l_b.replica_id());
    assert!(l_b.replica_id() == r_ids[2] || l_b.replica_id() == r_ids[3]);
    drop((l_a, l_b));

    // When all scores become stale (now_ms = 20_000 > 10_000 + 5_000), fall back to LeastInFlight.
    let stale_ctx = ctx_base.clone().with_now_ms(20_000);
    let s0 = llr_pool.acquire_replica(&stale_ctx).unwrap();
    let s1 = llr_pool.acquire_replica(&stale_ctx).unwrap();
    let s2 = llr_pool.acquire_replica(&stale_ctx).unwrap();
    let s3 = llr_pool.acquire_replica(&stale_ctx).unwrap();
    let all4: HashSet<JobId> = [
        s0.replica_id(),
        s1.replica_id(),
        s2.replica_id(),
        s3.replica_id(),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        all4.len(),
        4,
        "stale scores must fall back to LeastInFlight"
    );
}

// ===========================================================================
// 3. Scale-From-Zero Hold & Replay + Timeout + DoS Cap Enforcement
// ===========================================================================

struct DelayedCloneWakeup {
    dir: Arc<InMemoryIngressDirectory>,
    coord_slot: Mutex<Option<Arc<ScaleFromZeroCoordinator>>>,
    clone_delay: Duration,
    attach_replica_addr: Option<SocketAddr>,
    wake_calls: AtomicUsize,
}

impl ReplicaWakeup for DelayedCloneWakeup {
    fn ensure_replica(&self, service_id: &str, _demand: WakeDemand) -> Result<(), WakeupError> {
        self.wake_calls.fetch_add(1, Ordering::AcqRel);
        let Some(addr) = self.attach_replica_addr else {
            // Simulate cold start that never finishes (for timeout/cap tests).
            return Ok(());
        };
        let dir = Arc::clone(&self.dir);
        let coord = self.coord_slot.lock().unwrap().clone();
        let delay = self.clone_delay;
        let svc = service_id.to_owned();
        thread::spawn(move || {
            thread::sleep(delay);
            if let Some(pool) = dir.get_service_pool(&svc) {
                pool.add_replica(JobId::new(9, 1), addr);
            }
            if let Some(c) = coord {
                c.notify_replica_ready(&svc);
            }
        });
        Ok(())
    }
}

#[test]
fn issue101_scale_from_zero_holds_client_hello_replays_seamlessly_and_enforces_timeouts_and_caps() {
    let domains =
        DomainConfig::new("rvisorapps.dev", "api.rvisor.dev", "console.rvisor.dev").unwrap();

    // 3a. Cold-start hold & transparent replay across 4 concurrent clients (doubling demand wakeups).
    let dir = Arc::new(InMemoryIngressDirectory::new(domains.clone()));
    let cold_host = "cold--infer--acme.rvisorapps.dev";
    dir.register_service(ServiceSpec {
        service_id: "svc-cold".into(),
        tenant_id: 1,
        network_id: 100,
        exposure: ExposureMode::SharedProxy,
        wildcard_hostname: Some(cold_host.into()),
        public_ipv6: None,
        policy: BalancingPolicy::LeastInFlight,
        scale_from_zero: true,
    })
    .unwrap();

    let replica = MockProxyV2Replica::start("CLONED_READY");
    let wakeup = Arc::new(DelayedCloneWakeup {
        dir: Arc::clone(&dir),
        coord_slot: Mutex::new(None),
        clone_delay: Duration::from_millis(45),
        attach_replica_addr: Some(replica.addr),
        wake_calls: AtomicUsize::new(0),
    });
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(2),
            max_held_connections_per_service: 16,
            max_held_connections_global: 64,
            max_held_bytes_global: 1024 * 1024,
            ..ScaleFromZeroConfig::default()
        },
        wakeup.clone(),
    ));
    *wakeup.coord_slot.lock().unwrap() = Some(Arc::clone(&coord));

    let mut proxy = ProxyTierServer::start(ProxyTierConfig::default(), dir, Arc::clone(&coord))
        .expect("start proxy");
    let proxy_addr = proxy.local_addr();

    let t0 = Instant::now();
    let handles: Vec<_> = (0..4)
        .map(|_| thread::spawn(move || send_sni_and_read_reply(proxy_addr, cold_host)))
        .collect();
    for h in handles {
        let (_, reply) = h.join().unwrap();
        assert_eq!(reply, b"CLONED_READY");
    }
    let elapsed = t0.elapsed();
    assert!(
        elapsed >= Duration::from_millis(40),
        "clients must have waited for the 45ms clone attach, elapsed={elapsed:?}"
    );
    assert_eq!(replica.hits(), 4);
    let calls = wakeup.wake_calls.load(Ordering::Acquire);
    assert!(
        (1..=3).contains(&calls),
        "4 concurrent cold arrivals must trigger doubling wakeups (1..=3), got {calls}"
    );
    assert_eq!(coord.hold_stats(), HoldStats::default());
    let _ = proxy.begin_node_drain(Duration::from_secs(1));

    // 3b. Cold-start timeout & hold-cap DoS enforcement.
    let dir2 = Arc::new(InMemoryIngressDirectory::new(domains));
    let timeout_host = "stalled--app--acme.rvisorapps.dev";
    dir2.register_service(ServiceSpec {
        service_id: "svc-stalled".into(),
        tenant_id: 1,
        network_id: 100,
        exposure: ExposureMode::SharedProxy,
        wildcard_hostname: Some(timeout_host.into()),
        public_ipv6: None,
        policy: BalancingPolicy::LeastInFlight,
        scale_from_zero: true,
    })
    .unwrap();

    let stall_wakeup = Arc::new(DelayedCloneWakeup {
        dir: Arc::clone(&dir2),
        coord_slot: Mutex::new(None),
        clone_delay: Duration::from_secs(10),
        attach_replica_addr: None,
        wake_calls: AtomicUsize::new(0),
    });
    let coord2 = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_millis(80),
            max_held_connections_per_service: 1,
            max_held_connections_global: 1,
            max_held_bytes_global: 1024 * 1024,
            ..ScaleFromZeroConfig::default()
        },
        stall_wakeup,
    ));

    let mut proxy2 =
        ProxyTierServer::start(ProxyTierConfig::default(), dir2, Arc::clone(&coord2)).unwrap();
    let addr2 = proxy2.local_addr();

    // Launch client 1 (holds for 80ms then times out) and client 2 (15ms later -> rejected by cap=1 immediately!).
    let h1 = thread::spawn(move || send_sni_and_read_reply(addr2, timeout_host));
    thread::sleep(Duration::from_millis(20));
    let t_cap = Instant::now();
    let (_, cap_reply) = send_sni_and_read_reply(addr2, timeout_host);
    let cap_elapsed = t_cap.elapsed();
    assert_eq!(cap_reply, TLS_ALERT_FATAL_INTERNAL_ERROR);
    assert!(
        cap_elapsed < Duration::from_millis(50),
        "cap-exceeded client must fail fast, took {cap_elapsed:?}"
    );

    let (_, timeout_reply) = h1.join().unwrap();
    assert_eq!(timeout_reply, TLS_ALERT_FATAL_INTERNAL_ERROR);

    // Wait briefly for proxy connection threads to unwind and verify 0 leaked held buffers!
    thread::sleep(Duration::from_millis(20));
    assert_eq!(coord2.hold_stats(), HoldStats::default());
    let m2 = proxy2.metrics();
    assert_eq!(m2.connections_scale_from_zero_timeout, 1);
    assert_eq!(m2.connections_scale_from_zero_cap_rejected, 1);
    let _ = proxy2.begin_node_drain(Duration::from_secs(1));
}

// ===========================================================================
// 4. Departing Replica Graceful Drain with Long-Lived Streaming Connections
// ===========================================================================

#[test]
fn issue101_departing_replica_graceful_drain_preserves_live_streams_and_resets_stalled_at_deadline()
{
    let domains =
        DomainConfig::new("rvisorapps.dev", "api.rvisor.dev", "console.rvisor.dev").unwrap();
    let dir = Arc::new(InMemoryIngressDirectory::new(domains));
    let host = "stream--app--acme.rvisorapps.dev";
    let pool = dir
        .register_service(ServiceSpec {
            service_id: "svc-stream".into(),
            tenant_id: 1,
            network_id: 100,
            exposure: ExposureMode::SharedProxy,
            wildcard_hostname: Some(host.into()),
            public_ipv6: None,
            policy: BalancingPolicy::RoundRobin,
            scale_from_zero: false,
        })
        .unwrap();

    // Two real streaming echo replicas: R1 (will drain) and R2 (stays healthy).
    let spawn_streaming_replica = |tag: &'static str| -> (
        SocketAddr,
        Arc<AtomicUsize>,
        Arc<AtomicBool>,
        thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let accepted = Arc::new(AtomicUsize::new(0));
        let stop_bg = Arc::clone(&stop);
        let acc_bg = Arc::clone(&accepted);
        let h = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        let _ = s.set_nodelay(true);
                        acc_bg.fetch_add(1, Ordering::AcqRel);
                        thread::spawn(move || {
                            if ProxyV2Header::read_from(&mut s).is_err() {
                                return;
                            }
                            let _ = s.write_all(tag.as_bytes());
                            let _ = s.flush();
                            let mut buf = [0u8; 256];
                            while let Ok(n) = s.read(&mut buf) {
                                if n == 0 {
                                    break;
                                }
                                if buf[..n].windows(4).any(|w| w == b"PING")
                                    && s.write_all(b"PONG").is_err()
                                {
                                    break;
                                }
                                if buf[..n].windows(4).any(|w| w == b"DONE") {
                                    let _ = s.write_all(b"BYE!");
                                    let _ = s.shutdown(Shutdown::Both);
                                    break;
                                }
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });
        (addr, accepted, stop, h)
    };

    let (r1_addr, r1_hits, r1_stop, r1_thread) = spawn_streaming_replica("R1");
    let (r2_addr, r2_hits, r2_stop, r2_thread) = spawn_streaming_replica("R2");

    let r1_id = JobId::new(1, 1);
    let r2_id = JobId::new(1, 2);
    pool.add_replica(r1_id, r1_addr);
    pool.add_replica(r2_id, r2_addr);

    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig::default(),
        Arc::new(NoopReplicaWakeup),
    ));
    let proxy = ProxyTierServer::start(ProxyTierConfig::default(), dir, coord).unwrap();
    let proxy_addr = proxy.local_addr();

    let open_stream = || -> (TcpStream, [u8; 2]) {
        let mut c = TcpStream::connect(proxy_addr).unwrap();
        let _ = c.set_nodelay(true);
        let _ = c.set_read_timeout(Some(Duration::from_secs(2)));
        let hello = build_tls_client_hello(host, 200, 0);
        c.write_all(&hello).unwrap();
        let mut tag = [0u8; 2];
        c.read_exact(&mut tag).unwrap();
        (c, tag)
    };

    // Round-robin opens: stream1 -> R1 (graceful), stream2 -> R2 (stays alive), stream3 -> R1 (stalled).
    let (mut s_r1_graceful, tag1) = open_stream();
    assert_eq!(&tag1, b"R1");
    let (mut s_r2_keep, tag2) = open_stream();
    assert_eq!(&tag2, b"R2");
    let (mut s_r1_stalled, tag3) = open_stream();
    assert_eq!(&tag3, b"R1");

    let r1_hits_before_drain = r1_hits.load(Ordering::Acquire);
    assert_eq!(r1_hits_before_drain, 2);

    // Begin draining R1 in a background thread with 200ms deadline.
    let proxy_arc = Arc::new(Mutex::new(proxy));
    let proxy_drain = Arc::clone(&proxy_arc);
    let drain_handle = thread::spawn(move || {
        proxy_drain.lock().unwrap().begin_replica_drain(
            "svc-stream",
            r1_id,
            Duration::from_millis(200),
        )
    });

    // Wait briefly so R1 is marked Draining.
    thread::sleep(Duration::from_millis(25));

    // 1. While R1 is draining, 4 brand-new connections MUST route exclusively to R2 (0 new hits on R1)!
    for _ in 0..4 {
        let (mut c, tag) = open_stream();
        assert_eq!(
            &tag, b"R2",
            "draining replica R1 must receive 0 new connections"
        );
        c.write_all(b"DONE").unwrap();
    }
    assert_eq!(r1_hits.load(Ordering::Acquire), r1_hits_before_drain);
    assert_eq!(r2_hits.load(Ordering::Acquire), 5);

    // 2. Existing graceful stream on R1 continues exchanging data and closes cleanly!
    s_r1_graceful.write_all(b"PING").unwrap();
    let mut pong = [0u8; 4];
    s_r1_graceful.read_exact(&mut pong).unwrap();
    assert_eq!(&pong, b"PONG");
    s_r1_graceful.write_all(b"DONE").unwrap();
    let mut bye = [0u8; 4];
    s_r1_graceful.read_exact(&mut bye).unwrap();
    assert_eq!(&bye, b"BYE!");
    drop(s_r1_graceful);

    // 3. Stalled stream on R1 stays idle until deadline -> forcibly reset by drain!
    let report = drain_handle.join().unwrap();
    assert_eq!(report.drained_gracefully, 1);
    assert_eq!(report.forcibly_reset, 1);
    assert!(report.elapsed >= Duration::from_millis(180));

    // Confirm stalled stream on R1 now sees EOF/reset.
    let mut tmp = [0u8; 8];
    let stalled_res = s_r1_stalled.read(&mut tmp);
    assert!(matches!(stalled_res, Ok(0) | Err(_)));

    // 4. Existing stream on healthy replica R2 is STILL completely alive!
    s_r2_keep.write_all(b"PING").unwrap();
    s_r2_keep.read_exact(&mut pong).unwrap();
    assert_eq!(&pong, b"PONG");
    s_r2_keep.write_all(b"DONE").unwrap();
    drop(s_r2_keep);

    let _ = proxy_arc
        .lock()
        .unwrap()
        .begin_node_drain(Duration::from_secs(1));
    r1_stop.store(true, Ordering::Release);
    r2_stop.store(true, Ordering::Release);
    let _ = r1_thread.join();
    let _ = r2_thread.join();
}

// ===========================================================================
// 5. Departing Proxy Node Drain with StickyFrontBalancer (Hazard B:F4.1)
// ===========================================================================

#[test]
fn issue101_departing_proxy_node_drain_sticky_front_balancer_vs_stateless_hashing() {
    // 5a. Contrast StickyFrontBalancer against naive stateless consistent hashing (Hazard B:F4.1).
    let nodes = vec![
        ("edge-a".into(), "127.0.0.1:41001".parse().unwrap()),
        ("edge-b".into(), "127.0.0.1:41002".parse().unwrap()),
        ("edge-c".into(), "127.0.0.1:41003".parse().unwrap()),
    ];
    let mut bal = StickyFrontBalancer::new(nodes, 64);
    let now = Instant::now();

    // Establish 30 existing flows and collect all flows pinned to `edge-a`.
    let mut edge_a_flows = Vec::new();
    for port in 50_000u16..50_030 {
        let f = FlowTuple {
            client_addr: format!("203.0.113.10:{port}").parse().unwrap(),
            dst_addr: "198.51.100.1:443".parse().unwrap(),
        };
        let picked = bal.route_flow(f, now).unwrap();
        if picked.node_id == "edge-a" {
            edge_a_flows.push(f);
        }
    }
    assert!(!edge_a_flows.is_empty(), "expected flows on edge-a");

    // Begin draining `edge-a` with a 10s deadline.
    let deadline = now + Duration::from_secs(10);
    assert!(bal.begin_node_drain("edge-a", deadline));
    assert_eq!(
        bal.node_state("edge-a"),
        Some(ProxyNodeState::Draining { deadline })
    );

    // Proof of Hazard B:F4.1: naive stateless consistent hashing IMMEDIATELY reroutes existing
    // `edge-a` flows to `edge-b`/`edge-c`, whereas StickyFrontBalancer keeps EVERY existing flow
    // pinned to `edge-a`!
    for &f in &edge_a_flows {
        let stateless = bal.stateless_consistent_hash_route(f).unwrap();
        assert_ne!(
            stateless.node_id, "edge-a",
            "stateless consistent hashing reroutes existing flow away from draining node"
        );
        let sticky = bal.route_flow(f, now + Duration::from_secs(1)).unwrap();
        assert_eq!(
            sticky.node_id, "edge-a",
            "StickyFrontBalancer must keep existing long-lived flow pinned during drain"
        );
    }

    // All brand-new flows avoid `edge-a` completely!
    for port in 60_000u16..60_030 {
        let new_flow = FlowTuple {
            client_addr: format!("203.0.113.99:{port}").parse().unwrap(),
            dst_addr: "198.51.100.1:443".parse().unwrap(),
        };
        let picked = bal
            .route_flow(new_flow, now + Duration::from_secs(1))
            .unwrap();
        assert_ne!(picked.node_id, "edge-a");
    }

    // Close all but one flow gracefully; then expire deadline -> node transitions cleanly to Stopped.
    for &f in &edge_a_flows[1..] {
        bal.close_flow(&f);
    }
    assert_eq!(bal.pinned_flow_count("edge-a"), 1);
    let expired = bal.reap_expired_drains(deadline + Duration::from_millis(1));
    assert_eq!(expired, 1);
    assert_eq!(bal.node_state("edge-a"), Some(ProxyNodeState::Stopped));

    // 5b. Live TCP StickyTcpFrontBalancer in front of 2 real proxy nodes (`edge-1`, `edge-2`).
    let spawn_proxy_node =
        |node_tag: &'static str| -> (SocketAddr, Arc<AtomicBool>, thread::JoinHandle<()>) {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = l.local_addr().unwrap();
            l.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let h = thread::spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match l.accept() {
                        Ok((mut s, _)) => {
                            let _ = s.set_nodelay(true);
                            thread::spawn(move || {
                                let _ = s.write_all(node_tag.as_bytes());
                                let _ = s.flush();
                                let mut buf = [0u8; 64];
                                while let Ok(n) = s.read(&mut buf) {
                                    if n == 0 {
                                        break;
                                    }
                                    if s.write_all(&buf[..n]).is_err() {
                                        break;
                                    }
                                }
                            });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => break,
                    }
                }
            });
            (addr, stop, h)
        };

    let (n1_addr, n1_stop, n1_h) = spawn_proxy_node("N1");
    let (n2_addr, n2_stop, n2_h) = spawn_proxy_node("N2");

    let mut front = StickyTcpFrontBalancer::start(
        "127.0.0.1:0".parse().unwrap(),
        vec![("edge-1".into(), n1_addr), ("edge-2".into(), n2_addr)],
    )
    .unwrap();

    // Open one live long-lived stream through the front balancer.
    let mut long_lived = TcpStream::connect(front.local_addr()).unwrap();
    let _ = long_lived.set_nodelay(true);
    let _ = long_lived.set_read_timeout(Some(Duration::from_secs(2)));
    let mut pinned_tag = [0u8; 2];
    long_lived.read_exact(&mut pinned_tag).unwrap();
    let (draining_id, healthy_tag) = if &pinned_tag == b"N1" {
        ("edge-1", b"N2")
    } else {
        ("edge-2", b"N1")
    };

    // Begin draining the node holding `long_lived`.
    assert!(front.begin_node_drain(draining_id, Instant::now() + Duration::from_secs(5)));
    assert!(matches!(
        front.node_state(draining_id),
        Some(ProxyNodeState::Draining { .. })
    ));

    // All 8 new connections through `front` MUST land on the healthy peer!
    for _ in 0..8 {
        let mut c = TcpStream::connect(front.local_addr()).unwrap();
        let _ = c.set_read_timeout(Some(Duration::from_secs(2)));
        let mut tag = [0u8; 2];
        c.read_exact(&mut tag).unwrap();
        assert_eq!(
            &tag, healthy_tag,
            "new flows must route away from draining proxy node"
        );
    }

    // Meanwhile, the existing long-lived stream on the draining proxy node stays 100% live!
    long_lived.write_all(b"still-streaming").unwrap();
    let mut echo = [0u8; 15];
    long_lived.read_exact(&mut echo).unwrap();
    assert_eq!(&echo, b"still-streaming");
    drop(long_lived);

    // Wait briefly for flow closure -> draining node automatically transitions to Stopped!
    let wait_until = Instant::now() + Duration::from_secs(2);
    while front.node_state(draining_id) != Some(ProxyNodeState::Stopped)
        && Instant::now() < wait_until
    {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(front.node_state(draining_id), Some(ProxyNodeState::Stopped));

    front.shutdown();
    n1_stop.store(true, Ordering::Release);
    n2_stop.store(true, Ordering::Release);
    let _ = n1_h.join();
    let _ = n2_h.join();
}

// ===========================================================================
// 6. End-to-End Client IP Preservation Across ALL Paths
// ===========================================================================

#[test]
fn issue101_client_ip_preserved_across_passthrough_chained_tenant_router_l7_and_public_ipv6() {
    let domains =
        DomainConfig::new("rvisorapps.dev", "api.rvisor.dev", "console.rvisor.dev").unwrap();
    let dir = Arc::new(InMemoryIngressDirectory::new(domains));

    // 6a. Direct Pass-Through SNI Leg (`ProxyTierServer` -> replica): PROXY v2 + authority TLV.
    let direct_host = "pt--app--acme.rvisorapps.dev";
    let pt_replica = MockProxyV2Replica::start("PT_OK");
    let pt_pool = dir
        .register_service(ServiceSpec {
            service_id: "svc-pt".into(),
            tenant_id: 1,
            network_id: 100,
            exposure: ExposureMode::SharedProxy,
            wildcard_hostname: Some(direct_host.into()),
            public_ipv6: None,
            policy: BalancingPolicy::LeastInFlight,
            scale_from_zero: false,
        })
        .unwrap();
    pt_pool.add_replica(JobId::new(1, 1), pt_replica.addr);

    // 6b. Chained Pass-Through -> Per-Service Tenant Router (`ChainedProxyV2`):
    //     Replica MUST observe the EXACT original client SocketAddr (IP + ephemeral port),
    //     NOT the shared proxy's or tenant router's loopback port!
    let chained_host = "chained--app--acme.rvisorapps.dev";
    let chained_replica = MockProxyV2Replica::start("CHAINED_OK");
    let inner_pool = Arc::new(ServicePool::new(
        "svc-chained-inner".into(),
        1,
        100,
        BalancingPolicy::LeastInFlight,
        false,
    ));
    inner_pool.add_replica(JobId::new(2, 1), chained_replica.addr);
    let mut tenant_router_v2 = PerServiceTenantRouter::start(
        "127.0.0.1:0".parse().unwrap(),
        inner_pool,
        TenantRouterMode::ChainedProxyV2,
    )
    .unwrap();

    let outer_chained_pool = dir
        .register_service(ServiceSpec {
            service_id: "svc-chained".into(),
            tenant_id: 1,
            network_id: 100,
            exposure: ExposureMode::SharedProxy,
            wildcard_hostname: Some(chained_host.into()),
            public_ipv6: None,
            policy: BalancingPolicy::LeastInFlight,
            scale_from_zero: false,
        })
        .unwrap();
    outer_chained_pool.add_replica(JobId::new(2, 99), tenant_router_v2.local_addr());

    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig::default(),
        Arc::new(NoopReplicaWakeup),
    ));
    let mut proxy = ProxyTierServer::start(ProxyTierConfig::default(), dir, coord).unwrap();

    // Test 6a: Pass-through PROXY v2 + authority TLV.
    let (client_addr_pt, reply_pt) = send_sni_and_read_reply(proxy.local_addr(), direct_host);
    assert_eq!(reply_pt, b"PT_OK");
    let pt_obs = pt_replica.observed.lock().unwrap();
    assert_eq!(pt_obs.len(), 1);
    assert_eq!(pt_obs[0].0, Some(client_addr_pt));
    assert_eq!(pt_obs[0].1.as_deref(), Some(direct_host));
    drop(pt_obs);

    // Test 6b: Chained Pass-Through -> Tenant Router preserves exact original client SocketAddr!
    let (client_addr_ch, reply_ch) = send_sni_and_read_reply(proxy.local_addr(), chained_host);
    assert_eq!(reply_ch, b"CHAINED_OK");
    let ch_obs = chained_replica.observed.lock().unwrap();
    assert_eq!(ch_obs.len(), 1);
    assert_eq!(
        ch_obs[0].0,
        Some(client_addr_ch),
        "chained tenant router MUST preserve exact original client IP:port across both hops"
    );
    assert_eq!(ch_obs[0].1.as_deref(), Some(chained_host));
    drop(ch_obs);

    // 6c. L7 HTTP path (`PerServiceTenantRouter` in `HttpL7` mode):
    //     Strips spoofed X-Forwarded-For/Forwarded, injects real client IP from PROXY v2,
    //     evaluates Cookie BoundedConsistentHash, and emits upstream PROXY v2!
    let l7_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let l7_backend_addr = l7_listener.local_addr().unwrap();
    let l7_captured = Arc::new(Mutex::new((None::<SocketAddr>, String::new())));
    let l7_cap_bg = Arc::clone(&l7_captured);
    let l7_backend_thread = thread::spawn(move || {
        let (mut s, _) = l7_listener.accept().unwrap();
        let hdr = ProxyV2Header::read_from(&mut s).unwrap();
        let mut req_buf = [0u8; 4096];
        let n = s.read(&mut req_buf).unwrap();
        *l7_cap_bg.lock().unwrap() = (
            hdr.src_addr,
            String::from_utf8_lossy(&req_buf[..n]).into_owned(),
        );
        let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
        let _ = s.write_all(resp.as_bytes());
    });

    let l7_pool = Arc::new(ServicePool::new(
        "svc-l7".into(),
        1,
        100,
        BalancingPolicy::BoundedConsistentHash {
            key_source: HashKeySource::Cookie("session".into()),
            load_bound_pct: 125,
        },
        false,
    ));
    l7_pool.add_replica(JobId::new(3, 1), l7_backend_addr);

    let mut l7_router = PerServiceTenantRouter::start(
        "127.0.0.1:0".parse().unwrap(),
        l7_pool,
        TenantRouterMode::HttpL7(ClientIpForwardingConfig {
            trust_existing_xff: false,
            emit_forwarded: true,
            emit_proxy_v2: true,
        }),
    )
    .unwrap();

    // Simulate shared pass-through proxy delivering PROXY v2 carrying real external IP 203.0.113.42:54321
    // followed by a client HTTP request containing spoofed X-Forwarded-For / Forwarded headers.
    let real_external_client: SocketAddr = "203.0.113.42:54321".parse().unwrap();
    let edge_vip: SocketAddr = "198.51.100.1:443".parse().unwrap();
    let mut l7_conn = TcpStream::connect(l7_router.local_addr()).unwrap();
    let preamble = ProxyV2Header::proxy(real_external_client, edge_vip)
        .unwrap()
        .with_authority("l7--app--acme.rvisorapps.dev")
        .encode();
    l7_conn.write_all(&preamble).unwrap();
    let http_req = concat!(
        "GET /infer HTTP/1.1\r\n",
        "Host: l7--app--acme.rvisorapps.dev\r\n",
        "Cookie: session=abc123\r\n",
        "X-Forwarded-For: 9.9.9.9\r\n",
        "Forwarded: for=9.9.9.9\r\n",
        "\r\n"
    );
    l7_conn.write_all(http_req.as_bytes()).unwrap();
    let mut http_resp = String::new();
    let _ = l7_conn.read_to_string(&mut http_resp);
    assert!(http_resp.starts_with("HTTP/1.1 200 OK"));
    let _ = l7_backend_thread.join();

    let (seen_v2_src, seen_http) = l7_captured.lock().unwrap().clone();
    assert_eq!(seen_v2_src, Some(real_external_client));
    assert!(
        !seen_http.contains("9.9.9.9"),
        "spoofed client XFF/Forwarded headers MUST be stripped: {seen_http}"
    );
    assert!(seen_http.contains("X-Forwarded-For: 203.0.113.42\r\n"));
    assert!(
        seen_http.contains(
            "Forwarded: for=203.0.113.42;proto=https;host=l7--app--acme.rvisorapps.dev\r\n"
        )
    );

    // 6d. Dedicated-IP / Public-IPv6 path (`ExposureMode::PublicIpv6` + `EdgeRouter`):
    //     Preserves native L3 client IPv6 source address unchanged with zero proxy hop.
    let client_v6: Ipv6Addr = "2001:db8:cafe::99".parse().unwrap();
    let service_v6: Ipv6Addr = "2001:db8:beef::10".parse().unwrap();
    let job_v6 = JobId::new(4, 77);
    let edge_dir = Arc::new(InMemoryDirectory::new(1024, 64));
    edge_dir.set_dedicated_ip(IpAddr::V6(service_v6), LookupResult::Found(job_v6));
    edge_dir.set_location(
        job_v6,
        LookupResult::Found(SandboxLocation {
            job_id: job_v6,
            worker_id: 4,
            worker_addr: "127.0.0.1:45000".parse().unwrap(),
            epoch: PlacementEpoch(1),
            network_id: 400,
            region_id: 1,
        }),
    );
    let mut edge_router = EdgeRouter::new(
        EdgeRouterConfig::default(),
        edge_dir.clone(),
        edge_dir.clone(),
        edge_dir,
    );
    let raw_v6_pkt = build_ipv6_packet(client_v6, service_v6, 6, b"hello-ipv6-native");
    match edge_router.route_internet_packet(&raw_v6_pkt, Instant::now()) {
        RouteAction::ForwardToWorker { frame, .. } => {
            let (_hdr, inner_pkt) = decode_intra_region_frame(&frame, None).unwrap();
            let parsed = parse_ip_packet(inner_pkt).unwrap();
            match parsed {
                rvisor_infra_edge::packet::ParsedPacket::Ipv6 { src_ip, dst_ip, .. } => {
                    assert_eq!(src_ip, client_v6);
                    assert_eq!(dst_ip, service_v6);
                }
                other => panic!("expected native IPv6 packet, got {other:?}"),
            }
        }
        other => panic!("expected ForwardToWorker for PublicIpv6, got {other:?}"),
    }

    l7_router.shutdown();
    tenant_router_v2.shutdown();
    let _ = proxy.begin_node_drain(Duration::from_secs(1));
}
