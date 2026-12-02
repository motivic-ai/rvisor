#![forbid(unsafe_code)]

//! `ServiceAuthFeed` + `ServiceRouter` against a scripted stand-in for
//! `GET /v1/internal/ingress/service-auth` (issue 278): revocation within the poll cadence,
//! any non-200 denies, a snapshot older than `max_age_ms` denies, and refused requests never
//! reach scale-from-zero. Also: the feed's poll floor, the router's pre-lookup host validation
//! and host-lookup budget, and service tokens stripped before the replica. The same flow against the real
//! `rvisor-infra-api` binary is in `live_api_service_auth.rs`.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_edge::api_client::{
    ApiClientConfig, MIN_SERVICE_AUTH_POLL, ServiceAuthFeed, ServiceAuthFeedConfig,
};
use rvisor_infra_edge::proxy_tier::{
    BalancingPolicy, ExposureMode, IngressDirectory, IngressResolveError, ReplicaWakeup,
    ResolvedService, ScaleFromZeroConfig, ScaleFromZeroCoordinator, ServicePool, WakeDemand,
    WakeupError,
};
use rvisor_infra_edge::service_router::{
    ServiceAuthConfig, ServiceRouter, ServiceRouterConfig, service_token_hash,
};
use rvisor_protocol::JobId;

const SERVICE: &str = "web";
const TENANT: u64 = 10;
const TOKEN_ID: &str = "0123456789abcdef01234567";
const TOKEN: &str = "rvst_0123456789abcdef01234567.5ec2e7";
const SALT: [u8; 16] = [0x5a; 16];
const MAX_AGE_MS: u64 = 600;
const POLL: Duration = Duration::from_millis(50);
const SIGNER: &str = "feed-test-signer";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn snapshot_body(auth_required: bool, with_token: bool) -> String {
    let tokens = if with_token {
        format!(
            r#"{{"token_id":"{TOKEN_ID}","salt_hex":"{}","hash_hex":"{}"}}"#,
            hex(&SALT),
            hex(&service_token_hash(&SALT, TOKEN.as_bytes()))
        )
    } else {
        String::new()
    };
    format!(
        r#"{{"auth_mode":"bearer_token","auth_required":{auth_required},"directory_epoch":"0123456789abcdef","directory_version":3,"max_age_ms":{MAX_AGE_MS},"service_id":"{SERVICE}","tenant_id":{TENANT},"token_hash":"rvisor-service-token-v1","token_version":1,"tokens":[{tokens}]}}"#
    )
}

/// Answers every request with the current `(status, body)`, counting requests and checking
/// that each carries the signer token on the snapshot path.
struct ScriptedApi {
    addr: SocketAddr,
    reply: Arc<Mutex<(u16, String)>>,
    hits: Arc<AtomicUsize>,
    bad_requests: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ScriptedApi {
    fn start(status: u16, body: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind scripted api");
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let reply = Arc::new(Mutex::new((status, body)));
        let hits = Arc::new(AtomicUsize::new(0));
        let bad_requests = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (r, h, b, st) = (
            Arc::clone(&reply),
            Arc::clone(&hits),
            Arc::clone(&bad_requests),
            Arc::clone(&stop),
        );
        let thread = thread::spawn(move || {
            while !st.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut conn, _)) => {
                        conn.set_nonblocking(false).unwrap();
                        conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                        let head = read_head(&mut conn);
                        let first = head.lines().next().unwrap_or_default().to_owned();
                        let want_path =
                            format!("GET /v1/internal/ingress/service-auth?service_id={SERVICE} ");
                        let want_auth = format!("authorization: bearer {SIGNER}");
                        if !first.starts_with(&want_path)
                            || !head.to_ascii_lowercase().contains(&want_auth)
                        {
                            b.fetch_add(1, Ordering::AcqRel);
                        }
                        h.fetch_add(1, Ordering::AcqRel);
                        let (status, body) = r.lock().unwrap().clone();
                        let resp = format!(
                            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = conn.write_all(resp.as_bytes());
                    }
                    Err(_) => thread::sleep(Duration::from_millis(2)),
                }
            }
        });
        Self {
            addr,
            reply,
            hits,
            bad_requests,
            stop,
            thread: Some(thread),
        }
    }

    fn set(&self, status: u16, body: String) {
        *self.reply.lock().unwrap() = (status, body);
    }

    /// Stop answering and close the listener: the feed now sees connection errors.
    fn shut(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for ScriptedApi {
    fn drop(&mut self) {
        self.shut();
    }
}

const MAX_MOCK_HTTP_HEADER_BYTES: usize = 64 * 1024;

fn read_head(conn: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") && buf.len() < MAX_MOCK_HTTP_HEADER_BYTES {
        match conn.read(&mut byte) {
            Ok(1) => buf.push(byte[0]),
            _ => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

struct CountingWakeup(Arc<AtomicUsize>);

impl ReplicaWakeup for CountingWakeup {
    fn ensure_replica(&self, _service_id: &str, _demand: WakeDemand) -> Result<(), WakeupError> {
        self.0.fetch_add(1, Ordering::AcqRel);
        Err(WakeupError("no replica in this test".into()))
    }
}

/// HTTP/1.1 request to the router; returns the status code.
fn get(router: SocketAddr, path: &str, authorization: Option<&str>) -> u16 {
    get_host(router, "web.svc.rvisor.local", path, authorization)
}

fn get_host(router: SocketAddr, host: &str, path: &str, authorization: Option<&str>) -> u16 {
    let head = head_host(router, host, path, authorization);
    head.split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or_else(|| panic!("bad response: {head}"))
}

fn head_host(router: SocketAddr, host: &str, path: &str, authorization: Option<&str>) -> String {
    let mut s = TcpStream::connect_timeout(&router, Duration::from_secs(2)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    if let Some(a) = authorization {
        req.push_str(&format!("Authorization: {a}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    String::from_utf8_lossy(&raw).into_owned()
}

/// Time until `pred` holds, polling every 5 ms, or panic after `limit`.
fn until(limit: Duration, what: &str, mut pred: impl FnMut() -> bool) -> Duration {
    let start = Instant::now();
    while !pred() {
        assert!(start.elapsed() < limit, "{what}: not within {limit:?}");
        thread::sleep(Duration::from_millis(5));
    }
    start.elapsed()
}

#[test]
fn feed_admits_issued_tokens_and_denies_after_revoke_non_200_and_staleness() {
    let mut api = ScriptedApi::start(200, snapshot_body(true, true));
    let feed = ServiceAuthFeed::start(ServiceAuthFeedConfig {
        poll_interval: POLL,
        ..ServiceAuthFeedConfig::new(
            ApiClientConfig::new(api.addr).with_ingress_signer_token(SIGNER),
            SERVICE,
            TENANT,
        )
    })
    .expect("start feed");

    let wakeups = Arc::new(AtomicUsize::new(0));
    let wakeup: Arc<dyn ReplicaWakeup> = Arc::new(CountingWakeup(Arc::clone(&wakeups)));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_millis(200),
            ..ScaleFromZeroConfig::default()
        },
        Arc::clone(&wakeup),
    ));
    let pool = Arc::new(ServicePool::new(
        SERVICE.into(),
        TENANT,
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    let router = ServiceRouter::start(
        ServiceRouterConfig {
            service_id: SERVICE.into(),
            tenant_id: TENANT,
            auth: feed.auth_config(),
            scale_from_zero: Some((coord, wakeup)),
            ..ServiceRouterConfig::default()
        },
        pool,
    )
    .expect("start router");
    let at = router.local_addr();
    let good = format!("Bearer {TOKEN}");
    // Past the gate a request reaches scale-from-zero, whose wakeup fails here: `503`.
    let admitted = |auth: Option<&str>| get(at, "/", auth) == 503;

    until(Duration::from_secs(3), "first snapshot", || {
        admitted(Some(&good))
    });
    let woken = wakeups.load(Ordering::Acquire);
    assert!(woken >= 1);

    let wrong_secret = "Bearer rvst_0123456789abcdef01234567.5ec2e8";
    let unknown_id = "Bearer rvst_ffffffffffffffffffffffff.5ec2e7";
    for auth in [None, Some(wrong_secret), Some(unknown_id), Some(TOKEN)] {
        assert_eq!(get(at, "/", auth), 401, "{auth:?}");
    }
    for path in [
        format!("/?token={TOKEN}"),
        format!("/?access_token={TOKEN}"),
    ] {
        assert_eq!(get(at, &path, None), 401, "{path}");
    }
    assert_eq!(
        wakeups.load(Ordering::Acquire),
        woken,
        "refused requests must never reach scale-from-zero"
    );

    // Revocation reaches the router within the poll cadence.
    api.set(200, snapshot_body(true, false));
    let lag = until(Duration::from_millis(MAX_AGE_MS), "revocation", || {
        get(at, "/", Some(&good)) == 401
    });
    println!("revocation observed after {lag:?} (poll {POLL:?})");

    // `auth_required: false` from the API admits a request without a token.
    api.set(200, snapshot_body(false, false));
    until(Duration::from_millis(MAX_AGE_MS), "public snapshot", || {
        admitted(None)
    });

    // Any non-200 answer clears the snapshot at once.
    for status in [404, 403, 500] {
        api.set(200, snapshot_body(true, true));
        until(Duration::from_millis(MAX_AGE_MS), "re-issue", || {
            admitted(Some(&good))
        });
        api.set(
            status,
            r#"{"error":"service_not_found","directory_epoch":"0123456789abcdef","directory_version":3}"#.into(),
        );
        // Well inside `max_age`: only the clear on non-200 can deny this fast.
        until(
            Duration::from_millis(MAX_AGE_MS / 3),
            "non-200 deny",
            || get(at, "/", Some(&good)) == 401,
        );
    }

    // API unreachable: the last snapshot holds until `max_age_ms` from its fetch start, then
    // everything is denied.
    api.set(200, snapshot_body(true, true));
    until(Duration::from_millis(MAX_AGE_MS), "re-issue", || {
        admitted(Some(&good))
    });
    api.shut();
    let shut_at = Instant::now();
    thread::sleep(Duration::from_millis(MAX_AGE_MS / 2));
    assert!(
        admitted(Some(&good)),
        "a transport error must keep the last snapshot until max_age"
    );
    until(
        Duration::from_millis(MAX_AGE_MS + 500).saturating_sub(shut_at.elapsed()),
        "stale deny",
        || get(at, "/", Some(&good)) == 401,
    );
    println!(
        "stale snapshot denied {:?} after the API went away (max_age {MAX_AGE_MS} ms)",
        shut_at.elapsed()
    );

    assert!(api.hits.load(Ordering::Acquire) > 0);
    assert_eq!(api.bad_requests.load(Ordering::Acquire), 0);
    drop(router);
    drop(feed);
}

#[test]
fn feed_never_polls_faster_than_its_floor_and_refuses_a_tiny_max_age() {
    let api = ScriptedApi::start(200, snapshot_body(true, true));
    let feed = ServiceAuthFeed::start(ServiceAuthFeedConfig {
        poll_interval: Duration::ZERO,
        ..ServiceAuthFeedConfig::new(
            ApiClientConfig::new(api.addr).with_ingress_signer_token(SIGNER),
            SERVICE,
            TENANT,
        )
    })
    .expect("start feed");
    let admitted = || feed.auth().allows(Some(TOKEN.as_bytes()), Instant::now());
    until(Duration::from_secs(2), "good snapshot", admitted);

    let tiny = snapshot_body(true, true).replace(
        &format!(r#""max_age_ms":{MAX_AGE_MS}"#),
        r#""max_age_ms":0"#,
    );
    api.set(200, tiny);
    until(Duration::from_secs(1), "tiny max_age denies", || {
        !admitted()
    });

    let window = Duration::from_millis(500);
    let before = api.hits.load(Ordering::Acquire);
    thread::sleep(window);
    let hits = api.hits.load(Ordering::Acquire) - before;
    assert!(!admitted());
    drop(feed);
    let ceiling = (window.as_millis() / MIN_SERVICE_AUTH_POLL.as_millis()) as usize + 2;
    println!("{hits} snapshot GETs in {window:?} with max_age_ms 0 and poll_interval 0");
    assert!(hits >= 1, "the feed must keep polling");
    assert!(
        hits <= ceiling,
        "{hits} GETs in {window:?}: more than {ceiling}"
    );
}

/// Counts every lookup; knows no host.
struct CountingDirectory(AtomicUsize);

impl IngressDirectory for CountingDirectory {
    fn resolve_hostname(&self, _hostname: &str) -> Result<ResolvedService, IngressResolveError> {
        self.0.fetch_add(1, Ordering::AcqRel);
        Err(IngressResolveError::NotFound)
    }

    fn get_service_pool(&self, _service_id: &str) -> Option<Arc<ServicePool>> {
        None
    }
}

#[test]
fn host_check_refuses_non_dns_and_oversized_hosts_without_a_lookup() {
    let dir = Arc::new(CountingDirectory(AtomicUsize::new(0)));
    let hosts: Arc<dyn IngressDirectory> = dir.clone();
    let pool = Arc::new(ServicePool::new(
        SERVICE.into(),
        TENANT,
        1,
        BalancingPolicy::LeastInFlight,
        false,
    ));
    let router = ServiceRouter::start(
        ServiceRouterConfig {
            service_id: SERVICE.into(),
            tenant_id: TENANT,
            ..ServiceRouterConfig::default()
        }
        .with_service_hosts(hosts),
        pool,
    )
    .expect("start router");
    let at = router.local_addr();
    let long_label = format!("{}.example", "a".repeat(64));
    let long_name = format!("{}example", "abcdefghi.".repeat(26));
    for host in [
        long_label.as_str(),
        long_name.as_str(),
        "bad_host.example",
        "-dash.example",
        "single-label",
        "[::1]",
    ] {
        assert_eq!(get_host(at, host, "/", None), 404, "{host}");
    }
    assert_eq!(
        dir.0.load(Ordering::Acquire),
        0,
        "no lookup for an invalid host"
    );
    assert_eq!(get_host(at, "unknown.example", "/", None), 404);
    assert_eq!(dir.0.load(Ordering::Acquire), 1);
}

type Heads = Arc<Mutex<Vec<String>>>;

/// Plain HTTP/1.1 replica recording every request head.
fn recording_replica() -> (SocketAddr, Heads, Arc<AtomicBool>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let (h, st) = (Arc::clone(&heads), Arc::clone(&stop));
    let t = thread::spawn(move || {
        while !st.load(Ordering::Acquire) {
            let Ok((mut c, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(2));
                continue;
            };
            c.set_nonblocking(false).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            h.lock().unwrap().push(read_head(&mut c));
            let _ =
                c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        }
    });
    (addr, heads, stop, t)
}

#[test]
fn service_tokens_are_stripped_before_the_replica() {
    let (replica, heads, stop, t) = recording_replica();
    let pool = Arc::new(ServicePool::new(
        SERVICE.into(),
        TENANT,
        1,
        BalancingPolicy::LeastInFlight,
        false,
    ));
    pool.add_replica(JobId::new(0, 1), replica);
    let router = ServiceRouter::start(
        ServiceRouterConfig {
            service_id: SERVICE.into(),
            tenant_id: TENANT,
            auth: ServiceAuthConfig::BearerTokens(vec![
                TOKEN.as_bytes().to_vec(),
                b"app-own-token".to_vec(),
            ]),
            ..ServiceRouterConfig::default()
        },
        pool,
    )
    .expect("start router");
    let at = router.local_addr();
    assert_eq!(get(at, "/", Some(&format!("Bearer {TOKEN}"))), 200);
    assert_eq!(get(at, "/", Some("Bearer app-own-token")), 200);
    drop(router);
    stop.store(true, Ordering::Release);
    t.join().unwrap();
    let heads = heads.lock().unwrap();
    assert_eq!(heads.len(), 2);
    assert!(
        !heads[0].to_ascii_lowercase().contains("authorization"),
        "an rvst_ service token reached the replica: {}",
        heads[0]
    );
    assert!(
        heads[1].contains("Bearer app-own-token"),
        "a non-service bearer header is forwarded unchanged: {}",
        heads[1]
    );
}

/// Knows no host. Counts lookups, each taking `delay`; caches the answer only if `cache` is
/// set; a lookup fails as `Unavailable` (not cached) if `fail` is set.
struct SlowDirectory {
    lookups: AtomicUsize,
    delay: Duration,
    cache: bool,
    fail: bool,
    cached: Mutex<std::collections::HashSet<String>>,
}

impl SlowDirectory {
    fn new(delay: Duration, cache: bool) -> Arc<Self> {
        Arc::new(Self {
            lookups: AtomicUsize::new(0),
            delay,
            cache,
            fail: false,
            cached: Mutex::new(Default::default()),
        })
    }

    fn failing(delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            lookups: AtomicUsize::new(0),
            delay,
            cache: false,
            fail: true,
            cached: Mutex::new(Default::default()),
        })
    }
}

impl IngressDirectory for SlowDirectory {
    fn resolve_hostname(&self, hostname: &str) -> Result<ResolvedService, IngressResolveError> {
        self.lookups.fetch_add(1, Ordering::AcqRel);
        thread::sleep(self.delay);
        if self.fail {
            return Err(IngressResolveError::Unavailable);
        }
        if self.cache {
            self.cached.lock().unwrap().insert(hostname.to_owned());
        }
        Err(IngressResolveError::NotFound)
    }

    fn get_service_pool(&self, _service_id: &str) -> Option<Arc<ServicePool>> {
        None
    }

    fn resolve_hostname_cached(
        &self,
        hostname: &str,
    ) -> Option<Result<ResolvedService, IngressResolveError>> {
        self.cached
            .lock()
            .unwrap()
            .contains(hostname)
            .then_some(Err(IngressResolveError::NotFound))
    }
}

const REAL_HOST: &str = "web.svc.rvisor.local";

/// Like `ApiIngressDirectory`: while `real_ok`, `REAL_HOST` is this service's for
/// `positive_ttl` per lookup; any other host is unknown for 2 s. Expired entries are not served.
struct TtlDirectory {
    real_lookups: AtomicUsize,
    real_ok: AtomicBool,
    positive_ttl: Duration,
    cache: Mutex<HashMap<String, (bool, Instant)>>,
    pool: Arc<ServicePool>,
}

impl TtlDirectory {
    fn answer(&self, ok: bool) -> Result<ResolvedService, IngressResolveError> {
        if !ok {
            return Err(IngressResolveError::NotFound);
        }
        Ok(ResolvedService {
            service_id: SERVICE.into(),
            tenant_id: TENANT,
            network_id: 1,
            exposure: ExposureMode::SharedProxy,
            matched_hostname: REAL_HOST.into(),
            is_custom_domain: false,
            cert_id: None,
            pool: Arc::clone(&self.pool),
        })
    }
}

impl IngressDirectory for TtlDirectory {
    fn resolve_hostname(&self, hostname: &str) -> Result<ResolvedService, IngressResolveError> {
        let real = hostname == REAL_HOST;
        if real {
            self.real_lookups.fetch_add(1, Ordering::AcqRel);
        }
        let ok = real && self.real_ok.load(Ordering::Acquire);
        let ttl = if ok {
            self.positive_ttl
        } else {
            Duration::from_secs(2)
        };
        self.cache
            .lock()
            .unwrap()
            .insert(hostname.to_owned(), (ok, Instant::now() + ttl));
        self.answer(ok)
    }

    fn get_service_pool(&self, _service_id: &str) -> Option<Arc<ServicePool>> {
        Some(Arc::clone(&self.pool))
    }

    fn resolve_hostname_cached(
        &self,
        hostname: &str,
    ) -> Option<Result<ResolvedService, IngressResolveError>> {
        let (ok, expires) = *self.cache.lock().unwrap().get(hostname)?;
        (Instant::now() < expires).then(|| self.answer(ok))
    }
}

/// A router that denies every request past the host check (`401`).
fn router_with_hosts(hosts: Arc<dyn IngressDirectory>, per_sec: u32) -> io::Result<ServiceRouter> {
    let pool = Arc::new(ServicePool::new(
        SERVICE.into(),
        TENANT,
        1,
        BalancingPolicy::LeastInFlight,
        false,
    ));
    ServiceRouter::start(
        ServiceRouterConfig {
            service_id: SERVICE.into(),
            tenant_id: TENANT,
            auth: ServiceAuthConfig::BearerTokens(Vec::new()),
            host_lookups_per_sec: per_sec,
            ..ServiceRouterConfig::default()
        }
        .with_service_hosts(hosts),
        pool,
    )
}

#[test]
fn concurrent_misses_for_one_host_share_one_lookup() {
    let dir = SlowDirectory::new(Duration::from_millis(200), true);
    let router = router_with_hosts(dir.clone(), 1000).expect("start router");
    let at = router.local_addr();
    let clients: Vec<_> = (0..8)
        .map(|_| thread::spawn(move || get_host(at, "same.example", "/", None)))
        .collect();
    for c in clients {
        assert_eq!(c.join().unwrap(), 404);
    }
    assert_eq!(dir.lookups.load(Ordering::Acquire), 1);
}

#[test]
fn concurrent_misses_share_a_failed_lookup() {
    let lookup = Duration::from_millis(500);
    let dir = SlowDirectory::failing(lookup);
    let router = router_with_hosts(dir.clone(), 1000).expect("start router");
    let at = router.local_addr();
    let start = Instant::now();
    let clients: Vec<_> = (0..8)
        .map(|_| thread::spawn(move || (get_host(at, "same.example", "/", None), start.elapsed())))
        .collect();
    // Waiters that lined up behind each other would take up to 8 lookups.
    for c in clients {
        let (code, took) = c.join().unwrap();
        assert_eq!(code, 503);
        assert!(took < 4 * lookup, "answered after {took:?}");
    }
    println!(
        "{} lookups for 8 concurrent requests",
        dir.lookups.load(Ordering::Acquire)
    );
}

#[test]
fn uncached_host_lookups_are_rate_limited_before_auth() {
    let dir = SlowDirectory::new(Duration::ZERO, false);
    let per_sec = 20;
    let router = router_with_hosts(dir.clone(), per_sec).expect("start router");
    let at = router.local_addr();
    let window = Duration::from_millis(500);
    let start = Instant::now();
    let (mut sent, mut refused) = (0usize, 0usize);
    while start.elapsed() < window {
        match get_host(at, &format!("h{sent}.example"), "/", None) {
            404 => {}
            503 => refused += 1,
            other => panic!("uncached host got {other}"),
        }
        sent += 1;
    }
    let elapsed = start.elapsed().as_secs_f64();
    let lookups = dir.lookups.load(Ordering::Acquire);
    // Burst `per_sec`, then `per_sec` per second, plus one token of rounding.
    let ceiling = per_sec as usize + (elapsed * f64::from(per_sec)).ceil() as usize + 1;
    println!("{lookups} lookups for {sent} distinct uncached hosts in {elapsed:.3} s");
    assert!(lookups <= ceiling, "{lookups} lookups: more than {ceiling}");
    assert!(sent > 2 * lookups, "the limit must have refused most hosts");
    assert_eq!(refused, sent - lookups, "a refusal is a 503, not a 404");
}

#[test]
fn a_zero_host_lookup_budget_is_refused_at_start() {
    let err = router_with_hosts(SlowDirectory::new(Duration::ZERO, false), 0)
        .err()
        .expect("host_lookups_per_sec 0 must not start");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn junk_host_flood_does_not_starve_this_services_hosts() {
    let ttl = Duration::from_millis(250);
    let dir = Arc::new(TtlDirectory {
        real_lookups: AtomicUsize::new(0),
        real_ok: AtomicBool::new(true),
        positive_ttl: ttl,
        cache: Mutex::new(HashMap::new()),
        pool: Arc::new(ServicePool::new(
            SERVICE.into(),
            TENANT,
            1,
            BalancingPolicy::LeastInFlight,
            false,
        )),
    });
    let router = router_with_hosts(dir.clone(), 20).expect("start router");
    let at = router.local_addr();
    assert_eq!(
        get(at, "/", None),
        401,
        "the real host passes the host check"
    );

    let stop = Arc::new(AtomicBool::new(false));
    let refused = Arc::new(AtomicUsize::new(0));
    let attackers: Vec<_> = (0..4)
        .map(|t| {
            let (stop, refused) = (Arc::clone(&stop), Arc::clone(&refused));
            thread::spawn(move || {
                let mut i = 0u64;
                while !stop.load(Ordering::Acquire) {
                    match get_host(at, &format!("j{t}-{i}.example"), "/", None) {
                        404 => {}
                        503 => {
                            refused.fetch_add(1, Ordering::AcqRel);
                        }
                        other => panic!("junk host got {other}"),
                    }
                    i += 1;
                }
            })
        })
        .collect();
    let flood = || {
        until(
            Duration::from_secs(30),
            "the flood exhausts the budget",
            || refused.load(Ordering::Acquire) > 0,
        );

        // The real host's entry expires every `ttl`: each refresh happens during the flood.
        let before = dir.real_lookups.load(Ordering::Acquire);
        let start = Instant::now();
        let mut sent = 0;
        while dir.real_lookups.load(Ordering::Acquire) < before + 4 {
            assert!(start.elapsed() < Duration::from_secs(30), "no refresh");
            assert_eq!(get(at, "/", None), 401, "real host, request {sent}");
            sent += 1;
            thread::sleep(Duration::from_millis(20));
        }
        println!("{sent} requests to the real host, 4 refreshes, all past the host check");

        let head = (0..1000)
            .map(|i| head_host(at, &format!("probe{i}.example"), "/", None))
            .find(|h| h.starts_with("HTTP/1.1 503"))
            .expect("a refusal over budget");
        assert!(
            head.to_ascii_lowercase().contains("\r\nretry-after: 1\r\n"),
            "{head}"
        );

        // Known hosts keep no stale entry: removed from the API, the host is refused once its
        // positive entry expires.
        dir.real_ok.store(false, Ordering::Release);
        let took = until(8 * ttl, "removed host refused", || {
            get(at, "/", None) == 404
        });
        println!("removed host refused after {took:?} (positive TTL {ttl:?})");
    };
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(flood));
    stop.store(true, Ordering::Release);
    for a in attackers {
        a.join().unwrap();
    }
    if let Err(e) = outcome {
        std::panic::resume_unwind(e);
    }
    println!(
        "{} junk requests refused over budget",
        refused.load(Ordering::Acquire)
    );
}

/// Uncached programmable directory with per-host answers and lookup counts.
struct DynamicHostDirectory {
    answers: Mutex<HashMap<String, Result<ResolvedService, IngressResolveError>>>,
    lookups: Mutex<HashMap<String, usize>>,
    pool: Arc<ServicePool>,
}

impl DynamicHostDirectory {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(HashMap::new()),
            lookups: Mutex::new(HashMap::new()),
            pool: Arc::new(ServicePool::new(
                SERVICE.into(),
                TENANT,
                1,
                BalancingPolicy::LeastInFlight,
                false,
            )),
        })
    }

    fn resolved_for(&self, service_id: &str, tenant_id: u64, host: &str) -> ResolvedService {
        ResolvedService {
            service_id: service_id.into(),
            tenant_id,
            network_id: 1,
            exposure: ExposureMode::SharedProxy,
            matched_hostname: host.into(),
            is_custom_domain: false,
            cert_id: None,
            pool: Arc::clone(&self.pool),
        }
    }

    fn set(&self, host: &str, answer: Result<ResolvedService, IngressResolveError>) {
        self.answers.lock().unwrap().insert(host.to_owned(), answer);
    }

    fn lookups_for(&self, host: &str) -> usize {
        self.lookups.lock().unwrap().get(host).copied().unwrap_or(0)
    }
}

impl IngressDirectory for DynamicHostDirectory {
    fn resolve_hostname(&self, hostname: &str) -> Result<ResolvedService, IngressResolveError> {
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
        Some(Arc::clone(&self.pool))
    }

    fn resolve_hostname_cached(
        &self,
        _hostname: &str,
    ) -> Option<Result<ResolvedService, IngressResolveError>> {
        None
    }
}

fn router_with_seeded_hosts(
    hosts: Arc<dyn IngressDirectory>,
    per_sec: u32,
    known_hosts: Vec<String>,
) -> io::Result<ServiceRouter> {
    let pool = Arc::new(ServicePool::new(
        SERVICE.into(),
        TENANT,
        1,
        BalancingPolicy::LeastInFlight,
        false,
    ));
    ServiceRouter::start(
        ServiceRouterConfig {
            service_id: SERVICE.into(),
            tenant_id: TENANT,
            auth: ServiceAuthConfig::BearerTokens(Vec::new()),
            host_lookups_per_sec: per_sec,
            ..ServiceRouterConfig::default()
        }
        .with_service_hosts(hosts)
        .with_known_hosts(known_hosts),
        pool,
    )
}

#[test]
fn seeded_host_survives_cold_start_junk_flood_with_zero_503s() {
    let dir = DynamicHostDirectory::new();
    dir.set(REAL_HOST, Ok(dir.resolved_for(SERVICE, TENANT, REAL_HOST)));

    // Seed with non-normalized form (whitespace, mixed case, trailing dot, port) to verify
    // startup normalization matches incoming HTTP Host normalization.
    let router = router_with_seeded_hosts(
        dir.clone(),
        5,
        vec![format!("  {}.:443  ", REAL_HOST.to_ascii_uppercase())],
    )
    .expect("start router");
    let at = router.local_addr();

    // Immediately after startup (before REAL_HOST has ever been looked up), exhaust
    // `other_budget` with a flood of distinct junk hostnames until we observe 503.
    let mut saw_503 = false;
    for i in 0..200 {
        match get_host(at, &format!("junk-cold-{i}.example"), "/", None) {
            404 => {}
            503 => {
                saw_503 = true;
                break;
            }
            other => panic!("junk host got unexpected status {other}"),
        }
    }
    assert!(saw_503, "junk flood must exhaust other_budget");

    // First-ever request for the seeded real host succeeds immediately on known_budget
    // (reaches auth -> 401, zero 503s) and still verifies against the directory.
    assert_eq!(get(at, "/", None), 401);
    assert_eq!(dir.lookups_for(REAL_HOST), 1);
}

#[test]
fn seeded_host_rejected_by_directory_is_evicted_from_known_budget() {
    let dir = DynamicHostDirectory::new();
    dir.set(REAL_HOST, Ok(dir.resolved_for(SERVICE, TENANT, REAL_HOST)));
    dir.set("stale.example", Err(IngressResolveError::NotFound));
    dir.set(
        "foreign.example",
        Ok(dir.resolved_for("other-service", TENANT, "foreign.example")),
    );

    let router = router_with_seeded_hosts(
        dir.clone(),
        3,
        vec![
            "stale.example".into(),
            "foreign.example".into(),
            REAL_HOST.into(),
        ],
    )
    .expect("start router");
    let at = router.local_addr();

    // First lookup verifies against the directory, returns 404, and evicts both hosts from known.
    assert_eq!(get_host(at, "stale.example", "/", None), 404);
    assert_eq!(get_host(at, "foreign.example", "/", None), 404);
    assert_eq!(dir.lookups_for("stale.example"), 1);
    assert_eq!(dir.lookups_for("foreign.example"), 1);

    // Exhaust `other_budget` with junk hosts.
    let mut saw_503 = false;
    for i in 0..200 {
        if get_host(at, &format!("drain-{i}.example"), "/", None) == 503 {
            saw_503 = true;
            break;
        }
    }
    assert!(saw_503, "other_budget must be exhausted");

    // Evicted seeded hosts can no longer draw on `known_budget`; they are refused with 503
    // without touching the directory.
    assert_eq!(get_host(at, "stale.example", "/", None), 503);
    assert_eq!(get_host(at, "foreign.example", "/", None), 503);
    assert_eq!(dir.lookups_for("stale.example"), 1);
    assert_eq!(dir.lookups_for("foreign.example"), 1);

    // The genuinely owned seeded host still succeeds via `known_budget`.
    assert_eq!(get(at, "/", None), 401);
    assert_eq!(dir.lookups_for(REAL_HOST), 1);
}

#[test]
fn failing_known_host_backs_off_without_starving_peer_and_recovers() {
    let flaky = "flaky.svc.rvisor.local";
    let dir = DynamicHostDirectory::new();
    dir.set(flaky, Err(IngressResolveError::Unavailable));
    dir.set(REAL_HOST, Ok(dir.resolved_for(SERVICE, TENANT, REAL_HOST)));

    let router = router_with_seeded_hosts(dir.clone(), 2, vec![flaky.into(), REAL_HOST.into()])
        .expect("start router");
    let at = router.local_addr();

    // Hammer the failing known host; only the first lookup hits the directory, and the rest
    // are rejected during per-host cooldown with 503 + Retry-After.
    for i in 0..30 {
        let head = head_host(at, flaky, "/", None);
        assert!(
            head.starts_with("HTTP/1.1 503"),
            "flaky request {i} expected 503, got: {head}"
        );
        assert!(
            head.to_ascii_lowercase().contains("\r\nretry-after: 1\r\n"),
            "flaky request {i} missing Retry-After: {head}"
        );
    }
    assert_eq!(
        dir.lookups_for(flaky),
        1,
        "failing known host must back off instead of burning known_budget"
    );

    // Peer known host of the same service is not starved out of `known_budget`.
    assert_eq!(get(at, "/", None), 401);
    assert_eq!(dir.lookups_for(REAL_HOST), 1);

    // Once the directory recovers, the failing known host recovers automatically after backoff.
    dir.set(flaky, Ok(dir.resolved_for(SERVICE, TENANT, flaky)));
    until(
        Duration::from_secs(5),
        "flaky known host recovers after backoff",
        || get_host(at, flaky, "/", None) == 401,
    );
}
