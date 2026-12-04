#![forbid(unsafe_code)]

//! Black-box HTTP integration tests for sandbox-scoped job tunnels and `ReplicaAddress`
//! validation (`PUT`/`GET`/`DELETE /v1/sandboxes/<id>/tunnels/<port>`,
//! `GET /v1/sandboxes/<id>/tunnels`, `POST /v1/sandboxes/<id>/tunnels/<port>/rotate`).

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, IngressDirectory, MAX_TUNNELS_PER_JOB, MultiShardConfig,
    ShardEndpoint, TenantQuotaMode, TenantRecord, TenantRegistry, home_shard,
    service_auth_snapshot,
};
use rvisor_infra_log::{LogServer, ShardLog, SharedShardLog};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, JobId, LeaderTerm, PlacementEpoch, PlacementRecord,
    RECORD_VERSION,
};

struct RawHttpResp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl RawHttpResp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn http_send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: &str,
) -> RawHttpResp {
    let mut stream = TcpStream::connect(addr).expect("connect to API");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();

    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n");
    for &(k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    stream.write_all(req.as_bytes()).expect("write request");

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    let n = reader
        .read_line(&mut status_line)
        .expect("read status line");
    assert!(n > 0, "unexpected EOF reading status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("invalid status line: {status_line:?}"));

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        let hn = reader.read_line(&mut line).expect("read header line");
        assert!(hn > 0, "unexpected EOF in headers");
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        let (k, v) = trimmed.split_once(':').expect("header colon");
        let v_trimmed = v.trim().to_owned();
        if k.eq_ignore_ascii_case("content-length") {
            content_length = v_trimmed.parse::<usize>().expect("parse Content-Length");
        }
        headers.push((k.to_owned(), v_trimmed));
    }

    let body_bytes = if method == "HEAD" {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).expect("read response body");
        buf
    } else {
        let mut buf = vec![0u8; content_length];
        reader.read_exact(&mut buf).expect("read response body");
        buf
    };
    let body = String::from_utf8(body_bytes).expect("utf-8 body");
    RawHttpResp {
        status,
        headers,
        body,
    }
}

fn extract_json_str(body: &str, key: &str) -> Option<String> {
    let pat = format!(r#""{key}":""#);
    let start = body.find(&pat)? + pat.len();
    let rest = &body[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn extract_json_u64(body: &str, key: &str) -> Option<u64> {
    let pat = format!(r#""{key}":"#);
    let start = body.find(&pat)? + pat.len();
    let rest = &body[start..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u64>().ok()
}

fn parse_job_id_str(s: &str) -> JobId {
    s.parse::<JobId>().expect("job_id")
}

struct TestCluster {
    log: SharedShardLog,
    api: ApiServer,
    auth_a1: String,
    auth_a2: String,
    auth_b: String,
    auth_admin: String,
}

fn start_test_api() -> TestCluster {
    start_test_api_with_interval(Duration::from_secs(1))
}

fn start_test_api_with_interval(watch_interval: Duration) -> TestCluster {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(
            1,
            "tenant-alpha",
            TenantQuotaMode::HomeShard,
        ))
        .unwrap();
    tenants
        .create_tenant(TenantRecord::new(
            2,
            "tenant-beta",
            TenantQuotaMode::HomeShard,
        ))
        .unwrap();
    let key_a1 = tenants
        .issue_api_key(1, "alpha-key-1")
        .unwrap()
        .plaintext_key;
    let key_a2 = tenants
        .issue_api_key(1, "alpha-key-2")
        .unwrap()
        .plaintext_key;
    let key_b = tenants.issue_api_key(2, "beta-key").unwrap().plaintext_key;

    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(shared_log.clone()),
        )
        .with_api_key(Some("admin-root".into()))
        .with_tenants(tenants)
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap())
        .with_tunnel_watch_interval(watch_interval),
    )
    .expect("start test api");
    TestCluster {
        log: shared_log,
        api,
        auth_a1: format!("Bearer {key_a1}"),
        auth_a2: format!("Bearer {key_a2}"),
        auth_b: format!("Bearer {key_b}"),
        auth_admin: "Bearer admin-root".to_owned(),
    }
}

fn create_sandbox(addr: SocketAddr, auth: &str, req_byte: u8) -> (String, JobId) {
    let req_id = format!("{req_byte:02x}").repeat(16);
    let body = "{}";
    let resp = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", auth),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", &req_id),
        ],
        body,
    );
    assert_eq!(resp.status, 201, "create sandbox failed: {}", resp.body);
    let id_str = extract_json_str(&resp.body, "job_id").expect("job_id in create response");
    let job_id = parse_job_id_str(&id_str);
    (id_str, job_id)
}

fn place_job(log: &SharedShardLog, job_id: JobId, attempt: u32, epoch: u64) {
    log.append_placement(
        LeaderTerm(1),
        PlacementRecord::assigned(
            job_id,
            7,
            Attempt(attempt),
            PlacementEpoch(epoch),
            0,
            0,
            1_700_000_000_000,
        ),
    )
    .expect("append placement");
}

fn exit_job(log: &SharedShardLog, job_id: JobId, attempt: u32, epoch: u64, reason: ExitReason) {
    log.append_exit(
        LeaderTerm(1),
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            reason,
            worker_id: 7,
            epoch: PlacementEpoch(epoch),
            attempt: Attempt(attempt),
            exit_code: 0,
            exited_at_unix_ms: 1_700_000_000_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
    )
    .expect("append exit");
}

#[test]
fn tunnel_get_or_create_lookup_headers_and_multi_key_access() {
    let mut c = start_test_api();
    let addr = c.api.local_addr();
    let int_addr = c.api.internal_addr();

    let (id_str, job_id) = create_sandbox(addr, &c.auth_a1, 0x11);
    place_job(&c.log, job_id, 1, 1);

    // PUT default (token) -> 201 Created with Cache-Control: no-store.
    let r1 = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        "{}",
    );
    assert_eq!(r1.status, 201, "create tunnel 1 failed: {}", r1.body);
    assert_eq!(r1.header("cache-control"), Some("no-store"));

    let tid1 = extract_json_str(&r1.body, "tunnel_id").expect("tunnel_id");
    let host1 = extract_json_str(&r1.body, "hostname").expect("hostname");
    let url1 = extract_json_str(&r1.body, "url").expect("url");
    let port1 = extract_json_u64(&r1.body, "port").expect("port");
    let auth1 = extract_json_str(&r1.body, "auth").expect("auth");
    let token1 = extract_json_str(&r1.body, "token").expect("token");
    let gen1 = extract_json_u64(&r1.body, "generation").expect("generation");
    let created1 = extract_json_u64(&r1.body, "created_at_unix_ms").expect("created_at_unix_ms");

    let tid1_suffix = tid1
        .strip_prefix("tunnel-")
        .expect("tunnel_id must have tunnel- prefix");
    assert_eq!(
        tid1_suffix.len(),
        20,
        "tunnel_id suffix must be 20 Crockford base32 chars: {tid1}"
    );
    assert!(
        tid1_suffix
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'z')),
        "tunnel_id suffix must be lowercase alphanumeric: {tid1}"
    );
    assert_eq!(url1, format!("https://{host1}"));
    assert_eq!(port1, 8080);
    assert_eq!(auth1, "token");
    assert_eq!(gen1, 1);
    assert!(created1 > 0);
    assert!(
        token1.starts_with("rvst_"),
        "unexpected token prefix: {token1}"
    );

    let label1 = host1
        .strip_suffix(".apps.rvisor.local")
        .expect("hostname under apps domain");
    assert_eq!(label1.len(), 20, "label must be 20 chars: {label1}");
    assert!(
        label1
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'2'..=b'7')),
        "label must be lowercase base32: {label1}"
    );

    // Repeat PUT with second API key of the same tenant -> 200 OK with byte-identical object.
    let ver_after_create = c.api.ingress().directory_version();
    let r1_dup = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[
            ("Authorization", &c.auth_a2),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"token"}"#,
    );
    assert_eq!(r1_dup.status, 200, "{}", r1_dup.body);
    assert_eq!(r1_dup.header("cache-control"), Some("no-store"));
    assert_eq!(
        r1_dup.body, r1.body,
        "second caller must get identical object"
    );
    assert_eq!(
        c.api.ingress().directory_version(),
        ver_after_create,
        "idempotent PUT must not bump directory version"
    );

    // Admin key also gets the identical object on PUT and GET.
    let r1_admin = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[
            ("Authorization", &c.auth_admin),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"token"}"#,
    );
    assert_eq!(r1_admin.status, 200, "{}", r1_admin.body);
    assert_eq!(r1_admin.body, r1.body);

    // Two GETs on /tunnels/<port> return byte-identical objects and tokens.
    let g1 = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[("Authorization", &c.auth_a1)],
        "",
    );
    assert_eq!(g1.status, 200, "{}", g1.body);
    assert_eq!(g1.header("cache-control"), Some("no-store"));
    assert_eq!(g1.body, r1.body);

    let g2 = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[("Authorization", &c.auth_a2)],
        "",
    );
    assert_eq!(g2.status, 200, "{}", g2.body);
    assert_eq!(g2.body, r1.body);

    // HEAD on /tunnels and /tunnels/<port> returns 200 with empty body and no-store.
    let head_one = http_send(
        addr,
        "HEAD",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[("Authorization", &c.auth_a1)],
        "",
    );
    assert_eq!(head_one.status, 200);
    assert!(head_one.body.is_empty());
    assert_eq!(head_one.header("cache-control"), Some("no-store"));

    let head_list = http_send(
        addr,
        "HEAD",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[("Authorization", &c.auth_a1)],
        "",
    );
    assert_eq!(head_list.status, 200);
    assert!(head_list.body.is_empty());
    assert_eq!(head_list.header("cache-control"), Some("no-store"));

    // GET on port with no tunnel -> 404 not_found.
    let g_missing = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{id_str}/tunnels/1234"),
        &[
            ("Authorization", &c.auth_a1),
            ("Accept", "application/json"),
        ],
        "",
    );
    assert_eq!(g_missing.status, 404, "{}", g_missing.body);
    assert_eq!(
        extract_json_str(&g_missing.body, "error").as_deref(),
        Some("not_found")
    );

    // ServiceTokenStore & ServiceAuthSnapshot verify the derived token and hold exactly 1 hash.
    let service_id1 = format!("tunnel-{label1}");
    assert!(
        c.api
            .service_tokens()
            .verify(1, &service_id1, &token1)
            .is_some(),
        "bearer token must verify for tunnel service"
    );
    let snap = service_auth_snapshot(c.api.ingress(), c.api.service_tokens(), &service_id1)
        .expect("auth snapshot");
    assert_eq!(snap.tokens.len(), 1, "snapshot must hold exactly one hash");
    assert!(snap.verify(Some(&token1)));

    // Second tunnel (public) has distinct label, distinct tunnel_id, and `"token":null`.
    let r2 = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/9090"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"public"}"#,
    );
    assert_eq!(r2.status, 201, "create tunnel 2 failed: {}", r2.body);
    let host2 = extract_json_str(&r2.body, "hostname").expect("hostname 2");
    let tid2 = extract_json_str(&r2.body, "tunnel_id").expect("tunnel_id 2");
    assert_ne!(host1, host2);
    assert_ne!(tid1, tid2);
    assert_eq!(
        extract_json_str(&r2.body, "auth").as_deref(),
        Some("public")
    );
    assert!(
        r2.body.contains(r#""token":null"#),
        "public tunnel must have token: null: {}",
        r2.body
    );

    // Lookup is an ordinary replica_pool with scale_from_zero: false, no owner_job_id,
    // and one sandbox member {"job_id":..., "port":8080} with no "endpoint".
    let lookup = http_send(
        int_addr,
        "GET",
        &format!("/internal/v1/ingress/lookup?host={host1}"),
        &[("Authorization", &c.auth_admin)],
        "",
    );
    assert_eq!(lookup.status, 200, "lookup failed: {}", lookup.body);
    assert!(
        lookup.body.contains(r#""routable":true"#),
        "{}",
        lookup.body
    );
    assert!(
        lookup.body.contains(r#""kind":"replica_pool""#),
        "{}",
        lookup.body
    );
    assert!(
        lookup.body.contains(r#""scale_from_zero":false"#),
        "{}",
        lookup.body
    );
    assert!(
        lookup
            .body
            .contains(&format!(r#""service_id":"{service_id1}""#)),
        "{}",
        lookup.body
    );
    assert!(!lookup.body.contains("owner_job_id"), "{}", lookup.body);
    assert!(lookup.body.contains(r#""port":8080"#), "{}", lookup.body);
    assert!(!lookup.body.contains(r#""endpoint""#), "{}", lookup.body);

    // Unknown field is 400.
    let unknown = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"token","unexpected":true}"#,
    );
    assert_eq!(unknown.status, 400, "{}", unknown.body);

    // Missing job is 404.
    let missing_path = format!("/v1/sandboxes/{}/tunnels/8080", JobId::new(0, 9999));
    let missing = http_send(
        addr,
        "PUT",
        &missing_path,
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"token"}"#,
    );
    assert_eq!(missing.status, 404, "{}", missing.body);

    // Terminally exited job is 409 not_running.
    exit_job(&c.log, job_id, 1, 1, ExitReason::Exited);
    let exited = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/7070"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"token"}"#,
    );
    assert_eq!(exited.status, 409, "{}", exited.body);
    assert_eq!(
        extract_json_str(&exited.body, "error").as_deref(),
        Some("not_running")
    );

    c.api.shutdown();
}

#[test]
fn tunnel_hundred_concurrent_puts_converge_on_one_tunnel() {
    let mut c = start_test_api();
    let addr = c.api.local_addr();

    let (id_str, job_id) = create_sandbox(addr, &c.auth_a1, 0x19);
    place_job(&c.log, job_id, 1, 1);

    const CALLS: usize = 100;
    const THREADS: usize = 10;
    let barrier = Arc::new(Barrier::new(THREADS));
    let mut handles = Vec::with_capacity(THREADS);
    for t in 0..THREADS {
        let bar = Arc::clone(&barrier);
        let id = id_str.clone();
        let auth = if t % 2 == 0 {
            c.auth_a1.clone()
        } else {
            c.auth_a2.clone()
        };
        handles.push(thread::spawn(move || {
            bar.wait();
            let mut results = Vec::with_capacity(CALLS / THREADS);
            for _ in 0..(CALLS / THREADS) {
                let r = http_send(
                    addr,
                    "PUT",
                    &format!("/v1/sandboxes/{id}/tunnels/8080"),
                    &[
                        ("Authorization", &auth),
                        ("Content-Type", "application/json"),
                    ],
                    r#"{"auth":"token"}"#,
                );
                results.push((r.status, r.body));
            }
            results
        }));
    }

    let mut created_count = 0usize;
    let mut ok_count = 0usize;
    let mut bodies = HashSet::new();
    let mut first_body = None;
    for h in handles {
        for (status, body) in h.join().expect("join thread") {
            match status {
                201 => created_count += 1,
                200 => ok_count += 1,
                other => panic!("unexpected status {other}: {body}"),
            }
            if first_body.is_none() {
                first_body = Some(body.clone());
            }
            bodies.insert(body);
        }
    }

    assert_eq!(created_count, 1, "exactly one caller must receive 201");
    assert_eq!(ok_count, CALLS - 1, "all other callers must receive 200");
    assert_eq!(
        bodies.len(),
        1,
        "all 100 callers must receive the exact same tunnel object"
    );

    let body = first_body.unwrap();
    let host = extract_json_str(&body, "hostname").unwrap();
    let token = extract_json_str(&body, "token").unwrap();
    let svc = format!(
        "tunnel-{}",
        host.strip_suffix(".apps.rvisor.local").unwrap()
    );
    let snap = service_auth_snapshot(c.api.ingress(), c.api.service_tokens(), &svc)
        .expect("auth snapshot");
    assert_eq!(snap.tokens.len(), 1);
    assert!(
        snap.verify(Some(&token)),
        "first caller's token must still verify after 100 concurrent PUTs"
    );

    c.api.shutdown();
}

#[test]
fn tunnel_conflict_both_directions_and_per_job_limit() {
    let mut c = start_test_api();
    let addr = c.api.local_addr();

    let (id_str, job_id) = create_sandbox(addr, &c.auth_a1, 0x22);
    place_job(&c.log, job_id, 1, 1);

    // Direction 1: token -> public conflict.
    let first = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/8001"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"token"}"#,
    );
    assert_eq!(first.status, 201, "{}", first.body);
    let _tid1 = extract_json_str(&first.body, "tunnel_id").unwrap();
    let host1 = extract_json_str(&first.body, "hostname").unwrap();
    let tok1 = extract_json_str(&first.body, "token").unwrap();
    let svc1 = format!(
        "tunnel-{}",
        host1.strip_suffix(".apps.rvisor.local").unwrap()
    );
    let ver1 = c.api.ingress().directory_version();

    let c1 = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/8001"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"public"}"#,
    );
    assert_eq!(c1.status, 409, "{}", c1.body);
    assert_eq!(
        extract_json_str(&c1.body, "error").as_deref(),
        Some("tunnel_conflict")
    );
    assert!(
        c1.body.contains("token") && c1.body.contains("8001"),
        "conflict message must mention current auth and port: {}",
        c1.body
    );
    assert_eq!(c.api.ingress().directory_version(), ver1);
    assert!(c.api.service_tokens().verify(1, &svc1, &tok1).is_some());
    let g1 = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{id_str}/tunnels/8001"),
        &[("Authorization", &c.auth_a1)],
        "",
    );
    assert_eq!(g1.body, first.body);

    // Direction 2: public -> token conflict.
    let pub_r = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/8002"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"public"}"#,
    );
    assert_eq!(pub_r.status, 201, "{}", pub_r.body);
    let _tid2 = extract_json_str(&pub_r.body, "tunnel_id").unwrap();
    let ver2 = c.api.ingress().directory_version();

    let c2 = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/8002"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"token"}"#,
    );
    assert_eq!(c2.status, 409, "{}", c2.body);
    assert_eq!(
        extract_json_str(&c2.body, "error").as_deref(),
        Some("tunnel_conflict")
    );
    assert!(
        c2.body.contains("public") && c2.body.contains("8002"),
        "conflict must include current tunnel_id and auth: {}",
        c2.body
    );
    assert_eq!(c.api.ingress().directory_version(), ver2);
    let g2 = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{id_str}/tunnels/8002"),
        &[("Authorization", &c.auth_a1)],
        "",
    );
    assert_eq!(g2.body, pub_r.body);

    // Fill up to MAX_TUNNELS_PER_JOB (16), then 17th is 409 too_many_tunnels.
    for port in 8003..=(8000 + MAX_TUNNELS_PER_JOB as u16) {
        let r = http_send(
            addr,
            "PUT",
            &format!("/v1/sandboxes/{id_str}/tunnels/{port}"),
            &[
                ("Authorization", &c.auth_a1),
                ("Content-Type", "application/json"),
            ],
            r#"{"auth":"public"}"#,
        );
        assert_eq!(r.status, 201, "port {port} failed: {}", r.body);
    }

    let overflow = http_send(
        addr,
        "PUT",
        &format!(
            "/v1/sandboxes/{id_str}/tunnels/{}",
            8001 + MAX_TUNNELS_PER_JOB as u16
        ),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"public"}"#,
    );
    assert_eq!(overflow.status, 409, "{}", overflow.body);
    assert_eq!(
        extract_json_str(&overflow.body, "error").as_deref(),
        Some("too_many_tunnels")
    );

    c.api.shutdown();
}

#[test]
fn tunnel_list_delete_with_id_stale_id_and_recreate() {
    let mut c = start_test_api();
    let addr = c.api.local_addr();
    let int_addr = c.api.internal_addr();

    let (id_str, job_id) = create_sandbox(addr, &c.auth_a1, 0x33);
    place_job(&c.log, job_id, 1, 1);

    let r_hi = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/9000"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"public"}"#,
    );
    assert_eq!(r_hi.status, 201);

    let r_mid = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"token"}"#,
    );
    assert_eq!(r_mid.status, 201);
    let old_tid = extract_json_str(&r_mid.body, "tunnel_id").unwrap();
    let old_host = extract_json_str(&r_mid.body, "hostname").unwrap();
    let old_tok = extract_json_str(&r_mid.body, "token").unwrap();
    let old_svc = format!(
        "tunnel-{}",
        old_host.strip_suffix(".apps.rvisor.local").unwrap()
    );

    let r_lo = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/3000"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"token"}"#,
    );
    assert_eq!(r_lo.status, 201);

    // List ordered by port, includes derived token, carries Cache-Control: no-store.
    let list = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[("Authorization", &c.auth_a1)],
        "",
    );
    assert_eq!(list.status, 200, "{}", list.body);
    assert_eq!(list.header("cache-control"), Some("no-store"));
    assert!(
        list.body.contains(&format!(r#""token":"{old_tok}""#)),
        "list must include derived token: {}",
        list.body
    );
    let p3000 = list.body.find(r#""port":3000"#).expect("port 3000");
    let p8080 = list.body.find(r#""port":8080"#).expect("port 8080");
    let p9000 = list.body.find(r#""port":9000"#).expect("port 9000");
    assert!(p3000 < p8080 && p8080 < p9000, "{}", list.body);

    // Delete 8080 with its live tunnel_id -> 200 {"deleted":true,"id":"<old_tid>"}, revokes token.
    let del1 = http_send(
        addr,
        "DELETE",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080?tunnel_id={old_tid}"),
        &[("Authorization", &c.auth_a1)],
        "",
    );
    assert_eq!(del1.status, 200, "{}", del1.body);
    assert_eq!(
        del1.body.trim(),
        format!(r#"{{"deleted":true,"id":"{old_tid}"}}"#)
    );
    assert!(
        c.api
            .service_tokens()
            .verify(1, &old_svc, &old_tok)
            .is_none(),
        "delete must revoke tunnel token"
    );

    // Repeat delete with same id -> 404 not_found.
    let del2 = http_send(
        addr,
        "DELETE",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080?tunnel_id={old_tid}"),
        &[("Authorization", &c.auth_a1)],
        "",
    );
    assert_eq!(del2.status, 404, "{}", del2.body);
    assert_eq!(
        extract_json_str(&del2.body, "error").as_deref(),
        Some("not_found")
    );

    // Old hostname lookup fails, and Tenant B cannot hijack the released label early.
    let old_lookup = http_send(
        int_addr,
        "GET",
        &format!("/internal/v1/ingress/lookup?host={old_host}"),
        &[("Authorization", &c.auth_admin)],
        "",
    );
    assert_eq!(old_lookup.status, 404, "{}", old_lookup.body);
    let hijack = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", &c.auth_b),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"{old_host}","target":{{"kind":"replica_pool","service_id":"hijack-svc","network_id":2,"replicas":[]}}}}"#
        ),
    );
    assert_eq!(hijack.status, 409, "{}", hijack.body);

    // Recreate on port 8080 -> 201 with new tunnel_id and new hostname.
    let recreated = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"token"}"#,
    );
    assert_eq!(recreated.status, 201, "{}", recreated.body);
    let new_tid = extract_json_str(&recreated.body, "tunnel_id").unwrap();
    let new_host = extract_json_str(&recreated.body, "hostname").unwrap();
    let new_tok = extract_json_str(&recreated.body, "token").unwrap();
    let new_svc = format!(
        "tunnel-{}",
        new_host.strip_suffix(".apps.rvisor.local").unwrap()
    );
    assert_ne!(new_tid, old_tid);
    assert_ne!(new_host, old_host);
    assert_ne!(new_tok, old_tok);

    // Delete with the STALE tunnel_id -> 404 not_found; new tunnel & token untouched!
    let ver_before_stale = c.api.ingress().directory_version();
    let del_stale = http_send(
        addr,
        "DELETE",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080?tunnel_id={old_tid}"),
        &[("Authorization", &c.auth_a1)],
        "",
    );
    assert_eq!(del_stale.status, 404, "{}", del_stale.body);
    assert_eq!(
        extract_json_str(&del_stale.body, "error").as_deref(),
        Some("not_found")
    );
    assert_eq!(c.api.ingress().directory_version(), ver_before_stale);
    assert!(
        c.api
            .service_tokens()
            .verify(1, &new_svc, &new_tok)
            .is_some(),
        "stale delete must not touch new tunnel token"
    );
    let g_live = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[("Authorization", &c.auth_a1)],
        "",
    );
    assert_eq!(g_live.status, 200);
    assert_eq!(g_live.body, recreated.body);

    // Delete WITHOUT tunnel_id removes whatever is on the port; second call returns 404.
    let del_any = http_send(
        addr,
        "DELETE",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[("Authorization", &c.auth_a1)],
        "",
    );
    assert_eq!(del_any.status, 200, "{}", del_any.body);
    assert_eq!(
        del_any.body.trim(),
        format!(r#"{{"deleted":true,"id":"{new_tid}"}}"#)
    );
    assert!(
        c.api
            .service_tokens()
            .verify(1, &new_svc, &new_tok)
            .is_none()
    );

    let del_any_again = http_send(
        addr,
        "DELETE",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[("Authorization", &c.auth_a1)],
        "",
    );
    assert_eq!(del_any_again.status, 404, "{}", del_any_again.body);
    assert_eq!(
        extract_json_str(&del_any_again.body, "error").as_deref(),
        Some("not_found")
    );

    c.api.shutdown();
}

#[test]
fn tunnel_rotate_idempotency_errors_and_verification() {
    let mut c = start_test_api();
    let addr = c.api.local_addr();

    let (id_str, job_id) = create_sandbox(addr, &c.auth_a1, 0x3a);
    place_job(&c.log, job_id, 1, 1);

    let created = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"token"}"#,
    );
    assert_eq!(created.status, 201, "{}", created.body);
    let tid = extract_json_str(&created.body, "tunnel_id").unwrap();
    let host = extract_json_str(&created.body, "hostname").unwrap();
    let tok1 = extract_json_str(&created.body, "token").unwrap();
    let created_ts = extract_json_u64(&created.body, "created_at_unix_ms").unwrap();
    let svc = format!(
        "tunnel-{}",
        host.strip_suffix(".apps.rvisor.local").unwrap()
    );

    // Rotate from generation 1 -> 2.
    let rot1 = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080/rotate"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        &format!(r#"{{"tunnel_id":"{tid}","from_generation":1}}"#),
    );
    assert_eq!(rot1.status, 200, "{}", rot1.body);
    assert_eq!(rot1.header("cache-control"), Some("no-store"));
    let tok2 = extract_json_str(&rot1.body, "token").unwrap();
    assert_eq!(extract_json_u64(&rot1.body, "generation"), Some(2));
    assert_eq!(
        extract_json_str(&rot1.body, "tunnel_id").as_deref(),
        Some(tid.as_str())
    );
    assert_eq!(
        extract_json_str(&rot1.body, "hostname").as_deref(),
        Some(host.as_str())
    );
    assert_eq!(
        extract_json_u64(&rot1.body, "created_at_unix_ms"),
        Some(created_ts)
    );
    assert_ne!(tok2, tok1);

    // Old token no longer verifies; new token verifies; snapshot has strictly 1 hash.
    assert!(c.api.service_tokens().verify(1, &svc, &tok1).is_none());
    assert!(c.api.service_tokens().verify(1, &svc, &tok2).is_some());
    let snap = service_auth_snapshot(c.api.ingress(), c.api.service_tokens(), &svc).unwrap();
    assert_eq!(snap.tokens.len(), 1);
    assert!(!snap.verify(Some(&tok1)));
    assert!(snap.verify(Some(&tok2)));

    // Retried rotate with same from_generation=1 returns generation 2 unchanged (no double rotate).
    let rot1_retry = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080/rotate"),
        &[
            ("Authorization", &c.auth_a2),
            ("Content-Type", "application/json"),
        ],
        &format!(r#"{{"tunnel_id":"{tid}","from_generation":1}}"#),
    );
    assert_eq!(rot1_retry.status, 200, "{}", rot1_retry.body);
    assert_eq!(rot1_retry.body, rot1.body);

    // GET now returns generation 2 and tok2.
    let g = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[("Authorization", &c.auth_a1)],
        "",
    );
    assert_eq!(g.status, 200);
    assert_eq!(g.body, rot1.body);

    // Rotate from 2 -> 3, then from_generation=1 is now a 409 tunnel_generation_conflict.
    let rot2 = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080/rotate"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        &format!(r#"{{"tunnel_id":"{tid}","from_generation":2}}"#),
    );
    assert_eq!(rot2.status, 200, "{}", rot2.body);
    assert_eq!(extract_json_u64(&rot2.body, "generation"), Some(3));
    let tok3 = extract_json_str(&rot2.body, "token").unwrap();
    assert!(c.api.service_tokens().verify(1, &svc, &tok2).is_none());
    assert!(c.api.service_tokens().verify(1, &svc, &tok3).is_some());

    for bad_gen in [1u64, 5u64] {
        let bad = http_send(
            addr,
            "POST",
            &format!("/v1/sandboxes/{id_str}/tunnels/8080/rotate"),
            &[
                ("Authorization", &c.auth_a1),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"tunnel_id":"{tid}","from_generation":{bad_gen}}}"#),
        );
        assert_eq!(bad.status, 409, "gen={bad_gen}: {}", bad.body);
        assert_eq!(
            extract_json_str(&bad.body, "error").as_deref(),
            Some("tunnel_generation_conflict")
        );
        assert!(
            bad.body.contains("generation is 3")
                && bad.body.contains(&format!("expected {bad_gen}")),
            "{}",
            bad.body
        );
    }

    // Stale tunnel_id -> 404 not_found.
    let stale = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080/rotate"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"tunnel_id":"tunnel-00000000000000000000","from_generation":3}"#,
    );
    assert_eq!(stale.status, 404, "{}", stale.body);
    assert_eq!(
        extract_json_str(&stale.body, "error").as_deref(),
        Some("not_found")
    );

    // Unconditional rotate with empty body advances generation 3 -> 4 without requiring tunnel_id/from_generation.
    let rot_uncond = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080/rotate"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        "",
    );
    assert_eq!(rot_uncond.status, 200, "{}", rot_uncond.body);
    assert_eq!(extract_json_u64(&rot_uncond.body, "generation"), Some(4));
    let tok4 = extract_json_str(&rot_uncond.body, "token").unwrap();
    assert!(c.api.service_tokens().verify(1, &svc, &tok3).is_none());
    assert!(c.api.service_tokens().verify(1, &svc, &tok4).is_some());

    // Public tunnel -> 409 tunnel_not_token_auth.
    let pub_r = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/9090"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"public"}"#,
    );
    assert_eq!(pub_r.status, 201);
    let pub_tid = extract_json_str(&pub_r.body, "tunnel_id").unwrap();
    let pub_rot = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels/9090/rotate"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        &format!(r#"{{"tunnel_id":"{pub_tid}","from_generation":1}}"#),
    );
    assert_eq!(pub_rot.status, 409, "{}", pub_rot.body);
    assert_eq!(
        extract_json_str(&pub_rot.body, "error").as_deref(),
        Some("tunnel_not_token_auth")
    );

    c.api.shutdown();
}

#[test]
fn tunnel_rotate_on_exited_sandbox_and_delete_with_empty_id_are_refused() {
    // A long interval keeps the watcher from removing the exited sandbox's tunnel first.
    let mut c = start_test_api_with_interval(Duration::from_secs(60));
    let addr = c.api.local_addr();
    let (id_str, job_id) = create_sandbox(addr, &c.auth_a1, 0x19);
    place_job(&c.log, job_id, 1, 1);
    let json = [
        ("Authorization", c.auth_a1.as_str()),
        ("Content-Type", "application/json"),
    ];
    let put = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &json,
        "{}",
    );
    assert_eq!(put.status, 201, "{}", put.body);
    let tid = extract_json_str(&put.body, "tunnel_id").unwrap();

    // An empty `tunnel_id` is refused, not read as "whatever is on the port".
    let del = http_send(
        addr,
        "DELETE",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080?tunnel_id="),
        &json,
        "",
    );
    assert_eq!(del.status, 400, "{}", del.body);
    assert_eq!(
        extract_json_str(&del.body, "error").as_deref(),
        Some("invalid_request")
    );
    let get = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[("Authorization", c.auth_a1.as_str())],
        "",
    );
    assert_eq!(get.status, 200, "{}", get.body);
    assert_eq!(get.body, put.body);

    // Gone for good: rotating the live tunnel is `not_running`, a stale id is `not_found`.
    exit_job(&c.log, job_id, 1, 1, ExitReason::Exited);
    for (tunnel_id, status, error) in [
        (tid.as_str(), 409, "not_running"),
        ("tunnel-00000000000000000000", 404, "not_found"),
    ] {
        let rot = http_send(
            addr,
            "POST",
            &format!("/v1/sandboxes/{id_str}/tunnels/8080/rotate"),
            &json,
            &format!(r#"{{"tunnel_id":"{tunnel_id}","from_generation":1}}"#),
        );
        assert_eq!(rot.status, status, "{}", rot.body);
        assert_eq!(extract_json_str(&rot.body, "error").as_deref(), Some(error));
    }

    c.api.shutdown();
}

#[test]
fn replica_member_shape_validation_and_roundtrip() {
    let mut c = start_test_api();
    let addr = c.api.local_addr();
    let int_addr = c.api.internal_addr();
    let (id1, _) = create_sandbox(addr, &c.auth_a1, 0x51);
    let (id2, _) = create_sandbox(addr, &c.auth_a1, 0x52);

    // Both `port` and `endpoint` -> 400.
    let both = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"both-shape.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-both","network_id":1,"replicas":[{{"job_id":"{id1}","port":8080,"endpoint":"10.0.0.1:8080"}}]}}}}"#
        ),
    );
    assert_eq!(both.status, 400, "{}", both.body);

    // Neither `port` nor `endpoint` -> 400.
    let neither = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"neither-shape.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-neither","network_id":1,"replicas":[{{"job_id":"{id1}"}}]}}}}"#
        ),
    );
    assert_eq!(neither.status, 400, "{}", neither.body);

    // `port: 0` -> 400.
    let zero_port = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"zero-port.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-zero","network_id":1,"replicas":[{{"job_id":"{id1}","port":0}}]}}}}"#
        ),
    );
    assert_eq!(zero_port.status, 400, "{}", zero_port.body);

    // Tenant specifying `endpoint` is refused with 403 (#2237); admin keeps `endpoint`
    // and round-trips it unchanged with no `port`.
    let tenant_ep_refused = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"ep-tenant.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-ep-tenant","network_id":1,"replicas":[{{"job_id":"{id1}","endpoint":"10.0.0.9:8080"}}]}}}}"#
        ),
    );
    assert_eq!(tenant_ep_refused.status, 403, "{}", tenant_ep_refused.body);
    assert!(
        tenant_ep_refused.body.contains("endpoint"),
        "{}",
        tenant_ep_refused.body
    );

    let ep_create = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", &c.auth_admin),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"tenant_id":1,"hostname":"ep-shape.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-ep","tenant_id":1,"network_id":1,"replicas":[{{"job_id":"{id1}","endpoint":"10.0.0.9:8080"}}]}}}}"#
        ),
    );
    assert_eq!(ep_create.status, 201, "{}", ep_create.body);
    let ep_lookup = http_send(
        int_addr,
        "GET",
        "/internal/v1/ingress/lookup?host=ep-shape.apps.rvisor.local",
        &[("Authorization", &c.auth_admin)],
        "",
    );
    assert_eq!(ep_lookup.status, 200);
    assert!(ep_lookup.body.contains(r#""endpoint":"10.0.0.9:8080""#));
    assert!(!ep_lookup.body.contains(r#""port""#));

    // Tenant attempting to inherit the admin-created `endpoint` pool via omitted `replicas`
    // must also be refused with 403 (#2237).
    let inherit_ep_refused = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"hostname":"ep-inherit.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"svc-ep","network_id":1}}"#,
    );
    assert_eq!(
        inherit_ep_refused.status, 403,
        "{}",
        inherit_ep_refused.body
    );
    assert!(
        inherit_ep_refused.body.contains("endpoint"),
        "{}",
        inherit_ep_refused.body
    );

    // `port` member round-trips with no `endpoint`.
    let port_create = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"port-shape.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-port","network_id":1,"replicas":[{{"job_id":"{id2}","port":3000}}]}}}}"#
        ),
    );
    assert_eq!(port_create.status, 201, "{}", port_create.body);
    let port_lookup = http_send(
        int_addr,
        "GET",
        "/internal/v1/ingress/lookup?host=port-shape.apps.rvisor.local",
        &[("Authorization", &c.auth_admin)],
        "",
    );
    assert_eq!(port_lookup.status, 200);
    assert!(port_lookup.body.contains(r#""port":3000"#));
    assert!(!port_lookup.body.contains(r#""endpoint""#));

    c.api.shutdown();
}

#[test]
fn tunnel_tenant_isolation_and_owned_route_refusals() {
    let mut c = start_test_api();
    let addr = c.api.local_addr();
    let int_addr = c.api.internal_addr();

    let (id_str, job_id) = create_sandbox(addr, &c.auth_a1, 0x44);
    place_job(&c.log, job_id, 1, 1);

    let created = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"token"}"#,
    );
    assert_eq!(created.status, 201, "{}", created.body);
    let tid = extract_json_str(&created.body, "tunnel_id").unwrap();
    let host = extract_json_str(&created.body, "hostname").unwrap();

    // Compare Tenant B's refusal on GET /v1/sandboxes/<id> with all five tunnel endpoints.
    let baseline = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{id_str}"),
        &[("Authorization", &c.auth_b), ("Accept", "application/json")],
        "",
    );
    assert_eq!(baseline.status, 404);
    let baseline_code = extract_json_str(&baseline.body, "error");

    for (method, path, body) in [
        (
            "PUT",
            format!("/v1/sandboxes/{id_str}/tunnels/8081"),
            r#"{"auth":"token"}"#.to_owned(),
        ),
        (
            "GET",
            format!("/v1/sandboxes/{id_str}/tunnels"),
            String::new(),
        ),
        (
            "GET",
            format!("/v1/sandboxes/{id_str}/tunnels/8080"),
            String::new(),
        ),
        (
            "DELETE",
            format!("/v1/sandboxes/{id_str}/tunnels/8080"),
            String::new(),
        ),
        (
            "POST",
            format!("/v1/sandboxes/{id_str}/tunnels/8080/rotate"),
            format!(r#"{{"tunnel_id":"{tid}","from_generation":1}}"#),
        ),
    ] {
        let resp = http_send(
            addr,
            method,
            &path,
            &[
                ("Authorization", &c.auth_b),
                ("Content-Type", "application/json"),
                ("Accept", "application/json"),
            ],
            &body,
        );
        assert_eq!(
            resp.status, baseline.status,
            "{method} {path}: {}",
            resp.body
        );
        assert_eq!(
            extract_json_str(&resp.body, "error"),
            baseline_code,
            "{method} {path}: {}",
            resp.body
        );
    }

    // Owned route is refused by POST and DELETE /v1/ingress/routes (both tenant owner and admin).
    for caller in [&c.auth_a1, &c.auth_admin] {
        let post_route = http_send(
            addr,
            "POST",
            "/v1/ingress/routes",
            &[
                ("Authorization", caller),
                ("Content-Type", "application/json"),
            ],
            &format!(
                r#"{{"hostname":"{host}","target":{{"kind":"replica_pool","service_id":"overwrite-svc","network_id":1,"replicas":[]}}}}"#
            ),
        );
        assert_eq!(post_route.status, 409, "{}", post_route.body);
        assert_eq!(
            extract_json_str(&post_route.body, "error").as_deref(),
            Some("route_owned_by_sandbox")
        );

        let del_route = http_send(
            addr,
            "DELETE",
            &format!("/v1/ingress/routes?host={host}"),
            &[("Authorization", caller)],
            "",
        );
        assert_eq!(del_route.status, 409, "{}", del_route.body);
        assert_eq!(
            extract_json_str(&del_route.body, "error").as_deref(),
            Some("route_owned_by_sandbox")
        );
    }

    // Tunnel route is still intact.
    let lookup = http_send(
        int_addr,
        "GET",
        &format!("/internal/v1/ingress/lookup?host={host}"),
        &[("Authorization", &c.auth_admin)],
        "",
    );
    assert_eq!(lookup.status, 200);
    assert!(lookup.body.contains(r#""routable":true"#));

    c.api.shutdown();
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    pred()
}

#[test]
fn watcher_terminal_exit_removes_routes_tokens_and_wakes_version_poll() {
    let mut c = start_test_api_with_interval(Duration::from_millis(20));
    let addr = c.api.local_addr();
    let int_addr = c.api.internal_addr();

    let (id_str, job_id) = create_sandbox(addr, &c.auth_a1, 0x61);
    place_job(&c.log, job_id, 1, 1);

    let r1 = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"token"}"#,
    );
    assert_eq!(r1.status, 201);
    let host1 = extract_json_str(&r1.body, "hostname").unwrap();
    let tok1 = extract_json_str(&r1.body, "token").unwrap();
    let svc1 = format!(
        "tunnel-{}",
        host1.strip_suffix(".apps.rvisor.local").unwrap()
    );

    let r2 = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/9090"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"public"}"#,
    );
    assert_eq!(r2.status, 201);
    let host2 = extract_json_str(&r2.body, "hostname").unwrap();

    let ver_before = c.api.ingress().directory_version();
    let poll_admin = c.auth_admin.clone();
    let poll_thread = thread::spawn(move || {
        let started = Instant::now();
        let resp = http_send(
            int_addr,
            "GET",
            &format!("/internal/v1/ingress/version?after={ver_before}&timeout_ms=5000"),
            &[("Authorization", &poll_admin)],
            "",
        );
        (resp, started.elapsed())
    });

    assert!(
        wait_until(Duration::from_secs(1), || c.api.parked_version_waiters()
            == 1),
        "version long-poll did not park"
    );

    // Terminal exit: watcher must delete both routes, revoke tokens, and wake the version poll.
    exit_job(&c.log, job_id, 1, 1, ExitReason::Exited);

    let (poll_resp, poll_elapsed) = poll_thread.join().expect("join version poll");
    assert_eq!(poll_resp.status, 200, "{}", poll_resp.body);
    let ver_after = extract_json_u64(&poll_resp.body, "directory_version").unwrap();
    assert!(ver_after > ver_before);
    assert!(poll_elapsed < Duration::from_secs(2));

    for host in [&host1, &host2] {
        let lookup = http_send(
            int_addr,
            "GET",
            &format!("/internal/v1/ingress/lookup?host={host}"),
            &[("Authorization", &c.auth_admin)],
            "",
        );
        assert_eq!(lookup.status, 404, "{}", lookup.body);
    }

    assert!(
        c.api.service_tokens().verify(1, &svc1, &tok1).is_none(),
        "tunnel token must be revoked atomically with route removal"
    );

    let list = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[("Authorization", &c.auth_a1)],
        "",
    );
    assert_eq!(list.status, 200);
    assert_eq!(list.body.trim(), r#"{"tunnels":[]}"#);

    c.api.shutdown();
}

#[test]
fn watcher_moved_empties_members_and_resume_restores_member() {
    let mut c = start_test_api_with_interval(Duration::from_millis(20));
    let addr = c.api.local_addr();
    let int_addr = c.api.internal_addr();

    // Start pending (no placement yet).
    let (id_str, job_id) = create_sandbox(addr, &c.auth_a1, 0x62);

    let created = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"token"}"#,
    );
    assert_eq!(created.status, 201, "{}", created.body);
    let tid = extract_json_str(&created.body, "tunnel_id").unwrap();
    let host = extract_json_str(&created.body, "hostname").unwrap();
    let tok = extract_json_str(&created.body, "token").unwrap();
    let svc = format!(
        "tunnel-{}",
        host.strip_suffix(".apps.rvisor.local").unwrap()
    );

    // Pending job has no members.
    let pending_lookup = http_send(
        int_addr,
        "GET",
        &format!("/internal/v1/ingress/lookup?host={host}"),
        &[("Authorization", &c.auth_admin)],
        "",
    );
    assert_eq!(pending_lookup.status, 200);
    assert!(pending_lookup.body.contains(r#""replicas":[]"#));

    // Live placement: watcher populates exactly one ready sandbox member {"job_id","port"}.
    place_job(&c.log, job_id, 1, 1);
    assert!(
        wait_until(Duration::from_secs(1), || {
            let l = http_send(
                int_addr,
                "GET",
                &format!("/internal/v1/ingress/lookup?host={host}"),
                &[("Authorization", &c.auth_admin)],
                "",
            );
            l.status == 200
                && l.body.contains(&format!(r#""job_id":"{id_str}""#))
                && l.body.contains(r#""port":8080"#)
                && l.body.contains(r#""state":"ready""#)
                && !l.body.contains(r#""endpoint""#)
        }),
        "watcher did not populate live placement member"
    );

    // Stopped (`ExitReason::Moved`): capture snapshot before exit, then stop.
    let manifest_bytes = [0xabu8; 32];
    let inc = c.log.query_job(job_id).incarnation;
    c.log
        .record_manifest_owner(job_id, manifest_bytes, inc)
        .expect("record manifest owner");
    exit_job(&c.log, job_id, 1, 1, ExitReason::Moved);
    assert!(
        wait_until(Duration::from_secs(1), || {
            let l = http_send(
                int_addr,
                "GET",
                &format!("/internal/v1/ingress/lookup?host={host}"),
                &[("Authorization", &c.auth_admin)],
                "",
            );
            l.status == 200 && l.body.contains(r#""replicas":[]"#)
        }),
        "watcher did not empty members on Moved exit"
    );
    assert!(c.api.service_tokens().verify(1, &svc, &tok).is_some());
    let g_stopped = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[("Authorization", &c.auth_a1)],
        "",
    );
    assert_eq!(g_stopped.status, 200);
    assert_eq!(
        extract_json_str(&g_stopped.body, "tunnel_id").as_deref(),
        Some(tid.as_str())
    );
    assert_eq!(
        extract_json_str(&g_stopped.body, "token").as_deref(),
        Some(tok.as_str())
    );

    // Resume and place again (live move to new epoch): member comes back with same tunnel_id and token.
    let resume_req_id = "63".repeat(16);
    let resume_resp = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/resume"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", &resume_req_id),
        ],
        "{}",
    );
    assert!(
        matches!(resume_resp.status, 200 | 201),
        "{}",
        resume_resp.body
    );
    place_job(&c.log, job_id, 2, 2);

    assert!(
        wait_until(Duration::from_secs(1), || {
            let l = http_send(
                int_addr,
                "GET",
                &format!("/internal/v1/ingress/lookup?host={host}"),
                &[("Authorization", &c.auth_admin)],
                "",
            );
            l.status == 200
                && l.body.contains(&format!(r#""job_id":"{id_str}""#))
                && l.body.contains(r#""port":8080"#)
                && l.body.contains(r#""state":"ready""#)
                && !l.body.contains(r#""endpoint""#)
        }),
        "watcher did not restore member after stop and resume"
    );
    assert!(c.api.service_tokens().verify(1, &svc, &tok).is_some());

    c.api.shutdown();
}

#[test]
fn watcher_failing_query_job_changes_nothing() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let log_server = LogServer::bind("127.0.0.1:0", shared_log.clone()).expect("log server");
    let log_addr = log_server.local_addr();

    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(
            1,
            "tenant-alpha",
            TenantQuotaMode::HomeShard,
        ))
        .unwrap();
    let key_a = tenants.issue_api_key(1, "alpha-key").unwrap().plaintext_key;
    let auth_a = format!("Bearer {key_a}");
    let auth_admin = "Bearer admin-root";

    let mut api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::RemoteLog(log_addr),
        )
        .with_api_key(Some("admin-root".into()))
        .with_tenants(tenants)
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap())
        .with_log_rpc_timeout(Duration::from_millis(100))
        .with_tunnel_watch_interval(Duration::from_millis(20)),
    )
    .expect("start remote-log api");
    let addr = api.local_addr();
    let int_addr = api.internal_addr();

    let (id_str, job_id) = create_sandbox(addr, &auth_a, 0x64);
    place_job(&shared_log, job_id, 1, 1);

    let created = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"token"}"#,
    );
    assert_eq!(created.status, 201);
    let host = extract_json_str(&created.body, "hostname").unwrap();
    let tok = extract_json_str(&created.body, "token").unwrap();
    let svc = format!(
        "tunnel-{}",
        host.strip_suffix(".apps.rvisor.local").unwrap()
    );
    let ver_before = api.ingress().directory_version();

    // Stop the remote log server so every watcher `query_job` fails, and wait for
    // at least three completed watcher rounds via the round counter (no fixed sleep).
    let rounds_before = api.tunnel_watch_rounds();
    drop(log_server);
    assert!(
        wait_until(Duration::from_secs(3), || {
            api.tunnel_watch_rounds() >= rounds_before + 3
        }),
        "watcher did not complete rounds while remote log was down"
    );

    assert_eq!(api.ingress().directory_version(), ver_before);
    let lookup = http_send(
        int_addr,
        "GET",
        &format!("/internal/v1/ingress/lookup?host={host}"),
        &[("Authorization", auth_admin)],
        "",
    );
    assert_eq!(lookup.status, 200);
    assert!(lookup.body.contains(r#""port":8080"#));
    assert!(api.service_tokens().verify(1, &svc, &tok).is_some());

    api.shutdown();
}

#[test]
fn watcher_noop_round_does_not_bump_version() {
    let mut c = start_test_api_with_interval(Duration::from_millis(15));
    let addr = c.api.local_addr();

    let (id_str, job_id) = create_sandbox(addr, &c.auth_a1, 0x65);
    place_job(&c.log, job_id, 1, 1);

    let created = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"public"}"#,
    );
    assert_eq!(created.status, 201);

    let ver_after_create = c.api.ingress().directory_version();
    let rounds_before = c.api.tunnel_watch_rounds();
    assert!(
        wait_until(Duration::from_secs(2), || {
            c.api.tunnel_watch_rounds() >= rounds_before + 3
        }),
        "watcher did not complete noop rounds"
    );
    assert_eq!(c.api.ingress().directory_version(), ver_after_create);

    c.api.shutdown();
}

#[test]
fn watcher_server_shutdown_is_prompt() {
    let mut c = start_test_api_with_interval(Duration::from_secs(60));
    let started = Instant::now();
    c.api.shutdown();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "server shutdown waited on watcher interval: {elapsed:?}"
    );
}

#[test]
fn tunnel_generic_token_routes_refuse_and_workspace_tokens_excluded() {
    let mut c = start_test_api();
    let addr = c.api.local_addr();
    let int_addr = c.api.internal_addr();

    let (id_str, job_id) = create_sandbox(addr, &c.auth_a1, 0x71);
    place_job(&c.log, job_id, 1, 1);

    let created = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"token"}"#,
    );
    assert_eq!(created.status, 201, "{}", created.body);
    let host = extract_json_str(&created.body, "hostname").unwrap();
    let tok = extract_json_str(&created.body, "token").unwrap();
    let tok_id = tok
        .strip_prefix("rvst_")
        .and_then(|s| s.split_once('.'))
        .map(|(id, _)| id.to_owned())
        .expect("tunnel token wire format");
    let svc = format!(
        "tunnel-{}",
        host.strip_suffix(".apps.rvisor.local").unwrap()
    );

    // Owner and admin cannot mint or revoke service tokens on a job-owned tunnel service.
    for caller in [&c.auth_a1, &c.auth_admin] {
        let mint = http_send(
            addr,
            "POST",
            &format!("/v1/services/{svc}/tokens"),
            &[
                ("Authorization", caller),
                ("Content-Type", "application/json"),
            ],
            r#"{"label":"hijack"}"#,
        );
        assert_eq!(mint.status, 409, "{}", mint.body);
        assert_eq!(
            extract_json_str(&mint.body, "error").as_deref(),
            Some("route_owned_by_sandbox")
        );

        let revoke = http_send(
            addr,
            "DELETE",
            &format!("/v1/services/{svc}/tokens/{tok_id}"),
            &[("Authorization", caller)],
            "",
        );
        assert_eq!(revoke.status, 409, "{}", revoke.body);
        assert_eq!(
            extract_json_str(&revoke.body, "error").as_deref(),
            Some("route_owned_by_sandbox")
        );
    }

    // Cross-tenant caller receives 404 (no existence leak).
    let cross_mint = http_send(
        addr,
        "POST",
        &format!("/v1/services/{svc}/tokens"),
        &[
            ("Authorization", &c.auth_b),
            ("Content-Type", "application/json"),
        ],
        r#"{"label":"peek"}"#,
    );
    assert_eq!(cross_mint.status, 404, "{}", cross_mint.body);
    let cross_revoke = http_send(
        addr,
        "DELETE",
        &format!("/v1/services/{svc}/tokens/{tok_id}"),
        &[("Authorization", &c.auth_b)],
        "",
    );
    assert_eq!(cross_revoke.status, 404, "{}", cross_revoke.body);

    // Admin cannot mint or revoke router tokens on a job-owned tunnel service.
    let rt_mint = http_send(
        int_addr,
        "POST",
        &format!("/internal/v1/services/{svc}/router-tokens"),
        &[
            ("Authorization", &c.auth_admin),
            ("Content-Type", "application/json"),
        ],
        r#"{"label":"rt"}"#,
    );
    assert_eq!(rt_mint.status, 409, "{}", rt_mint.body);
    assert_eq!(
        extract_json_str(&rt_mint.body, "error").as_deref(),
        Some("route_owned_by_sandbox")
    );

    let rt_revoke = http_send(
        int_addr,
        "DELETE",
        &format!("/internal/v1/services/{svc}/router-tokens/any-id"),
        &[("Authorization", &c.auth_admin)],
        "",
    );
    assert_eq!(rt_revoke.status, 409, "{}", rt_revoke.body);
    assert_eq!(
        extract_json_str(&rt_revoke.body, "error").as_deref(),
        Some("route_owned_by_sandbox")
    );

    // A tenant workspace token does not appear in the tunnel's service-auth snapshot and
    // is rejected when verifying against the tunnel service; the tunnel token still passes.
    let ws = http_send(
        addr,
        "POST",
        "/v1/service-tokens",
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
        ],
        r#"{"label":"ws"}"#,
    );
    assert_eq!(ws.status, 201, "{}", ws.body);
    let ws_tok = extract_json_str(&ws.body, "token").unwrap();

    let snap = service_auth_snapshot(c.api.ingress(), c.api.service_tokens(), &svc)
        .expect("tunnel service snapshot");
    assert_eq!(snap.tokens.len(), 1);
    assert_eq!(snap.tokens[0].token_id, tok_id);

    let verify_ws = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/service-auth/verify",
        &[
            ("Authorization", &c.auth_admin),
            ("Content-Type", "application/json"),
        ],
        &format!(r#"{{"service_id":"{svc}","token":"{ws_tok}"}}"#),
    );
    assert_eq!(verify_ws.status, 200, "{}", verify_ws.body);
    assert!(
        verify_ws.body.contains(r#""allowed":false"#),
        "{}",
        verify_ws.body
    );

    let verify_tunnel = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/service-auth/verify",
        &[
            ("Authorization", &c.auth_admin),
            ("Content-Type", "application/json"),
        ],
        &format!(r#"{{"service_id":"{svc}","token":"{tok}"}}"#),
    );
    assert_eq!(verify_tunnel.status, 200, "{}", verify_tunnel.body);
    assert!(
        verify_tunnel.body.contains(r#""allowed":true"#),
        "{}",
        verify_tunnel.body
    );

    c.api.shutdown();
}

#[test]
fn tunnel_server_wide_cap_refuses_and_frees_on_delete() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(
            1,
            "tenant-alpha",
            TenantQuotaMode::HomeShard,
        ))
        .unwrap();
    let key = tenants.issue_api_key(1, "alpha").unwrap().plaintext_key;
    let auth = format!("Bearer {key}");

    let mut api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        )
        .with_api_key(Some("admin-root".into()))
        .with_tenants(tenants)
        .with_ingress(
            IngressDirectory::new("apps.rvisor.local")
                .unwrap()
                .with_max_tunnels_total(3),
        )
        .with_tunnel_watch_interval(Duration::from_secs(60)),
    )
    .expect("start api");
    let addr = api.local_addr();

    let (id1, j1) = create_sandbox(addr, &auth, 0x72);
    let (id2, j2) = create_sandbox(addr, &auth, 0x73);
    place_job(&log, j1, 1, 1);
    place_job(&log, j2, 1, 1);

    for (sid, port) in [(&id1, 8001), (&id1, 8002), (&id2, 8001)] {
        let r = http_send(
            addr,
            "PUT",
            &format!("/v1/sandboxes/{sid}/tunnels/{port}"),
            &[
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
            ],
            r#"{"auth":"public"}"#,
        );
        assert_eq!(r.status, 201, "{}", r.body);
    }

    // Idempotent PUT on an existing port still succeeds at the cap.
    let existing = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id1}/tunnels/8001"),
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"public"}"#,
    );
    assert_eq!(existing.status, 200, "{}", existing.body);

    // 4th distinct tunnel hits the server-wide limit.
    let over = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id2}/tunnels/8002"),
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"public"}"#,
    );
    assert_eq!(over.status, 409, "{}", over.body);
    assert_eq!(
        extract_json_str(&over.body, "error").as_deref(),
        Some("too_many_tunnels")
    );
    assert!(
        over.body.contains("server-wide"),
        "expected server-wide limit message: {}",
        over.body
    );

    // Deleting one tunnel frees a slot.
    let del = http_send(
        addr,
        "DELETE",
        &format!("/v1/sandboxes/{id1}/tunnels/8002"),
        &[("Authorization", &auth)],
        "",
    );
    assert_eq!(del.status, 200, "{}", del.body);
    assert!(del.body.contains(r#""deleted":true"#));

    let after = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id2}/tunnels/8002"),
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"public"}"#,
    );
    assert_eq!(after.status, 201, "{}", after.body);

    api.shutdown();
}

#[test]
fn watcher_budget_round_robin_reaches_all_jobs() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(
            1,
            "tenant-alpha",
            TenantQuotaMode::HomeShard,
        ))
        .unwrap();
    let key = tenants.issue_api_key(1, "alpha").unwrap().plaintext_key;
    let auth = format!("Bearer {key}");
    let auth_admin = "Bearer admin-root";

    let mut api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        )
        .with_api_key(Some("admin-root".into()))
        .with_tenants(tenants)
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap())
        .with_tunnel_watch_interval(Duration::from_millis(10))
        .with_tunnel_watch_budget(1),
    )
    .expect("start api");
    let addr = api.local_addr();
    let int_addr = api.internal_addr();

    // 2 alive sandboxes + 4 sandboxes that will exit: with budget=1, round-robin must wrap
    // past the alive sandboxes and clean up all 4 exited sandboxes across multiple rounds.
    let mut alive_hosts = Vec::new();
    for i in 0u8..2 {
        let (sid, jid) = create_sandbox(addr, &auth, 0x80 + i);
        place_job(&log, jid, 1, 1);
        let r = http_send(
            addr,
            "PUT",
            &format!("/v1/sandboxes/{sid}/tunnels/8080"),
            &[
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
            ],
            r#"{"auth":"public"}"#,
        );
        assert_eq!(r.status, 201);
        alive_hosts.push(extract_json_str(&r.body, "hostname").unwrap());
    }

    let mut exiting = Vec::new();
    for i in 0u8..4 {
        let (sid, jid) = create_sandbox(addr, &auth, 0x90 + i);
        place_job(&log, jid, 1, 1);
        let r = http_send(
            addr,
            "PUT",
            &format!("/v1/sandboxes/{sid}/tunnels/8080"),
            &[
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
            ],
            r#"{"auth":"public"}"#,
        );
        assert_eq!(r.status, 201);
        let host = extract_json_str(&r.body, "hostname").unwrap();
        exiting.push((jid, host));
    }

    let rounds_before = api.tunnel_watch_rounds();
    for &(jid, _) in &exiting {
        exit_job(&log, jid, 1, 1, ExitReason::Exited);
    }

    assert!(
        wait_until(Duration::from_secs(3), || {
            exiting.iter().all(|(_, host)| {
                http_send(
                    int_addr,
                    "GET",
                    &format!("/internal/v1/ingress/lookup?host={host}"),
                    &[("Authorization", auth_admin)],
                    "",
                )
                .status
                    == 404
            })
        }),
        "round-robin watcher did not clean up all exited sandboxes"
    );
    let rounds_after = api.tunnel_watch_rounds();
    // With budget=1, at most 1 of the 4 exited jobs could be visited by an already-running
    // round, so the remaining 3 require at least 3 subsequent rounds before all 4 are gone.
    assert!(
        rounds_after >= rounds_before + 3,
        "expected budget=1 to spread 4 cleanups across rounds (before={rounds_before}, after={rounds_after})"
    );

    // Alive sandboxes remain routable.
    for host in &alive_hosts {
        let l = http_send(
            int_addr,
            "GET",
            &format!("/internal/v1/ingress/lookup?host={host}"),
            &[("Authorization", auth_admin)],
            "",
        );
        assert_eq!(l.status, 200, "{}", l.body);
    }

    api.shutdown();
}

#[test]
fn watcher_unreachable_shard_does_not_stall_healthy_shard() {
    let log0 = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let log1 = SharedShardLog::new(ShardLog::in_memory(1, LeaderTerm(1)));
    let srv0 = LogServer::bind("127.0.0.1:0", log0.clone()).expect("shard 0 server");
    let srv1 = LogServer::bind("127.0.0.1:0", log1.clone()).expect("shard 1 server");

    // Pick two tenant IDs whose home shards are 0 and 1 respectively.
    let tid_s0 = (1u64..1000).find(|&t| home_shard(t, 2) == 0).unwrap();
    let tid_s1 = (1u64..1000).find(|&t| home_shard(t, 2) == 1).unwrap();

    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(tid_s0, "s0", TenantQuotaMode::HomeShard))
        .unwrap();
    tenants
        .create_tenant(TenantRecord::new(tid_s1, "s1", TenantQuotaMode::HomeShard))
        .unwrap();
    let auth_s0 = format!(
        "Bearer {}",
        tenants.issue_api_key(tid_s0, "k0").unwrap().plaintext_key
    );
    let auth_s1 = format!(
        "Bearer {}",
        tenants.issue_api_key(tid_s1, "k1").unwrap().plaintext_key
    );
    let auth_admin = "Bearer admin-root";

    let multi = MultiShardConfig::new(vec![
        ShardEndpoint::single(0, srv0.local_addr()),
        ShardEndpoint::single(1, srv1.local_addr()),
    ]);
    let mut api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::MultiShard(multi),
        )
        .with_api_key(Some("admin-root".into()))
        .with_tenants(tenants)
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap())
        .with_log_rpc_timeout(Duration::from_millis(100))
        .with_tunnel_watch_interval(Duration::from_millis(30))
        // Budget of 2: if the 6 jobs on unreachable shard 0 consumed budget instead of
        // being skipped after shard 0's first error, shard 1 would wait >= 3 rounds.
        .with_tunnel_watch_budget(2),
    )
    .expect("start multi-shard api");
    let addr = api.local_addr();
    let int_addr = api.internal_addr();

    let mut s0_hosts = Vec::new();
    for i in 0u8..6 {
        let (sid, jid) = create_sandbox(addr, &auth_s0, 0xa0 + i);
        assert_eq!(jid.shard, 0);
        place_job(&log0, jid, 1, 1);
        let r = http_send(
            addr,
            "PUT",
            &format!("/v1/sandboxes/{sid}/tunnels/8080"),
            &[
                ("Authorization", &auth_s0),
                ("Content-Type", "application/json"),
            ],
            r#"{"auth":"public"}"#,
        );
        assert_eq!(r.status, 201);
        s0_hosts.push(extract_json_str(&r.body, "hostname").unwrap());
    }

    let (sid_s1, jid_s1) = create_sandbox(addr, &auth_s1, 0xb0);
    assert_eq!(jid_s1.shard, 1);
    place_job(&log1, jid_s1, 1, 1);
    let r1 = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{sid_s1}/tunnels/8080"),
        &[
            ("Authorization", &auth_s1),
            ("Content-Type", "application/json"),
        ],
        r#"{"auth":"public"}"#,
    );
    assert_eq!(r1.status, 201);
    let host_s1 = extract_json_str(&r1.body, "hostname").unwrap();

    // Bring down shard 0, wait for one completed round so shard 0 is already observed down,
    // then exit the sandbox on healthy shard 1 and verify it is cleaned up within one round.
    drop(srv0);
    let r_down = api.tunnel_watch_rounds();
    assert!(wait_until(Duration::from_secs(3), || {
        api.tunnel_watch_rounds() > r_down
    }));

    let r_before_exit = api.tunnel_watch_rounds();
    exit_job(&log1, jid_s1, 1, 1, ExitReason::Exited);
    let mut r_after_cleanup = 0;
    assert!(
        wait_until(Duration::from_secs(3), || {
            let gone = http_send(
                int_addr,
                "GET",
                &format!("/internal/v1/ingress/lookup?host={host_s1}"),
                &[("Authorization", auth_admin)],
                "",
            )
            .status
                == 404;
            if gone {
                r_after_cleanup = api.tunnel_watch_rounds();
            }
            gone
        }),
        "healthy shard 1 tunnel was not cleaned up while shard 0 was unreachable"
    );
    // At most one full round after `exit_job` (plus any round already mid-flight -> +2).
    assert!(
        r_after_cleanup <= r_before_exit + 2,
        "unreachable shard 0 delayed shard 1 cleanup: before={r_before_exit}, after={r_after_cleanup}"
    );

    // Every tunnel on unreachable shard 0 remains untouched.
    for host in &s0_hosts {
        let l = http_send(
            int_addr,
            "GET",
            &format!("/internal/v1/ingress/lookup?host={host}"),
            &[("Authorization", auth_admin)],
            "",
        );
        assert_eq!(l.status, 200, "{}", l.body);
    }

    api.shutdown();
    drop(srv1);
}

#[test]
fn tunnel_token_key_config_validation_and_redaction() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let short_cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(log.clone()),
    )
    .with_tunnel_token_key(Some(b"short-secret-key".to_vec()));

    let dbg = format!("{short_cfg:?}");
    assert!(dbg.contains("<redacted>"), "{dbg}");
    assert!(!dbg.contains("short-secret-key"), "{dbg}");

    let err = match ApiServer::start(short_cfg) {
        Ok(mut srv) => {
            srv.shutdown();
            panic!("short tunnel_token_key must fail");
        }
        Err(err) => err,
    };
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(!err.to_string().contains("short-secret-key"));

    let mut ok = ApiServer::start(
        ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
            .with_tunnel_token_key(Some(vec![0x5au8; 32]))
            .with_tunnel_watch_interval(Duration::from_secs(60)),
    )
    .expect("32-byte tunnel_token_key accepted");
    ok.shutdown();
}

#[test]
fn vivid_sandbox_cannot_create_tunnel() {
    let mut c = start_test_api();
    let addr = c.api.local_addr();

    let idem_key = "33".repeat(16);
    let create = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
            ("Idempotency-Key", &idem_key),
        ],
        r#"{"runtime":"vivid","vcpus":0.5,"ram_mib":256}"#,
    );
    assert_eq!(create.status, 201, "create vivid failed: {}", create.body);
    let id_str = extract_json_str(&create.body, "job_id").expect("job_id");

    let put = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[
            ("Authorization", &c.auth_a1),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        r#"{"auth":"token"}"#,
    );
    assert_eq!(put.status, 400, "{}", put.body);
    assert!(put.body.contains("invalid_request"), "{}", put.body);
    assert!(
        put.body.contains("does not support ports, tunnels"),
        "{}",
        put.body
    );

    c.api.shutdown();
}
