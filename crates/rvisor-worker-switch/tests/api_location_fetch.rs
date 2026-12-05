#![forbid(unsafe_code)]

//! Integration tests for [`ApiLocationFetch`] (`GET /internal/v1/locations/<job_id>`),
//! including HTTP/1.1 framing, JSON validation, timeouts, prompt cancellation,
//! [`ResolvingLocationDirectory`] caching/backoff, and end-to-end two-switch delivery.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch, ProjectId, WorkerId};
use rvisor_worker_switch::{
    ApiLocationClientConfig, ApiLocationFetch, EgressPolicy, InMemoryAliasDirectory,
    InMemoryLocationDirectory, InMemoryNicPort, LocationAnswer, LocationEntry, LocationFetch,
    LocationLookup, LocationResolverConfig, MESH_ID_BIT, ManualClock, MeshMemberships, MeshSet,
    MockUpstreamResolver, NicFrame, RateLimits, ResolvingLocationDirectory, SandboxRegistration,
    Switch, SwitchConfig, SystemMonotonicClock, TransportMeta, UdpTunnelTransport, WardenNicHandle,
    build_ipv6_udp_packet, intra_region_mac_key, parse_ip_packet,
};

const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const INTER_KEY: [u8; 32] = [0x3C; 32];
const POLICY_KEY: [u8; 32] = [0xA5; 32];

/// Read an HTTP/1.1 request head (`\r\n\r\n`) from `stream`.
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

/// Spawn a single-shot or multi-request mock TCP server on `127.0.0.1:0` that runs `handler`
/// for each accepted connection until `max_conns` connections are handled, joining cleanly.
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

/// Stoppable mock HTTP server for tests where connection count is verified dynamically.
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

#[allow(clippy::too_many_arguments)]
fn location_json(
    job_id: JobId,
    worker_id: WorkerId,
    tunnel_addr: &str,
    region_id: u16,
    epoch: u64,
    tenant_id: ProjectId,
    environment_id: u32,
    network_id: u64,
    mesh_ids: &[u64],
) -> String {
    let meshes: Vec<String> = mesh_ids.iter().map(u64::to_string).collect();
    format!(
        r#"{{"job_id":"{job_id}","worker_id":{worker_id},"tunnel_addr":"{tunnel_addr}","region_id":{region_id},"epoch":{epoch},"tenant_id":{tenant_id},"environment_id":{environment_id},"network_id":{network_id},"mesh_ids":[{}]}}"#,
        meshes.join(",")
    )
}

fn wait_until(what: &str, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    while !pred() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn valid_200_framing_modes_ipv4_ipv6_meshes_and_auth_headers() {
    let job_id = JobId::new(3, 42);
    let m1 = MESH_ID_BIT | 10;
    let m2 = MESH_ID_BIT | 20;

    // 1. Content-Length + IPv4 + multi-entry mesh_ids + Authorization: Bearer <token>.
    let body1 = location_json(job_id, 11, "10.0.0.5:4100", 2, 7, 101, 202, 303, &[m1, m2]);
    let resp1 = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body1.len(),
        body1
    );
    let (addr, server) = spawn_fixed_count_server(1, move |_req, stream| {
        let _ = stream.write_all(resp1.as_bytes());
    });
    let cfg = ApiLocationClientConfig::new(addr).with_bearer_token("secret-ingress-tok");
    let client = ApiLocationFetch::new(cfg).unwrap();
    let entry = client.fetch(job_id).unwrap().expect("200 returns Some");
    let reqs = server.join().unwrap();

    assert!(reqs[0].starts_with(&format!("GET /internal/v1/locations/{job_id} HTTP/1.1\r\n")));
    assert!(reqs[0].contains(&format!("Host: {addr}\r\n")));
    assert!(reqs[0].contains("Accept: application/json\r\n"));
    assert!(reqs[0].contains("Connection: close\r\n"));
    assert!(reqs[0].contains("Authorization: Bearer secret-ingress-tok\r\n"));
    assert_eq!(entry.job_id, job_id);
    assert_eq!(entry.worker_id, 11);
    assert_eq!(entry.worker_addr, "10.0.0.5:4100".parse().unwrap());
    assert_eq!(entry.region_id, 2);
    assert_eq!(entry.epoch, PlacementEpoch(7));
    assert_eq!(entry.tenant_id, 101);
    assert_eq!(entry.environment_id, 202);
    assert_eq!(entry.network_id, 303);
    assert_eq!(entry.mesh_ids, MeshSet::new(&[m1, m2]).unwrap());

    // 2. Transfer-Encoding: chunked (multi-chunk + trailer) + IPv6 + empty mesh_ids + no auth header + extra nested fields.
    let body2 = r#"{"job_id":"ignored","worker_id":99,"tunnel_addr":"[2001:db8::9]:5500","region_id":4,"epoch":12,"tenant_id":500,"environment_id":600,"network_id":700,"mesh_ids":[],"extra":{"nested":[1,-2,3.5,1e2,true,false,null]}}"#;
    let split = body2.len() / 2;
    let part_a = &body2[..split];
    let part_b = &body2[split..];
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
    let client2 = ApiLocationFetch::new(ApiLocationClientConfig::new(addr2)).unwrap();
    let entry2 = client2.fetch(job_id).unwrap().expect("chunked 200");
    let reqs2 = server2.join().unwrap();
    assert!(
        !reqs2[0].contains("Authorization:"),
        "unexpected Authorization header when bearer_token is None: {}",
        reqs2[0]
    );
    assert_eq!(entry2.job_id, job_id);
    assert_eq!(entry2.worker_id, 99);
    assert_eq!(entry2.worker_addr, "[2001:db8::9]:5500".parse().unwrap());
    assert_eq!(entry2.mesh_ids, MeshSet::EMPTY);

    // 3. EOF-delimited Connection: close (no Content-Length, no Transfer-Encoding).
    let body3 = location_json(job_id, 55, "127.0.0.1:4200", 1, 3, 7, 8, 9, &[m1]);
    let resp3 = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{body3}");
    let (addr3, server3) = spawn_fixed_count_server(1, move |_req, stream| {
        let _ = stream.write_all(resp3.as_bytes());
    });
    let client3 = ApiLocationFetch::new(ApiLocationClientConfig::new(addr3)).unwrap();
    let entry3 = client3.fetch(job_id).unwrap().expect("EOF-delimited 200");
    let _ = server3.join().unwrap();
    assert_eq!(entry3.worker_id, 55);
    assert_eq!(entry3.mesh_ids, MeshSet::new(&[m1]).unwrap());
}

#[test]
fn not_found_404_returns_none_and_negative_caches_in_resolver() {
    let job_id = JobId::new(1, 77);
    let server = StoppableServer::start(|_req, stream| {
        let body = r#"{"error":"not_placed"}"#;
        let resp = format!(
            "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    });

    let fetcher =
        Arc::new(ApiLocationFetch::new(ApiLocationClientConfig::new(server.addr)).unwrap());
    assert_eq!(fetcher.fetch(job_id).unwrap(), None);
    assert_eq!(server.count(), 1);

    let clock = Arc::new(ManualClock::new(1_000));
    let rcfg = LocationResolverConfig {
        negative_ttl: Duration::from_secs(10),
        workers: 1,
        ..Default::default()
    };
    let dir = ResolvingLocationDirectory::with_clock(fetcher, rcfg, clock.clone());

    assert_eq!(dir.lookup_or_pending(job_id), LocationAnswer::Pending);
    wait_until("404 fetch settled", || dir.stats().fetches_not_found == 1);
    assert_eq!(server.count(), 2);

    // Subsequent lookups within negative_ttl hit the negative cache without issuing HTTP requests.
    for _ in 0..5 {
        assert_eq!(dir.lookup_or_pending(job_id), LocationAnswer::Absent);
    }
    assert_eq!(dir.stats().negative_hits, 5);
    assert_eq!(server.count(), 2);

    // Advancing past negative_ttl triggers a fresh fetch.
    clock.advance_ms(10_000);
    assert_eq!(dir.lookup_or_pending(job_id), LocationAnswer::Pending);
    wait_until("second 404 fetch settled", || {
        dir.stats().fetches_not_found == 2
    });
    assert_eq!(server.count(), 3);
    dir.stop();
}

#[test]
fn error_statuses_return_err_and_trigger_error_backoff_in_resolver() {
    let job_id = JobId::new(2, 88);
    let secret = "do-not-leak-this-token-12345";

    for status in [401u16, 403, 409, 500, 503] {
        let (addr, server) = spawn_fixed_count_server(1, move |_req, stream| {
            let body = r#"{"error":"failed"}"#;
            let resp = format!(
                "HTTP/1.1 {status} Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });
        let cfg = ApiLocationClientConfig::new(addr).with_bearer_token(secret);
        let client = ApiLocationFetch::new(cfg).unwrap();
        let err = client.fetch(job_id).unwrap_err();
        let _ = server.join().unwrap();
        assert!(
            err.message().contains(&status.to_string()),
            "expected status {status} in error: {err}"
        );
        assert!(
            !err.message().contains(secret),
            "bearer token leaked in error: {err}"
        );
    }

    // Verify error backoff inside ResolvingLocationDirectory for 503.
    let server = StoppableServer::start(|_req, stream| {
        let resp =
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
        let _ = stream.write_all(resp.as_bytes());
    });
    let fetcher =
        Arc::new(ApiLocationFetch::new(ApiLocationClientConfig::new(server.addr)).unwrap());
    let clock = Arc::new(ManualClock::new(5_000));
    let rcfg = LocationResolverConfig {
        error_backoff: Duration::from_secs(5),
        workers: 1,
        ..Default::default()
    };
    let dir = ResolvingLocationDirectory::with_clock(fetcher, rcfg, clock.clone());

    assert_eq!(dir.lookup_or_pending(job_id), LocationAnswer::Pending);
    wait_until("503 fetch settled", || dir.stats().fetches_failed == 1);
    assert_eq!(server.count(), 1);

    // Within error_backoff, lookups are suppressed.
    for _ in 0..4 {
        assert_eq!(dir.lookup_or_pending(job_id), LocationAnswer::Absent);
    }
    assert_eq!(dir.stats().negative_hits, 4);
    assert_eq!(server.count(), 1);

    // After error_backoff expires, a retry is issued.
    clock.advance_ms(5_000);
    assert_eq!(dir.lookup_or_pending(job_id), LocationAnswer::Pending);
    wait_until("second 503 fetch settled", || {
        dir.stats().fetches_failed == 2
    });
    assert_eq!(server.count(), 2);
    dir.stop();
}

#[test]
fn malformed_and_adversarial_http_and_json_responses_rejected() {
    let job_id = JobId::new(4, 1);
    let m1 = MESH_ID_BIT | 1;
    let m2 = MESH_ID_BIT | 2;
    let m3 = MESH_ID_BIT | 3;
    let m4 = MESH_ID_BIT | 4;
    let m5 = MESH_ID_BIT | 5;

    let valid_body = location_json(job_id, 1, "127.0.0.1:9000", 1, 1, 1, 1, 1, &[]);
    let deep_nested = format!("{{\"extra\":{}1{}}}", "[".repeat(128), "]".repeat(128));

    let bad_json_bodies: Vec<String> = vec![
        // Non-object top-level
        "[]".into(),
        "null".into(),
        "123".into(),
        // Missing each required field
        r#"{"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.into(),
        r#"{"worker_id":1,"region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.into(),
        r#"{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.into(),
        r#"{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.into(),
        r#"{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.into(),
        r#"{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"network_id":1,"mesh_ids":[]}"#.into(),
        r#"{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"mesh_ids":[]}"#.into(),
        r#"{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1}"#.into(),
        // Wrong JSON types (string/float/negative)
        r#"{"worker_id":"1","tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.into(),
        r#"{"worker_id":1.5,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.into(),
        r#"{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":-1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.into(),
        // Out of range integer fields
        r#"{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":65536,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.into(),
        r#"{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":4294967296,"network_id":1,"mesh_ids":[]}"#.into(),
        // Invalid tunnel_addr variants
        r#"{"worker_id":1,"tunnel_addr":"","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.into(),
        r#"{"worker_id":1,"tunnel_addr":"0.0.0.0:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.into(),
        r#"{"worker_id":1,"tunnel_addr":"[::]:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.into(),
        r#"{"worker_id":1,"tunnel_addr":"127.0.0.1:0","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.into(),
        r#"{"worker_id":1,"tunnel_addr":"224.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.into(),
        r#"{"worker_id":1,"tunnel_addr":"255.255.255.255:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.into(),
        r#"{"worker_id":1,"tunnel_addr":"[::ffff:255.255.255.255]:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.into(),
        // network_id with MESH_ID_BIT set
        format!(r#"{{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":{m1},"mesh_ids":[]}}"#),
        // mesh_ids missing MESH_ID_BIT / duplicate / >4 items
        r#"{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[99]}"#.into(),
        format!(r#"{{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[{m1},{m1}]}}"#),
        format!(r#"{{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[{m1},{m2},{m3},{m4},{m5}]}}"#),
        // Deeply nested JSON
        deep_nested,
    ];

    let mut raw_responses: Vec<Vec<u8>> = bad_json_bodies
        .into_iter()
        .map(|b| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                b.len()
            )
            .into_bytes()
        })
        .collect();

    // Add HTTP framing attacks:
    // 1. Truncated Content-Length body
    raw_responses.push(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            valid_body.len() + 20,
            valid_body
        )
        .into_bytes(),
    );
    // 2. Malformed chunked body (bad hex)
    raw_responses.push(
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\nZZ\r\nabc\r\n0\r\n\r\n"
            .to_vec(),
    );
    // 3. Truncated chunked body (missing final \r\n after 0\r\n)
    raw_responses.push(
        format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n",
            valid_body.len(),
            valid_body
        )
        .into_bytes(),
    );
    // 4. Truncated chunked body (missing terminating 0 chunk)
    raw_responses.push(
        format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n",
            valid_body.len(),
            valid_body
        )
        .into_bytes(),
    );
    // 5. Contradictory Content-Length + Transfer-Encoding: chunked
    raw_responses.push(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            valid_body.len(),
            valid_body.len(),
            valid_body
        )
        .into_bytes(),
    );
    // 6. Conflicting multiple Content-Length headers
    raw_responses.push(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            valid_body.len(),
            valid_body.len() + 1,
            valid_body
        )
        .into_bytes(),
    );
    // 7. Malformed status line
    raw_responses.push(b"GARBAGE 200 OK\r\nConnection: close\r\n\r\n{}".to_vec());

    let idx = Arc::new(AtomicUsize::new(0));
    let count = raw_responses.len();
    let responses_arc = Arc::new(raw_responses);
    let idx_bg = Arc::clone(&idx);
    let resp_bg = Arc::clone(&responses_arc);

    let (addr, server) = spawn_fixed_count_server(count, move |_req, stream| {
        let i = idx_bg.fetch_add(1, Ordering::Relaxed);
        let _ = stream.write_all(&resp_bg[i]);
    });

    let client = ApiLocationFetch::new(ApiLocationClientConfig::new(addr)).unwrap();
    for i in 0..count {
        let res = client.fetch(job_id);
        assert!(res.is_err(), "case {i} unexpectedly succeeded: {res:?}");
    }
    let _ = server.join().unwrap();

    // Oversized valid location JSON body and oversized headers rejected against max_response_bytes.
    let (addr_big, server_big) = spawn_fixed_count_server(2, |_req, stream| {
        let pad = "a".repeat(2048);
        let big_valid_json = format!(
            r#"{{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[],"pad":"{pad}"}}"#
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{big_valid_json}",
            big_valid_json.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    });
    let client_small =
        ApiLocationFetch::new(ApiLocationClientConfig::new(addr_big).with_max_response_bytes(256))
            .unwrap();
    let err_small = client_small.fetch(job_id).unwrap_err();
    assert!(
        err_small.message().contains("max_response_bytes"),
        "expected max_response_bytes error, got: {}",
        err_small.message()
    );

    let client_tiny_hdr =
        ApiLocationFetch::new(ApiLocationClientConfig::new(addr_big).with_max_response_bytes(16))
            .unwrap();
    let err_tiny_hdr = client_tiny_hdr.fetch(job_id).unwrap_err();
    assert!(
        err_tiny_hdr.message().contains("max_response_bytes"),
        "expected max_response_bytes header error, got: {}",
        err_tiny_hdr.message()
    );
    let _ = server_big.join().unwrap();
}

#[test]
fn silent_and_slow_drip_servers_bounded_by_io_timeout() {
    let job_id = JobId::new(5, 10);
    let io_timeout = Duration::from_millis(150);

    // 1. Completely silent server.
    let release_silent = Arc::new((Mutex::new(false), Condvar::new()));
    let release_bg = Arc::clone(&release_silent);
    let (addr_silent, server_silent) = spawn_fixed_count_server(1, move |_req, _stream| {
        let (lock, cvar) = &*release_bg;
        let mut done = lock.lock().unwrap();
        while !*done {
            done = cvar.wait(done).unwrap();
        }
    });

    let client = ApiLocationFetch::new(
        ApiLocationClientConfig::new(addr_silent).with_timeouts(Duration::from_secs(2), io_timeout),
    )
    .unwrap();
    let start = Instant::now();
    let err = client.fetch(job_id).unwrap_err();
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "silent server took too long: {elapsed:?} ({err})"
    );
    {
        let (lock, cvar) = &*release_silent;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
    let _ = server_silent.join().unwrap();

    // 2. Slow-drip server sending 1 byte every 20 ms for 2 seconds.
    // Total wait MUST still be bounded by io_timeout (150 ms), not reset on every byte!
    let stop_drip = Arc::new(AtomicBool::new(false));
    let stop_drip_bg = Arc::clone(&stop_drip);
    let (addr_drip, server_drip) = spawn_fixed_count_server(1, move |_req, stream| {
        let header = b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(header);
        for _ in 0..100 {
            if stop_drip_bg.load(Ordering::Acquire) {
                break;
            }
            if stream.write_all(b"{").is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    });

    let client_drip = ApiLocationFetch::new(
        ApiLocationClientConfig::new(addr_drip).with_timeouts(Duration::from_secs(2), io_timeout),
    )
    .unwrap();
    let start = Instant::now();
    let err = client_drip.fetch(job_id).unwrap_err();
    let elapsed = start.elapsed();
    stop_drip.store(true, Ordering::Release);
    let _ = server_drip.join().unwrap();
    assert!(
        elapsed < Duration::from_millis(600),
        "slow-drip server bypassed io_timeout: elapsed={elapsed:?} ({err})"
    );
}

#[test]
fn prompt_cancellation_unblocks_resolver_and_rejects_subsequent_fetches() {
    let job_id = JobId::new(6, 20);
    let accepted = Arc::new((Mutex::new(false), Condvar::new()));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let accepted_bg = Arc::clone(&accepted);
    let release_bg = Arc::clone(&release);

    let (addr, server) = spawn_fixed_count_server(1, move |_req, _stream| {
        {
            let (lock, cvar) = &*accepted_bg;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        let (lock, cvar) = &*release_bg;
        let mut done = lock.lock().unwrap();
        while !*done {
            done = cvar.wait(done).unwrap();
        }
    });

    // Long io_timeout (30 s) so only cancel() can unblock promptly.
    let fetcher = Arc::new(
        ApiLocationFetch::new(
            ApiLocationClientConfig::new(addr)
                .with_timeouts(Duration::from_secs(2), Duration::from_secs(30)),
        )
        .unwrap(),
    );
    let rcfg = LocationResolverConfig {
        workers: 1,
        ..Default::default()
    };
    let dir = ResolvingLocationDirectory::new(fetcher.clone(), rcfg);

    assert_eq!(dir.lookup_or_pending(job_id), LocationAnswer::Pending);

    // Wait until the background resolver thread has connected and sent its request.
    {
        let (lock, cvar) = &*accepted;
        let mut guard = lock.lock().unwrap();
        let deadline = Instant::now() + WAIT_TIMEOUT;
        while !*guard {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for server accept");
            let (g, _) = cvar.wait_timeout(guard, rem).unwrap();
            guard = g;
        }
    }

    let cancel_start = Instant::now();
    fetcher.cancel();
    dir.stop();
    let stop_elapsed = cancel_start.elapsed();
    assert!(
        stop_elapsed < Duration::from_secs(2),
        "cancel() + dir.stop() did not unblock promptly: {stop_elapsed:?}"
    );

    {
        let (lock, cvar) = &*release;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
    let _ = server.join().unwrap();

    // Subsequent fetches after cancel() fail immediately without opening a socket.
    let unused_server = StoppableServer::start(|_req, _stream| {});
    let cancelled_fetcher =
        ApiLocationFetch::new(ApiLocationClientConfig::new(unused_server.addr)).unwrap();
    cancelled_fetcher.cancel();
    assert!(cancelled_fetcher.is_cancelled());
    let err = cancelled_fetcher.fetch(job_id).unwrap_err();
    assert!(
        err.message().contains("cancelled"),
        "expected cancelled error, got: {err}"
    );
    assert_eq!(
        unused_server.count(),
        0,
        "cancelled client must not open a socket"
    );
}

#[test]
fn end_to_end_two_switch_mesh_delivery_via_api_location_fetch() {
    let region_id: u16 = 1;
    let tenant_id: ProjectId = 77;
    let environment_id: u32 = 3;
    let mesh_id: u64 = MESH_ID_BIT | 0xCAFE;
    let shared_mesh = MeshSet::new(&[mesh_id]).unwrap();
    let intra_key = intra_region_mac_key(&INTER_KEY);

    let job_a = JobId::new(1, 100);
    let job_b = JobId::new(1, 200);
    let home_net_a = 1001;
    let home_net_b = 1002;

    // 1. Build Switch B with sandbox B registered in `shared_mesh`.
    let mut cfg_b = SwitchConfig::new(2, region_id, INTER_KEY, POLICY_KEY);
    cfg_b.tunnel_crypto.intra_region_key = Some(intra_key);
    let switch_b = Arc::new(
        Switch::new(
            cfg_b,
            Arc::new(UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap()),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            Arc::new(SystemMonotonicClock::new()),
            None,
        )
        .unwrap(),
    );
    let (nic_b, warden_b): (InMemoryNicPort, WardenNicHandle) = InMemoryNicPort::pair(64);
    let ip_b = switch_b
        .register_sandbox(SandboxRegistration {
            job_id: job_b,
            tenant_id,
            network_id: home_net_b,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(nic_b),
            imported_state: None,
        })
        .unwrap();
    switch_b
        .set_mesh_memberships(job_b, environment_id, MeshMemberships::from(shared_mesh))
        .unwrap();

    // 2. Start mock HTTP locations server answering GET /internal/v1/locations/<job_b>.
    let expected_path = format!("/internal/v1/locations/{job_b}");
    let b_tunnel_addr = switch_b.local_tunnel_addr().to_string();
    let b_worker_id = switch_b.worker_id();
    let bearer = "switch-a-location-token";

    let server = StoppableServer::start(move |req, stream| {
        if !req.contains(&format!("Authorization: Bearer {bearer}\r\n")) {
            let resp =
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            let _ = stream.write_all(resp.as_bytes());
            return;
        }
        if req.starts_with(&format!("GET {expected_path} HTTP/1.1\r\n")) {
            let body = location_json(
                job_b,
                b_worker_id,
                &b_tunnel_addr,
                region_id,
                1,
                tenant_id,
                environment_id,
                home_net_b,
                &[mesh_id],
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        } else {
            let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    // 3. Build Switch A backed by ResolvingLocationDirectory + ApiLocationFetch.
    let fetcher = Arc::new(
        ApiLocationFetch::new(ApiLocationClientConfig::new(server.addr).with_bearer_token(bearer))
            .unwrap(),
    );
    let rcfg = LocationResolverConfig {
        workers: 1,
        ..Default::default()
    };
    let dir_a = Arc::new(ResolvingLocationDirectory::new(fetcher.clone(), rcfg));

    let mut cfg_a = SwitchConfig::new(1, region_id, INTER_KEY, POLICY_KEY);
    cfg_a.tunnel_crypto.intra_region_key = Some(intra_key);
    let switch_a = Arc::new(
        Switch::new(
            cfg_a,
            Arc::new(UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap()),
            dir_a.clone(),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            Arc::new(SystemMonotonicClock::new()),
            None,
        )
        .unwrap(),
    );

    let (settled_tx, settled_rx) = mpsc::channel();
    let sw_a_weak = Arc::downgrade(&switch_a);
    dir_a.set_on_resolved(Box::new(move |id| {
        if let Some(sw) = sw_a_weak.upgrade() {
            sw.on_location_settled(id);
        }
        let _ = settled_tx.send(id);
    }));

    let (nic_a, warden_a): (InMemoryNicPort, WardenNicHandle) = InMemoryNicPort::pair(64);
    let ip_a = switch_a
        .register_sandbox(SandboxRegistration {
            job_id: job_a,
            tenant_id,
            network_id: home_net_a,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(nic_a),
            imported_state: None,
        })
        .unwrap();
    switch_a
        .set_mesh_memberships(job_a, environment_id, MeshMemberships::from(shared_mesh))
        .unwrap();

    // 4. Sandbox A sends a UDP packet to Sandbox B -> held on miss -> HTTP fetch -> delivered over signed UDP tunnel.
    let payload = b"hello-via-api-location-fetch";
    let frame = NicFrame::new_ip(build_ipv6_udp_packet(ip_a, ip_b, 40_000, 50_000, payload));
    warden_a.tx_send(frame).unwrap();

    // Poll Switch A to ingest the frame and hold it while the HTTP fetch runs.
    let mut held = false;
    wait_until("Switch A holds frame and resolves job_b", || {
        switch_a.poll_once();
        if switch_a.stats().location_held_frames >= 1 {
            held = true;
        }
        held && settled_rx.try_recv().ok() == Some(job_b)
    });

    // Poll Switch A to release held frame over tunnel, and Switch B to receive and deliver to sandbox B.
    let mut rx_frames = Vec::new();
    wait_until("Switch B delivers UDP packet to sandbox B", || {
        switch_a.poll_once();
        switch_b.poll_once();
        warden_b.rx_recv_batch(&mut rx_frames, 8) > 0
    });

    let rx_frame = rx_frames.remove(0);
    let parsed = parse_ip_packet(&rx_frame.payload).expect("valid IPv6 packet");
    let TransportMeta::Udp {
        payload_offset,
        payload_len,
        ..
    } = parsed.transport
    else {
        panic!("expected UDP transport");
    };
    assert_eq!(
        &rx_frame.payload[payload_offset..payload_offset + payload_len],
        payload
    );
    assert_eq!(server.count(), 1, "expected exactly 1 HTTP location lookup");
    assert!(
        server.requests()[0]
            .starts_with(&format!("GET /internal/v1/locations/{job_b} HTTP/1.1\r\n"))
    );
    assert_eq!(switch_a.stats().location_hold_released, 1);
    assert_eq!(switch_a.stats().tunnel_tx_datagrams, 1);
    assert_eq!(switch_b.stats().tunnel_rx_datagrams, 1);
    assert_eq!(
        dir_a.lookup(job_b),
        Some(LocationEntry {
            job_id: job_b,
            worker_id: b_worker_id,
            worker_addr: switch_b.local_tunnel_addr(),
            region_id,
            epoch: PlacementEpoch(1),
            tenant_id,
            environment_id,
            network_id: home_net_b,
            mesh_ids: shared_mesh,
        })
    );

    fetcher.cancel();
    dir_a.stop();
}
