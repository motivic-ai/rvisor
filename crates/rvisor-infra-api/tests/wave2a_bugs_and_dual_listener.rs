#![forbid(unsafe_code)]

//! Focused regression tests for API Wave 2A bug fixes, security hygiene,
//! and `--internal-listen` dual-listener isolation.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use rvisor_infra_api::{ApiBackend, ApiConfig, ApiServer};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::{
    Attempt, BINARY_VERSION_TAG, ExitReason, ExitRecord, JobId, LeaderTerm, PlacementEpoch,
    PlacementRecord, RECORD_VERSION,
};

struct RawResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl RawResponse {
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
    headers: &[(&str, &str)],
    body: &str,
) -> RawResponse {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");

    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    stream.write_all(req.as_bytes()).expect("write request");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body_part) = text.split_once("\r\n\r\n").expect("http framing");
    let mut lines = head.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse::<u16>()
        .expect("numeric status");
    let parsed_headers = lines
        .filter_map(|line| {
            line.split_once(':')
                .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        })
        .collect();
    RawResponse {
        status,
        headers: parsed_headers,
        body: body_part.to_owned(),
    }
}

fn create_and_optionally_exit(
    addr: SocketAddr,
    log: &SharedShardLog,
    exit_reason: Option<ExitReason>,
) -> JobId {
    let create = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        "{}",
    );
    assert_eq!(create.status, 201, "create body={}", create.body);
    let marker = "\"job_id\":\"";
    let start = create.body.find(marker).expect("job_id") + marker.len();
    let end = start + create.body[start..].find('"').expect("closing quote");
    let job_id: JobId = create.body[start..end].parse().expect("parse job_id");

    if let Some(reason) = exit_reason {
        log.append_placement(
            LeaderTerm(1),
            PlacementRecord::assigned(job_id, 1, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
        )
        .expect("append placement");
        log.append_exit(
            LeaderTerm(1),
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                reason,
                exit_code: 0,
                exited_at_unix_ms: 1_700_000_000_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .expect("append exit");
    }
    job_id
}

#[test]
fn malformed_tenant_id_query_returns_400_instead_of_silent_default() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let cfg = ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
        .with_api_key(Some("admin-secret".into()));
    let api = ApiServer::start(cfg).expect("start api");
    let addr = api.local_addr();
    let int_addr = api.internal_addr();

    let bad_alpha = http_send(
        addr,
        "GET",
        "/v1/aliases?tenant_id=abc",
        &[("Authorization", "Bearer admin-secret")],
        "",
    );
    assert_eq!(bad_alpha.status, 400, "body={}", bad_alpha.body);
    assert!(
        bad_alpha
            .header("content-type")
            .is_some_and(|ct| ct.contains("application/json"))
    );

    let bad_zero = http_send(
        addr,
        "GET",
        "/v1/aliases?tenant_id=0",
        &[("Authorization", "Bearer admin-secret")],
        "",
    );
    assert_eq!(bad_zero.status, 400, "body={}", bad_zero.body);

    let bad_route_zero = http_send(
        addr,
        "DELETE",
        "/v1/ingress/routes?host=example.com&tenant_id=0",
        &[("Authorization", "Bearer admin-secret")],
        "",
    );
    assert_eq!(bad_route_zero.status, 400, "body={}", bad_route_zero.body);

    // Platform wildcard certs live on the internal listener (`/internal/v1/ingress/wildcard-certs`)
    // with server-assigned opaque `cert-*` IDs and redact private_key.
    let store_wild = http_send(
        int_addr,
        "POST",
        "/internal/v1/ingress/wildcard-certs",
        &[
            ("Authorization", "Bearer admin-secret"),
            ("Content-Type", "application/json"),
        ],
        r#"{"cert_chain_pem":"-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----","private_key":"secret-key-material"}"#,
    );
    assert_eq!(store_wild.status, 201, "body={}", store_wild.body);
    assert!(
        !store_wild.body.contains("private_key"),
        "cert metadata must omit private_key: {}",
        store_wild.body
    );
    let cert_marker = "\"cert_id\":\"";
    let cert_start = store_wild.body.find(cert_marker).expect("cert_id") + cert_marker.len();
    let cert_end = cert_start + store_wild.body[cert_start..].find('"').expect("quote");
    let cert_id = &store_wild.body[cert_start..cert_end];
    assert!(cert_id.starts_with("cert-"), "cert_id={cert_id}");

    let list_wild = http_send(
        int_addr,
        "GET",
        "/internal/v1/ingress/wildcard-certs",
        &[("Authorization", "Bearer admin-secret")],
        "",
    );
    assert_eq!(list_wild.status, 200, "body={}", list_wild.body);
    assert!(
        list_wild
            .body
            .contains(&format!("\"cert_id\":\"{cert_id}\""))
    );

    let bad_cert_alpha = http_send(
        addr,
        "GET",
        "/v1/ingress/certs?tenant_id=abc",
        &[("Authorization", "Bearer admin-secret")],
        "",
    );
    assert_eq!(bad_cert_alpha.status, 400, "body={}", bad_cert_alpha.body);

    let bad_cert_get_alpha = http_send(
        addr,
        "GET",
        &format!("/v1/ingress/certs/{cert_id}?tenant_id=abc"),
        &[("Authorization", "Bearer admin-secret")],
        "",
    );
    assert_eq!(
        bad_cert_get_alpha.status, 400,
        "body={}",
        bad_cert_get_alpha.body
    );
}

#[test]
fn list_sandboxes_supports_state_stopped_and_omits_fabricated_exit_fields() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(log.clone()),
    );
    let api = ApiServer::start(cfg).expect("start api");
    let addr = api.local_addr();

    let pending_id = create_and_optionally_exit(addr, &log, None);
    let stopped_id = create_and_optionally_exit(addr, &log, Some(ExitReason::Moved));
    let exited_id = create_and_optionally_exit(addr, &log, Some(ExitReason::Exited));

    // Full list should NOT fabricate exited_at_unix_ms:0 or exit_count:1.
    let all = http_send(
        addr,
        "GET",
        "/v1/sandboxes",
        &[("Accept", "application/json")],
        "",
    );
    assert_eq!(all.status, 200, "body={}", all.body);
    assert!(!all.body.contains("exited_at_unix_ms"));
    assert!(!all.body.contains("exit_count"));

    // ?state=stopped returns ONLY the stopped (Moved) sandbox.
    let stopped = http_send(
        addr,
        "GET",
        "/v1/sandboxes?state=stopped",
        &[("Accept", "application/json")],
        "",
    );
    assert_eq!(stopped.status, 200, "body={}", stopped.body);
    assert!(stopped.body.contains(&stopped_id.to_string()));
    assert!(!stopped.body.contains(&exited_id.to_string()));
    assert!(!stopped.body.contains(&pending_id.to_string()));

    // ?state=exited returns ONLY the exited sandbox (not stopped).
    let exited = http_send(
        addr,
        "GET",
        "/v1/sandboxes?state=exited",
        &[("Accept", "application/json")],
        "",
    );
    assert_eq!(exited.status, 200, "body={}", exited.body);
    assert!(exited.body.contains(&exited_id.to_string()));
    assert!(!exited.body.contains(&stopped_id.to_string()));

    // Invalid ?state= returns 400.
    let bad_state = http_send(
        addr,
        "GET",
        "/v1/sandboxes?state=unknown",
        &[("Accept", "application/json")],
        "",
    );
    assert_eq!(bad_state.status, 400, "body={}", bad_state.body);

    // Removed `/v1/frontend/sandboxes` surface returns 404 on the public listener;
    // `/v1/sandboxes` now includes `summary` and `watermark` directly.
    let fe_stopped = http_send(addr, "GET", "/v1/frontend/sandboxes?state=stopped", &[], "");
    assert_eq!(fe_stopped.status, 404, "body={}", fe_stopped.body);
    assert!(all.body.contains("\"summary\":"), "body={}", all.body);
    let paginated = http_send(
        addr,
        "GET",
        "/v1/sandboxes?limit=10",
        &[("Accept", "application/json")],
        "",
    );
    assert_eq!(paginated.status, 200, "body={}", paginated.body);
    assert!(
        paginated.body.contains("\"watermark\":"),
        "body={}",
        paginated.body
    );
}

#[test]
fn delete_sandbox_terminates_and_405_responses_include_allow_header() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(log.clone()),
    );
    let api = ApiServer::start(cfg).expect("start api");
    let addr = api.local_addr();
    let int_addr = api.internal_addr();

    let exited_id = create_and_optionally_exit(addr, &log, Some(ExitReason::Exited));

    // DELETE /v1/sandboxes/<id> works alongside POST /v1/sandboxes/<id>/terminate
    // and returns canonical `{"deleted":true,"id":"<id>"}`.
    let del = http_send(
        addr,
        "DELETE",
        &format!("/v1/sandboxes/{exited_id}"),
        &[("Accept", "application/json")],
        "",
    );
    assert_eq!(del.status, 200, "body={}", del.body);
    assert!(del.body.contains("\"deleted\":true"), "body={}", del.body);
    assert!(
        del.body.contains(&format!("\"id\":\"{exited_id}\"")),
        "body={}",
        del.body
    );

    // 405 responses across routes include an Allow header.
    let mna_health = http_send(addr, "POST", "/healthz", &[], "");
    assert_eq!(mna_health.status, 405);
    assert_eq!(mna_health.header("allow"), Some("GET, HEAD"));

    let mna_sb = http_send(
        addr,
        "PUT",
        &format!("/v1/sandboxes/{exited_id}"),
        &[("Accept", "application/json")],
        "",
    );
    assert_eq!(mna_sb.status, 405);
    assert_eq!(mna_sb.header("allow"), Some("GET, HEAD, DELETE"));

    let mna_workers = http_send(int_addr, "POST", "/internal/v1/workers", &[], "");
    assert_eq!(mna_workers.status, 405);
    assert_eq!(mna_workers.header("allow"), Some("GET, HEAD"));
}

#[test]
fn invalid_boolean_query_param_returns_400() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let cfg = ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log));
    let api = ApiServer::start(cfg).expect("start api");
    let addr = api.local_addr();

    let bad_bool = http_send(
        addr,
        "POST",
        "/v1/sandboxes?stream_shell=notabool",
        &[("Content-Type", "application/json")],
        "{}",
    );
    assert_eq!(bad_bool.status, 400, "body={}", bad_bool.body);
    assert!(bad_bool.body.contains("stream_shell"));
}

#[test]
fn dual_listener_isolates_internal_routes_from_public_port() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let cfg = ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
        .with_api_key(Some("admin-secret".into()))
        .with_internal_listen("127.0.0.1:0".parse().unwrap());
    let api = ApiServer::start(cfg).expect("start api");

    let pub_addr = api.local_addr();
    let int_addr = api.internal_addr();
    assert_ne!(pub_addr, int_addr);

    // Public port unconditionally refuses internal, admin, and removed frontend routes with 404.
    for path in [
        "/v1/internal/functions",
        "/v1/frontend/sandboxes",
        "/v1/frontend/quotas",
        "/v1/workers",
        "/v1/tenants",
        "/v1/version",
        "/v1/ingress/lookup?host=test.apps.rvisor.local",
    ] {
        let pub_rejected = http_send(
            pub_addr,
            "GET",
            path,
            &[("Authorization", "Bearer admin-secret")],
            "",
        );
        assert_eq!(
            pub_rejected.status, 404,
            "path={path} body={}",
            pub_rejected.body
        );
    }

    // Public port still serves /v1/sandboxes normally.
    let pub_sb = http_send(
        pub_addr,
        "GET",
        "/v1/sandboxes",
        &[
            ("Authorization", "Bearer admin-secret"),
            ("Accept", "application/json"),
        ],
        "",
    );
    assert_eq!(pub_sb.status, 200, "body={}", pub_sb.body);

    // Internal port serves /internal/v1/version, /internal/v1/functions, /internal/v1/workers,
    // /internal/v1/triggers/cron, /internal/v1/workflows, /internal/v1/ingress/version.
    let int_ver = http_send(
        int_addr,
        "GET",
        "/internal/v1/version",
        &[("Accept", "application/json")],
        "",
    );
    assert_eq!(int_ver.status, 200, "body={}", int_ver.body);
    assert!(int_ver.body.contains(BINARY_VERSION_TAG));

    for path in [
        "/internal/v1/functions",
        "/internal/v1/workers",
        "/internal/v1/triggers/cron",
        "/internal/v1/workflows",
        "/internal/v1/ingress/version?after=0&timeout_ms=0",
    ] {
        let resp = http_send(
            int_addr,
            "GET",
            path,
            &[
                ("Authorization", "Bearer admin-secret"),
                ("Accept", "application/json"),
            ],
            "",
        );
        assert_eq!(resp.status, 200, "path={path} body={}", resp.body);
    }

    // Internal port refuses public /v1/sandboxes with 404.
    let int_pub = http_send(
        int_addr,
        "GET",
        "/v1/sandboxes",
        &[("Authorization", "Bearer admin-secret")],
        "",
    );
    assert_eq!(int_pub.status, 404, "body={}", int_pub.body);
}
