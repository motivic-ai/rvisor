#![forbid(unsafe_code)]

//! `ServiceAuthFeed` + `ServiceRouter` against a scripted stand-in for
//! `GET /v1/internal/ingress/service-auth` (issue 278): revocation within the poll cadence,
//! any non-200 denies, a snapshot older than `max_age_ms` denies, and refused requests never
//! reach scale-from-zero. Also: the feed's poll floor, the router's pre-lookup host validation,
//! and service tokens stripped before the replica. The same flow against the real
//! `rvisor-infra-api` binary is in `live_api_service_auth.rs`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_edge::api_client::{
    ApiClientConfig, MIN_SERVICE_AUTH_POLL, ServiceAuthFeed, ServiceAuthFeedConfig,
};
use rvisor_infra_edge::proxy_tier::{
    BalancingPolicy, IngressDirectory, IngressResolveError, ReplicaWakeup, ResolvedService,
    ScaleFromZeroConfig, ScaleFromZeroCoordinator, ServicePool, WakeupError,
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
        r#"{{"auth_mode":"bearer_token","auth_required":{auth_required},"directory_version":3,"max_age_ms":{MAX_AGE_MS},"service_id":"{SERVICE}","tenant_id":{TENANT},"token_hash":"rvisor-service-token-v1","token_version":1,"tokens":[{tokens}]}}"#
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

fn read_head(conn: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        match conn.read(&mut byte) {
            Ok(1) => buf.push(byte[0]),
            _ => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

struct CountingWakeup(Arc<AtomicUsize>);

impl ReplicaWakeup for CountingWakeup {
    fn ensure_replica(&self, _service_id: &str) -> Result<(), WakeupError> {
        self.0.fetch_add(1, Ordering::AcqRel);
        Err(WakeupError("no replica in this test".into()))
    }
}

/// HTTP/1.1 request to the router; returns the status code.
fn get(router: SocketAddr, path: &str, authorization: Option<&str>) -> u16 {
    get_host(router, "web.svc.rvisor.local", path, authorization)
}

fn get_host(router: SocketAddr, host: &str, path: &str, authorization: Option<&str>) -> u16 {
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
    let head = String::from_utf8_lossy(&raw);
    head.split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or_else(|| panic!("bad response: {head}"))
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
            r#"{"error":"service_not_found","directory_version":3}"#.into(),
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

/// Never caches by itself unless `cache` is set; counts lookups, each taking `delay`.
struct SlowDirectory {
    lookups: AtomicUsize,
    delay: Duration,
    cache: bool,
    cached: Mutex<std::collections::HashSet<String>>,
}

impl SlowDirectory {
    fn new(delay: Duration, cache: bool) -> Arc<Self> {
        Arc::new(Self {
            lookups: AtomicUsize::new(0),
            delay,
            cache,
            cached: Mutex::new(Default::default()),
        })
    }
}

impl IngressDirectory for SlowDirectory {
    fn resolve_hostname(&self, hostname: &str) -> Result<ResolvedService, IngressResolveError> {
        self.lookups.fetch_add(1, Ordering::AcqRel);
        thread::sleep(self.delay);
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

fn router_with_hosts(dir: Arc<SlowDirectory>, per_sec: u32) -> ServiceRouter {
    let hosts: Arc<dyn IngressDirectory> = dir;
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
            host_lookups_per_sec: per_sec,
            ..ServiceRouterConfig::default()
        }
        .with_service_hosts(hosts),
        pool,
    )
    .expect("start router")
}

#[test]
fn concurrent_misses_for_one_host_share_one_lookup() {
    let dir = SlowDirectory::new(Duration::from_millis(200), true);
    let router = router_with_hosts(Arc::clone(&dir), 1000);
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
fn uncached_host_lookups_are_rate_limited_before_auth() {
    let dir = SlowDirectory::new(Duration::ZERO, false);
    let per_sec = 20;
    let router = router_with_hosts(Arc::clone(&dir), per_sec);
    let at = router.local_addr();
    let window = Duration::from_millis(500);
    let start = Instant::now();
    let mut sent = 0usize;
    while start.elapsed() < window {
        assert_eq!(get_host(at, &format!("h{sent}.example"), "/", None), 404);
        sent += 1;
    }
    let elapsed = start.elapsed().as_secs_f64();
    let lookups = dir.lookups.load(Ordering::Acquire);
    // Burst `per_sec`, then `per_sec` per second, plus one token of rounding.
    let ceiling = per_sec as usize + (elapsed * f64::from(per_sec)).ceil() as usize + 1;
    println!("{lookups} lookups for {sent} distinct uncached hosts in {elapsed:.3} s");
    assert!(lookups <= ceiling, "{lookups} lookups: more than {ceiling}");
    assert!(sent > 2 * lookups, "the limit must have refused most hosts");
}
