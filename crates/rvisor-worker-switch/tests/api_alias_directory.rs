#![forbid(unsafe_code)]

//! Integration tests for [`ApiAliasFetch`] (`GET /internal/v1/aliases?network_id=<u64>&alias=<name>`)
//! and [`ResolvingAliasDirectory`]: HTTP/1.1 framing, RFC 8259 JSON validation, error backoff,
//! authoritative 404 negative caching, staleness/refresh, cross-tenant isolation, per-requester
//! pending caps, eviction order, timeouts, prompt cancellation, and end-to-end `Switch` DNS
//! resolution (`<alias>.<mesh>.mesh.rvisor.internal` and `<alias>.rvisor.internal`).

mod support;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch, ProjectId};
use rvisor_worker_switch::{
    AliasAnswer, AliasDirectory, AliasFetch, AliasFetchError, AliasRecord, AliasResolverConfig,
    ApiAliasClientConfig, ApiAliasFetch, DNS_TYPE_AAAA, DnsMessage, EgressPolicy,
    InMemoryLocationDirectory, InMemoryNicPort, LocationEntry, LocationFetch, LocationFetchError,
    LocationLookup, LocationResolverConfig, MESH_ID_BIT, ManualClock, MeshMemberships, MeshSet,
    MockUpstreamResolver, MonotonicClock, NicFrame, RCODE_NOERROR, RCODE_NXDOMAIN, RCODE_SERVFAIL,
    RateLimits, ResolvingAliasDirectory, ResolvingLocationDirectory, SandboxRegistration, Switch,
    SwitchConfig, SystemMonotonicClock, TransportMeta, TunnelTransport, UdpTunnelTransport,
    WardenNicHandle, build_dns_query, build_ipv6_udp_packet, intra_region_mac_key, parse_ip_packet,
};
use support::{TcpDnsClient, parse_single_aaaa_answer};

const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const INTER_KEY: [u8; 32] = [0x4D; 32];
const POLICY_KEY: [u8; 32] = [0x9B; 32];

fn read_request_head(stream: &mut TcpStream) -> String {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 512];
    loop {
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn spawn_fixed_count_server<F>(
    max_conns: usize,
    handler: F,
) -> (SocketAddr, JoinHandle<Vec<String>>)
where
    F: Fn(&str, &mut TcpStream) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let mut requests = Vec::with_capacity(max_conns);
        for _ in 0..max_conns {
            let (mut stream, _) = listener.accept().expect("accept");
            let req = read_request_head(&mut stream);
            handler(&req, &mut stream);
            requests.push(req);
        }
        requests
    });
    (addr, handle)
}

struct StoppableServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<String>>>,
    conn_count: Arc<AtomicUsize>,
    handle: Option<JoinHandle<()>>,
}

impl StoppableServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str, &mut TcpStream) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stoppable server");
        listener.set_nonblocking(true).expect("set_nonblocking");
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let conn_count = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(handler);

        let stop_bg = Arc::clone(&stop);
        let requests_bg = Arc::clone(&requests);
        let conn_count_bg = Arc::clone(&conn_count);

        let handle = thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        conn_count_bg.fetch_add(1, Ordering::AcqRel);
                        let reqs = Arc::clone(&requests_bg);
                        let h = Arc::clone(&handler);
                        workers.push(thread::spawn(move || {
                            let req = read_request_head(&mut stream);
                            reqs.lock().unwrap().push(req.clone());
                            h(&req, &mut stream);
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });

        Self {
            addr,
            stop,
            requests,
            conn_count,
            handle: Some(handle),
        }
    }

    fn count(&self) -> usize {
        self.conn_count.load(Ordering::Acquire)
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for StoppableServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn alias_json(network_id: u64, alias: &str, tenant_id: ProjectId, job_id: JobId) -> String {
    format!(
        r#"{{"network_id":{network_id},"alias":"{alias}","tenant_id":{tenant_id},"job_id":"{job_id}"}}"#
    )
}

fn wait_until(what: &str, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    while !pred() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

fn query_dns_aaaa(
    sw: &Switch,
    warden: &WardenNicHandle,
    src_ip: Ipv6Addr,
    txid: u16,
    name: &str,
) -> DnsMessage {
    let dns_ip = sw.address_config().dns_ipv6;
    let query = build_dns_query(txid, name, DNS_TYPE_AAAA);
    let pkt = build_ipv6_udp_packet(src_ip, dns_ip, 54000u16.wrapping_add(txid), 53, &query);
    warden.tx_send(NicFrame::new_ip(pkt)).expect("tx_send DNS");

    let mut reply = None;
    wait_until("switch DNS reply", || {
        sw.poll_once();
        let mut out = Vec::new();
        warden.rx_recv_batch(&mut out, 1);
        if let Some(f) = out.into_iter().next() {
            reply = Some(f);
            true
        } else {
            false
        }
    });
    let frame = reply.unwrap();
    let parsed = parse_ip_packet(&frame.payload).expect("valid IPv6 DNS reply");
    assert_eq!(parsed.src_ip, IpAddr::V6(dns_ip));
    let TransportMeta::Udp {
        src_port: 53,
        payload_offset,
        payload_len,
        ..
    } = parsed.transport
    else {
        panic!("expected UDP/53 reply");
    };
    DnsMessage::parse(&frame.payload[payload_offset..payload_offset + payload_len])
        .expect("valid DNS wire reply")
}

// ===========================================================================
// 1. Valid 200 framing modes (Content-Length, chunked, EOF-delimited) & Bearer auth
// ===========================================================================

#[test]
fn valid_200_framing_modes_auth_header_and_extra_fields() {
    let job_a = JobId::new(2, 101);
    let job_b = JobId::new(4, 202);
    let job_c = JobId::new(5, 303);
    let net = 404u64;
    let mesh = MESH_ID_BIT | 0x99;

    // 1. Content-Length + Bearer header + uppercase alias normalized to lowercase.
    let body1 = alias_json(net, "db-primary", 55, job_a);
    let resp1 = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body1.len(),
        body1
    );
    let (addr1, server1) = spawn_fixed_count_server(1, move |_req, stream| {
        let _ = stream.write_all(resp1.as_bytes());
    });
    let client1 =
        ApiAliasFetch::new(ApiAliasClientConfig::new(addr1).with_bearer_token("secret-alias-tok"))
            .unwrap();
    let rec1 = client1
        .fetch(net, "DB-Primary.")
        .unwrap()
        .expect("200 returns Some");
    let reqs1 = server1.join().unwrap();

    assert!(reqs1[0].starts_with(&format!(
        "GET /internal/v1/aliases?network_id={net}&alias=db-primary HTTP/1.1\r\n"
    )));
    assert!(reqs1[0].contains(&format!("Host: {addr1}\r\n")));
    assert!(reqs1[0].contains("Accept: application/json\r\n"));
    assert!(reqs1[0].contains("Connection: close\r\n"));
    assert!(reqs1[0].contains("Authorization: Bearer secret-alias-tok\r\n"));
    assert_eq!(
        rec1,
        AliasRecord {
            tenant_id: 55,
            job_id: job_a,
        }
    );

    // 2. Transfer-Encoding: chunked (multi-chunk + extensions + trailer) + extra nested fields + no auth.
    let body2 = format!(
        r#"{{"network_id":{mesh},"alias":"API","tenant_id":88,"job_id":"{job_b}","extra":{{"k":[1,-2,3.14,true,false,null]}}}}"#
    );
    let split = body2.len() / 2;
    let (part_a, part_b) = body2.split_at(split);
    let resp2 = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x};ext=1\r\n{}\r\n{:X}\r\n{}\r\n0\r\nX-Trailer: ok\r\n\r\n",
        part_a.len(),
        part_a,
        part_b.len(),
        part_b
    );
    let (addr2, server2) = spawn_fixed_count_server(1, move |_req, stream| {
        let _ = stream.write_all(resp2.as_bytes());
    });
    let client2 = ApiAliasFetch::new(ApiAliasClientConfig::new(addr2)).unwrap();
    let rec2 = client2
        .fetch(mesh, "api")
        .unwrap()
        .expect("chunked 200 returns Some");
    let reqs2 = server2.join().unwrap();
    assert!(
        !reqs2[0].contains("Authorization:"),
        "unexpected Authorization header when bearer_token is None: {}",
        reqs2[0]
    );
    assert_eq!(
        rec2,
        AliasRecord {
            tenant_id: 88,
            job_id: job_b,
        }
    );

    // 3. EOF-delimited Connection: close (no Content-Length, no Transfer-Encoding).
    let body3 = alias_json(net, "cache", 99, job_c);
    let resp3 = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{body3}");
    let (addr3, server3) = spawn_fixed_count_server(1, move |_req, stream| {
        let _ = stream.write_all(resp3.as_bytes());
    });
    let client3 = ApiAliasFetch::new(ApiAliasClientConfig::new(addr3)).unwrap();
    let rec3 = client3
        .fetch(net, "cache")
        .unwrap()
        .expect("EOF-delimited 200 returns Some");
    let _ = server3.join().unwrap();
    assert_eq!(
        rec3,
        AliasRecord {
            tenant_id: 99,
            job_id: job_c,
        }
    );
}

// ===========================================================================
// 2. Security & parser hardening (non-vacuous specific error assertions)
// ===========================================================================

#[test]
fn security_and_parser_rejections_assert_specific_reasons() {
    let job = JobId::new(1, 77);
    let secret = "do-not-leak-this-secret-tok";

    // 2a. Oversized valid JSON body exceeding max_response_bytes.
    let padding = "x".repeat(400);
    let big_valid_body = format!(
        r#"{{"network_id":10,"alias":"db","tenant_id":1,"job_id":"{job}","pad":"{padding}"}}"#
    );
    let resp_big = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        big_valid_body.len(),
        big_valid_body
    );
    let (addr, server) = spawn_fixed_count_server(1, move |_req, stream| {
        let _ = stream.write_all(resp_big.as_bytes());
    });
    let client = ApiAliasFetch::new(
        ApiAliasClientConfig::new(addr)
            .with_max_response_bytes(256)
            .with_bearer_token(secret),
    )
    .unwrap();
    let err = client.fetch(10, "db").unwrap_err();
    let _ = server.join().unwrap();
    assert!(
        err.message().contains("max_response_bytes"),
        "expected max_response_bytes error, got: {}",
        err.message()
    );
    assert!(!err.message().contains(secret));

    // 2b. Oversized response headers exceeding max_response_bytes.
    let big_hdr = "X-Big: ".to_owned() + &"a".repeat(300);
    let resp_hdr = format!("HTTP/1.1 200 OK\r\n{big_hdr}\r\nContent-Length: 2\r\n\r\n{{}}");
    let (addr, server) = spawn_fixed_count_server(1, move |_req, stream| {
        let _ = stream.write_all(resp_hdr.as_bytes());
    });
    let client =
        ApiAliasFetch::new(ApiAliasClientConfig::new(addr).with_max_response_bytes(128)).unwrap();
    let err = client.fetch(10, "db").unwrap_err();
    let _ = server.join().unwrap();
    assert!(
        err.message().contains("max_response_bytes"),
        "expected header max_response_bytes error, got: {}",
        err.message()
    );

    // 2c. Duplicate JSON key, mismatched network_id, mismatched alias, invalid job_id, zero job_id.
    let cases: Vec<(String, &str)> = vec![
        (
            format!(
                r#"{{"network_id":10,"alias":"db","tenant_id":1,"job_id":"{job}","tenant_id":2}}"#
            ),
            "duplicate key",
        ),
        (
            alias_json(999, "db", 1, job),
            "network_id 999 does not match requested 10",
        ),
        (
            alias_json(10, "other", 1, job),
            "does not match requested `db`",
        ),
        (
            r#"{"network_id":10,"alias":"db","tenant_id":1,"job_id":"worker-0000000000001"}"#
                .to_owned(),
            "invalid job_id",
        ),
        (alias_json(10, "db", 1, JobId::ZERO), "must not be zero"),
    ];
    for (body, expected_substr) in cases {
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let (addr, server) = spawn_fixed_count_server(1, move |_req, stream| {
            let _ = stream.write_all(resp.as_bytes());
        });
        let client = ApiAliasFetch::new(ApiAliasClientConfig::new(addr)).unwrap();
        let err = client.fetch(10, "db").unwrap_err();
        let _ = server.join().unwrap();
        assert!(
            err.message().contains(expected_substr),
            "expected error containing {expected_substr:?}, got: {}",
            err.message()
        );
    }

    // 2d. Non-200/404 status codes (400, 401, 403, 500, 503) return Err with status code and no token leak.
    for status in [400u16, 401, 403, 500, 503] {
        let resp = format!("HTTP/1.1 {status} Err\r\nContent-Length: 2\r\n\r\n{{}}");
        let (addr, server) = spawn_fixed_count_server(1, move |_req, stream| {
            let _ = stream.write_all(resp.as_bytes());
        });
        let client =
            ApiAliasFetch::new(ApiAliasClientConfig::new(addr).with_bearer_token(secret)).unwrap();
        let err = client.fetch(10, "db").unwrap_err();
        let _ = server.join().unwrap();
        assert!(
            err.message().contains(&status.to_string()),
            "expected status {status} in error, got: {}",
            err.message()
        );
        assert!(!err.message().contains(secret));
    }
}

// ===========================================================================
// 3. 404 authoritative negative caching in ResolvingAliasDirectory
// ===========================================================================

#[test]
fn authoritative_404_negative_caching_respects_negative_ttl() {
    let server = StoppableServer::start(|_req, stream| {
        let body = r#"{"error":"alias_not_found"}"#;
        let resp = format!(
            "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes());
    });

    let clock = Arc::new(ManualClock::new(10_000));
    let fetcher = Arc::new(ApiAliasFetch::new(ApiAliasClientConfig::new(server.addr)).unwrap());
    let dir = ResolvingAliasDirectory::with_clock(
        fetcher,
        AliasResolverConfig {
            negative_ttl: Duration::from_secs(5),
            workers: 1,
            ..AliasResolverConfig::default()
        },
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );

    assert_eq!(
        dir.resolve_alias_or_pending(1, 0, 100, "missing"),
        AliasAnswer::Pending
    );
    wait_until("404 fetch settles", || {
        let s = dir.stats();
        s.fetches_not_found == 1 && s.pending == 0
    });
    assert_eq!(server.count(), 1);

    // Within negative_ttl -> Absent without re-fetching.
    clock.advance_ms(4_999);
    assert_eq!(
        dir.resolve_alias_or_pending(1, 0, 100, "missing"),
        AliasAnswer::Absent
    );
    assert_eq!(dir.stats().negative_hits, 1);
    assert_eq!(server.count(), 1);

    // At negative_ttl -> re-enqueues fetch.
    clock.advance_ms(1);
    assert_eq!(
        dir.resolve_alias_or_pending(1, 0, 100, "missing"),
        AliasAnswer::Pending
    );
    wait_until("second 404 fetch settles", || {
        let s = dir.stats();
        s.fetches_not_found == 2 && s.pending == 0
    });
    assert_eq!(server.count(), 2);
}

// ===========================================================================
// 4. Stale refresh, error backoff preserving usable stale entries, and max_stale expiry
// ===========================================================================

#[test]
fn stale_refresh_error_backoff_and_max_stale_expiry() {
    let job_v1 = JobId::new(1, 10);
    let job_v2 = JobId::new(1, 20);
    let mode = Arc::new(AtomicUsize::new(0)); // 0 => 200 v1, 1 => 503, 2 => 200 v2
    let mode_srv = Arc::clone(&mode);

    let server = StoppableServer::start(move |_req, stream| {
        let m = mode_srv.load(Ordering::Acquire);
        let resp = match m {
            0 => {
                let body = alias_json(50, "svc", 7, job_v1);
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            }
            1 => "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                .to_owned(),
            _ => {
                let body = alias_json(50, "svc", 7, job_v2);
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            }
        };
        let _ = stream.write_all(resp.as_bytes());
    });

    let clock = Arc::new(ManualClock::new(1_000));
    let fetcher = Arc::new(ApiAliasFetch::new(ApiAliasClientConfig::new(server.addr)).unwrap());
    let dir = ResolvingAliasDirectory::with_clock(
        fetcher,
        AliasResolverConfig {
            refresh_after: Duration::from_secs(10),
            max_stale: Duration::from_secs(30),
            error_backoff: Duration::from_secs(5),
            workers: 1,
            ..AliasResolverConfig::default()
        },
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );

    // Initial miss -> 200 v1.
    assert_eq!(
        dir.resolve_alias_or_pending(7, 0, 50, "svc"),
        AliasAnswer::Pending
    );
    wait_until("initial fetch", || {
        dir.stats().fetches_ok == 1 && dir.stats().pending == 0
    });
    assert_eq!(
        dir.resolve_alias_or_pending(7, 0, 50, "svc"),
        AliasAnswer::Found(job_v1)
    );
    assert_eq!(dir.stats().hits, 1);

    // Advance into stale window; server returns 503 -> stale entry still served and preserved!
    mode.store(1, Ordering::Release);
    clock.advance_ms(10_000);
    assert_eq!(
        dir.resolve_alias_or_pending(7, 0, 50, "svc"),
        AliasAnswer::Found(job_v1)
    );
    assert_eq!(dir.stats().stale_hits, 1);
    wait_until("failed refresh settles", || {
        dir.stats().fetches_failed == 1 && dir.stats().pending == 0
    });
    assert_eq!(server.count(), 2);

    // During error_backoff (5s), stale entry is still served without triggering another fetch.
    clock.advance_ms(4_000);
    assert_eq!(
        dir.resolve_alias_or_pending(7, 0, 50, "svc"),
        AliasAnswer::Found(job_v1)
    );
    assert_eq!(dir.stats().stale_hits, 2);
    assert_eq!(server.count(), 2);

    // Past max_stale (30s total from initial fetch at t=1000 -> t=31000) and past error_backoff ->
    // entry is no longer servable, returns Pending and refreshes to v2!
    mode.store(2, Ordering::Release);
    clock.advance_ms(20_000); // now at t = 35_000 (age = 34s >= 30s)
    assert_eq!(
        dir.resolve_alias_or_pending(7, 0, 50, "svc"),
        AliasAnswer::Pending
    );
    wait_until("refresh to v2 settles", || {
        dir.stats().fetches_ok == 2 && dir.stats().pending == 0
    });
    assert_eq!(
        dir.resolve_alias_or_pending(7, 0, 50, "svc"),
        AliasAnswer::Found(job_v2)
    );
}

// ===========================================================================
// 5. Cross-tenant isolation (tenant A cached -> tenant B gets Absent, zero extra fetches)
// ===========================================================================

#[test]
fn cross_tenant_isolation_returns_absent_without_extra_fetches() {
    let job_a = JobId::new(2, 500);
    let server = StoppableServer::start(move |_req, stream| {
        let body = alias_json(70, "db", 1001, job_a);
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes());
    });

    let clock = Arc::new(ManualClock::new(1_000));
    let fetcher = Arc::new(ApiAliasFetch::new(ApiAliasClientConfig::new(server.addr)).unwrap());
    let dir = ResolvingAliasDirectory::with_clock(
        fetcher,
        AliasResolverConfig {
            refresh_after: Duration::from_secs(10),
            max_stale: Duration::from_secs(30),
            workers: 1,
            ..AliasResolverConfig::default()
        },
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );

    // Tenant 1001 populates cache.
    assert_eq!(
        dir.resolve_alias_or_pending(1001, 0, 70, "db"),
        AliasAnswer::Pending
    );
    wait_until("tenant 1001 fetch settles", || {
        dir.stats().fetches_ok == 1 && dir.stats().pending == 0
    });
    assert_eq!(
        dir.resolve_alias_or_pending(1001, 0, 70, "db"),
        AliasAnswer::Found(job_a)
    );
    assert_eq!(server.count(), 1);

    // Fresh cache hit: Tenant 2002 MUST receive Absent (and AliasDirectory::resolve_alias -> None)
    // without triggering any additional upstream fetch.
    assert_eq!(
        dir.resolve_alias_or_pending(2002, 0, 70, "db"),
        AliasAnswer::Absent
    );
    assert_eq!(dir.resolve_alias(2002, 0, 70, "db"), None);
    assert_eq!(server.count(), 1);
    assert_eq!(dir.stats().pending, 0);
    assert_eq!(dir.stats().negative_hits, 2);

    // Stale cache hit: Tenant 2002 still receives Absent without triggering a refresh.
    clock.advance_ms(15_000);
    assert_eq!(
        dir.resolve_alias_or_pending(2002, 0, 70, "db"),
        AliasAnswer::Absent
    );
    assert_eq!(server.count(), 1);
    assert_eq!(dir.stats().pending, 0);
}

// ===========================================================================
// 6. Per-requester cap, global pending cap, and marks-before-positives eviction
// ===========================================================================

#[test]
fn per_requester_cap_and_marks_before_positives_eviction() {
    struct BlockingFetch {
        gate: Mutex<bool>,
        cvar: Condvar,
    }
    impl AliasFetch for BlockingFetch {
        fn fetch(
            &self,
            _network_id: u64,
            alias: &str,
        ) -> Result<Option<AliasRecord>, AliasFetchError> {
            let mut open = self.gate.lock().unwrap();
            while !*open {
                open = self.cvar.wait(open).unwrap();
            }
            if alias.starts_with("pos-") {
                Ok(Some(AliasRecord {
                    tenant_id: 1,
                    job_id: JobId::new(1, 1),
                }))
            } else {
                Ok(None)
            }
        }
    }

    let gate = Arc::new(BlockingFetch {
        gate: Mutex::new(false),
        cvar: Condvar::new(),
    });
    let clock = Arc::new(ManualClock::new(1_000));
    let dir = ResolvingAliasDirectory::with_clock(
        Arc::clone(&gate) as Arc<dyn AliasFetch>,
        AliasResolverConfig {
            max_pending: 4,
            max_pending_per_requester: 2,
            max_entries: 3,
            workers: 1,
            ..AliasResolverConfig::default()
        },
        clock,
    );

    let req_a = JobId::new(1, 100);
    let req_b = JobId::new(1, 200);

    // Requester A can enqueue at most 2 pending lookups; 3rd is dropped.
    assert_eq!(
        dir.resolve_alias_or_pending_for(1, 0, 10, "neg-1", req_a),
        AliasAnswer::Pending
    );
    assert_eq!(
        dir.resolve_alias_or_pending_for(1, 0, 10, "neg-2", req_a),
        AliasAnswer::Pending
    );
    assert_eq!(
        dir.resolve_alias_or_pending_for(1, 0, 10, "neg-3", req_a),
        AliasAnswer::Absent
    );
    assert_eq!(dir.stats().misses_dropped_requester, 1);

    // Sharing an already-pending key does not charge req_a or req_b.
    assert_eq!(
        dir.resolve_alias_or_pending_for(1, 0, 10, "neg-1", req_a),
        AliasAnswer::Pending
    );

    // Requester B still gets its own 2 slots (up to global max_pending = 4).
    assert_eq!(
        dir.resolve_alias_or_pending_for(1, 0, 10, "pos-1", req_b),
        AliasAnswer::Pending
    );
    assert_eq!(
        dir.resolve_alias_or_pending_for(1, 0, 10, "pos-2", req_b),
        AliasAnswer::Pending
    );
    // Global max_pending=4 is now full; requester C is dropped as full.
    assert_eq!(
        dir.resolve_alias_or_pending_for(1, 0, 10, "pos-3", JobId::new(1, 300)),
        AliasAnswer::Absent
    );
    assert_eq!(dir.stats().misses_dropped_full, 1);

    // Release gate so all 4 settle into max_entries=3 table:
    // neg-1, neg-2, pos-1, pos-2 arrive in FIFO order -> when pos-2 is stored, oldest mark (neg-1)
    // must be evicted before any positive!
    {
        let mut open = gate.gate.lock().unwrap();
        *open = true;
        gate.cvar.notify_all();
    }
    wait_until("all 4 fetches settle", || {
        let s = dir.stats();
        s.pending == 0 && (s.fetches_ok + s.fetches_not_found) == 4
    });

    let snap = dir.stats();
    assert_eq!(snap.entries, 3);
    assert_eq!(snap.evictions, 1);
    assert_eq!(snap.requesters_charged, 0);

    // Both positive entries survived eviction!
    assert_eq!(
        dir.resolve_alias_or_pending(1, 0, 10, "pos-1"),
        AliasAnswer::Found(JobId::new(1, 1))
    );
    assert_eq!(
        dir.resolve_alias_or_pending(1, 0, 10, "pos-2"),
        AliasAnswer::Found(JobId::new(1, 1))
    );
}

// ===========================================================================
// 7. Silent/slow-drip timeout + prompt cancel() + dir.stop() unblocking
// ===========================================================================

#[test]
fn slow_drip_timeout_and_prompt_cancel_unblocks_stop() {
    // 7a. Slow-drip server triggers total io_timeout well before it finishes.
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let (addr_slow, slow_srv) = spawn_fixed_count_server(1, move |_req, stream| {
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n");
        let _ = stream.flush();
        for _ in 0..40 {
            if done_rx.try_recv().is_ok() {
                break;
            }
            if stream.write_all(b" ").is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
    });
    let client_slow = ApiAliasFetch::new(
        ApiAliasClientConfig::new(addr_slow)
            .with_timeouts(Duration::from_secs(2), Duration::from_millis(120)),
    )
    .unwrap();
    let t0 = Instant::now();
    let err = client_slow.fetch(10, "slow").unwrap_err();
    let elapsed = t0.elapsed();
    let _ = done_tx.send(());
    let _ = slow_srv.join();
    assert!(
        err.message().contains("timed out"),
        "expected timeout error, got: {}",
        err.message()
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "slow-drip fetch took too long: {elapsed:?}"
    );

    // 7b. Silent server: cancel() unblocks in-flight fetch promptly so dir.stop() finishes fast.
    let (accepted_tx, accepted_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let (addr_silent, silent_srv) = spawn_fixed_count_server(1, move |_req, _stream| {
        let _ = accepted_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(10));
    });

    let fetcher = Arc::new(
        ApiAliasFetch::new(
            ApiAliasClientConfig::new(addr_silent)
                .with_timeouts(Duration::from_secs(2), Duration::from_secs(30)),
        )
        .unwrap(),
    );
    let dir = ResolvingAliasDirectory::new(
        Arc::clone(&fetcher) as Arc<dyn AliasFetch>,
        AliasResolverConfig {
            workers: 1,
            ..AliasResolverConfig::default()
        },
    );

    assert_eq!(
        dir.resolve_alias_or_pending(1, 0, 10, "hung"),
        AliasAnswer::Pending
    );
    accepted_rx
        .recv_timeout(WAIT_TIMEOUT)
        .expect("server accepted silent connection");

    let t_cancel = Instant::now();
    fetcher.cancel();
    dir.stop();
    let cancel_elapsed = t_cancel.elapsed();
    let _ = release_tx.send(());
    let _ = silent_srv.join();

    assert!(fetcher.is_cancelled());
    assert!(
        cancel_elapsed < Duration::from_secs(2),
        "cancel() + dir.stop() did not unblock promptly: {cancel_elapsed:?}"
    );

    // Subsequent fetch on cancelled client fails immediately without connecting.
    let post_err = fetcher.fetch(10, "after").unwrap_err();
    assert!(
        post_err.message().contains("cancelled"),
        "expected cancelled error, got: {}",
        post_err.message()
    );
}

// ===========================================================================
// 8. End-to-end Switch DNS test: <alias>.<mesh>.mesh.rvisor.internal & <alias>.rvisor.internal
// ===========================================================================

#[test]
fn end_to_end_switch_dns_resolves_short_and_mesh_qualified_aliases_via_http() {
    let tenant_id: ProjectId = 42;
    let env_id: u32 = 7;
    let home_net: u64 = 100;
    let mesh_id: u64 = MESH_ID_BIT | 0x5555;

    let asker_job = JobId::new(1, 10);
    let home_target = JobId::new(1, 11);
    let mesh_target = JobId::new(1, 12);
    let bearer = "switch-e2e-alias-token";

    let server = StoppableServer::start(move |req, stream| {
        if !req.contains(&format!("Authorization: Bearer {bearer}\r\n")) {
            let _ = stream.write_all(
                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            );
            return;
        }
        let first_line = req.lines().next().unwrap_or("");
        let home_path = format!("GET /internal/v1/aliases?network_id={home_net}&alias=web ");
        let mesh_path = format!("GET /internal/v1/aliases?network_id={mesh_id}&alias=db ");
        let resp = if first_line.starts_with(&home_path) {
            let body = alias_json(home_net, "web", tenant_id, home_target);
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
        } else if first_line.starts_with(&mesh_path) {
            let body = alias_json(mesh_id, "db", tenant_id, mesh_target);
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
        } else {
            let body = r#"{"error":"alias_not_found"}"#;
            format!(
                "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
        };
        let _ = stream.write_all(resp.as_bytes());
    });

    let fetcher = Arc::new(
        ApiAliasFetch::new(ApiAliasClientConfig::new(server.addr).with_bearer_token(bearer))
            .unwrap(),
    );
    let alias_dir = Arc::new(ResolvingAliasDirectory::new(
        Arc::clone(&fetcher) as Arc<dyn AliasFetch>,
        AliasResolverConfig {
            workers: 2,
            ..AliasResolverConfig::default()
        },
    ));

    let locations = Arc::new(InMemoryLocationDirectory::new());
    let transport = Arc::new(UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap());
    let local_addr = transport.local_addr();
    let mut cfg = SwitchConfig::new(1, 1, INTER_KEY, POLICY_KEY);
    cfg.tunnel_crypto.intra_region_key = Some(intra_region_mac_key(&INTER_KEY));
    let sw = Arc::new(
        Switch::new(
            cfg,
            transport,
            Arc::clone(&locations) as Arc<dyn LocationLookup>,
            Arc::clone(&alias_dir) as Arc<dyn AliasDirectory>,
            Arc::new(MockUpstreamResolver::new()),
            Arc::new(SystemMonotonicClock::new()),
            None,
        )
        .unwrap(),
    );

    let (resolved_tx, resolved_rx) = mpsc::channel::<(u64, String)>();
    let sw_weak = Arc::downgrade(&sw);
    alias_dir.set_on_resolved(Box::new(move |net, alias| {
        if let Some(sw) = sw_weak.upgrade() {
            sw.on_alias_settled(net, alias);
        }
        let _ = resolved_tx.send((net, alias.to_owned()));
    }));

    let register = |job: JobId,
                    net: u64,
                    meshes: MeshMemberships,
                    mesh_set: MeshSet|
     -> (Ipv6Addr, WardenNicHandle) {
        let (port, warden) = InMemoryNicPort::pair(64);
        let ip = sw
            .register_sandbox(SandboxRegistration {
                job_id: job,
                tenant_id,
                network_id: net,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: Vec::new(),
                dedicated_ingress_ips: Vec::new(),
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port),
                imported_state: None,
            })
            .unwrap();
        sw.set_mesh_memberships(job, env_id, meshes).unwrap();
        locations.upsert(LocationEntry {
            job_id: job,
            worker_id: 1,
            worker_addr: local_addr,
            region_id: 1,
            epoch: PlacementEpoch(1),
            tenant_id,
            environment_id: env_id,
            network_id: net,
            mesh_ids: mesh_set,
        });
        (ip, warden)
    };

    let prod_mesh_set = MeshSet::new(&[mesh_id]).unwrap();
    let (ip_asker, warden_asker) = register(
        asker_job,
        home_net,
        MeshMemberships::named(&[(mesh_id, "prod")]).unwrap(),
        prod_mesh_set,
    );
    let (ip_home_target, _w1) = register(
        home_target,
        home_net,
        MeshMemberships::from(MeshSet::EMPTY),
        MeshSet::EMPTY,
    );
    let (ip_mesh_target, _w2) = register(
        mesh_target,
        200, // different home network, reachable via `prod` mesh
        MeshMemberships::named(&[(mesh_id, "prod")]).unwrap(),
        prod_mesh_set,
    );

    // 1. Cold query for `<alias>.<mesh>.mesh.rvisor.internal` holds while HTTP fetch runs,
    //    wakes on `Switch::on_alias_settled`, and answers `AAAA` on the VERY FIRST query (no retry).
    let first_mesh = query_dns_aaaa(
        &sw,
        &warden_asker,
        ip_asker,
        1,
        "db.prod.mesh.rvisor.internal",
    );
    assert_eq!(first_mesh.rcode(), RCODE_NOERROR);
    assert_eq!(parse_single_aaaa_answer(&first_mesh), ip_mesh_target);

    let woke = resolved_rx
        .recv_timeout(WAIT_TIMEOUT)
        .expect("mesh alias resolved");
    assert_eq!(woke, (mesh_id, "db".to_owned()));

    // 2. Cold short alias `<alias>.rvisor.internal` holds across home_net + mesh_id fetches
    //    and answers `AAAA` on the VERY FIRST query (no pre-warm, no retry).
    let first_short = query_dns_aaaa(&sw, &warden_asker, ip_asker, 2, "web.rvisor.internal");
    assert_eq!(first_short.rcode(), RCODE_NOERROR);
    assert_eq!(parse_single_aaaa_answer(&first_short), ip_home_target);

    let st = sw.stats();
    assert_eq!(sw.held_location_frame_count(), 0);
    assert_eq!(st.location_held_frames, 2);
    assert_eq!(st.location_hold_released, 2);
    assert_eq!(st.location_hold_expired_drops, 0);

    // Confirm HTTP requests hit the expected endpoints with Bearer auth.
    let reqs = server.requests();
    assert!(
        reqs.iter().any(|r| r.contains(&format!(
            "GET /internal/v1/aliases?network_id={mesh_id}&alias=db "
        ))),
        "expected mesh alias HTTP request in {reqs:?}"
    );
    assert!(
        reqs.iter().any(|r| r.contains(&format!(
            "GET /internal/v1/aliases?network_id={home_net}&alias=web "
        ))),
        "expected home alias HTTP request in {reqs:?}"
    );

    fetcher.cancel();
    alias_dir.stop();
}

// ===========================================================================
// 9. Alias hold queue: two-hop cold chain, deadline preservation, absent/error,
//    ambiguity, TCP SERVFAIL / hold-disabled, overflow, and unregister-during-checkout
// ===========================================================================

type AliasFetchRes = Result<Option<AliasRecord>, AliasFetchError>;
type LocFetchRes = Result<Option<LocationEntry>, LocationFetchError>;

#[derive(Clone, Debug)]
struct AliasGate {
    blocked: bool,
    permits: usize,
    response: AliasFetchRes,
}

impl Default for AliasGate {
    fn default() -> Self {
        Self {
            blocked: false,
            permits: 0,
            response: Ok(None),
        }
    }
}

type AliasKey = (u64, String);

struct GatedAliasState {
    gates: HashMap<AliasKey, AliasGate>,
    calls: Vec<AliasKey>,
}

struct GatedAliasFetch {
    state: Mutex<GatedAliasState>,
    cvar: Condvar,
}

impl GatedAliasFetch {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(GatedAliasState {
                gates: HashMap::new(),
                calls: Vec::new(),
            }),
            cvar: Condvar::new(),
        })
    }

    fn block(&self, net: u64, alias: &str) {
        let mut st = self.state.lock().unwrap();
        let g = st
            .gates
            .entry((net, alias.to_ascii_lowercase()))
            .or_default();
        g.blocked = true;
        g.permits = 0;
    }

    fn release_once(&self, net: u64, alias: &str, response: AliasFetchRes) {
        {
            let mut st = self.state.lock().unwrap();
            let g = st
                .gates
                .entry((net, alias.to_ascii_lowercase()))
                .or_default();
            g.blocked = true;
            g.permits += 1;
            g.response = response;
        }
        self.cvar.notify_all();
    }

    fn open(&self, net: u64, alias: &str, response: AliasFetchRes) {
        {
            let mut st = self.state.lock().unwrap();
            let g = st
                .gates
                .entry((net, alias.to_ascii_lowercase()))
                .or_default();
            g.blocked = false;
            g.permits = 0;
            g.response = response;
        }
        self.cvar.notify_all();
    }

    fn release_all(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            for g in st.gates.values_mut() {
                g.blocked = false;
            }
        }
        self.cvar.notify_all();
    }

    fn wait_entered(&self, net: u64, alias: &str, min_count: usize) {
        let key = (net, alias.to_ascii_lowercase());
        let deadline = Instant::now() + WAIT_TIMEOUT;
        let mut st = self.state.lock().unwrap();
        loop {
            let count = st.calls.iter().filter(|k| **k == key).count();
            if count >= min_count {
                return;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for alias fetch {key:?}");
            let (guard, _) = self.cvar.wait_timeout(st, rem).unwrap();
            st = guard;
        }
    }
}

impl AliasFetch for GatedAliasFetch {
    fn fetch(&self, network_id: u64, alias: &str) -> AliasFetchRes {
        let key = (network_id, alias.to_ascii_lowercase());
        let mut st = self.state.lock().unwrap();
        st.calls.push(key.clone());
        self.cvar.notify_all();
        loop {
            let blocked = match st.gates.get_mut(&key) {
                Some(g) => {
                    if !g.blocked {
                        false
                    } else if g.permits > 0 {
                        g.permits -= 1;
                        false
                    } else {
                        true
                    }
                }
                None => false,
            };
            if !blocked {
                return st
                    .gates
                    .get(&key)
                    .map(|g| g.response.clone())
                    .unwrap_or(Ok(None));
            }
            st = self.cvar.wait(st).unwrap();
        }
    }
}

struct ReleaseAliasOnDrop(Arc<GatedAliasFetch>);
impl Drop for ReleaseAliasOnDrop {
    fn drop(&mut self) {
        self.0.release_all();
    }
}

#[derive(Clone, Debug)]
struct LocGate {
    blocked: bool,
    permits: usize,
    response: LocFetchRes,
}

impl Default for LocGate {
    fn default() -> Self {
        Self {
            blocked: false,
            permits: 0,
            response: Ok(None),
        }
    }
}

struct GatedLocFetch {
    state: Mutex<(HashMap<JobId, LocGate>, Vec<JobId>)>,
    cvar: Condvar,
}

impl GatedLocFetch {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new((HashMap::new(), Vec::new())),
            cvar: Condvar::new(),
        })
    }

    fn block(&self, id: JobId) {
        let mut st = self.state.lock().unwrap();
        let g = st.0.entry(id).or_default();
        g.blocked = true;
        g.permits = 0;
    }

    fn release_once(&self, id: JobId, response: LocFetchRes) {
        {
            let mut st = self.state.lock().unwrap();
            let g = st.0.entry(id).or_default();
            g.blocked = true;
            g.permits += 1;
            g.response = response;
        }
        self.cvar.notify_all();
    }

    fn release_all(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            for g in st.0.values_mut() {
                g.blocked = false;
            }
        }
        self.cvar.notify_all();
    }

    fn wait_entered(&self, id: JobId, min_count: usize) {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        let mut st = self.state.lock().unwrap();
        loop {
            let count = st.1.iter().filter(|k| **k == id).count();
            if count >= min_count {
                return;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for loc fetch {id:?}");
            let (guard, _) = self.cvar.wait_timeout(st, rem).unwrap();
            st = guard;
        }
    }
}

impl LocationFetch for GatedLocFetch {
    fn fetch(&self, job_id: JobId) -> LocFetchRes {
        let mut st = self.state.lock().unwrap();
        st.1.push(job_id);
        self.cvar.notify_all();
        loop {
            let blocked = match st.0.get_mut(&job_id) {
                Some(g) => {
                    if !g.blocked {
                        false
                    } else if g.permits > 0 {
                        g.permits -= 1;
                        false
                    } else {
                        true
                    }
                }
                None => false,
            };
            if !blocked {
                return st
                    .0
                    .get(&job_id)
                    .map(|g| g.response.clone())
                    .unwrap_or(Ok(None));
            }
            st = self.cvar.wait(st).unwrap();
        }
    }
}

struct ReleaseLocOnDrop(Arc<GatedLocFetch>);
impl Drop for ReleaseLocOnDrop {
    fn drop(&mut self) {
        self.0.release_all();
    }
}

fn send_udp_dns(
    sw: &Switch,
    warden: &WardenNicHandle,
    src_ip: Ipv6Addr,
    src_port: u16,
    txid: u16,
    name: &str,
) {
    let dns_ip = sw.address_config().dns_ipv6;
    let query = build_dns_query(txid, name, DNS_TYPE_AAAA);
    let pkt = build_ipv6_udp_packet(src_ip, dns_ip, src_port, 53, &query);
    warden.tx_send(NicFrame::new_ip(pkt)).expect("send udp dns");
}

fn try_recv_udp_dns(sw: &Switch, warden: &WardenNicHandle) -> Option<DnsMessage> {
    let mut out = Vec::new();
    if warden.rx_recv_batch(&mut out, 1) == 0 {
        return None;
    }
    let frame = out.pop().unwrap();
    let parsed = parse_ip_packet(&frame.payload).expect("valid IPv6 DNS reply");
    assert_eq!(parsed.src_ip, IpAddr::V6(sw.address_config().dns_ipv6));
    let TransportMeta::Udp {
        src_port: 53,
        payload_offset,
        payload_len,
        ..
    } = parsed.transport
    else {
        panic!("expected UDP/53 reply");
    };
    Some(
        DnsMessage::parse(&frame.payload[payload_offset..payload_offset + payload_len])
            .expect("valid DNS wire reply"),
    )
}

fn make_test_switch(
    hold_ms: u64,
    locations: Arc<dyn LocationLookup>,
    aliases: Arc<dyn AliasDirectory>,
    clock: Arc<dyn MonotonicClock>,
) -> Arc<Switch> {
    let mut cfg = SwitchConfig::new(1, 1, INTER_KEY, POLICY_KEY);
    cfg.tunnel_crypto.intra_region_key = Some(intra_region_mac_key(&INTER_KEY));
    cfg.location_hold_ms = hold_ms;
    Arc::new(
        Switch::new(
            cfg,
            Arc::new(UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap()),
            locations,
            aliases,
            Arc::new(MockUpstreamResolver::new()),
            clock,
            None,
        )
        .unwrap(),
    )
}

fn register_sb(
    sw: &Switch,
    job_id: JobId,
    tenant_id: ProjectId,
    network_id: u64,
) -> (Ipv6Addr, WardenNicHandle) {
    let (port, warden) = InMemoryNicPort::pair(64);
    let ip = sw
        .register_sandbox(SandboxRegistration {
            job_id,
            tenant_id,
            network_id,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port),
            imported_state: None,
        })
        .unwrap();
    (ip, warden)
}

#[test]
fn alias_hold_two_hop_cold_chain_and_original_deadline_expiry() {
    let clock = Arc::new(ManualClock::new(10_000));
    let alias_fetch = GatedAliasFetch::new();
    let loc_fetch = GatedLocFetch::new();

    let alias_dir = Arc::new(ResolvingAliasDirectory::with_clock(
        Arc::clone(&alias_fetch) as Arc<dyn AliasFetch>,
        AliasResolverConfig {
            workers: 2,
            ..AliasResolverConfig::default()
        },
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    ));
    let loc_dir = Arc::new(ResolvingLocationDirectory::with_clock(
        Arc::clone(&loc_fetch) as Arc<dyn LocationFetch>,
        LocationResolverConfig {
            workers: 2,
            ..LocationResolverConfig::default()
        },
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    ));
    // Declared after `alias_dir`/`loc_dir` so on unwind gates open before directories join workers.
    let _ag = ReleaseAliasOnDrop(Arc::clone(&alias_fetch));
    let _lg = ReleaseLocOnDrop(Arc::clone(&loc_fetch));

    let sw = make_test_switch(
        500,
        Arc::clone(&loc_dir) as Arc<dyn LocationLookup>,
        Arc::clone(&alias_dir) as Arc<dyn AliasDirectory>,
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );

    let (alias_tx, alias_rx) = mpsc::channel::<(u64, String)>();
    let sw_weak_a = Arc::downgrade(&sw);
    alias_dir.set_on_resolved(Box::new(move |net, alias| {
        if let Some(s) = sw_weak_a.upgrade() {
            s.on_alias_settled(net, alias);
        }
        let _ = alias_tx.send((net, alias.to_owned()));
    }));
    let (loc_tx, loc_rx) = mpsc::channel::<JobId>();
    let sw_weak_l = Arc::downgrade(&sw);
    loc_dir.set_on_resolved(Box::new(move |id| {
        if let Some(s) = sw_weak_l.upgrade() {
            s.on_location_settled(id);
        }
        let _ = loc_tx.send(id);
    }));

    let home_net = 100u64;
    let mesh_id = MESH_ID_BIT | 0x4201;
    let asker = JobId::new(1, 1);
    let target_ok = JobId::new(1, 2);
    let target_exp = JobId::new(1, 3);
    let remote_addr: SocketAddr = "127.0.0.1:49999".parse().unwrap();

    let (ip_asker, w_asker) = register_sb(&sw, asker, 7, home_net);
    sw.set_mesh_memberships(
        asker,
        0,
        MeshMemberships::named(&[(mesh_id, "prod")]).unwrap(),
    )
    .unwrap();

    // Subtest A: Two-hop cold chain (cold alias -> HoldKey::Alias -> on_alias_settled ->
    // cold location -> HoldKey::Location -> on_location_settled -> AAAA) on first query!
    alias_fetch.block(mesh_id, "api");
    loc_fetch.block(target_ok);

    send_udp_dns(
        &sw,
        &w_asker,
        ip_asker,
        55_001,
        10,
        "api.prod.mesh.rvisor.internal",
    );
    assert_eq!(sw.poll_once(), 1);
    assert_eq!(sw.held_location_frame_count(), 1);
    assert!(try_recv_udp_dns(&sw, &w_asker).is_none());

    // Hop 1: alias settles at t = 10_200 -> transitions to HoldKey::Location(target_ok).
    alias_fetch.wait_entered(mesh_id, "api", 1);
    clock.set_ms(10_200);
    alias_fetch.release_once(
        mesh_id,
        "api",
        Ok(Some(AliasRecord {
            tenant_id: 7,
            job_id: target_ok,
        })),
    );
    assert_eq!(
        alias_rx.recv_timeout(WAIT_TIMEOUT),
        Ok((mesh_id, "api".to_owned()))
    );
    assert_eq!(sw.poll_once(), 1);
    assert_eq!(
        sw.held_location_frame_count(),
        1,
        "must rehold on cold location"
    );
    assert_eq!(
        sw.stats().location_held_frames,
        1,
        "transition must not double-count held frames"
    );
    assert!(try_recv_udp_dns(&sw, &w_asker).is_none());

    // Hop 2: location settles at t = 10_400 (before original deadline 10_500) -> delivers AAAA!
    loc_fetch.wait_entered(target_ok, 1);
    clock.set_ms(10_400);
    loc_fetch.release_once(
        target_ok,
        Ok(Some(LocationEntry {
            job_id: target_ok,
            worker_id: 2,
            worker_addr: remote_addr,
            region_id: 1,
            epoch: PlacementEpoch(1),
            tenant_id: 7,
            environment_id: 0,
            network_id: 999,
            mesh_ids: MeshSet::new(&[mesh_id]).unwrap(),
        })),
    );
    assert_eq!(loc_rx.recv_timeout(WAIT_TIMEOUT), Ok(target_ok));
    assert_eq!(sw.poll_once(), 1);
    assert_eq!(sw.held_location_frame_count(), 0);
    let reply = try_recv_udp_dns(&sw, &w_asker).expect("two-hop AAAA reply");
    assert_eq!(reply.id, 10);
    assert_eq!(reply.rcode(), RCODE_NOERROR);
    assert_eq!(
        parse_single_aaaa_answer(&reply),
        sw.address_config().sandbox_ipv6(target_ok)
    );
    assert_eq!(sw.stats().location_hold_released, 1);

    // Subtest B: Original deadline is preserved across Alias -> Location transition (NOT reset!).
    clock.set_ms(20_000); // deadline = 20_500
    alias_fetch.block(mesh_id, "slow");
    loc_fetch.block(target_exp);

    send_udp_dns(
        &sw,
        &w_asker,
        ip_asker,
        55_002,
        11,
        "slow.prod.mesh.rvisor.internal",
    );
    assert_eq!(sw.poll_once(), 1);
    assert_eq!(sw.held_location_frame_count(), 1);

    // Alias settles at t = 20_300 -> reholds on Location(target_exp) with ORIGINAL deadline 20_500!
    alias_fetch.wait_entered(mesh_id, "slow", 1);
    clock.set_ms(20_300);
    alias_fetch.release_once(
        mesh_id,
        "slow",
        Ok(Some(AliasRecord {
            tenant_id: 7,
            job_id: target_exp,
        })),
    );
    assert_eq!(
        alias_rx.recv_timeout(WAIT_TIMEOUT),
        Ok((mesh_id, "slow".to_owned()))
    );
    assert_eq!(sw.poll_once(), 1);
    assert_eq!(sw.held_location_frame_count(), 1);
    loc_fetch.wait_entered(target_exp, 1);

    // At t = 20_499, still held.
    clock.set_ms(20_499);
    assert_eq!(sw.poll_once(), 0);
    assert_eq!(sw.held_location_frame_count(), 1);
    assert!(try_recv_udp_dns(&sw, &w_asker).is_none());

    // At t = 20_500 (original deadline, NOT 20_800!), expires with NXDOMAIN!
    clock.set_ms(20_500);
    assert_eq!(sw.poll_once(), 1);
    assert_eq!(sw.held_location_frame_count(), 0);
    let exp_reply = try_recv_udp_dns(&sw, &w_asker).expect("expired NXDOMAIN reply");
    assert_eq!(exp_reply.id, 11);
    assert_eq!(exp_reply.rcode(), RCODE_NXDOMAIN);
    assert_eq!(sw.stats().location_hold_expired_drops, 1);

    alias_fetch.release_all();
    loc_fetch.release_all();
    alias_dir.stop();
    loc_dir.stop();
}

#[test]
fn alias_hold_absent_and_error_release_promptly_before_deadline() {
    let clock = Arc::new(ManualClock::new(10_000));
    let alias_fetch = GatedAliasFetch::new();

    let alias_dir = Arc::new(ResolvingAliasDirectory::with_clock(
        Arc::clone(&alias_fetch) as Arc<dyn AliasFetch>,
        AliasResolverConfig {
            workers: 2,
            ..AliasResolverConfig::default()
        },
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    ));
    let _ag = ReleaseAliasOnDrop(Arc::clone(&alias_fetch));
    let sw = make_test_switch(
        500,
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::clone(&alias_dir) as Arc<dyn AliasDirectory>,
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let (tx, rx) = mpsc::channel();
    let sw_weak = Arc::downgrade(&sw);
    alias_dir.set_on_resolved(Box::new(move |net, alias| {
        if let Some(s) = sw_weak.upgrade() {
            s.on_alias_settled(net, alias);
        }
        let _ = tx.send((net, alias.to_owned()));
    }));

    let home_net = 100u64;
    let asker = JobId::new(1, 10);
    let (ip_asker, w_asker) = register_sb(&sw, asker, 1, home_net);

    // 1. Settles to Ok(None) (404) at t = 10_000 (well before deadline 10_500).
    alias_fetch.block(home_net, "missing");
    send_udp_dns(
        &sw,
        &w_asker,
        ip_asker,
        56_001,
        20,
        "missing.rvisor.internal",
    );
    assert_eq!(sw.poll_once(), 1);
    assert_eq!(sw.held_location_frame_count(), 1);
    assert!(try_recv_udp_dns(&sw, &w_asker).is_none());

    alias_fetch.wait_entered(home_net, "missing", 1);
    alias_fetch.release_once(home_net, "missing", Ok(None));
    assert_eq!(
        rx.recv_timeout(WAIT_TIMEOUT),
        Ok((home_net, "missing".to_owned()))
    );
    assert_eq!(sw.poll_once(), 1);
    let r1 = try_recv_udp_dns(&sw, &w_asker).expect("404 NXDOMAIN");
    assert_eq!(r1.id, 20);
    assert_eq!(r1.rcode(), RCODE_NXDOMAIN);
    assert_eq!(sw.stats().location_hold_expired_drops, 0);
    assert_eq!(sw.stats().location_hold_released, 1);

    // 2. Settles to Err(...) at t = 10_000 (well before deadline 10_500).
    alias_fetch.block(home_net, "errored");
    send_udp_dns(
        &sw,
        &w_asker,
        ip_asker,
        56_002,
        21,
        "errored.rvisor.internal",
    );
    assert_eq!(sw.poll_once(), 1);
    assert_eq!(sw.held_location_frame_count(), 1);

    alias_fetch.wait_entered(home_net, "errored", 1);
    alias_fetch.release_once(home_net, "errored", Err(AliasFetchError::new("503")));
    assert_eq!(
        rx.recv_timeout(WAIT_TIMEOUT),
        Ok((home_net, "errored".to_owned()))
    );
    assert_eq!(sw.poll_once(), 1);
    let r2 = try_recv_udp_dns(&sw, &w_asker).expect("error NXDOMAIN");
    assert_eq!(r2.id, 21);
    assert_eq!(r2.rcode(), RCODE_NXDOMAIN);
    assert_eq!(sw.stats().location_hold_expired_drops, 0);
    assert_eq!(sw.stats().location_hold_released, 2);

    alias_dir.stop();
}

#[test]
fn alias_hold_short_alias_ambiguity_and_pending_interactions() {
    let clock = Arc::new(ManualClock::new(10_000));
    let alias_fetch = GatedAliasFetch::new();

    let alias_dir = Arc::new(ResolvingAliasDirectory::with_clock(
        Arc::clone(&alias_fetch) as Arc<dyn AliasFetch>,
        AliasResolverConfig {
            workers: 2,
            ..AliasResolverConfig::default()
        },
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    ));
    let _ag = ReleaseAliasOnDrop(Arc::clone(&alias_fetch));
    let locations = Arc::new(InMemoryLocationDirectory::new());
    let sw = make_test_switch(
        500,
        Arc::clone(&locations) as Arc<dyn LocationLookup>,
        Arc::clone(&alias_dir) as Arc<dyn AliasDirectory>,
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let (tx, rx) = mpsc::channel();
    let sw_weak = Arc::downgrade(&sw);
    alias_dir.set_on_resolved(Box::new(move |net, alias| {
        if let Some(s) = sw_weak.upgrade() {
            s.on_alias_settled(net, alias);
        }
        let _ = tx.send((net, alias.to_owned()));
    }));

    let home_net = 100u64;
    let mesh_a = MESH_ID_BIT | 0x6001;
    let mesh_b = MESH_ID_BIT | 0x6002;
    let asker = JobId::new(1, 30);
    let job_a = JobId::new(1, 31);
    let job_b = JobId::new(1, 32);

    let (ip_asker, w_asker) = register_sb(&sw, asker, 1, home_net);
    sw.set_mesh_memberships(
        asker,
        0,
        MeshMemberships::named(&[(mesh_a, "alpha"), (mesh_b, "beta")]).unwrap(),
    )
    .unwrap();
    let (_ip_a, _wa) = register_sb(&sw, job_a, 1, 200);
    sw.set_mesh_memberships(
        job_a,
        0,
        MeshMemberships::named(&[(mesh_a, "alpha")]).unwrap(),
    )
    .unwrap();
    let (_ip_b, _wb) = register_sb(&sw, job_b, 1, home_net);
    sw.set_mesh_memberships(
        job_b,
        0,
        MeshMemberships::named(&[(mesh_b, "beta")]).unwrap(),
    )
    .unwrap();

    // Subcase 1: home is Pending, mesh_a is Found(job_a), mesh_b is Absent.
    // Must HOLD until home settles -> home settles to Found(job_b != job_a) -> NXDOMAIN + ambiguous!
    alias_dir.insert(
        mesh_a,
        "svc1",
        AliasRecord {
            tenant_id: 1,
            job_id: job_a,
        },
    );
    alias_fetch.open(mesh_b, "svc1", Ok(None));
    alias_fetch.block(home_net, "svc1");
    // Pre-populate negative cache for mesh_b so only home_net is pending.
    assert_eq!(
        alias_dir.resolve_alias_or_pending(1, 0, mesh_b, "svc1"),
        AliasAnswer::Pending
    );
    assert_eq!(
        rx.recv_timeout(WAIT_TIMEOUT),
        Ok((mesh_b, "svc1".to_owned()))
    );
    sw.poll_once();

    send_udp_dns(&sw, &w_asker, ip_asker, 57_001, 30, "svc1.rvisor.internal");
    assert_eq!(sw.poll_once(), 1);
    assert_eq!(
        sw.held_location_frame_count(),
        1,
        "must hold while home_net is Pending even though mesh_a is Found"
    );
    assert!(try_recv_udp_dns(&sw, &w_asker).is_none());
    assert_eq!(sw.stats().dns_ambiguous_alias, 0);

    alias_fetch.wait_entered(home_net, "svc1", 1);
    alias_fetch.release_once(
        home_net,
        "svc1",
        Ok(Some(AliasRecord {
            tenant_id: 1,
            job_id: job_b,
        })),
    );
    assert_eq!(
        rx.recv_timeout(WAIT_TIMEOUT),
        Ok((home_net, "svc1".to_owned()))
    );
    assert_eq!(sw.poll_once(), 1);
    let r1 = try_recv_udp_dns(&sw, &w_asker).expect("ambiguous reply");
    assert_eq!(r1.id, 30);
    assert_eq!(r1.rcode(), RCODE_NXDOMAIN);
    assert_eq!(sw.stats().dns_ambiguous_alias, 1);

    // Subcase 2: home is Pending, mesh_a is Found(job_a), mesh_b is Absent.
    // Home settles to Absent -> answers AAAA for job_a!
    alias_dir.insert(
        mesh_a,
        "svc2",
        AliasRecord {
            tenant_id: 1,
            job_id: job_a,
        },
    );
    alias_fetch.open(mesh_b, "svc2", Ok(None));
    assert_eq!(
        alias_dir.resolve_alias_or_pending(1, 0, mesh_b, "svc2"),
        AliasAnswer::Pending
    );
    assert_eq!(
        rx.recv_timeout(WAIT_TIMEOUT),
        Ok((mesh_b, "svc2".to_owned()))
    );
    sw.poll_once();

    alias_fetch.block(home_net, "svc2");
    send_udp_dns(&sw, &w_asker, ip_asker, 57_002, 31, "svc2.rvisor.internal");
    assert_eq!(sw.poll_once(), 1);
    assert_eq!(sw.held_location_frame_count(), 1);
    assert!(try_recv_udp_dns(&sw, &w_asker).is_none());

    alias_fetch.wait_entered(home_net, "svc2", 1);
    alias_fetch.release_once(home_net, "svc2", Ok(None));
    assert_eq!(
        rx.recv_timeout(WAIT_TIMEOUT),
        Ok((home_net, "svc2".to_owned()))
    );
    assert_eq!(sw.poll_once(), 1);
    let r2 = try_recv_udp_dns(&sw, &w_asker).expect("AAAA for job_a");
    assert_eq!(r2.id, 31);
    assert_eq!(r2.rcode(), RCODE_NOERROR);
    assert_eq!(
        parse_single_aaaa_answer(&r2),
        sw.address_config().sandbox_ipv6(job_a)
    );
    assert_eq!(sw.stats().dns_ambiguous_alias, 1);

    // Subcase 3: Two meshes ALREADY resolve to job_a != job_b while home_net is Pending ->
    // UDP immediately answers NXDOMAIN + dns_ambiguous_alias += 1 WITHOUT holding, and
    // TCP immediately answers NXDOMAIN + dns_ambiguous_alias += 1 WITHOUT SERVFAIL!
    alias_dir.insert(
        mesh_a,
        "svc3",
        AliasRecord {
            tenant_id: 1,
            job_id: job_a,
        },
    );
    alias_dir.insert(
        mesh_b,
        "svc3",
        AliasRecord {
            tenant_id: 1,
            job_id: job_b,
        },
    );
    alias_fetch.block(home_net, "svc3");

    let held_before = sw.stats().location_held_frames;
    send_udp_dns(&sw, &w_asker, ip_asker, 57_003, 32, "svc3.rvisor.internal");
    assert_eq!(sw.poll_once(), 1);
    assert_eq!(
        sw.held_location_frame_count(),
        0,
        "already-decided ambiguity must NOT hold"
    );
    assert_eq!(sw.stats().location_held_frames, held_before);
    let r3 = try_recv_udp_dns(&sw, &w_asker).expect("immediate ambiguous UDP NXDOMAIN");
    assert_eq!(r3.id, 32);
    assert_eq!(r3.rcode(), RCODE_NXDOMAIN);
    assert_eq!(sw.stats().dns_ambiguous_alias, 2);

    let mut tcp = TcpDnsClient::open(&sw, &w_asker, ip_asker, 57_004);
    let (_, r3_tcp) = tcp.query_aaaa_wire(&sw, &w_asker, 33, "svc3.rvisor.internal");
    assert_eq!(
        r3_tcp.rcode(),
        RCODE_NXDOMAIN,
        "TCP must not overwrite already-decided ambiguity with SERVFAIL"
    );
    assert_eq!(sw.stats().dns_ambiguous_alias, 3);
    assert_eq!(sw.stats().dns_pending_servfail, 0);
    tcp.close(&sw, &w_asker);

    alias_fetch.release_all();
    alias_dir.stop();
}

#[test]
fn alias_hold_tcp_servfail_and_disabled_hold_mode() {
    let clock = Arc::new(ManualClock::new(10_000));
    let alias_fetch = GatedAliasFetch::new();

    let alias_dir = Arc::new(ResolvingAliasDirectory::with_clock(
        Arc::clone(&alias_fetch) as Arc<dyn AliasFetch>,
        AliasResolverConfig {
            workers: 2,
            ..AliasResolverConfig::default()
        },
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    ));
    let _ag = ReleaseAliasOnDrop(Arc::clone(&alias_fetch));

    // 1. With location_hold_ms > 0: TCP DNS returns SERVFAIL while alias is Pending,
    //    then AAAA once settled.
    let sw_hold = make_test_switch(
        500,
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::clone(&alias_dir) as Arc<dyn AliasDirectory>,
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let (tx, rx) = mpsc::channel();
    let sw_weak = Arc::downgrade(&sw_hold);
    alias_dir.set_on_resolved(Box::new(move |net, alias| {
        if let Some(s) = sw_weak.upgrade() {
            s.on_alias_settled(net, alias);
        }
        let _ = tx.send((net, alias.to_owned()));
    }));

    let home_net = 100u64;
    let asker = JobId::new(1, 40);
    let target = JobId::new(1, 41);
    let (ip_asker, w_asker) = register_sb(&sw_hold, asker, 1, home_net);
    let (ip_target, _wt) = register_sb(&sw_hold, target, 1, home_net);

    alias_fetch.block(home_net, "tcpdb");
    let mut tcp = TcpDnsClient::open(&sw_hold, &w_asker, ip_asker, 58_001);
    let (_, sf) = tcp.query_aaaa_wire(&sw_hold, &w_asker, 40, "tcpdb.rvisor.internal");
    assert_eq!(sf.rcode(), RCODE_SERVFAIL);
    assert_eq!(sw_hold.stats().dns_pending_servfail, 1);
    assert_eq!(sw_hold.held_location_frame_count(), 0);

    alias_fetch.wait_entered(home_net, "tcpdb", 1);
    alias_fetch.release_once(
        home_net,
        "tcpdb",
        Ok(Some(AliasRecord {
            tenant_id: 1,
            job_id: target,
        })),
    );
    assert_eq!(
        rx.recv_timeout(WAIT_TIMEOUT),
        Ok((home_net, "tcpdb".to_owned()))
    );

    let (_, ok) = tcp.query_aaaa_wire(&sw_hold, &w_asker, 41, "tcpdb.rvisor.internal");
    assert_eq!(ok.rcode(), RCODE_NOERROR);
    assert_eq!(parse_single_aaaa_answer(&ok), ip_target);
    assert_eq!(sw_hold.stats().dns_pending_servfail, 1);
    tcp.close(&sw_hold, &w_asker);

    // 2. With location_hold_ms == 0: both UDP and TCP treat Pending as Absent (NXDOMAIN, no SERVFAIL).
    let sw_nohold = make_test_switch(
        0,
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::clone(&alias_dir) as Arc<dyn AliasDirectory>,
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let (ip_asker2, w_asker2) = register_sb(&sw_nohold, asker, 1, home_net);
    alias_fetch.block(home_net, "cold-udp");
    alias_fetch.block(home_net, "cold-tcp");

    send_udp_dns(
        &sw_nohold,
        &w_asker2,
        ip_asker2,
        58_002,
        42,
        "cold-udp.rvisor.internal",
    );
    assert_eq!(sw_nohold.poll_once(), 1);
    let udp_nx = try_recv_udp_dns(&sw_nohold, &w_asker2).expect("immediate UDP NXDOMAIN");
    assert_eq!(udp_nx.rcode(), RCODE_NXDOMAIN);
    assert_eq!(sw_nohold.held_location_frame_count(), 0);
    assert_eq!(sw_nohold.stats().location_held_frames, 0);

    let mut tcp2 = TcpDnsClient::open(&sw_nohold, &w_asker2, ip_asker2, 58_003);
    let (_, tcp_nx) = tcp2.query_aaaa_wire(&sw_nohold, &w_asker2, 43, "cold-tcp.rvisor.internal");
    assert_eq!(
        tcp_nx.rcode(),
        RCODE_NXDOMAIN,
        "location_hold_ms == 0 must return NXDOMAIN, not SERVFAIL"
    );
    assert_eq!(sw_nohold.stats().dns_pending_servfail, 0);
    tcp2.close(&sw_nohold, &w_asker2);

    alias_fetch.release_all();
    alias_dir.stop();
}

#[test]
fn alias_hold_settled_waiters_overflow_and_unregister_reregister_during_checkout() {
    // Subtest A: Overflowing settled_waiters (> 1024 distinct wakes) still releases held alias queries!
    {
        let clock = Arc::new(ManualClock::new(10_000));
        let alias_fetch = GatedAliasFetch::new();
        let _ag = ReleaseAliasOnDrop(Arc::clone(&alias_fetch));
        let alias_dir = Arc::new(ResolvingAliasDirectory::with_clock(
            Arc::clone(&alias_fetch) as Arc<dyn AliasFetch>,
            AliasResolverConfig {
                workers: 1,
                ..AliasResolverConfig::default()
            },
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        ));
        let mut cfg = SwitchConfig::new(1, 1, INTER_KEY, POLICY_KEY);
        cfg.tunnel_crypto.intra_region_key = Some(intra_region_mac_key(&INTER_KEY));
        cfg.location_hold_ms = 500;
        cfg.location_hold_frames_total = 64; // settled_waiters cap = max(64, 1024) = 1024
        let sw = Arc::new(
            Switch::new(
                cfg,
                Arc::new(UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap()),
                Arc::new(InMemoryLocationDirectory::new()),
                Arc::clone(&alias_dir) as Arc<dyn AliasDirectory>,
                Arc::new(MockUpstreamResolver::new()),
                Arc::clone(&clock) as Arc<dyn MonotonicClock>,
                None,
            )
            .unwrap(),
        );
        let (tx, rx) = mpsc::channel();
        let sw_weak = Arc::downgrade(&sw);
        alias_dir.set_on_resolved(Box::new(move |net, alias| {
            if let Some(s) = sw_weak.upgrade() {
                s.on_alias_settled(net, alias);
            }
            let _ = tx.send((net, alias.to_owned()));
        }));

        let home_net = 100u64;
        let asker = JobId::new(1, 50);
        let target = JobId::new(1, 51);
        let (ip_asker, w_asker) = register_sb(&sw, asker, 1, home_net);
        let (ip_target, _wt) = register_sb(&sw, target, 1, home_net);

        alias_fetch.block(home_net, "ovf");
        send_udp_dns(&sw, &w_asker, ip_asker, 59_001, 50, "ovf.rvisor.internal");
        assert_eq!(sw.poll_once(), 1);
        assert_eq!(sw.held_location_frame_count(), 1);

        // Overflow settled_waiters with > 1024 unrelated wakes BEFORE settling "ovf".
        for i in 0..1_100u64 {
            sw.on_alias_settled(999, &format!("noise-{i}"));
        }
        assert_eq!(sw.settled_location_count(), 1024);

        alias_fetch.wait_entered(home_net, "ovf", 1);
        alias_fetch.release_once(
            home_net,
            "ovf",
            Ok(Some(AliasRecord {
                tenant_id: 1,
                job_id: target,
            })),
        );
        assert_eq!(
            rx.recv_timeout(WAIT_TIMEOUT),
            Ok((home_net, "ovf".to_owned()))
        );

        assert_eq!(sw.poll_once(), 1);
        assert_eq!(sw.held_location_frame_count(), 0);
        let reply = try_recv_udp_dns(&sw, &w_asker).expect("overflow fallback AAAA");
        assert_eq!(reply.id, 50);
        assert_eq!(reply.rcode(), RCODE_NOERROR);
        assert_eq!(parse_single_aaaa_answer(&reply), ip_target);
        alias_dir.stop();
    }

    // Subtest B: Unregister + reregister of src_id DURING checked-out alias release lookup.
    {
        struct ReregisterOnSecondAliasLookup {
            calls: AtomicUsize,
            src_id: JobId,
            target_id: JobId,
            network_id: u64,
            sw: OnceLock<Arc<Switch>>,
            new_warden: Mutex<Option<WardenNicHandle>>,
        }

        impl AliasDirectory for ReregisterOnSecondAliasLookup {
            fn resolve_alias(
                &self,
                _tenant_id: ProjectId,
                _environment_id: u32,
                _network_id: u64,
                _alias: &str,
            ) -> Option<JobId> {
                None
            }

            fn resolve_alias_or_pending(
                &self,
                _tenant_id: ProjectId,
                _environment_id: u32,
                _network_id: u64,
                _alias: &str,
                _requester: JobId,
            ) -> AliasAnswer {
                let n = self.calls.fetch_add(1, Ordering::AcqRel);
                if n == 0 {
                    AliasAnswer::Pending
                } else {
                    let sw = self.sw.get().unwrap();
                    assert!(sw.unregister_sandbox(self.src_id).is_some());
                    let (_, new_w) = register_sb(sw, self.src_id, 1, self.network_id);
                    *self.new_warden.lock().unwrap() = Some(new_w);
                    AliasAnswer::Found(self.target_id)
                }
            }
        }

        let clock = Arc::new(ManualClock::new(10_000));
        let home_net = 100u64;
        let asker = JobId::new(1, 60);
        let target = JobId::new(1, 61);
        let dir = Arc::new(ReregisterOnSecondAliasLookup {
            calls: AtomicUsize::new(0),
            src_id: asker,
            target_id: target,
            network_id: home_net,
            sw: OnceLock::new(),
            new_warden: Mutex::new(None),
        });
        let sw = make_test_switch(
            500,
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::clone(&dir) as Arc<dyn AliasDirectory>,
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        );
        let _ = dir.sw.set(Arc::clone(&sw));

        let (ip_asker, old_w) = register_sb(&sw, asker, 1, home_net);
        let (_ip_target, _wt) = register_sb(&sw, target, 1, home_net);

        send_udp_dns(&sw, &old_w, ip_asker, 59_002, 60, "race.rvisor.internal");
        assert_eq!(sw.poll_once(), 1);
        assert_eq!(sw.held_location_frame_count(), 1);

        // Settle alias: release lookup unregisters and re-registers asker mid-checkout.
        sw.on_alias_settled(home_net, "RACE.");
        assert_eq!(sw.poll_once(), 1);
        assert_eq!(sw.held_location_frame_count(), 0);
        assert_eq!(sw.stats().location_hold_unregister_drops, 1);
        assert!(try_recv_udp_dns(&sw, &old_w).is_none());
        let new_w = dir.new_warden.lock().unwrap().take().expect("reregistered");
        assert!(
            try_recv_udp_dns(&sw, &new_w).is_none(),
            "old held query must never be delivered to re-registered sandbox"
        );
    }
}
