#![forbid(unsafe_code)]

//! `ServiceAuthFeed` + `ServiceRouter` against a scripted stand-in for
//! `GET /v1/internal/ingress/service-auth` (issue 278): revocation within the poll cadence,
//! any non-200 denies, a snapshot older than `max_age_ms` denies, and refused requests never
//! reach scale-from-zero. The same flow against the real `rvisor-infra-api` binary is in
//! `live_api_service_auth.rs`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_edge::api_client::{ApiClientConfig, ServiceAuthFeed, ServiceAuthFeedConfig};
use rvisor_infra_edge::proxy_tier::{
    BalancingPolicy, ReplicaWakeup, ScaleFromZeroConfig, ScaleFromZeroCoordinator, ServicePool,
    WakeupError,
};
use rvisor_infra_edge::service_router::{ServiceRouter, ServiceRouterConfig, service_token_hash};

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
    let mut s = TcpStream::connect_timeout(&router, Duration::from_secs(2)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut req =
        format!("GET {path} HTTP/1.1\r\nHost: web.svc.rvisor.local\r\nConnection: close\r\n");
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
        until(Duration::from_millis(MAX_AGE_MS), "non-200 deny", || {
            get(at, "/", Some(&good)) == 401
        });
    }

    // API unreachable: the last snapshot holds until `max_age_ms` from its fetch start, then
    // everything is denied.
    api.set(200, snapshot_body(true, true));
    until(Duration::from_millis(MAX_AGE_MS), "re-issue", || {
        admitted(Some(&good))
    });
    api.shut();
    let stale = until(
        Duration::from_millis(MAX_AGE_MS + 500),
        "stale deny",
        || get(at, "/", Some(&good)) == 401,
    );
    println!("stale snapshot denied {stale:?} after the API went away (max_age {MAX_AGE_MS} ms)");

    assert!(api.hits.load(Ordering::Acquire) > 0);
    assert_eq!(api.bad_requests.load(Ordering::Acquire), 0);
    drop(router);
    drop(feed);
}
