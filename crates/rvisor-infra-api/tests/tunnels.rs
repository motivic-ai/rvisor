#![forbid(unsafe_code)]

//! Black-box HTTP integration tests for sandbox-scoped job tunnels and `ReplicaAddress`
//! validation (`POST`/`GET /v1/sandboxes/<id>/tunnels`, `DELETE /v1/sandboxes/<id>/tunnels/<port>`).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, IngressDirectory, MAX_TUNNELS_PER_JOB, TenantQuotaMode,
    TenantRecord, TenantRegistry,
};
use rvisor_infra_log::{LogServer, ShardLog, SharedShardLog};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, JobId, LeaderTerm, PlacementEpoch, PlacementRecord,
    RECORD_VERSION,
};

struct RawHttpResp {
    status: u16,
    body: String,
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
        if k.eq_ignore_ascii_case("content-length") {
            content_length = v.trim().parse::<usize>().expect("parse Content-Length");
        }
    }

    let body_bytes = if method == "HEAD" || status == 204 {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).expect("read response body");
        buf
    } else {
        let mut buf = vec![0u8; content_length];
        reader.read_exact(&mut buf).expect("read response body");
        buf
    };
    let body = String::from_utf8(body_bytes).expect("utf-8 body");
    RawHttpResp { status, body }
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
    let (sh, seq) = s.split_once(':').expect("job_id shard:seq");
    JobId {
        shard: sh.parse().unwrap(),
        sequence: seq.parse().unwrap(),
    }
}

fn start_test_api() -> (SharedShardLog, ApiServer, String, String, String) {
    start_test_api_with_interval(Duration::from_secs(1))
}

fn start_test_api_with_interval(
    watch_interval: Duration,
) -> (SharedShardLog, ApiServer, String, String, String) {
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
    let key_a = tenants.issue_api_key(1, "alpha-key").unwrap().plaintext_key;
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
    (
        shared_log,
        api,
        format!("Bearer {key_a}"),
        format!("Bearer {key_b}"),
        "Bearer admin-root".to_owned(),
    )
}

fn create_sandbox(addr: SocketAddr, auth: &str, req_byte: u8) -> (String, JobId) {
    let req_id = format!("{req_byte:02x}").repeat(16);
    let spec = format!("{req_byte:02x}").repeat(32);
    let body = format!(r#"{{"request_id":"{req_id}","spec":"{spec}"}}"#);
    let resp = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", auth),
            ("Content-Type", "application/json"),
        ],
        &body,
    );
    assert_eq!(resp.status, 201, "create sandbox failed: {}", resp.body);
    let id_str = extract_json_str(&resp.body, "job_id").expect("job_id in create response");
    let job_id = parse_job_id_str(&id_str);
    (id_str, job_id)
}

fn place_job(log: &SharedShardLog, job_id: JobId, attempt: u32, epoch: u64) {
    log.append_placement(
        LeaderTerm(1),
        PlacementRecord::assigned(job_id, 7, Attempt(attempt), PlacementEpoch(epoch), 0, 0),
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
        },
    )
    .expect("append exit");
}

#[test]
fn tunnel_create_lookup_and_bearer_token() {
    let (log, mut api, auth_a, _auth_b, auth_admin) = start_test_api();
    let addr = api.local_addr();

    let (id_str, job_id) = create_sandbox(addr, &auth_a, 0x11);
    place_job(&log, job_id, 1, 1);

    // Create default (bearer_token) tunnel.
    let r1 = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"port":8080}"#,
    );
    assert_eq!(r1.status, 200, "create tunnel 1 failed: {}", r1.body);
    let host1 = extract_json_str(&r1.body, "hostname").expect("hostname");
    let url1 = extract_json_str(&r1.body, "url").expect("url");
    let port1 = extract_json_u64(&r1.body, "port").expect("port");
    let mode1 = extract_json_str(&r1.body, "auth_mode").expect("auth_mode");
    let token_id1 = extract_json_str(&r1.body, "token_id").expect("token_id");
    let token1 = extract_json_str(&r1.body, "token").expect("token");

    assert_eq!(url1, format!("https://{host1}"));
    assert_eq!(port1, 8080);
    assert_eq!(mode1, "bearer_token");
    assert!(!token_id1.is_empty());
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

    // ServiceTokenStore::verify accepts the returned token for `tunnel-<label>`.
    let service_id1 = format!("tunnel-{label1}");
    let verified = api
        .service_tokens()
        .verify(1, &service_id1, &token1)
        .expect("bearer token must verify for tunnel service");
    assert_eq!(verified.token_id, token_id1);

    // Second tunnel (public) has a different random label and no token/token_id.
    let r2 = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"port":9090,"auth_mode":"public"}"#,
    );
    assert_eq!(r2.status, 200, "create tunnel 2 failed: {}", r2.body);
    let host2 = extract_json_str(&r2.body, "hostname").expect("hostname 2");
    assert_ne!(host1, host2, "two tunnels must get distinct random labels");
    assert_eq!(
        extract_json_str(&r2.body, "auth_mode").as_deref(),
        Some("public")
    );
    assert!(
        !r2.body.contains(r#""token""#) && !r2.body.contains(r#""token_id""#),
        "public tunnel must not include token fields: {}",
        r2.body
    );

    // Lookup is an ordinary replica_pool with scale_from_zero: false, no owner_job_id,
    // and one sandbox member {"job_id":..., "port":8080} with no "endpoint".
    let lookup = http_send(
        addr,
        "GET",
        &format!("/v1/ingress/lookup?host={host1}"),
        &[("Authorization", &auth_admin)],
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
    assert!(
        !lookup.body.contains("owner_job_id"),
        "lookup JSON must not expose owner_job_id: {}",
        lookup.body
    );
    assert!(
        lookup.body.contains(r#""port":8080"#),
        "expected sandbox member port: {}",
        lookup.body
    );
    assert!(
        !lookup.body.contains(r#""endpoint""#),
        "sandbox member must not have endpoint: {}",
        lookup.body
    );

    // Unknown field is 400.
    let unknown = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"port":8080,"unexpected":true}"#,
    );
    assert_eq!(
        unknown.status, 400,
        "unknown field must be 400: {}",
        unknown.body
    );

    // Missing job is 404.
    let missing = http_send(
        addr,
        "POST",
        "/v1/sandboxes/0:9999/tunnels",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"port":8080}"#,
    );
    assert_eq!(
        missing.status, 404,
        "missing job must be 404: {}",
        missing.body
    );

    // Terminally exited job is 409 not_running.
    exit_job(&log, job_id, 1, 1, ExitReason::Exited);
    let exited = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"port":7070}"#,
    );
    assert_eq!(
        exited.status, 409,
        "exited job must be 409: {}",
        exited.body
    );
    assert_eq!(
        extract_json_str(&exited.body, "error").as_deref(),
        Some("not_running")
    );

    api.shutdown();
}

#[test]
fn tunnel_repeat_create_conflict_and_limit() {
    let (log, mut api, auth_a, _auth_b, _auth_admin) = start_test_api();
    let addr = api.local_addr();

    let (id_str, job_id) = create_sandbox(addr, &auth_a, 0x22);
    place_job(&log, job_id, 1, 1);

    let first = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"port":8001,"auth_mode":"bearer_token"}"#,
    );
    assert_eq!(first.status, 200, "{}", first.body);
    let host1 = extract_json_str(&first.body, "hostname").unwrap();
    let tok1 = extract_json_str(&first.body, "token").unwrap();
    let label1 = host1.strip_suffix(".apps.rvisor.local").unwrap();
    let svc1 = format!("tunnel-{label1}");

    // Repeat create: same hostname, new token, old token no longer verifies.
    let second = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"port":8001,"auth_mode":"bearer_token"}"#,
    );
    assert_eq!(second.status, 200, "{}", second.body);
    let host2 = extract_json_str(&second.body, "hostname").unwrap();
    let tok2 = extract_json_str(&second.body, "token").unwrap();
    assert_eq!(host1, host2, "repeat create must keep hostname");
    assert_ne!(tok1, tok2, "repeat create must rotate token");
    assert!(
        api.service_tokens().verify(1, &svc1, &tok1).is_none(),
        "earlier token must be revoked on repeat create"
    );
    assert!(
        api.service_tokens().verify(1, &svc1, &tok2).is_some(),
        "new token must verify"
    );

    // Repeat create with different auth_mode -> 409 tunnel_auth_mode_conflict, changes nothing.
    let conflict = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"port":8001,"auth_mode":"public"}"#,
    );
    assert_eq!(conflict.status, 409, "{}", conflict.body);
    assert_eq!(
        extract_json_str(&conflict.body, "error").as_deref(),
        Some("tunnel_auth_mode_conflict")
    );
    assert!(
        api.service_tokens().verify(1, &svc1, &tok2).is_some(),
        "conflict must not revoke live token"
    );

    // Fill up to MAX_TUNNELS_PER_JOB (16), then 17th is 409 too_many_tunnels.
    for port in 8002..=(8000 + MAX_TUNNELS_PER_JOB as u16) {
        let r = http_send(
            addr,
            "POST",
            &format!("/v1/sandboxes/{id_str}/tunnels"),
            &[
                ("Authorization", &auth_a),
                ("Content-Type", "application/json"),
            ],
            &format!(r#"{{"port":{port},"auth_mode":"public"}}"#),
        );
        assert_eq!(r.status, 200, "port {port} failed: {}", r.body);
    }

    let overflow = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"port":{},"auth_mode":"public"}}"#,
            8001 + MAX_TUNNELS_PER_JOB as u16
        ),
    );
    assert_eq!(
        overflow.status, 409,
        "17th tunnel must be 409: {}",
        overflow.body
    );
    assert_eq!(
        extract_json_str(&overflow.body, "error").as_deref(),
        Some("too_many_tunnels")
    );

    api.shutdown();
}

#[test]
fn tunnel_list_delete_idempotency_and_recreate() {
    let (log, mut api, auth_a, auth_b, auth_admin) = start_test_api();
    let addr = api.local_addr();

    let (id_str, job_id) = create_sandbox(addr, &auth_a, 0x33);
    place_job(&log, job_id, 1, 1);

    let r_hi = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"port":9000,"auth_mode":"public"}"#,
    );
    assert_eq!(r_hi.status, 200);

    let r_mid = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"port":8080,"auth_mode":"bearer_token"}"#,
    );
    assert_eq!(r_mid.status, 200);
    let old_host = extract_json_str(&r_mid.body, "hostname").unwrap();
    let old_tok_id = extract_json_str(&r_mid.body, "token_id").unwrap();
    let old_tok = extract_json_str(&r_mid.body, "token").unwrap();
    let old_label = old_host.strip_suffix(".apps.rvisor.local").unwrap();
    let old_svc = format!("tunnel-{old_label}");

    let r_lo = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"port":3000,"auth_mode":"bearer_token"}"#,
    );
    assert_eq!(r_lo.status, 200);

    // List ordered by port, never contains a token.
    let list = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[("Authorization", &auth_a)],
        "",
    );
    assert_eq!(list.status, 200, "{}", list.body);
    assert!(
        !list.body.contains(r#""token":"#),
        "list must never contain a token: {}",
        list.body
    );
    assert!(
        !list.body.contains(&old_tok),
        "list must never contain raw token secret: {}",
        list.body
    );
    assert!(
        list.body.contains(&format!(r#""token_id":"{old_tok_id}""#)),
        "list must include token_id for bearer_token tunnels: {}",
        list.body
    );
    let p3000 = list.body.find(r#""port":3000"#).expect("port 3000");
    let p8080 = list.body.find(r#""port":8080"#).expect("port 8080");
    let p9000 = list.body.find(r#""port":9000"#).expect("port 9000");
    assert!(
        p3000 < p8080 && p8080 < p9000,
        "tunnels must be ordered by port: {}",
        list.body
    );

    // Delete 8080 -> 204, removes route and revokes token.
    let del1 = http_send(
        addr,
        "DELETE",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[("Authorization", &auth_a)],
        "",
    );
    assert_eq!(del1.status, 204, "delete must return 204: {}", del1.body);
    assert!(del1.body.is_empty());
    assert!(
        api.service_tokens().verify(1, &old_svc, &old_tok).is_none(),
        "delete must revoke tunnel token"
    );

    // Repeat delete and delete of non-existent port -> 204 (idempotent).
    let del2 = http_send(
        addr,
        "DELETE",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[("Authorization", &auth_a)],
        "",
    );
    assert_eq!(del2.status, 204);
    let del_missing = http_send(
        addr,
        "DELETE",
        &format!("/v1/sandboxes/{id_str}/tunnels/1234"),
        &[("Authorization", &auth_a)],
        "",
    );
    assert_eq!(del_missing.status, 204);

    // Old hostname lookup fails, and another tenant cannot hijack the released label early.
    let old_lookup = http_send(
        addr,
        "GET",
        &format!("/v1/ingress/lookup?host={old_host}"),
        &[("Authorization", &auth_admin)],
        "",
    );
    assert_eq!(
        old_lookup.status, 404,
        "deleted tunnel hostname must not resolve: {}",
        old_lookup.body
    );
    let hijack = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", &auth_b),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"{old_host}","target":{{"kind":"replica_pool","service_id":"hijack-svc","network_id":2,"replicas":[]}}}}"#
        ),
    );
    assert_eq!(
        hijack.status, 409,
        "released tunnel label must remain held for its prior owner: {}",
        hijack.body
    );

    // Recreate on port 8080 -> yields a new hostname.
    let recreated = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"port":8080,"auth_mode":"bearer_token"}"#,
    );
    assert_eq!(recreated.status, 200, "{}", recreated.body);
    let new_host = extract_json_str(&recreated.body, "hostname").unwrap();
    assert_ne!(
        new_host, old_host,
        "recreated tunnel must get a new hostname"
    );

    let old_lookup_again = http_send(
        addr,
        "GET",
        &format!("/v1/ingress/lookup?host={old_host}"),
        &[("Authorization", &auth_admin)],
        "",
    );
    assert_eq!(old_lookup_again.status, 404);

    api.shutdown();
}

#[test]
fn replica_member_shape_validation_and_roundtrip() {
    let (_log, mut api, auth_a, _auth_b, auth_admin) = start_test_api();
    let addr = api.local_addr();
    let (id1, _) = create_sandbox(addr, &auth_a, 0x51);
    let (id2, _) = create_sandbox(addr, &auth_a, 0x52);

    // Both `port` and `endpoint` -> 400.
    let both = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"both-shape.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-both","network_id":1,"replicas":[{{"job_id":"{id1}","port":8080,"endpoint":"10.0.0.1:8080"}}]}}}}"#
        ),
    );
    assert_eq!(
        both.status, 400,
        "both port and endpoint must be 400: {}",
        both.body
    );

    // Neither `port` nor `endpoint` -> 400.
    let neither = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"neither-shape.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-neither","network_id":1,"replicas":[{{"job_id":"{id1}"}}]}}}}"#
        ),
    );
    assert_eq!(
        neither.status, 400,
        "neither port nor endpoint must be 400: {}",
        neither.body
    );

    // `port: 0` -> 400.
    let zero_port = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"zero-port.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-zero","network_id":1,"replicas":[{{"job_id":"{id1}","port":0}}]}}}}"#
        ),
    );
    assert_eq!(
        zero_port.status, 400,
        "port 0 must be 400: {}",
        zero_port.body
    );

    // `endpoint` member round-trips unchanged with no `port`.
    let ep_create = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"ep-shape.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-ep","network_id":1,"replicas":[{{"job_id":"{id1}","endpoint":"10.0.0.9:8080"}}]}}}}"#
        ),
    );
    assert_eq!(ep_create.status, 201, "{}", ep_create.body);
    let ep_lookup = http_send(
        addr,
        "GET",
        "/v1/ingress/lookup?host=ep-shape.apps.rvisor.local",
        &[("Authorization", &auth_admin)],
        "",
    );
    assert_eq!(ep_lookup.status, 200);
    assert!(
        ep_lookup.body.contains(r#""endpoint":"10.0.0.9:8080""#),
        "{}",
        ep_lookup.body
    );
    assert!(!ep_lookup.body.contains(r#""port""#), "{}", ep_lookup.body);

    // `port` member round-trips with no `endpoint`.
    let port_create = http_send(
        addr,
        "POST",
        "/v1/ingress/routes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"hostname":"port-shape.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-port","network_id":1,"replicas":[{{"job_id":"{id2}","port":3000}}]}}}}"#
        ),
    );
    assert_eq!(port_create.status, 201, "{}", port_create.body);
    let port_lookup = http_send(
        addr,
        "GET",
        "/v1/ingress/lookup?host=port-shape.apps.rvisor.local",
        &[("Authorization", &auth_admin)],
        "",
    );
    assert_eq!(port_lookup.status, 200);
    assert!(
        port_lookup.body.contains(r#""port":3000"#),
        "{}",
        port_lookup.body
    );
    assert!(
        !port_lookup.body.contains(r#""endpoint""#),
        "{}",
        port_lookup.body
    );

    api.shutdown();
}

#[test]
fn tunnel_tenant_isolation_and_owned_route_refusals() {
    let (log, mut api, auth_a, auth_b, auth_admin) = start_test_api();
    let addr = api.local_addr();

    let (id_str, job_id) = create_sandbox(addr, &auth_a, 0x44);
    place_job(&log, job_id, 1, 1);

    let created = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"port":8080,"auth_mode":"bearer_token"}"#,
    );
    assert_eq!(created.status, 200, "{}", created.body);
    let host = extract_json_str(&created.body, "hostname").unwrap();

    // Compare Tenant B's refusal on GET /v1/sandboxes/<id> with all three tunnel endpoints.
    let baseline = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{id_str}"),
        &[("Authorization", &auth_b), ("Accept", "application/json")],
        "",
    );
    assert_eq!(baseline.status, 404);
    let baseline_code = extract_json_str(&baseline.body, "error");

    let b_post = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[
            ("Authorization", &auth_b),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        r#"{"port":8081}"#,
    );
    assert_eq!(b_post.status, baseline.status);
    assert_eq!(extract_json_str(&b_post.body, "error"), baseline_code);

    let b_get = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[("Authorization", &auth_b), ("Accept", "application/json")],
        "",
    );
    assert_eq!(b_get.status, baseline.status);
    assert_eq!(extract_json_str(&b_get.body, "error"), baseline_code);

    let b_del = http_send(
        addr,
        "DELETE",
        &format!("/v1/sandboxes/{id_str}/tunnels/8080"),
        &[("Authorization", &auth_b), ("Accept", "application/json")],
        "",
    );
    assert_eq!(b_del.status, baseline.status);
    assert_eq!(extract_json_str(&b_del.body, "error"), baseline_code);

    // Owned route is refused by POST and DELETE /v1/ingress/routes (both tenant owner and admin).
    for caller in [&auth_a, &auth_admin] {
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
        assert_eq!(
            post_route.status, 409,
            "POST /v1/ingress/routes must refuse owned route: {}",
            post_route.body
        );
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
        assert_eq!(
            del_route.status, 409,
            "DELETE /v1/ingress/routes must refuse owned route: {}",
            del_route.body
        );
        assert_eq!(
            extract_json_str(&del_route.body, "error").as_deref(),
            Some("route_owned_by_sandbox")
        );
    }

    // Tunnel route is still intact.
    let lookup = http_send(
        addr,
        "GET",
        &format!("/v1/ingress/lookup?host={host}"),
        &[("Authorization", &auth_admin)],
        "",
    );
    assert_eq!(lookup.status, 200);
    assert!(lookup.body.contains(r#""routable":true"#));

    api.shutdown();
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
    let (log, mut api, auth_a, _auth_b, auth_admin) =
        start_test_api_with_interval(Duration::from_millis(20));
    let addr = api.local_addr();

    let (id_str, job_id) = create_sandbox(addr, &auth_a, 0x61);
    place_job(&log, job_id, 1, 1);

    let r1 = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"port":8080,"auth_mode":"bearer_token"}"#,
    );
    assert_eq!(r1.status, 200);
    let host1 = extract_json_str(&r1.body, "hostname").unwrap();
    let tok1 = extract_json_str(&r1.body, "token").unwrap();
    let svc1 = format!(
        "tunnel-{}",
        host1.strip_suffix(".apps.rvisor.local").unwrap()
    );

    let r2 = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"port":9090,"auth_mode":"public"}"#,
    );
    assert_eq!(r2.status, 200);
    let host2 = extract_json_str(&r2.body, "hostname").unwrap();

    let ver_before = api.ingress().directory_version();
    let poll_admin = auth_admin.clone();
    let poll_thread = thread::spawn(move || {
        let started = Instant::now();
        let resp = http_send(
            addr,
            "GET",
            &format!("/v1/internal/ingress/version?after={ver_before}&timeout_ms=5000"),
            &[("Authorization", &poll_admin)],
            "",
        );
        (resp, started.elapsed())
    });

    assert!(
        wait_until(Duration::from_secs(1), || api.parked_version_waiters() == 1),
        "version long-poll did not park"
    );

    // Terminal exit: watcher must delete both routes, revoke tokens, and wake the version poll.
    exit_job(&log, job_id, 1, 1, ExitReason::Exited);

    let (poll_resp, poll_elapsed) = poll_thread.join().expect("join version poll");
    assert_eq!(
        poll_resp.status, 200,
        "version poll failed: {}",
        poll_resp.body
    );
    let ver_after = extract_json_u64(&poll_resp.body, "directory_version").unwrap();
    assert!(
        ver_after > ver_before,
        "version must advance after terminal exit: before={ver_before}, after={ver_after}"
    );
    assert!(
        poll_elapsed < Duration::from_secs(2),
        "version poll waited too long: {poll_elapsed:?}"
    );

    let lookup1 = http_send(
        addr,
        "GET",
        &format!("/v1/ingress/lookup?host={host1}"),
        &[("Authorization", &auth_admin)],
        "",
    );
    assert_eq!(
        lookup1.status, 404,
        "host1 must be removed: {}",
        lookup1.body
    );
    let lookup2 = http_send(
        addr,
        "GET",
        &format!("/v1/ingress/lookup?host={host2}"),
        &[("Authorization", &auth_admin)],
        "",
    );
    assert_eq!(
        lookup2.status, 404,
        "host2 must be removed: {}",
        lookup2.body
    );

    assert!(
        wait_until(Duration::from_millis(500), || {
            api.service_tokens().verify(1, &svc1, &tok1).is_none()
        }),
        "tunnel token must be revoked on terminal exit"
    );

    let list = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[("Authorization", &auth_a)],
        "",
    );
    assert_eq!(list.status, 200);
    assert_eq!(list.body.trim(), r#"{"tunnels":[]}"#);

    api.shutdown();
}

#[test]
fn watcher_moved_empties_members_and_resume_restores_member() {
    let (log, mut api, auth_a, _auth_b, auth_admin) =
        start_test_api_with_interval(Duration::from_millis(20));
    let addr = api.local_addr();

    // Start pending (no placement yet).
    let (id_str, job_id) = create_sandbox(addr, &auth_a, 0x62);

    let created = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"port":8080,"auth_mode":"bearer_token"}"#,
    );
    assert_eq!(created.status, 200, "{}", created.body);
    let host = extract_json_str(&created.body, "hostname").unwrap();
    let tok = extract_json_str(&created.body, "token").unwrap();
    let svc = format!(
        "tunnel-{}",
        host.strip_suffix(".apps.rvisor.local").unwrap()
    );

    // Pending job has no members.
    let pending_lookup = http_send(
        addr,
        "GET",
        &format!("/v1/ingress/lookup?host={host}"),
        &[("Authorization", &auth_admin)],
        "",
    );
    assert_eq!(pending_lookup.status, 200);
    assert!(
        pending_lookup.body.contains(r#""replicas":[]"#),
        "pending job must have empty replicas: {}",
        pending_lookup.body
    );

    // Live placement: watcher populates exactly one ready sandbox member {"job_id","port"} with no "endpoint".
    place_job(&log, job_id, 1, 1);
    assert!(
        wait_until(Duration::from_secs(1), || {
            let l = http_send(
                addr,
                "GET",
                &format!("/v1/ingress/lookup?host={host}"),
                &[("Authorization", &auth_admin)],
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

    // Stopped (`ExitReason::Moved`): empties members, keeps hostname and tokens.
    exit_job(&log, job_id, 1, 1, ExitReason::Moved);
    assert!(
        wait_until(Duration::from_secs(1), || {
            let l = http_send(
                addr,
                "GET",
                &format!("/v1/ingress/lookup?host={host}"),
                &[("Authorization", &auth_admin)],
                "",
            );
            l.status == 200 && l.body.contains(r#""replicas":[]"#)
        }),
        "watcher did not empty members on Moved exit"
    );
    assert!(
        api.service_tokens().verify(1, &svc, &tok).is_some(),
        "Moved exit must keep tunnel tokens"
    );
    let list_stopped = http_send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[("Authorization", &auth_a)],
        "",
    );
    assert!(list_stopped.body.contains(&host));

    // Resume and place again: member comes back with the same hostname and token.
    let manifest_bytes = [0xabu8; 32];
    log.record_manifest_owner(job_id, manifest_bytes)
        .expect("record manifest owner");
    let resume_req_id = "63".repeat(16);
    let manifest_digest = "ab".repeat(32);
    let resume_resp = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"request_id":"{resume_req_id}","mode":"resume","job_id":"{id_str}","manifest_digest":"{manifest_digest}"}}"#
        ),
    );
    assert!(
        matches!(resume_resp.status, 200 | 201),
        "resume failed ({}): {}",
        resume_resp.status,
        resume_resp.body
    );
    place_job(&log, job_id, 2, 2);

    assert!(
        wait_until(Duration::from_secs(1), || {
            let l = http_send(
                addr,
                "GET",
                &format!("/v1/ingress/lookup?host={host}"),
                &[("Authorization", &auth_admin)],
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
    assert!(
        api.service_tokens().verify(1, &svc, &tok).is_some(),
        "token must remain valid after resume"
    );

    api.shutdown();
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

    let (id_str, job_id) = create_sandbox(addr, &auth_a, 0x64);
    place_job(&shared_log, job_id, 1, 1);

    let created = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"port":8080,"auth_mode":"bearer_token"}"#,
    );
    assert_eq!(created.status, 200);
    let host = extract_json_str(&created.body, "hostname").unwrap();
    let tok = extract_json_str(&created.body, "token").unwrap();
    let svc = format!(
        "tunnel-{}",
        host.strip_suffix(".apps.rvisor.local").unwrap()
    );
    let ver_before = api.ingress().directory_version();

    // Stop the remote log server so every watcher `query_job` fails.
    drop(log_server);
    thread::sleep(Duration::from_millis(120));

    assert_eq!(
        api.ingress().directory_version(),
        ver_before,
        "failing query_job must not bump directory version"
    );
    let lookup = http_send(
        addr,
        "GET",
        &format!("/v1/ingress/lookup?host={host}"),
        &[("Authorization", auth_admin)],
        "",
    );
    assert_eq!(lookup.status, 200);
    assert!(
        lookup.body.contains(r#""port":8080"#),
        "failing query_job must preserve member: {}",
        lookup.body
    );
    assert!(
        api.service_tokens().verify(1, &svc, &tok).is_some(),
        "failing query_job must preserve token"
    );

    api.shutdown();
}

#[test]
fn watcher_noop_round_does_not_bump_version() {
    let (log, mut api, auth_a, _auth_b, _auth_admin) =
        start_test_api_with_interval(Duration::from_millis(15));
    let addr = api.local_addr();

    let (id_str, job_id) = create_sandbox(addr, &auth_a, 0x65);
    place_job(&log, job_id, 1, 1);

    let created = http_send(
        addr,
        "POST",
        &format!("/v1/sandboxes/{id_str}/tunnels"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"port":8080,"auth_mode":"public"}"#,
    );
    assert_eq!(created.status, 200);

    let ver_after_create = api.ingress().directory_version();
    thread::sleep(Duration::from_millis(100));
    assert_eq!(
        api.ingress().directory_version(),
        ver_after_create,
        "no-op watcher rounds must not bump directory version"
    );

    api.shutdown();
}

#[test]
fn watcher_server_shutdown_is_prompt() {
    let (_log, mut api, _auth_a, _auth_b, _auth_admin) =
        start_test_api_with_interval(Duration::from_secs(60));
    let started = Instant::now();
    api.shutdown();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "server shutdown waited on watcher interval: {elapsed:?}"
    );
}
