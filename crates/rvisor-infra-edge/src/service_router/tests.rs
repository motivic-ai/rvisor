use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use http::header::{self, HeaderName, HeaderValue};
use rustls::SignatureScheme;
use rvisor_protocol::JobId;

use crate::api_client::RemoteSignScheme;
use crate::proxy_tier::{
    BalancingPolicy, IngressDirectory, IngressResolveError, ResolvedService, ServicePool,
};

use super::http_helpers::*;
use super::tls::{detect_remote_sign_scheme, rustls_sign_scheme};
use super::upstream_pool::{ReplicaKey, UpstreamPool};
use super::*;

#[test]
fn default_service_auth_constant_and_fail_closed_empty_tokens() {
    const { assert!(DEFAULT_SERVICE_AUTH_REQUIRED) };

    let default_with_tokens = ServiceAuthConfig::default_for_service(vec![b"tok-1".to_vec()]);
    assert_eq!(
        default_with_tokens.requires_auth(),
        DEFAULT_SERVICE_AUTH_REQUIRED
    );

    let default_empty = ServiceAuthConfig::default_for_service(Vec::new());
    assert_eq!(default_empty.requires_auth(), DEFAULT_SERVICE_AUTH_REQUIRED);

    // Fail-closed check: BearerTokens(vec![]) rejects every request (missing or present header).
    let mut no_hdr = http::HeaderMap::new();
    assert!(!ServiceAuthConfig::BearerTokens(vec![]).allows(&no_hdr));
    no_hdr.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer anything"),
    );
    assert!(!ServiceAuthConfig::BearerTokens(vec![]).allows(&no_hdr));

    // Explicit per-service overrides work independently of DEFAULT_SERVICE_AUTH_REQUIRED.
    let forced_public = ServiceAuthConfig::for_service(Some(false), vec![b"tok-1".to_vec()]);
    assert!(!forced_public.requires_auth());
    assert!(forced_public.allows(&http::HeaderMap::new()));

    let forced_auth = ServiceAuthConfig::for_service(Some(true), vec![b"tok-1".to_vec()]);
    assert!(forced_auth.requires_auth());
    assert!(!forced_auth.allows(&http::HeaderMap::new()));
    let mut valid_hdr = http::HeaderMap::new();
    valid_hdr.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer tok-1"),
    );
    assert!(forced_auth.allows(&valid_hdr));

    // ServiceRouterConfig builder hooks cleanly.
    let cfg = ServiceRouterConfig::default().with_default_service_auth(vec![b"s3cr3t".to_vec()]);
    assert_eq!(cfg.auth.requires_auth(), DEFAULT_SERVICE_AUTH_REQUIRED);
}

const TOKEN: &[u8] = b"rvst_0123456789abcdef01234567.c0ffee";

fn hashed(token_id: &str, token: &[u8], salt: [u8; 16]) -> HashedServiceToken {
    HashedServiceToken {
        token_id: token_id.to_owned(),
        salt,
        hash: service_token_hash(&salt, token),
    }
}

fn snapshot(auth_required: bool, tokens: Vec<HashedServiceToken>) -> ServiceAuthSnapshot {
    ServiceAuthSnapshot {
        auth_required,
        tokens,
        fetched_at: Instant::now(),
        max_age: Duration::from_secs(5),
    }
}

fn bearer(value: &str) -> http::HeaderMap {
    let mut h = http::HeaderMap::new();
    h.insert(header::AUTHORIZATION, HeaderValue::from_str(value).unwrap());
    h
}

#[test]
fn service_token_hash_matches_issue_278_definition() {
    let salt = [7u8; 16];
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"rvisor-service-token-v1\0");
    ctx.update(&salt);
    ctx.update(TOKEN);
    assert_eq!(
        service_token_hash(&salt, TOKEN).as_slice(),
        ctx.finish().as_ref()
    );
}

#[test]
fn hashed_tokens_accept_only_the_right_bearer_token() {
    let auth = Arc::new(HashedServiceAuth::new());
    let cfg = ServiceAuthConfig::HashedTokens(Arc::clone(&auth));
    assert!(!cfg.allows(&bearer("Bearer rvst_0123456789abcdef01234567.c0ffee")));

    auth.install(snapshot(
        true,
        vec![hashed("0123456789abcdef01234567", TOKEN, [9; 16])],
    ));
    assert!(cfg.allows(&bearer("Bearer rvst_0123456789abcdef01234567.c0ffee")));
    assert!(cfg.allows(&bearer("bearer  rvst_0123456789abcdef01234567.c0ffee ")));

    // Wrong secret, unknown id, malformed, wrong scheme, missing.
    assert!(!cfg.allows(&bearer("Bearer rvst_0123456789abcdef01234567.c0ffef")));
    assert!(!cfg.allows(&bearer("Bearer rvst_ffffffffffffffffffffffff.c0ffee")));
    assert!(!cfg.allows(&bearer("Bearer rvst_0123456789abcdef01234567.")));
    assert!(!cfg.allows(&bearer("Bearer rvst_.c0ffee")));
    assert!(!cfg.allows(&bearer("Bearer 0123456789abcdef01234567.c0ffee")));
    assert!(!cfg.allows(&bearer("Basic rvst_0123456789abcdef01234567.c0ffee")));
    assert!(!cfg.allows(&http::HeaderMap::new()));

    // Never from anywhere but `Authorization`: a query-string or other-header token is not read.
    let mut elsewhere = http::HeaderMap::new();
    elsewhere.insert(
        HeaderName::from_static("x-rvisor-token"),
        HeaderValue::from_static("rvst_0123456789abcdef01234567.c0ffee"),
    );
    assert!(!cfg.allows(&elsewhere));

    // Two `Authorization` headers are ambiguous: refused even if one is right.
    let mut twice = bearer("Bearer rvst_0123456789abcdef01234567.c0ffee");
    twice.append(header::AUTHORIZATION, HeaderValue::from_static("Bearer x"));
    assert!(!cfg.allows(&twice));

    // Revocation: the next snapshot without the token refuses it.
    auth.install(snapshot(true, Vec::new()));
    assert!(!cfg.allows(&bearer("Bearer rvst_0123456789abcdef01234567.c0ffee")));

    // `auth_required: false` from the API admits anyone; clearing denies again.
    auth.install(snapshot(false, Vec::new()));
    assert!(cfg.allows(&http::HeaderMap::new()));
    auth.clear();
    assert!(!cfg.allows(&http::HeaderMap::new()));
}

#[test]
fn hashed_tokens_deny_everything_once_the_snapshot_is_older_than_max_age() {
    let auth = HashedServiceAuth::new();
    let fetched_at = Instant::now();
    let max_age = Duration::from_millis(5000);
    let good = Some(TOKEN);
    auth.install(ServiceAuthSnapshot {
        auth_required: true,
        tokens: vec![hashed("0123456789abcdef01234567", TOKEN, [1; 16])],
        fetched_at,
        max_age,
    });
    assert!(auth.allows(good, fetched_at + max_age - Duration::from_millis(1)));
    assert!(!auth.allows(good, fetched_at + max_age));

    auth.install(ServiceAuthSnapshot {
        auth_required: false,
        tokens: Vec::new(),
        fetched_at,
        max_age,
    });
    assert!(auth.allows(None, fetched_at));
    assert!(!auth.allows(None, fetched_at + max_age));
}

#[test]
fn remote_sign_scheme_detects_p384_and_maps_to_rustls() {
    // SubjectPublicKeyInfo algorithm of a P-384 key: id-ecPublicKey + secp384r1.
    let p384_spki_alg = [
        0x30, 0x10, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x05, 0x2b, 0x81,
        0x04, 0x00, 0x22,
    ];
    assert_eq!(
        detect_remote_sign_scheme(&p384_spki_alg),
        RemoteSignScheme::EcdsaP384Sha384
    );
    assert_eq!(
        RemoteSignScheme::EcdsaP384Sha384.as_wire_str(),
        "ecdsa_p384_sha384"
    );
    assert_eq!(
        rustls_sign_scheme(RemoteSignScheme::EcdsaP384Sha384),
        SignatureScheme::ECDSA_NISTP384_SHA384
    );
}

/// Every lookup blocks until released, then answers `answer`; caches nothing.
struct BlockingDir {
    lookups: AtomicUsize,
    released: Mutex<bool>,
    release: Condvar,
    answer: Resolution,
}

impl BlockingDir {
    fn new(answer: Resolution) -> Arc<Self> {
        Arc::new(Self {
            lookups: AtomicUsize::new(0),
            released: Mutex::new(false),
            release: Condvar::new(),
            answer,
        })
    }

    fn open(&self) {
        *self.released.lock().unwrap() = true;
        self.release.notify_all();
    }
}

impl IngressDirectory for BlockingDir {
    fn resolve_hostname(&self, _hostname: &str) -> Resolution {
        self.lookups.fetch_add(1, Ordering::AcqRel);
        let released = self.released.lock().unwrap();
        drop(self.release.wait_while(released, |r| !*r).unwrap());
        self.answer.clone()
    }

    fn get_service_pool(&self, _service_id: &str) -> Option<Arc<ServicePool>> {
        None
    }

    fn resolve_hostname_cached(&self, _hostname: &str) -> Option<Resolution> {
        None
    }
}

fn resolved(service_id: &str) -> Resolution {
    Ok(ResolvedService {
        service_id: service_id.into(),
        tenant_id: 10,
        exposure: crate::proxy_tier::ExposureMode::SharedProxy,
        matched_hostname: String::new(),
        is_custom_domain: false,
        cert_id: None,
        pool: Arc::new(ServicePool::new(
            service_id.into(),
            10,
            BalancingPolicy::LeastInFlight,
            false,
        )),
    })
}

fn gated(dir: &Arc<BlockingDir>, per_sec: u32) -> Arc<GatedHosts> {
    let inner: Arc<dyn IngressDirectory> = dir.clone();
    Arc::new(GatedHosts::new(inner, per_sec, "web".into(), 10, &[]))
}

fn joined(gate: &GatedHosts, host: &str) -> usize {
    gate.in_flight
        .lock()
        .unwrap()
        .get(host)
        .map_or(0, Arc::strong_count)
}

fn wait_for(what: &str, mut pred: impl FnMut() -> bool) {
    let start = Instant::now();
    while !pred() {
        assert!(start.elapsed() < Duration::from_secs(30), "{what}");
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn waiters_share_the_leaders_failed_lookup() {
    let dir = BlockingDir::new(Err(IngressResolveError::Unavailable));
    let gate = gated(&dir, 1000);
    let clients: Vec<_> = (0..8)
        .map(|_| {
            let gate = Arc::clone(&gate);
            thread::spawn(move || gate.resolve_hostname("same.example"))
        })
        .collect();
    // The map's entry, the leader's and seven waiters'.
    wait_for("all eight requests join one lookup", || {
        joined(&gate, "same.example") == 9
    });
    dir.open();
    for c in clients {
        assert_eq!(
            c.join().unwrap().err(),
            Some(IngressResolveError::Unavailable)
        );
    }
    assert_eq!(dir.lookups.load(Ordering::Acquire), 1);
    assert_eq!(joined(&gate, "same.example"), 0);
}

#[test]
fn waiting_on_another_requests_lookup_is_bounded() {
    let dir = BlockingDir::new(resolved("web"));
    let mut g = GatedHosts::new(dir.clone(), 1000, "web".into(), 10, &[]);
    g.wait = Duration::from_millis(100);
    let gate = Arc::new(g);
    let leader = {
        let gate = Arc::clone(&gate);
        thread::spawn(move || gate.resolve_hostname("slow.example").is_ok())
    };
    wait_for("the leader's lookup starts", || {
        joined(&gate, "slow.example") > 0
    });
    let (tx, rx) = mpsc::channel();
    let waiter = {
        let gate = Arc::clone(&gate);
        thread::spawn(move || tx.send(gate.resolve_hostname("slow.example").err()))
    };
    let got = rx.recv_timeout(Duration::from_secs(30));
    dir.open();
    assert_eq!(
        got.expect("the waiter must give up"),
        Some(IngressResolveError::Unavailable)
    );
    waiter.join().unwrap().unwrap();
    assert!(leader.join().unwrap());
    assert_eq!(dir.lookups.load(Ordering::Acquire), 1);
}

#[test]
fn only_this_services_hosts_become_known_and_they_are_bounded() {
    let ours = BlockingDir::new(resolved("web"));
    ours.open();
    let gate = gated(&ours, 1000);
    for i in 0..MAX_KNOWN_HOSTS + 10 {
        assert!(gate.resolve_hostname(&format!("h{i}.example")).is_ok());
    }
    assert_eq!(gate.known.lock().unwrap().len(), MAX_KNOWN_HOSTS);

    for answer in [
        resolved("other"),
        Err(IngressResolveError::NotFound),
        Err(IngressResolveError::CustomDomainRevoked),
    ] {
        let dir = BlockingDir::new(answer);
        dir.open();
        let gate = gated(&dir, 1000);
        gate.known
            .lock()
            .unwrap()
            .insert("h.example".into(), KnownHostState::default());
        gate.resolve_hostname("h.example").ok();
        assert!(gate.known.lock().unwrap().is_empty());
    }

    let down = BlockingDir::new(Err(IngressResolveError::Unavailable));
    down.open();
    let gate = gated(&down, 1000);
    gate.known
        .lock()
        .unwrap()
        .insert("h.example".into(), KnownHostState::default());
    gate.resolve_hostname("h.example").ok();
    assert!(
        gate.known.lock().unwrap().contains_key("h.example"),
        "a failed lookup keeps the host known"
    );
}

#[test]
fn over_budget_refusal_is_answered_without_a_lookup() {
    let dir = BlockingDir::new(Err(IngressResolveError::NotFound));
    dir.open();
    let gate = gated(&dir, 3);
    gate.known
        .lock()
        .unwrap()
        .insert("ours.example".into(), KnownHostState::default());
    while gate.other_budget.take() {}
    assert_eq!(
        gate.resolve_hostname_cached("junk.example")
            .map(|r| r.err()),
        Some(Some(IngressResolveError::Unavailable))
    );
    assert!(gate.resolve_hostname_cached("ours.example").is_none());
    assert_eq!(dir.lookups.load(Ordering::Acquire), 0);
}

#[test]
fn seeded_known_hosts_are_normalized_deduplicated_and_capped() {
    let dir = BlockingDir::new(resolved("web"));
    dir.open();
    let mut seeds = vec![
        "  App.Example.COM.:443  ".to_owned(),
        "app.example.com".to_owned(),
        "APP.EXAMPLE.COM.".to_owned(),
        "".to_owned(),
        "   ".to_owned(),
        "singlelabel".to_owned(),
        "[::1]:443".to_owned(),
        "bad host.example".to_owned(),
    ];
    for i in 0..MAX_KNOWN_HOSTS + 20 {
        seeds.push(format!("H{i}.Example.COM."));
    }
    let gate = GatedHosts::new(dir, 100, "web".into(), 10, &seeds);
    let known = gate.known.lock().unwrap();
    assert_eq!(known.len(), MAX_KNOWN_HOSTS);
    assert!(known.contains_key("app.example.com"));
    assert!(known.contains_key("h0.example.com"));
    assert!(known.contains_key(&format!("h{}.example.com", MAX_KNOWN_HOSTS - 2)));
    assert!(!known.contains_key(&format!("h{}.example.com", MAX_KNOWN_HOSTS - 1)));
}

/// Per-host programmable directory with per-host lookup counts and no caching.
struct PerHostDir {
    answers: Mutex<HashMap<String, Resolution>>,
    lookups: Mutex<HashMap<String, usize>>,
}

impl PerHostDir {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(HashMap::new()),
            lookups: Mutex::new(HashMap::new()),
        })
    }

    fn set(&self, host: &str, answer: Resolution) {
        self.answers.lock().unwrap().insert(host.to_owned(), answer);
    }

    fn lookups_for(&self, host: &str) -> usize {
        self.lookups.lock().unwrap().get(host).copied().unwrap_or(0)
    }
}

impl IngressDirectory for PerHostDir {
    fn resolve_hostname(&self, hostname: &str) -> Resolution {
        *self
            .lookups
            .lock()
            .unwrap()
            .entry(hostname.to_owned())
            .or_insert(0) += 1;
        self.answers
            .lock()
            .unwrap()
            .get(hostname)
            .cloned()
            .unwrap_or(Err(IngressResolveError::NotFound))
    }

    fn get_service_pool(&self, _service_id: &str) -> Option<Arc<ServicePool>> {
        None
    }

    fn resolve_hostname_cached(&self, _hostname: &str) -> Option<Resolution> {
        None
    }
}

#[test]
fn failing_known_host_backs_off_without_starving_peer_and_recovers() {
    assert_eq!(
        failure_backoff(Duration::from_millis(50), Duration::from_millis(200), 1),
        Duration::from_millis(50)
    );
    assert_eq!(
        failure_backoff(Duration::from_millis(50), Duration::from_millis(200), 2),
        Duration::from_millis(100)
    );
    assert_eq!(
        failure_backoff(Duration::from_millis(50), Duration::from_millis(200), 3),
        Duration::from_millis(200)
    );
    assert_eq!(
        failure_backoff(Duration::from_millis(50), Duration::from_millis(200), 32),
        Duration::from_millis(200)
    );

    let dir = PerHostDir::new();
    dir.set("failing.example", Err(IngressResolveError::Unavailable));
    dir.set("healthy.example", resolved("web"));

    let seeds = vec!["failing.example".to_owned(), "healthy.example".to_owned()];
    let mut gate = GatedHosts::new(dir.clone(), 2, "web".into(), 10, &seeds);
    gate.backoff_base = Duration::from_millis(40);
    gate.backoff_max = Duration::from_millis(160);

    // Hammer the failing known host: only the first request consumes a token and hits
    // `inner`; subsequent requests during cooldown are refused immediately.
    for _ in 0..20 {
        assert_eq!(
            gate.resolve_hostname("failing.example").err(),
            Some(IngressResolveError::Unavailable)
        );
    }
    assert_eq!(dir.lookups_for("failing.example"), 1);
    assert_eq!(
        gate.resolve_hostname_cached("failing.example")
            .map(|r| r.err()),
        Some(Some(IngressResolveError::Unavailable))
    );

    // The peer known host is not starved out of `known_budget`.
    assert!(gate.resolve_hostname("healthy.example").is_ok());
    assert_eq!(dir.lookups_for("healthy.example"), 1);

    // Once the directory recovers and cooldown elapses, the failing host recovers and
    // resets its backoff state.
    dir.set("failing.example", resolved("web"));
    wait_for("failing known host recovers after backoff", || {
        gate.resolve_hostname("failing.example").is_ok()
    });
    let state = gate.known.lock().unwrap()["failing.example"];
    assert_eq!(state.consecutive_failures, 0);
    assert!(state.retry_after.is_none());
}

#[test]
fn hop_by_hop_strips_connection_listed_headers_and_non_ws_h2c_upgrade() {
    let mut req_headers = http::HeaderMap::new();
    req_headers.insert(
        http::header::CONNECTION,
        http::HeaderValue::from_static("keep-alive, X-Custom-Hop, HTTP2-Settings, Upgrade"),
    );
    req_headers.insert(http::header::UPGRADE, http::HeaderValue::from_static("h2c"));
    req_headers.insert(
        http::header::HeaderName::from_static("x-custom-hop"),
        http::HeaderValue::from_static("smuggled"),
    );
    req_headers.insert(
        http::header::HeaderName::from_static("http2-settings"),
        http::HeaderValue::from_static("AAMAAABkAAQAAP__"),
    );
    req_headers.insert(
        http::header::HeaderName::from_static("x-keep-me"),
        http::HeaderValue::from_static("ok"),
    );

    strip_h1_hop_by_hop_request_headers(&mut req_headers, false);
    assert!(!req_headers.contains_key(http::header::CONNECTION));
    assert!(!req_headers.contains_key(http::header::UPGRADE));
    assert!(!req_headers.contains_key("x-custom-hop"));
    assert!(!req_headers.contains_key("http2-settings"));
    assert_eq!(req_headers.get("x-keep-me").unwrap(), "ok");

    // WebSocket upgrade requests preserve Connection + Upgrade.
    let mut ws_headers = http::HeaderMap::new();
    ws_headers.insert(
        http::header::CONNECTION,
        http::HeaderValue::from_static("Upgrade"),
    );
    ws_headers.insert(
        http::header::UPGRADE,
        http::HeaderValue::from_static("websocket"),
    );
    strip_h1_hop_by_hop_request_headers(&mut ws_headers, true);
    assert_eq!(ws_headers.get(http::header::UPGRADE).unwrap(), "websocket");
    assert_eq!(ws_headers.get(http::header::CONNECTION).unwrap(), "Upgrade");

    // Response hop-by-hop stripping also removes custom headers nominated in `Connection:`.
    let mut resp_headers = http::HeaderMap::new();
    resp_headers.insert(
        http::header::CONNECTION,
        http::HeaderValue::from_static("X-Internal-Hop"),
    );
    resp_headers.insert(
        http::header::HeaderName::from_static("x-internal-hop"),
        http::HeaderValue::from_static("secret"),
    );
    resp_headers.insert(
        http::header::HeaderName::from_static("x-app-header"),
        http::HeaderValue::from_static("visible"),
    );
    strip_h1_hop_by_hop_response_headers(&mut resp_headers);
    assert!(!resp_headers.contains_key(http::header::CONNECTION));
    assert!(!resp_headers.contains_key("x-internal-hop"));
    assert_eq!(resp_headers.get("x-app-header").unwrap(), "visible");
}

#[test]
fn upstream_pool_sync_evicts_removed_and_replaced_replicas() {
    let pool = ServicePool::new(
        "svc-evict".to_owned(),
        1,
        BalancingPolicy::RoundRobin,
        false,
    );
    let r1 = JobId::new(1, 101);
    let r2 = JobId::new(1, 102);
    let addr1: SocketAddr = "127.0.0.1:4101".parse().unwrap();
    let addr2: SocketAddr = "127.0.0.1:4102".parse().unwrap();
    let addr2_new: SocketAddr = "127.0.0.1:4103".parse().unwrap();

    pool.add_replica(r1, addr1);
    pool.add_replica(r2, addr2);

    let upstream = UpstreamPool::new(Duration::from_secs(1));
    let _ = upstream.slot_for(ReplicaKey {
        replica_id: r1,
        addr: addr1,
        reset_gen: 0,
    });
    let _ = upstream.slot_for(ReplicaKey {
        replica_id: r2,
        addr: addr2,
        reset_gen: 0,
    });
    assert_eq!(upstream.slot_count(), 2);

    // First sync retains both live replicas.
    upstream.sync_with_pool(&pool);
    assert_eq!(upstream.slot_count(), 2);

    // In-place rollback bumps reset_gen for r1 and evicts its pre-rollback slot while keeping r1 live.
    assert_eq!(pool.mark_replica_reset(r1), Some(1));
    assert_eq!(pool.eligible_replica_count(), 2);
    upstream.sync_with_pool(&pool);
    assert_eq!(upstream.slot_count(), 1);

    // Re-insert r1 at reset_gen=1, then remove r1 -> evicted.
    let _ = upstream.slot_for(ReplicaKey {
        replica_id: r1,
        addr: addr1,
        reset_gen: 1,
    });
    assert_eq!(upstream.slot_count(), 2);

    // Removing r1 from ServicePool (as `reconcile_replica_pool` does) evicts r1's slot on sync.
    assert!(pool.remove_replica(r1));
    upstream.sync_with_pool(&pool);
    assert_eq!(upstream.slot_count(), 1);

    // Replacing r2's address evicts the stale (r2, addr2) slot too.
    pool.upsert_replica_state(r2, addr2_new, true, None);
    upstream.sync_with_pool(&pool);
    assert_eq!(upstream.slot_count(), 0);
}
