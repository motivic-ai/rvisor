#![forbid(unsafe_code)]

//! Integration tests for `/v1/functions*` pool CRUD and `GET /internal/v1/functions`
//! admin discovery (Roadmap Step 4; Part of #216 / #210 / #538).

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, TenantQuotaMode, TenantRecord, TenantRegistry, TierQuota,
};
use rvisor_infra_log::rpc::{
    ControlMessage, RpcError, WorkerSummary, read_control_frame, write_control_frame,
};
use rvisor_infra_log::{LogServer, ReadyReport, ShardLog, SharedShardLog};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, FrameHeader, HostArch, JobId, JobKind, JobRuntime, JobTier,
    LeaderTerm, LeaseTerm, PlacementEpoch, PlacementRecord, PreemptionOutcome, RECORD_VERSION,
    TerminateRequest, TerminateResponse, TerminateStatus, WorkerMessage,
};

const ADMIN_KEY: &str = "functions-admin-secret";
const SIGNER_TOKEN: &str = "functions-signer-secret";
const SPEC_HEX_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SPEC_HEX_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn send_raw(
    addr: SocketAddr,
    method: &str,
    path: &str,
    auth: Option<&str>,
    body: Option<&str>,
) -> (u16, String, String) {
    let mut stream = TcpStream::connect(addr).expect("connect to API");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let auth_hdr = auth.map_or(String::new(), |a| format!("Authorization: Bearer {a}\r\n"));
    let body_str = body.unwrap_or("");
    let ct_hdr = if body.is_some() {
        "Content-Type: application/json\r\n"
    } else {
        ""
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth_hdr}{ct_hdr}\
         Accept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_str}",
        body_str.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).unwrap();
    let status = resp
        .split_whitespace()
        .nth(1)
        .expect("HTTP status code")
        .parse()
        .expect("numeric status");
    let (headers, resp_body) = resp.split_once("\r\n\r\n").unwrap_or(("", ""));
    (status, headers.to_owned(), resp_body.to_owned())
}

fn send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    auth: Option<&str>,
    body: Option<&str>,
) -> (u16, String) {
    let (status, _, body) = send_raw(addr, method, path, auth, body);
    (status, body)
}

fn header_value<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    headers.lines().skip(1).find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

fn internal_function_items(body: &str) -> Vec<&str> {
    body.trim()
        .strip_prefix(r#"{"functions":["#)
        .and_then(|s| s.strip_suffix("]}"))
        .expect("functions array wrapper")
        .split("},{")
        .collect()
}

fn start_api() -> (ApiServer, String, String) {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(1, "tenant-a", TenantQuotaMode::HomeShard))
        .unwrap();
    tenants
        .create_tenant(TenantRecord::new(2, "tenant-b", TenantQuotaMode::HomeShard))
        .unwrap();
    let key_a = tenants.issue_api_key(1, "k-a").unwrap().plaintext_key;
    let key_b = tenants.issue_api_key(2, "k-b").unwrap().plaintext_key;

    let cfg = ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
        .with_api_key(Some(ADMIN_KEY.into()))
        .with_ingress_signer_token(Some(SIGNER_TOKEN.into()))
        .with_tenants(tenants);
    (ApiServer::start(cfg).expect("start api"), key_a, key_b)
}

#[test]
fn full_crud_lifecycle_and_defaults() {
    let (api, key_a, _key_b) = start_api();
    let addr = api.local_addr();

    // POST /v1/functions with minimal required fields verifies defaults.
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_a),
        Some(r#"{"name":"infer","image":"registry.local/infer:v1"}"#),
    );
    assert_eq!(st, 201, "body={body}");
    assert!(body.contains(r#""id":"func-"#), "body={body}");
    assert!(body.contains(r#""name":"infer""#), "body={body}");
    assert!(body.contains(r#""tenant_id":1"#), "body={body}");
    assert!(!body.contains("queue_object_id"), "body={body}");
    assert!(!body.contains("shape_class"), "body={body}");
    assert!(!body.contains("spec_digest"), "body={body}");
    assert!(!body.contains("next_revision"), "body={body}");
    assert!(body.contains(r#""vcpus":1"#), "body={body}");
    assert!(body.contains(r#""ram_mib":512"#), "body={body}");
    assert!(body.contains(r#""tier":"spot""#), "body={body}");
    assert!(body.contains(r#""runtime":"warden""#), "body={body}");
    assert!(body.contains(r#""target_concurrency":1"#), "body={body}");
    assert!(body.contains(r#""max_concurrency":1"#), "body={body}");
    assert!(body.contains(r#""min_replicas":0"#), "body={body}");
    assert!(body.contains(r#""max_replicas":16"#), "body={body}");
    assert!(body.contains(r#""buffer_replicas":0"#), "body={body}");
    assert!(body.contains(r#""scaleup_window_ms":0"#), "body={body}");
    assert!(
        body.contains(r#""scaledown_window_ms":60000"#),
        "body={body}"
    );
    assert!(body.contains(r#""stale_after_ms":10000"#), "body={body}");
    assert!(body.contains(r#""created_at_unix_ms":"#), "body={body}");
    assert!(body.contains(r#""updated_at_unix_ms":"#), "body={body}");

    // Extract opaque func-* ID for verifying DELETE response.
    let func_id = body
        .split_once(r#""id":""#)
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(id, _)| id.to_owned())
        .expect("func-* id in create response");
    assert!(func_id.starts_with("func-"), "func_id={func_id}");

    // GET /v1/functions/infer
    let (st, body) = send(addr, "GET", "/v1/functions/infer", Some(&key_a), None);
    assert_eq!(st, 200, "body={body}");
    assert!(body.contains(r#""name":"infer""#), "body={body}");
    assert!(
        body.contains(&format!(r#""id":"{func_id}""#)),
        "body={body}"
    );

    // GET /v1/functions
    let (st, body) = send(addr, "GET", "/v1/functions", Some(&key_a), None);
    assert_eq!(st, 200, "body={body}");
    assert!(body.contains(r#""functions":[{"#), "body={body}");
    assert!(body.contains(r#""name":"infer""#), "body={body}");

    // PATCH /v1/functions/infer
    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/infer",
        Some(&key_a),
        Some(
            r#"{
                "image":"registry.local/infer:v2",
                "vcpus":2,
                "ram_mib":2048,
                "tier":"on-demand",
                "target_concurrency":4,
                "min_replicas":2,
                "max_replicas":32,
                "buffer_replicas":1,
                "scaleup_window_ms":5000,
                "scaledown_window_ms":120000,
                "stale_after_ms":15000,
                "queue_age_target_ms":250
            }"#,
        ),
    );
    assert_eq!(st, 200, "body={body}");
    assert!(
        body.contains(r#""image":"registry.local/infer:v2""#),
        "body={body}"
    );
    assert!(body.contains(r#""revision":2"#), "body={body}");
    assert!(!body.contains("queue_object_id"), "body={body}");
    assert!(!body.contains("shape_class"), "body={body}");
    assert!(!body.contains("next_revision"), "body={body}");
    assert!(body.contains(r#""vcpus":2"#), "body={body}");
    assert!(body.contains(r#""ram_mib":2048"#), "body={body}");
    assert!(body.contains(r#""tier":"on-demand""#), "body={body}");
    assert!(body.contains(r#""target_concurrency":4"#), "body={body}");
    assert!(body.contains(r#""max_concurrency":4"#), "body={body}");
    assert!(body.contains(r#""min_replicas":2"#), "body={body}");
    assert!(body.contains(r#""max_replicas":32"#), "body={body}");
    assert!(body.contains(r#""buffer_replicas":1"#), "body={body}");
    assert!(body.contains(r#""scaleup_window_ms":5000"#), "body={body}");
    assert!(
        body.contains(r#""scaledown_window_ms":120000"#),
        "body={body}"
    );
    assert!(body.contains(r#""stale_after_ms":15000"#), "body={body}");
    assert!(body.contains(r#""queue_age_target_ms":250"#), "body={body}");

    // PATCH clearing optional queue_age_target_ms via null
    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/infer",
        Some(&key_a),
        Some(r#"{"queue_age_target_ms":null}"#),
    );
    assert_eq!(st, 200, "body={body}");
    assert!(!body.contains("queue_age_target_ms"), "body={body}");

    // DELETE /v1/functions/infer returns {"deleted":true,"id":"func-*"}.
    let (st, body) = send(addr, "DELETE", "/v1/functions/infer", Some(&key_a), None);
    assert_eq!(st, 200, "body={body}");
    assert!(body.contains(r#""deleted":true"#), "body={body}");
    assert!(
        body.contains(&format!(r#""id":"{func_id}""#)),
        "body={body}"
    );

    // Subsequent GET / PATCH / DELETE return 404
    let (st, _) = send(addr, "GET", "/v1/functions/infer", Some(&key_a), None);
    assert_eq!(st, 404);
    let (st, _) = send(
        addr,
        "PATCH",
        "/v1/functions/infer",
        Some(&key_a),
        Some(r#"{"min_replicas":1}"#),
    );
    assert_eq!(st, 404);
    let (st, _) = send(addr, "DELETE", "/v1/functions/infer", Some(&key_a), None);
    assert_eq!(st, 404);
}

#[test]
fn strict_tenant_isolation_and_zero_oracle() {
    let (api, key_a, key_b) = start_api();
    let addr = api.local_addr();

    // Both tenant A and tenant B can create a pool named "infer".
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_a),
        Some(r#"{"name":"infer","image":"img-a"}"#),
    );
    assert_eq!(st, 201, "body={body}");
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_b),
        Some(r#"{"name":"infer","image":"img-b"}"#),
    );
    assert_eq!(st, 201, "body={body}");

    // Tenant A creates "only-a".
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_a),
        Some(r#"{"name":"only-a","image":"img-only-a"}"#),
    );
    assert_eq!(st, 201, "body={body}");

    // Tenant B gets 404 on GET/PATCH/DELETE of "only-a" (zero existence oracle).
    let (st, _) = send(addr, "GET", "/v1/functions/only-a", Some(&key_b), None);
    assert_eq!(st, 404);
    let (st, _) = send(
        addr,
        "PATCH",
        "/v1/functions/only-a",
        Some(&key_b),
        Some(r#"{"min_replicas":1}"#),
    );
    assert_eq!(st, 404);
    let (st, _) = send(addr, "DELETE", "/v1/functions/only-a", Some(&key_b), None);
    assert_eq!(st, 404);

    // Tenant B cannot impersonate tenant A on POST.
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_b),
        Some(r#"{"name":"spoof","tenant_id":1,"image":"img"}"#),
    );
    assert_eq!(st, 403, "body={body}");

    // GET /v1/functions returns only caller's own pools.
    let (st, body_a) = send(addr, "GET", "/v1/functions", Some(&key_a), None);
    assert_eq!(st, 200, "body={body_a}");
    assert!(body_a.contains(r#""image":"img-a""#), "body={body_a}");
    assert!(body_a.contains(r#""name":"only-a""#), "body={body_a}");
    assert!(!body_a.contains(r#""image":"img-b""#), "body={body_a}");

    let (st, body_b) = send(addr, "GET", "/v1/functions", Some(&key_b), None);
    assert_eq!(st, 200, "body={body_b}");
    assert!(body_b.contains(r#""image":"img-b""#), "body={body_b}");
    assert!(!body_b.contains(r#""name":"only-a""#), "body={body_b}");
    assert!(!body_b.contains(r#""image":"img-a""#), "body={body_b}");

    // Admin sees all pools sorted by (tenant_id, name), and can filter/inspect by ?tenant_id=.
    let (st, admin_all) = send(addr, "GET", "/v1/functions", Some(ADMIN_KEY), None);
    assert_eq!(st, 200, "body={admin_all}");
    let pos_a_infer = admin_all
        .find(r#""image":"img-a""#)
        .expect("tenant 1 infer");
    let pos_a_only = admin_all
        .find(r#""name":"only-a""#)
        .expect("tenant 1 only-a");
    let pos_b_infer = admin_all
        .find(r#""image":"img-b""#)
        .expect("tenant 2 infer");
    assert!(
        pos_a_infer < pos_a_only && pos_a_only < pos_b_infer,
        "expected sorted by (tenant_id, name): {admin_all}"
    );

    let (st, admin_t2) = send(
        addr,
        "GET",
        "/v1/functions?tenant_id=2",
        Some(ADMIN_KEY),
        None,
    );
    assert_eq!(st, 200, "body={admin_t2}");
    assert!(
        admin_t2.contains(r#""image":"img-b""#) && !admin_t2.contains(r#""image":"img-a""#),
        "body={admin_t2}"
    );

    let (st, admin_get) = send(
        addr,
        "GET",
        "/v1/functions/only-a?tenant_id=1",
        Some(ADMIN_KEY),
        None,
    );
    assert_eq!(st, 200, "body={admin_get}");
    assert!(admin_get.contains(r#""tenant_id":1"#));
}

#[test]
fn auth_checks_bare_runtime_and_internal_discovery() {
    let (api, key_a, key_b) = start_api();
    let addr = api.local_addr();
    let internal_addr = api.internal_addr();

    // Unauthenticated gets 401 on public & internal routes.
    let (st, _) = send(addr, "GET", "/v1/functions", None, None);
    assert_eq!(st, 401);
    let (st, _) = send(
        addr,
        "POST",
        "/v1/functions",
        None,
        Some(r#"{"name":"unauth","image":"img"}"#),
    );
    assert_eq!(st, 401);
    let (st, _) = send(internal_addr, "GET", "/internal/v1/functions", None, None);
    assert_eq!(st, 401);

    // Removed public /v1/internal/functions route returns 404 on the public listener.
    let (st, _) = send(addr, "GET", "/v1/internal/functions", Some(ADMIN_KEY), None);
    assert_eq!(st, 404);

    // Scoped ingress signer token gets 403 on both /v1/functions and /internal/v1/functions.
    let (st, _) = send(addr, "GET", "/v1/functions", Some(SIGNER_TOKEN), None);
    assert_eq!(st, 403);
    let (st, _) = send(
        internal_addr,
        "GET",
        "/internal/v1/functions",
        Some(SIGNER_TOKEN),
        None,
    );
    assert_eq!(st, 403);

    // Non-admin requesting runtime: "bare" gets 403.
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_a),
        Some(r#"{"name":"bare-fn","runtime":"bare","image":"img"}"#),
    );
    assert_eq!(st, 403, "body={body}");
    assert!(body.contains("forbidden_runtime"), "body={body}");

    // Admin requesting runtime: "bare" gets 201 (defaults to tenant_id 0).
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(ADMIN_KEY),
        Some(r#"{"name":"bare-fn","runtime":"bare","image":"img"}"#),
    );
    assert_eq!(st, 201, "body={body}");
    assert!(body.contains(r#""tenant_id":0"#), "body={body}");
    assert!(body.contains(r#""runtime":"bare""#), "body={body}");

    // Admin can manage the bare function (tenant_id=0) across GET, status, list, and PATCH.
    let (st, body) = send(addr, "GET", "/v1/functions/bare-fn", Some(ADMIN_KEY), None);
    assert_eq!(st, 200, "get bare-fn: {body}");
    let (st, body) = send(
        addr,
        "GET",
        "/v1/functions/bare-fn/status",
        Some(ADMIN_KEY),
        None,
    );
    assert_eq!(st, 200, "status bare-fn: {body}");
    let (st, body) = send(
        addr,
        "GET",
        "/v1/functions?tenant_id=0",
        Some(ADMIN_KEY),
        None,
    );
    assert_eq!(st, 200, "list tenant 0: {body}");
    assert!(body.contains(r#""name":"bare-fn""#), "body={body}");
    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/bare-fn",
        Some(ADMIN_KEY),
        Some(r#"{"max_replicas":3}"#),
    );
    assert_eq!(st, 200, "patch bare-fn: {body}");
    assert!(body.contains(r#""max_replicas":3"#), "body={body}");

    // Create pools for tenant A and tenant B.
    let (st, _) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_a),
        Some(r#"{"name":"fn-a","image":"img-a"}"#),
    );
    assert_eq!(st, 201);
    let (st, _) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_b),
        Some(r#"{"name":"fn-b","spec_digest":"sha256:abcd"}"#),
    );
    assert_eq!(st, 201);

    // GET /internal/v1/functions: 403 for tenant key, 200 with all tenants' pools for admin.
    let (st, _) = send(
        internal_addr,
        "GET",
        "/internal/v1/functions",
        Some(&key_a),
        None,
    );
    assert_eq!(st, 403);

    let (st, body) = send(
        internal_addr,
        "GET",
        "/internal/v1/functions",
        Some(ADMIN_KEY),
        None,
    );
    assert_eq!(st, 200, "body={body}");
    assert!(body.contains(r#""name":"bare-fn""#), "body={body}");
    assert!(body.contains(r#""name":"fn-a""#), "body={body}");
    assert!(body.contains(r#""name":"fn-b""#), "body={body}");
    let items = internal_function_items(&body);
    assert_eq!(items.len(), 3, "body={body}");
    for item in items {
        assert!(
            extract_u64_field(item, "queue_object_id") > 0,
            "internal discovery must expose server-assigned queue_object_id: {item}"
        );
    }

    // Open-mode server (no admin key, no tenants) still fails closed with 401.
    let open_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let open_api = ApiServer::start(ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(open_log),
    ))
    .unwrap();
    let (st, _) = send(open_api.local_addr(), "GET", "/v1/functions", None, None);
    assert_eq!(st, 401);
    let (st, _) = send(
        open_api.internal_addr(),
        "GET",
        "/internal/v1/functions",
        None,
        None,
    );
    assert_eq!(st, 401);
}

#[test]
fn validation_and_conflict_checks() {
    let (api, key_a, _key_b) = start_api();
    let addr = api.local_addr();

    let long_name = "a".repeat(64);
    let bad_payloads = [
        // Invalid names
        r#"{"name":"","image":"img"}"#.to_owned(),
        r#"{"name":"-bad","image":"img"}"#.to_owned(),
        r#"{"name":"bad-","image":"img"}"#.to_owned(),
        r#"{"name":"BadUpper","image":"img"}"#.to_owned(),
        r#"{"name":"bad_under","image":"img"}"#.to_owned(),
        format!(r#"{{"name":"{long_name}","image":"img"}}"#),
        // Caller-supplied removed / server-assigned fields rejected
        r#"{"name":"ok","image":"img","queue_object_id":1}"#.to_owned(),
        r#"{"name":"ok","image":"img","shape_class":1}"#.to_owned(),
        r#"{"name":"ok","image":"img","argv":["/bin/true"]}"#.to_owned(),
        // min_replicas > max_replicas
        r#"{"name":"ok","image":"img","min_replicas":5,"max_replicas":4}"#.to_owned(),
        // target_concurrency == 0
        r#"{"name":"ok","image":"img","target_concurrency":0}"#.to_owned(),
        // stale_after_ms == 0
        r#"{"name":"ok","image":"img","stale_after_ms":0}"#.to_owned(),
        // scaleup_window_ms > 3_600_000
        r#"{"name":"ok","image":"img","scaleup_window_ms":3600001}"#.to_owned(),
        // scaledown_window_ms > 3_600_000
        r#"{"name":"ok","image":"img","scaledown_window_ms":3600001}"#.to_owned(),
        // queue_age_target_ms == 0
        r#"{"name":"ok","image":"img","queue_age_target_ms":0}"#.to_owned(),
        // Neither image nor spec_digest
        r#"{"name":"ok"}"#.to_owned(),
        // Empty image without spec_digest
        r#"{"name":"ok","image":"   "}"#.to_owned(),
        // cpu_millis == 0 / memory_mib == 0
        r#"{"name":"ok","image":"img","cpu_millis":0}"#.to_owned(),
        r#"{"name":"ok","image":"img","memory_mib":0}"#.to_owned(),
        // Invalid tier / runtime
        r#"{"name":"ok","image":"img","tier":"gold"}"#.to_owned(),
        r#"{"name":"ok","image":"img","runtime":"vm"}"#.to_owned(),
    ];

    for payload in &bad_payloads {
        let (st, body) = send(addr, "POST", "/v1/functions", Some(&key_a), Some(payload));
        assert_eq!(st, 400, "expected 400 for payload={payload}, body={body}");
    }

    // Create valid pool, then duplicate returns 409.
    let valid = r#"{"name":"dup-fn","image":"img"}"#;
    let (st, body) = send(addr, "POST", "/v1/functions", Some(&key_a), Some(valid));
    assert_eq!(st, 201, "body={body}");
    let (st, body) = send(addr, "POST", "/v1/functions", Some(&key_a), Some(valid));
    assert_eq!(st, 409, "body={body}");

    // Invalid PATCHes return 400 and leave the stored record intact.
    for bad_patch in [
        r#"{"min_replicas":20}"#,
        r#"{"image":null}"#,
        r#"{"name":"renamed"}"#,
        r#"{"runtime":"bare"}"#,
        r#"{"queue_object_id":99}"#,
        r#"{"shape_class":1}"#,
        r#"{"argv":["/bin/true"]}"#,
        r#"{"queue_age_target_ms":0}"#,
    ] {
        let (st, body) = send(
            addr,
            "PATCH",
            "/v1/functions/dup-fn",
            Some(&key_a),
            Some(bad_patch),
        );
        assert_eq!(st, 400, "expected 400 for patch={bad_patch}, body={body}");
    }
}

#[test]
fn exhaustive_tier_and_runtime_round_trips() {
    let (api, _key_a, _key_b) = start_api();
    let addr = api.local_addr();

    for (idx, (tier, runtime)) in [
        ("on-demand", "warden"),
        ("spot", "warden"),
        ("batch", "warden"),
        ("spot", "bare"),
        ("on-demand", "bare"),
        ("batch", "bare"),
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("rt-{idx}");
        let payload = format!(
            r#"{{"name":"{name}","spec_digest":"sha256:000{idx}","tier":"{tier}","runtime":"{runtime}"}}"#
        );
        let (st, body) = send(
            addr,
            "POST",
            "/v1/functions",
            Some(ADMIN_KEY),
            Some(&payload),
        );
        assert_eq!(st, 201, "payload={payload}, body={body}");
        assert!(body.contains(&format!(r#""tier":"{tier}""#)), "body={body}");
        assert!(
            body.contains(&format!(r#""runtime":"{runtime}""#)),
            "body={body}"
        );

        let (st, fetched) = send(
            addr,
            "GET",
            &format!("/v1/functions/{name}"),
            Some(ADMIN_KEY),
            None,
        );
        assert_eq!(st, 200, "body={fetched}");
        assert!(
            fetched.contains(&format!(r#""tier":"{tier}""#)),
            "body={fetched}"
        );
        assert!(
            fetched.contains(&format!(r#""runtime":"{runtime}""#)),
            "body={fetched}"
        );
    }
}

#[test]
fn revisions_lifecycle_rollback_retire_discovery_cap_and_isolation() {
    let (api, key_a, key_b) = start_api();
    let addr = api.local_addr();
    let internal_addr = api.internal_addr();

    // 1. Create -> revision 1, revisions has one current entry; public JSON omits internal fields.
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_a),
        Some(&format!(
            r#"{{
                "name":"rev-fn",
                "image":"registry.local/rev:v1",
                "spec_digest":"{SPEC_HEX_A}",
                "min_replicas":2,
                "max_replicas":10,
                "buffer_replicas":1
            }}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");
    assert!(body.contains(r#""id":"func-"#), "body={body}");
    assert!(body.contains(r#""revision":1"#), "body={body}");
    assert!(!body.contains("next_revision"), "body={body}");
    assert!(!body.contains("queue_object_id"), "body={body}");
    assert!(!body.contains("spec_digest"), "body={body}");
    assert!(
        body.contains(r#""revisions":[{"created_at_unix_ms":"#),
        "body={body}"
    );
    assert!(body.contains(r#""current":true"#), "body={body}");

    // GET /v1/functions/rev-fn and GET /v1/functions include revision & revisions, omit next_revision.
    let (st, get_body) = send(addr, "GET", "/v1/functions/rev-fn", Some(&key_a), None);
    assert_eq!(st, 200, "body={get_body}");
    assert!(get_body.contains(r#""revision":1"#), "body={get_body}");
    assert!(!get_body.contains("next_revision"), "body={get_body}");
    assert!(get_body.contains(r#""current":true"#), "body={get_body}");

    let (st, list_body) = send(addr, "GET", "/v1/functions", Some(&key_a), None);
    assert_eq!(st, 200, "body={list_body}");
    assert!(list_body.contains(r#""revision":1"#), "body={list_body}");
    assert!(!list_body.contains("next_revision"), "body={list_body}");
    assert!(list_body.contains(r#""revisions":[{"#), "body={list_body}");

    // 2. Scaling-only patch keeps revision 1.
    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/rev-fn",
        Some(&key_a),
        Some(r#"{"min_replicas":3,"buffer_replicas":2}"#),
    );
    assert_eq!(st, 200, "body={body}");
    assert!(body.contains(r#""revision":1"#), "body={body}");
    assert!(body.contains(r#""min_replicas":3"#), "body={body}");
    assert!(body.contains(r#""buffer_replicas":2"#), "body={body}");

    // 3. Patch with caller-supplied queue_object_id -> 400, nothing changed.
    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/rev-fn",
        Some(&key_a),
        Some(r#"{"image":"registry.local/rev:v2","queue_object_id":1002}"#),
    );
    assert_eq!(st, 400, "body={body}");
    assert!(body.contains("queue_object_id"), "body={body}");
    let (st, check) = send(addr, "GET", "/v1/functions/rev-fn", Some(&key_a), None);
    assert_eq!(st, 200);
    assert!(check.contains(r#""revision":1"#), "body={check}");
    assert!(
        check.contains(r#""image":"registry.local/rev:v1""#),
        "body={check}"
    );

    // 4. expected_revision matches current revision (1): stale values -> 409 revision_conflict.
    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/rev-fn",
        Some(&key_a),
        Some(r#"{"image":"registry.local/rev:v2","expected_revision":2}"#),
    );
    assert_eq!(st, 409, "body={body}");
    assert!(body.contains("revision_conflict"), "body={body}");
    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/rev-fn",
        Some(&key_a),
        Some(r#"{"min_replicas":4,"expected_revision":2}"#),
    );
    assert_eq!(st, 409, "body={body}");
    assert!(body.contains("revision_conflict"), "body={body}");
    let (st, check) = send(addr, "GET", "/v1/functions/rev-fn", Some(&key_a), None);
    assert_eq!(st, 200);
    assert!(check.contains(r#""min_replicas":3"#), "body={check}");
    assert!(check.contains(r#""revision":1"#), "body={check}");

    // 5. Patch with new image and matching expected_revision (1) -> revision 2; rev 1 remembered.
    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/rev-fn",
        Some(&key_a),
        Some(r#"{"image":"registry.local/rev:v2","expected_revision":1}"#),
    );
    assert_eq!(st, 200, "body={body}");
    assert!(body.contains(r#""revision":2"#), "body={body}");
    assert!(!body.contains("next_revision"), "body={body}");
    assert!(!body.contains("queue_object_id"), "body={body}");
    // Both revisions appear sorted ascending in `revisions`.
    let rev_arr = body
        .split_once(r#""revisions":["#)
        .expect("revisions array")
        .1;
    let pos_v1 = rev_arr
        .find(r#""image":"registry.local/rev:v1""#)
        .expect("rev 1 remembered");
    let pos_v2 = rev_arr[pos_v1..]
        .find(r#""image":"registry.local/rev:v2""#)
        .expect("rev 2 entry after rev 1");
    assert!(pos_v2 > 0, "body={body}");

    // 6. Internal discovery lists both revisions with distinct server-assigned queues;
    //    remembered one has min_replicas 0, buffer_replicas 0, current false.
    let (st, internal) = send(
        internal_addr,
        "GET",
        "/internal/v1/functions",
        Some(ADMIN_KEY),
        None,
    );
    assert_eq!(st, 200, "body={internal}");
    let parts = internal_function_items(&internal);
    assert_eq!(parts.len(), 2, "expected 2 revision items, body={internal}");
    let current_item = parts
        .iter()
        .find(|p| p.contains(r#""revision":2"#))
        .expect("rev 2 item");
    assert!(current_item.contains(r#""current":true"#), "{current_item}");
    let q2 = extract_u64_field(current_item, "queue_object_id");
    assert!(q2 > 0, "{current_item}");
    assert!(
        current_item.contains(r#""image":"registry.local/rev:v2""#),
        "{current_item}"
    );
    assert!(
        current_item.contains(r#""min_replicas":3"#),
        "{current_item}"
    );
    assert!(
        current_item.contains(r#""buffer_replicas":2"#),
        "{current_item}"
    );

    let draining_item = parts
        .iter()
        .find(|p| p.contains(r#""revision":1"#))
        .expect("rev 1 item");
    assert!(
        draining_item.contains(r#""current":false"#),
        "{draining_item}"
    );
    let q1 = extract_u64_field(draining_item, "queue_object_id");
    assert!(
        q1 > 0 && q1 != q2,
        "distinct queues expected: q1={q1}, q2={q2}"
    );
    assert!(
        draining_item.contains(r#""image":"registry.local/rev:v1""#),
        "{draining_item}"
    );
    assert!(
        draining_item.contains(r#""min_replicas":0"#),
        "{draining_item}"
    );
    assert!(
        draining_item.contains(r#""buffer_replicas":0"#),
        "{draining_item}"
    );

    // 7. Tenant isolation: tenant B cannot roll back or retire tenant A's function.
    let (st, _) = send(
        addr,
        "POST",
        "/v1/functions/rev-fn/rollback",
        Some(&key_b),
        Some(r#"{"revision":1}"#),
    );
    assert_eq!(st, 404);
    let (st, _) = send(
        addr,
        "DELETE",
        "/v1/functions/rev-fn/revisions/1",
        Some(&key_b),
        None,
    );
    assert_eq!(st, 404);

    // 8. Rollback 2 -> 1: record shows revision 1; rev 2 remembered; scaling settings preserved.
    let (st, rb_body) = send(
        addr,
        "POST",
        "/v1/functions/rev-fn/rollback",
        Some(&key_a),
        Some(r#"{"revision":1}"#),
    );
    assert_eq!(st, 200, "body={rb_body}");
    assert!(rb_body.contains(r#""revision":1"#), "body={rb_body}");
    assert!(!rb_body.contains("next_revision"), "body={rb_body}");
    assert!(!rb_body.contains("queue_object_id"), "body={rb_body}");
    assert!(
        rb_body.contains(r#""image":"registry.local/rev:v1""#),
        "body={rb_body}"
    );
    assert!(rb_body.contains(r#""min_replicas":3"#), "body={rb_body}");
    assert!(rb_body.contains(r#""buffer_replicas":2"#), "body={rb_body}");
    assert!(
        rb_body.contains(r#""revision":2"#),
        "rev 2 should remain remembered: {rb_body}"
    );

    // Internal discovery after rollback flips current/min_replicas/buffer_replicas between rev 1 and 2
    // and preserves their auto-provisioned queue_object_ids.
    let (st, internal_rb) = send(
        internal_addr,
        "GET",
        "/internal/v1/functions",
        Some(ADMIN_KEY),
        None,
    );
    assert_eq!(st, 200, "body={internal_rb}");
    let rb_parts = internal_function_items(&internal_rb);
    assert_eq!(rb_parts.len(), 2, "body={internal_rb}");
    let rb_rev1 = rb_parts
        .iter()
        .find(|p| p.contains(r#""revision":1"#))
        .expect("rev 1 after rollback");
    assert!(rb_rev1.contains(r#""current":true"#), "{rb_rev1}");
    assert_eq!(extract_u64_field(rb_rev1, "queue_object_id"), q1);
    assert!(rb_rev1.contains(r#""min_replicas":3"#), "{rb_rev1}");
    assert!(rb_rev1.contains(r#""buffer_replicas":2"#), "{rb_rev1}");
    let rb_rev2 = rb_parts
        .iter()
        .find(|p| p.contains(r#""revision":2"#))
        .expect("rev 2 after rollback");
    assert!(rb_rev2.contains(r#""current":false"#), "{rb_rev2}");
    assert_eq!(extract_u64_field(rb_rev2, "queue_object_id"), q2);
    assert!(rb_rev2.contains(r#""min_replicas":0"#), "{rb_rev2}");
    assert!(rb_rev2.contains(r#""buffer_replicas":0"#), "{rb_rev2}");

    // Rollback to current revision is a no-op 200; unknown revision is 404.
    let (st, _) = send(
        addr,
        "POST",
        "/v1/functions/rev-fn/rollback",
        Some(&key_a),
        Some(r#"{"revision":1}"#),
    );
    assert_eq!(st, 200);
    let (st, _) = send(
        addr,
        "POST",
        "/v1/functions/rev-fn/rollback",
        Some(&key_a),
        Some(r#"{"revision":99}"#),
    );
    assert_eq!(st, 404);

    // Later new revision after rollback is 3, not 2; expected_revision matches current revision (1).
    let (st, v3_body) = send(
        addr,
        "PATCH",
        "/v1/functions/rev-fn",
        Some(&key_a),
        Some(r#"{"image":"registry.local/rev:v3","expected_revision":1}"#),
    );
    assert_eq!(st, 200, "body={v3_body}");
    assert!(v3_body.contains(r#""revision":3"#), "body={v3_body}");
    assert!(!v3_body.contains("next_revision"), "body={v3_body}");

    // 9. Retire: refuses current (400), removes remembered (200), 404 for unknown.
    let (st, err_cur) = send(
        addr,
        "DELETE",
        "/v1/functions/rev-fn/revisions/3",
        Some(&key_a),
        None,
    );
    assert_eq!(st, 400, "body={err_cur}");
    let (st, del_rev) = send(
        addr,
        "DELETE",
        "/v1/functions/rev-fn/revisions/2",
        Some(&key_a),
        None,
    );
    assert_eq!(st, 200, "body={del_rev}");
    assert!(del_rev.contains(r#""deleted":true"#), "body={del_rev}");
    assert!(del_rev.contains(r#""name":"rev-fn""#), "body={del_rev}");
    let (st, _) = send(
        addr,
        "DELETE",
        "/v1/functions/rev-fn/revisions/2",
        Some(&key_a),
        None,
    );
    assert_eq!(st, 404);

    // Changing only spec_digest triggers a new revision with auto-provisioned queue.
    let (st, v4_body) = send(
        addr,
        "PATCH",
        "/v1/functions/rev-fn",
        Some(&key_a),
        Some(r#"{"spec_digest":"sha256:rev4"}"#),
    );
    assert_eq!(st, 200, "body={v4_body}");
    assert!(v4_body.contains(r#""revision":4"#), "body={v4_body}");
    assert!(!v4_body.contains("spec_digest"), "body={v4_body}");
    assert!(
        v4_body.contains(r#""image":"registry.local/rev:v3""#),
        "body={v4_body}"
    );
    let (st, internal_v4) = send(
        internal_addr,
        "GET",
        "/internal/v1/functions",
        Some(ADMIN_KEY),
        None,
    );
    assert_eq!(st, 200, "body={internal_v4}");
    assert!(
        internal_v4.contains(r#""spec_digest":"sha256:rev4""#),
        "body={internal_v4}"
    );

    // Unknown subpaths still return 404.
    for bad_path in [
        "/v1/functions/rev-fn/unknown",
        "/v1/functions/rev-fn/revisions",
        "/v1/functions/rev-fn/revisions/1/extra",
        "/v1/functions/rev-fn/rollback/extra",
    ] {
        let (st, _) = send(addr, "GET", bad_path, Some(&key_a), None);
        assert_eq!(st, 404, "expected 404 for {bad_path}");
    }

    // 10. Cap: 17th retained revision is refused with 400.
    // Currently rev-fn has 3 retained revisions (1, 3, 4); create 13 more -> 16 total.
    for i in 0..13u64 {
        let payload = format!(r#"{{"image":"registry.local/rev:c{i}"}}"#);
        let (st, body) = send(
            addr,
            "PATCH",
            "/v1/functions/rev-fn",
            Some(&key_a),
            Some(&payload),
        );
        assert_eq!(st, 200, "i={i}, body={body}");
    }
    let (st, cap_body) = send(
        addr,
        "PATCH",
        "/v1/functions/rev-fn",
        Some(&key_a),
        Some(r#"{"image":"registry.local/rev:too-many"}"#),
    );
    assert_eq!(st, 400, "expected 400 on 17th revision, body={cap_body}");
    assert!(cap_body.contains("retire"), "body={cap_body}");
}

#[test]
fn revision_subroutes_methods_validation_auth_and_admin_tenant() {
    let (api, key_a, key_b) = start_api();
    let addr = api.local_addr();

    let (st, _) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_a),
        Some(r#"{"name":"rev-fn","image":"registry.local/rev:v1"}"#),
    );
    assert_eq!(st, 201);
    let (st, _) = send(
        addr,
        "PATCH",
        "/v1/functions/rev-fn",
        Some(&key_a),
        Some(r#"{"image":"registry.local/rev:v2"}"#),
    );
    assert_eq!(st, 200);

    // 401 unauthenticated on both sub-routes.
    let (st, _) = send(
        addr,
        "POST",
        "/v1/functions/rev-fn/rollback",
        None,
        Some(r#"{"revision":1}"#),
    );
    assert_eq!(st, 401);
    let (st, _) = send(
        addr,
        "DELETE",
        "/v1/functions/rev-fn/revisions/1",
        None,
        None,
    );
    assert_eq!(st, 401);

    // 405 with exact Allow headers on both sub-routes.
    let (st, hdrs, _) = send_raw(
        addr,
        "GET",
        "/v1/functions/rev-fn/rollback",
        Some(&key_a),
        None,
    );
    assert_eq!(st, 405);
    assert_eq!(header_value(&hdrs, "allow"), Some("POST"));

    let (st, hdrs, _) = send_raw(
        addr,
        "POST",
        "/v1/functions/rev-fn/revisions/1",
        Some(&key_a),
        None,
    );
    assert_eq!(st, 405);
    assert_eq!(header_value(&hdrs, "allow"), Some("DELETE"));

    // 400 on /rollback for zero, non-numeric, and malformed JSON (zero stays 400 cross-tenant).
    for (auth, payload) in [
        (&key_a, r#"{"revision":0}"#),
        (&key_b, r#"{"revision":0}"#),
        (&key_a, r#"{"revision":"abc"}"#),
        (&key_a, "{not-json"),
    ] {
        let (st, body) = send(
            addr,
            "POST",
            "/v1/functions/rev-fn/rollback",
            Some(auth),
            Some(payload),
        );
        assert_eq!(st, 400, "payload={payload}, body={body}");
        assert!(body.contains("invalid_request"), "body={body}");
        if payload == r#"{"revision":0}"# {
            assert!(body.contains(">= 1"), "body={body}");
        }
    }

    // 400 on /revisions/<n> for zero (including cross-tenant) and non-numeric revision.
    for (auth, path) in [
        (&key_a, "/v1/functions/rev-fn/revisions/0"),
        (&key_b, "/v1/functions/rev-fn/revisions/0"),
        (&key_a, "/v1/functions/rev-fn/revisions/abc"),
    ] {
        let (st, body) = send(addr, "DELETE", path, Some(auth), None);
        assert_eq!(st, 400, "path={path}, body={body}");
        assert!(body.contains("invalid_request"), "body={body}");
        if path.ends_with("/0") {
            assert!(body.contains(">= 1"), "body={body}");
        }
    }

    // Admin can roll back and retire a tenant's function via ?tenant_id=.
    let (st, rb_body) = send(
        addr,
        "POST",
        "/v1/functions/rev-fn/rollback?tenant_id=1",
        Some(ADMIN_KEY),
        Some(r#"{"revision":1}"#),
    );
    assert_eq!(st, 200, "body={rb_body}");
    assert!(rb_body.contains(r#""revision":1"#), "body={rb_body}");

    let (st, del_body) = send(
        addr,
        "DELETE",
        "/v1/functions/rev-fn/revisions/2?tenant_id=1",
        Some(ADMIN_KEY),
        None,
    );
    assert_eq!(st, 200, "body={del_body}");
    assert!(del_body.contains(r#""deleted":true"#), "body={del_body}");
    assert!(del_body.contains(r#""revision":2"#), "body={del_body}");
}

struct TerminateGate {
    arrived: mpsc::Sender<JobId>,
    release: mpsc::Receiver<()>,
}

struct MockTerminateWorker {
    addr: SocketAddr,
    received: Arc<Mutex<Vec<TerminateRequest>>>,
    gates: Arc<Mutex<VecDeque<TerminateGate>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockTerminateWorker {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock worker");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let received = Arc::new(Mutex::new(Vec::new()));
        let gates: Arc<Mutex<VecDeque<TerminateGate>>> = Arc::new(Mutex::new(VecDeque::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let recv_c = Arc::clone(&received);
        let gates_c = Arc::clone(&gates);
        let stop_c = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
                        if stream.read_exact(&mut hdr_buf).is_err() {
                            continue;
                        }
                        let Ok(hdr) = FrameHeader::decode(&hdr_buf) else {
                            continue;
                        };
                        let mut full =
                            Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
                        full.extend_from_slice(&hdr_buf);
                        let mut payload = vec![0u8; hdr.payload_len as usize];
                        if stream.read_exact(&mut payload).is_err() {
                            continue;
                        }
                        full.extend_from_slice(&payload);
                        let Ok((_, msg)) = WorkerMessage::decode_frame(&full) else {
                            continue;
                        };
                        if let WorkerMessage::TerminateRequest(req) = msg {
                            recv_c.lock().unwrap().push(req);
                            let gate = gates_c.lock().unwrap().pop_front();
                            if let Some(gate) = gate {
                                let _ = gate.arrived.send(req.job_id);
                                let _ = gate.release.recv();
                            }
                            let reply = WorkerMessage::TerminateResponse(TerminateResponse {
                                job_id: req.job_id,
                                status: TerminateStatus::Delivered,
                            });
                            let wire = reply
                                .encode_frame(hdr.correlation_id)
                                .expect("encode TerminateResponse");
                            let _ = stream.write_all(&wire);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            received,
            gates,
            stop,
            handle: Some(handle),
        }
    }

    fn hold_next_terminate(&self) -> (mpsc::Receiver<JobId>, mpsc::Sender<()>) {
        let (arrived_tx, arrived_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        self.gates.lock().unwrap().push_back(TerminateGate {
            arrived: arrived_tx,
            release: release_rx,
        });
        (arrived_rx, release_tx)
    }

    fn take_received(&self) -> Vec<TerminateRequest> {
        std::mem::take(&mut *self.received.lock().unwrap())
    }
}

impl Drop for MockTerminateWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.gates.lock().unwrap().clear();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct ReplicaHarness {
    api: ApiServer,
    log: SharedShardLog,
    worker: MockTerminateWorker,
    key_a: String,
    key_b: String,
}

impl ReplicaHarness {
    fn start() -> Self {
        let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let worker = MockTerminateWorker::start();
        log.register_worker(WorkerSummary {
            worker_id: 42,
            identity: "fn-worker-42".into(),
            spiffe_uri: String::new(),
            listen_addr: worker.addr.to_string(),
            tunnel_addr: String::new(),
            arch: HostArch::X86_64,
            lease_term: LeaseTerm(7),
            total_cpu_millis: 16_000,
            free_cpu_millis: 16_000,
            total_memory_mib: 32_768,
            free_memory_mib: 32_768,
            reclaimable: false,
            draining: false,
            active_jobs: 0,
        });

        let tenants = TenantRegistry::new();
        tenants
            .create_tenant(TenantRecord::new(1, "tenant-a", TenantQuotaMode::HomeShard))
            .unwrap();
        tenants
            .create_tenant(TenantRecord::new(2, "tenant-b", TenantQuotaMode::HomeShard))
            .unwrap();
        let key_a = tenants.issue_api_key(1, "k-a").unwrap().plaintext_key;
        let key_b = tenants.issue_api_key(2, "k-b").unwrap().plaintext_key;

        let cfg = ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        )
        .with_api_key(Some(ADMIN_KEY.into()))
        .with_ingress_signer_token(Some(SIGNER_TOKEN.into()))
        .with_tenants(tenants)
        .with_terminate_wait_timeout(Duration::from_millis(100));

        let api = ApiServer::start(cfg).expect("start api");
        Self {
            api,
            log,
            worker,
            key_a,
            key_b,
        }
    }

    fn place_and_ready(&self, job_id: JobId) {
        self.place(job_id);
        self.log.report_ready(ReadyReport {
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            ready: true,
            control_endpoint: format!("unix:///tmp/fn-{}-{}.sock", job_id.shard, job_id.sequence),
            error_code: 0,
            error_message: String::new(),
        });
    }

    fn place(&self, job_id: JobId) {
        self.log
            .append_placement(
                LeaderTerm(1),
                PlacementRecord::assigned(job_id, 42, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
            )
            .expect("append placement");
    }

    fn exit_job(&self, job_id: JobId) {
        self.log
            .append_exit(
                LeaderTerm(1),
                ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    reason: ExitReason::Exited,
                    worker_id: 42,
                    epoch: PlacementEpoch(1),
                    attempt: Attempt(1),
                    exit_code: 0,
                    exited_at_unix_ms: 1_700_000_001_000,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
            )
            .expect("append exit");
    }

    fn scale(&self, tenant_id: u64, name: &str, revision: u64, desired: u32) -> (u16, String) {
        let body = format!(
            r#"{{"tenant_id":{tenant_id},"name":"{name}","revision":{revision},"desired_replicas":{desired},"sample":{{"queued":5,"in_flight":2,"oldest_queued_age_ms":120,"sampled_at_unix_ms":1700000000123}}}}"#
        );
        send(
            self.api.internal_addr(),
            "POST",
            "/internal/v1/functions/scale",
            Some(ADMIN_KEY),
            Some(&body),
        )
    }
}

#[test]
fn scale_creates_function_jobs_reports_status_and_is_idempotent() {
    let h = ReplicaHarness::start();
    let addr = h.api.local_addr();

    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{
                "name":"infer",
                "spec_digest":"{SPEC_HEX_A}",
                "vcpus":1.5,
                "ram_mib":1024,
                "tier":"on-demand",
                "runtime":"warden",
                "target_concurrency":2,
                "max_concurrency":6,
                "min_replicas":0,
                "max_replicas":8
            }}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");

    // Status before any scale post has null sample fields and desired=0.
    let (st, status_init) = send(
        addr,
        "GET",
        "/v1/functions/infer/status",
        Some(&h.key_a),
        None,
    );
    assert_eq!(st, 200, "body={status_init}");
    assert!(
        status_init.contains(r#""name":"infer""#),
        "body={status_init}"
    );
    assert!(
        status_init.contains(r#""revision":1"#),
        "body={status_init}"
    );
    assert!(
        status_init.contains(r#""current":true"#),
        "body={status_init}"
    );
    assert!(status_init.contains(r#""desired":0"#), "body={status_init}");
    assert!(
        status_init.contains(r#""starting":0"#),
        "body={status_init}"
    );
    assert!(status_init.contains(r#""ready":0"#), "body={status_init}");
    assert!(
        status_init.contains(r#""stopping":0"#),
        "body={status_init}"
    );
    assert!(
        status_init.contains(r#""queued":null"#),
        "body={status_init}"
    );
    assert!(
        status_init.contains(r#""in_flight":null"#),
        "body={status_init}"
    );
    assert!(
        status_init.contains(r#""oldest_queued_age_ms":null"#),
        "body={status_init}"
    );
    assert!(
        status_init.contains(r#""sampled_at_unix_ms":null"#),
        "body={status_init}"
    );

    // Scale 0 -> 2 creates two JobKind::Function jobs with the pool's attributes.
    let (st, scale_body) = h.scale(1, "infer", 1, 2);
    assert_eq!(st, 200, "body={scale_body}");
    assert!(scale_body.contains(r#""revision":1"#), "body={scale_body}");
    assert!(scale_body.contains(r#""desired":2"#), "body={scale_body}");
    assert!(scale_body.contains(r#""starting":2"#), "body={scale_body}");
    assert!(scale_body.contains(r#""ready":0"#), "body={scale_body}");
    assert!(scale_body.contains(r#""stopping":0"#), "body={scale_body}");

    let jobs = h.log.list_jobs();
    assert_eq!(jobs.len(), 2, "expected 2 created jobs");
    for summary in &jobs {
        let q = h.log.query_job(summary.job_id);
        let req = q.create_request.expect("create request");
        assert_eq!(req.kind, JobKind::Function);
        assert_eq!(req.tenant_id, 1);
        assert_eq!(req.flags.tier(), Ok(JobTier::OnDemand));
        assert_eq!(req.runtime, JobRuntime::Warden);
        assert_eq!(req.shape_class, 0);
        assert_eq!(req.cpu_millis, 1500);
        assert_eq!(req.memory_mib, 1024);
        assert_eq!(req.spec_digest, [0xAA; 32]);
        assert_eq!(req.manifest_digest, [0u8; 32]);
    }

    // Status reflects 2 starting replicas and exact posted queue sample.
    let (st, status_body) = send(
        addr,
        "GET",
        "/v1/functions/infer/status",
        Some(&h.key_a),
        None,
    );
    assert_eq!(st, 200, "body={status_body}");
    assert!(status_body.contains(r#""desired":2"#), "body={status_body}");
    assert!(
        status_body.contains(r#""starting":2"#),
        "body={status_body}"
    );
    assert!(status_body.contains(r#""ready":0"#), "body={status_body}");
    assert!(
        status_body.contains(r#""stopping":0"#),
        "body={status_body}"
    );
    assert!(status_body.contains(r#""queued":5"#), "body={status_body}");
    assert!(
        status_body.contains(r#""in_flight":2"#),
        "body={status_body}"
    );
    assert!(
        status_body.contains(r#""oldest_queued_age_ms":120"#),
        "body={status_body}"
    );
    assert!(
        status_body.contains(r#""sampled_at_unix_ms":1700000000123"#),
        "body={status_body}"
    );

    // Repeating the identical scale post creates nothing more.
    let (st, repeat_body) = h.scale(1, "infer", 1, 2);
    assert_eq!(st, 200, "body={repeat_body}");
    assert!(
        repeat_body.contains(r#""starting":2"#),
        "body={repeat_body}"
    );
    assert_eq!(h.log.list_jobs().len(), 2);

    // Marking one replica ready shifts status to starting=1, ready=1.
    h.place_and_ready(jobs[0].job_id);
    let (st, ready_status) = send(
        addr,
        "GET",
        "/v1/functions/infer/status",
        Some(&h.key_a),
        None,
    );
    assert_eq!(st, 200, "body={ready_status}");
    assert!(
        ready_status.contains(r#""starting":1"#),
        "body={ready_status}"
    );
    assert!(ready_status.contains(r#""ready":1"#), "body={ready_status}");
}

#[test]
fn scale_down_stops_newest_and_replaces_exited_replicas() {
    let h = ReplicaHarness::start();
    let addr = h.api.local_addr();

    let (st, _) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"pool","spec_digest":"{SPEC_HEX_A}","min_replicas":0,"max_replicas":8}}"#
        )),
    );
    assert_eq!(st, 201);

    let (st, _) = h.scale(1, "pool", 1, 3);
    assert_eq!(st, 200);
    let jobs = h.log.list_jobs();
    assert_eq!(jobs.len(), 3);
    let (j1, j2, j3) = (jobs[0].job_id, jobs[1].job_id, jobs[2].job_id);
    h.place_and_ready(j1);
    h.place_and_ready(j2);
    h.place_and_ready(j3);

    // Scale 3 -> 1 stops newest first (j3, then j2).
    let (st, down_body) = h.scale(1, "pool", 1, 1);
    assert_eq!(st, 200, "body={down_body}");
    assert!(down_body.contains(r#""desired":1"#), "body={down_body}");
    assert!(down_body.contains(r#""ready":1"#), "body={down_body}");
    assert!(down_body.contains(r#""stopping":2"#), "body={down_body}");

    let terms = h.worker.take_received();
    assert_eq!(terms.len(), 2);
    assert_eq!(terms[0].job_id, j3, "newest replica must be stopped first");
    assert_eq!(terms[1].job_id, j2, "second-newest replica stopped next");

    // Repeated post before stopping replicas exit changes nothing (no extra terminates or creates).
    let (st, repeat_down) = h.scale(1, "pool", 1, 1);
    assert_eq!(st, 200, "body={repeat_down}");
    assert!(repeat_down.contains(r#""ready":1"#), "body={repeat_down}");
    assert!(
        repeat_down.contains(r#""stopping":2"#),
        "body={repeat_down}"
    );
    assert!(h.worker.take_received().is_empty());
    assert_eq!(h.log.list_jobs().len(), 3);

    // Stopping replicas exit; then the surviving replica (j1) also exits unexpectedly.
    h.exit_job(j3);
    h.exit_job(j2);
    h.exit_job(j1);

    // Next post for desired=1 drops all exited replicas and creates 1 replacement.
    let (st, replaced) = h.scale(1, "pool", 1, 1);
    assert_eq!(st, 200, "body={replaced}");
    assert!(replaced.contains(r#""desired":1"#), "body={replaced}");
    assert!(replaced.contains(r#""starting":1"#), "body={replaced}");
    assert!(replaced.contains(r#""ready":0"#), "body={replaced}");
    assert!(replaced.contains(r#""stopping":0"#), "body={replaced}");
    assert_eq!(h.log.list_jobs().len(), 4);
}

#[test]
fn clamping_independent_revisions_and_rollback_min_replicas() {
    let h = ReplicaHarness::start();
    let addr = h.api.local_addr();

    // Create rev 1 with min_replicas=2, max_replicas=3.
    let (st, _) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"multi","spec_digest":"{SPEC_HEX_A}","min_replicas":2,"max_replicas":3}}"#
        )),
    );
    assert_eq!(st, 201);

    // Request 10 -> clamped to max_replicas=3.
    let (st, body) = h.scale(1, "multi", 1, 10);
    assert_eq!(st, 200, "body={body}");
    assert!(body.contains(r#""desired":3"#), "body={body}");
    assert!(body.contains(r#""starting":3"#), "body={body}");
    for j in h.log.list_jobs() {
        h.place_and_ready(j.job_id);
    }

    // Request 0 on current rev 1 -> clamped to min_replicas=2 (stops 1).
    let (st, body) = h.scale(1, "multi", 1, 0);
    assert_eq!(st, 200, "body={body}");
    assert!(body.contains(r#""desired":2"#), "body={body}");
    assert!(body.contains(r#""ready":2"#), "body={body}");
    assert!(body.contains(r#""stopping":1"#), "body={body}");
    let stopped = h.worker.take_received();
    assert_eq!(stopped.len(), 1);
    h.exit_job(stopped[0].job_id);

    // Deploy rev 2 with its own spec & queue -> rev 1 is now draining, rev 2 is current.
    let (st, _) = send(
        addr,
        "PATCH",
        "/v1/functions/multi",
        Some(&h.key_a),
        Some(&format!(r#"{{"spec_digest":"{SPEC_HEX_B}"}}"#)),
    );
    assert_eq!(st, 200);

    // Scale rev 2 to 0 -> clamped to min_replicas=2 (creates 2 rev-2 replicas with SPEC_HEX_B).
    let (st, body) = h.scale(1, "multi", 2, 0);
    assert_eq!(st, 200, "body={body}");
    assert!(body.contains(r#""revision":2"#), "body={body}");
    assert!(body.contains(r#""desired":2"#), "body={body}");
    assert!(body.contains(r#""starting":2"#), "body={body}");

    let all_jobs = h.log.list_jobs();
    assert_eq!(all_jobs.len(), 5); // 3 from rev 1 (1 exited) + 2 from rev 2
    for j in &all_jobs[3..] {
        let req = h.log.query_job(j.job_id).create_request.unwrap();
        assert_eq!(req.spec_digest, [0xBB; 32]);
        h.place_and_ready(j.job_id);
    }

    // Draining rev 1 may scale down all the way to 0 without affecting rev 2.
    let (st, body) = h.scale(1, "multi", 1, 0);
    assert_eq!(st, 200, "body={body}");
    assert!(body.contains(r#""revision":1"#), "body={body}");
    assert!(body.contains(r#""desired":0"#), "body={body}");
    assert!(body.contains(r#""ready":0"#), "body={body}");
    assert!(body.contains(r#""stopping":2"#), "body={body}");
    for req in h.worker.take_received() {
        h.exit_job(req.job_id);
    }

    // Status lists both revisions ascending (1 then 2).
    let (st, status) = send(
        addr,
        "GET",
        "/v1/functions/multi/status",
        Some(&h.key_a),
        None,
    );
    assert_eq!(st, 200, "body={status}");
    let p1 = status.find(r#""revision":1"#).expect("rev 1");
    let p2 = status.find(r#""revision":2"#).expect("rev 2");
    assert!(p1 < p2, "revisions must be ascending: {status}");

    // Roll back to rev 1 -> now rev 1 is held at min_replicas=2 and rev 2 may scale to 0.
    let (st, _) = send(
        addr,
        "POST",
        "/v1/functions/multi/rollback",
        Some(&h.key_a),
        Some(r#"{"revision":1}"#),
    );
    assert_eq!(st, 200);

    let (st, rb_rev1) = h.scale(1, "multi", 1, 0);
    assert_eq!(st, 200, "body={rb_rev1}");
    assert!(rb_rev1.contains(r#""desired":2"#), "body={rb_rev1}");
    assert!(rb_rev1.contains(r#""starting":2"#), "body={rb_rev1}");

    let (st, rb_rev2) = h.scale(1, "multi", 2, 0);
    assert_eq!(st, 200, "body={rb_rev2}");
    assert!(rb_rev2.contains(r#""desired":0"#), "body={rb_rev2}");
    assert!(rb_rev2.contains(r#""ready":0"#), "body={rb_rev2}");
    assert!(rb_rev2.contains(r#""stopping":2"#), "body={rb_rev2}");
}

#[test]
fn retire_and_delete_stop_replicas_and_preserve_state_on_stop_failure() {
    let h = ReplicaHarness::start();
    let addr = h.api.local_addr();

    // Create rev 1 and deploy rev 2.
    let (st, _) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"clean","spec_digest":"{SPEC_HEX_A}"}}"#
        )),
    );
    assert_eq!(st, 201);
    let (st, _) = send(
        addr,
        "PATCH",
        "/v1/functions/clean",
        Some(&h.key_a),
        Some(&format!(r#"{{"spec_digest":"{SPEC_HEX_B}"}}"#)),
    );
    assert_eq!(st, 200);

    // Start 1 replica on rev 1 and 1 replica on rev 2 (unplaced at first).
    assert_eq!(h.scale(1, "clean", 1, 1).0, 200);
    assert_eq!(h.scale(1, "clean", 2, 1).0, 200);
    let jobs = h.log.list_jobs();
    assert_eq!(jobs.len(), 2);
    let (j_rev1, j_rev2) = (jobs[0].job_id, jobs[1].job_id);

    // Retiring rev 1 while its replica is unplaced fails and does NOT forget rev 1.
    let (st, err_body) = send(
        addr,
        "DELETE",
        "/v1/functions/clean/revisions/1",
        Some(&h.key_a),
        None,
    );
    assert_eq!(st, 409, "body={err_body}");
    let (st, check) = send(addr, "GET", "/v1/functions/clean", Some(&h.key_a), None);
    assert_eq!(st, 200);
    assert!(
        check.contains(r#""revision":1"#),
        "rev 1 must remain: {check}"
    );

    // Place rev 1's replica -> retire succeeds and sends TerminateRequest.
    h.place_and_ready(j_rev1);
    let (st, ok_retire) = send(
        addr,
        "DELETE",
        "/v1/functions/clean/revisions/1",
        Some(&h.key_a),
        None,
    );
    assert_eq!(st, 200, "body={ok_retire}");
    let terms = h.worker.take_received();
    assert_eq!(terms.len(), 1);
    assert_eq!(terms[0].job_id, j_rev1);

    // Deleting the function while rev 2's replica is unplaced fails and forgets nothing.
    let (st, del_err) = send(addr, "DELETE", "/v1/functions/clean", Some(&h.key_a), None);
    assert_eq!(st, 409, "body={del_err}");
    assert_eq!(
        send(addr, "GET", "/v1/functions/clean", Some(&h.key_a), None).0,
        200
    );

    // Place rev 2's replica -> delete succeeds and sends TerminateRequest.
    h.place_and_ready(j_rev2);
    let (st, del_ok) = send(addr, "DELETE", "/v1/functions/clean", Some(&h.key_a), None);
    assert_eq!(st, 200, "body={del_ok}");
    let terms = h.worker.take_received();
    assert_eq!(terms.len(), 1);
    assert_eq!(terms[0].job_id, j_rev2);
    assert_eq!(
        send(addr, "GET", "/v1/functions/clean", Some(&h.key_a), None).0,
        404
    );
}

#[test]
fn scale_and_status_errors_auth_max_concurrency_and_public_kind_refusal() {
    let h = ReplicaHarness::start();
    let addr = h.api.local_addr();
    let internal_addr = h.api.internal_addr();

    // Pool without spec_digest (image only): scale up returns 409 missing_spec_digest.
    let (st, _) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(r#"{"name":"no-spec","image":"registry.local/img:v1"}"#),
    );
    assert_eq!(st, 201);
    let (st, body) = h.scale(1, "no-spec", 1, 1);
    assert_eq!(st, 409, "body={body}");
    assert!(body.contains("missing_spec_digest"), "body={body}");
    assert!(h.log.list_jobs().is_empty());

    // Unknown function or revision -> 404.
    assert_eq!(h.scale(1, "unknown-fn", 1, 1).0, 404);
    assert_eq!(h.scale(1, "no-spec", 99, 1).0, 404);
    assert_eq!(
        send(
            addr,
            "GET",
            "/v1/functions/unknown-fn/status",
            Some(&h.key_a),
            None
        )
        .0,
        404
    );

    // Another tenant cannot read status (404 zero existence oracle); admin can target ?tenant_id=.
    assert_eq!(
        send(
            addr,
            "GET",
            "/v1/functions/no-spec/status",
            Some(&h.key_b),
            None
        )
        .0,
        404
    );
    assert_eq!(
        send(
            addr,
            "GET",
            "/v1/functions/no-spec/status?tenant_id=1",
            Some(ADMIN_KEY),
            None,
        )
        .0,
        200
    );

    // Missing required fields or revision 0 on scale return 400.
    for bad_scale in [
        r#"{"name":"no-spec","revision":1,"desired_replicas":0,"sample":{"queued":0,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":1}}"#,
        r#"{"tenant_id":1,"name":"no-spec","revision":0,"desired_replicas":0,"sample":{"queued":0,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":1}}"#,
        r#"{"tenant_id":1,"name":"no-spec","revision":1,"desired_replicas":0,"sample":{"queued":0,"in_flight":0,"oldest_queued_age_ms":0}}"#,
        r#"{"tenant_id":1,"name":"no-spec","revision":1,"desired_replicas":0}"#,
    ] {
        let (st, body) = send(
            internal_addr,
            "POST",
            "/internal/v1/functions/scale",
            Some(ADMIN_KEY),
            Some(bad_scale),
        );
        assert_eq!(st, 400, "bad_scale={bad_scale}, body={body}");
    }

    // Removed public /v1/internal/functions/scale returns 404 on the public listener.
    let scale_payload = r#"{"tenant_id":1,"name":"no-spec","revision":1,"desired_replicas":0,"sample":{"queued":0,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":1}}"#;
    assert_eq!(
        send(
            addr,
            "POST",
            "/v1/internal/functions/scale",
            Some(ADMIN_KEY),
            Some(scale_payload),
        )
        .0,
        404
    );

    // Non-internal callers cannot post scale (401 unauth, 403 tenant key, 403 signer token).
    assert_eq!(
        send(
            internal_addr,
            "POST",
            "/internal/v1/functions/scale",
            None,
            Some(scale_payload)
        )
        .0,
        401
    );
    assert_eq!(
        send(
            internal_addr,
            "POST",
            "/internal/v1/functions/scale",
            Some(&h.key_a),
            Some(scale_payload),
        )
        .0,
        403
    );
    assert_eq!(
        send(
            internal_addr,
            "POST",
            "/internal/v1/functions/scale",
            Some(SIGNER_TOKEN),
            Some(scale_payload),
        )
        .0,
        403
    );

    // Method & route guards on /status and /internal/v1/functions/scale.
    let (st, hdrs, _) = send_raw(
        addr,
        "POST",
        "/v1/functions/no-spec/status",
        Some(&h.key_a),
        None,
    );
    assert_eq!(st, 405);
    assert_eq!(header_value(&hdrs, "allow"), Some("GET, HEAD"));

    let (st, hdrs, _) = send_raw(
        internal_addr,
        "GET",
        "/internal/v1/functions/scale",
        Some(ADMIN_KEY),
        None,
    );
    assert_eq!(st, 405);
    assert_eq!(header_value(&hdrs, "allow"), Some("POST"));

    assert_eq!(
        send(
            addr,
            "GET",
            "/v1/functions/no-spec/status/extra",
            Some(&h.key_a),
            None,
        )
        .0,
        404
    );

    // max_concurrency validation: below target_concurrency -> 400; omitted -> equals target.
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"bad-mc","spec_digest":"{SPEC_HEX_A}","target_concurrency":4,"max_concurrency":3}}"#
        )),
    );
    assert_eq!(st, 400, "body={body}");

    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"omitted-mc","spec_digest":"{SPEC_HEX_A}","target_concurrency":5}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");
    assert!(body.contains(r#""target_concurrency":5"#), "body={body}");
    assert!(body.contains(r#""max_concurrency":5"#), "body={body}");

    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/omitted-mc",
        Some(&h.key_a),
        Some(r#"{"max_concurrency":4}"#),
    );
    assert_eq!(st, 400, "body={body}");

    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/omitted-mc",
        Some(&h.key_a),
        Some(r#"{"target_concurrency":7}"#),
    );
    assert_eq!(st, 200, "body={body}");
    assert!(body.contains(r#""target_concurrency":7"#), "body={body}");
    assert!(body.contains(r#""max_concurrency":7"#), "body={body}");

    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/omitted-mc",
        Some(&h.key_a),
        Some(r#"{"max_concurrency":12}"#),
    );
    assert_eq!(st, 200, "body={body}");
    assert!(body.contains(r#""max_concurrency":12"#), "body={body}");

    // Internal discovery includes max_concurrency.
    let (st, internal) = send(
        internal_addr,
        "GET",
        "/internal/v1/functions",
        Some(ADMIN_KEY),
        None,
    );
    assert_eq!(st, 200, "body={internal}");
    assert!(
        internal.contains(r#""max_concurrency":12"#),
        "body={internal}"
    );

    // Bare runtime function creates JobKind::Function + JobRuntime::Bare + PreemptionOutcome::Terminate.
    let (st, _) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(ADMIN_KEY),
        Some(&format!(
            r#"{{"name":"bare-scale","runtime":"bare","spec_digest":"{SPEC_HEX_A}"}}"#
        )),
    );
    assert_eq!(st, 201);
    let (st, _) = h.scale(0, "bare-scale", 1, 1);
    assert_eq!(st, 200);
    let jobs = h.log.list_jobs();
    assert_eq!(jobs.len(), 1);
    let bare_req = h.log.query_job(jobs[0].job_id).create_request.unwrap();
    assert_eq!(bare_req.kind, JobKind::Function);
    assert_eq!(bare_req.runtime, JobRuntime::Bare);
    assert_eq!(bare_req.tenant_id, 0);
    assert_eq!(
        bare_req.flags.preemption_outcome(),
        Ok(PreemptionOutcome::Terminate)
    );

    // Public POST /v1/sandboxes with "kind":"function" is still refused.
    let (st, body) = send(
        addr,
        "POST",
        "/v1/sandboxes",
        Some(&h.key_a),
        Some(r#"{"kind":"function"}"#),
    );
    assert_eq!(st, 501, "body={body}");
    assert!(body.contains("unsupported_job_kind"), "body={body}");
    assert!(body.contains("function"), "body={body}");
}

fn send_notify_written(
    addr: SocketAddr,
    method: &str,
    path: &str,
    auth: Option<&str>,
    body: Option<&str>,
    written: mpsc::Sender<()>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect to API");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let auth_hdr = auth.map_or(String::new(), |a| format!("Authorization: Bearer {a}\r\n"));
    let body_str = body.unwrap_or("");
    let ct_hdr = if body.is_some() {
        "Content-Type: application/json\r\n"
    } else {
        ""
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth_hdr}{ct_hdr}\
         Accept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_str}",
        body_str.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    stream.flush().unwrap();
    let _ = written.send(());
    let mut resp = String::new();
    stream.read_to_string(&mut resp).unwrap();
    let status = resp
        .split_whitespace()
        .nth(1)
        .expect("HTTP status code")
        .parse()
        .expect("numeric status");
    let (_, resp_body) = resp.split_once("\r\n\r\n").unwrap_or(("", ""));
    (status, resp_body.to_owned())
}

fn status_revision_item(body: &str, revision: u64) -> &str {
    let trimmed = body.trim();
    let prefix = r#""revisions":["#;
    let start = trimmed.find(prefix).expect("revisions array") + prefix.len();
    let arr = trimmed[start..]
        .strip_suffix("]}")
        .expect("revisions suffix");
    let needle = format!(r#""revision":{revision}"#);
    arr.split("},{")
        .find(|item| item.contains(&needle))
        .unwrap_or_else(|| panic!("missing revision {revision} in {body}"))
}

fn extract_u64_field(item: &str, key: &str) -> u64 {
    let needle = format!(r#""{key}":"#);
    let rest = item
        .split_once(&needle)
        .unwrap_or_else(|| panic!("missing `{key}` in {item}"))
        .1;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits
        .parse()
        .unwrap_or_else(|_| panic!("non-numeric `{key}` in {item}"))
}

#[test]
fn rollback_racing_retire_waits_for_retire_and_sees_404() {
    let h = ReplicaHarness::start();
    let addr = h.api.local_addr();

    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"race-retire","spec_digest":"{SPEC_HEX_A}","min_replicas":1,"max_replicas":4}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");

    assert_eq!(h.scale(1, "race-retire", 1, 2).0, 200);
    for j in h.log.list_jobs() {
        h.place_and_ready(j.job_id);
    }

    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/race-retire",
        Some(&h.key_a),
        Some(&format!(r#"{{"spec_digest":"{SPEC_HEX_B}"}}"#)),
    );
    assert_eq!(st, 200, "body={body}");

    let (arrived1, release1) = h.worker.hold_next_terminate();
    let (arrived2, release2) = h.worker.hold_next_terminate();

    let key_retire = h.key_a.clone();
    let retire_handle = thread::spawn(move || {
        send(
            addr,
            "DELETE",
            "/v1/functions/race-retire/revisions/1",
            Some(&key_retire),
            None,
        )
    });

    // Retire holds the function lock while blocked on the first terminate reply.
    arrived1
        .recv_timeout(Duration::from_secs(5))
        .expect("retire reached first terminate");

    let (rb_sent_tx, rb_sent_rx) = mpsc::channel();
    let (rb_done_tx, rb_done_rx) = mpsc::channel();
    let key_rb = h.key_a.clone();
    let rollback_handle = thread::spawn(move || {
        let res = send_notify_written(
            addr,
            "POST",
            "/v1/functions/race-retire/rollback",
            Some(&key_rb),
            Some(r#"{"revision":1}"#),
            rb_sent_tx,
        );
        let _ = rb_done_tx.send(res);
    });

    rb_sent_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("rollback request written");
    release1.send(()).expect("release first terminate");

    arrived2
        .recv_timeout(Duration::from_secs(5))
        .expect("retire reached second terminate");
    assert!(
        rb_done_rx.try_recv().is_err(),
        "rollback must block until retire finishes"
    );
    release2.send(()).expect("release second terminate");

    let (retire_st, retire_body) = retire_handle.join().expect("retire thread");
    rollback_handle.join().expect("rollback thread");
    let (rb_st, rb_body) = rb_done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("rollback result");

    assert_eq!(retire_st, 200, "retire body={retire_body}");
    assert_eq!(rb_st, 404, "rollback body={rb_body}");

    let (st, fn_body) = send(
        addr,
        "GET",
        "/v1/functions/race-retire",
        Some(&h.key_a),
        None,
    );
    assert_eq!(st, 200, "body={fn_body}");
    assert!(fn_body.contains(r#""revision":2"#), "body={fn_body}");
    assert!(
        !fn_body.contains(r#""revision":1"#),
        "rev 1 must be retired: {fn_body}"
    );
}

#[test]
fn scale_to_zero_racing_rollback_never_leaves_current_below_min_replicas() {
    let h = ReplicaHarness::start();
    let addr = h.api.local_addr();
    let internal_addr = h.api.internal_addr();

    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"race-scale","spec_digest":"{SPEC_HEX_A}","min_replicas":2,"max_replicas":4}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");

    assert_eq!(h.scale(1, "race-scale", 1, 2).0, 200);
    for j in h.log.list_jobs() {
        h.place_and_ready(j.job_id);
    }

    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/race-scale",
        Some(&h.key_a),
        Some(&format!(r#"{{"spec_digest":"{SPEC_HEX_B}"}}"#)),
    );
    assert_eq!(st, 200, "body={body}");

    let (arrived1, release1) = h.worker.hold_next_terminate();
    let (arrived2, release2) = h.worker.hold_next_terminate();

    let scale_handle = thread::spawn(move || {
        let body = r#"{"tenant_id":1,"name":"race-scale","revision":1,"desired_replicas":0,"sample":{"queued":0,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":1700000000500}}"#;
        send(
            internal_addr,
            "POST",
            "/internal/v1/functions/scale",
            Some(ADMIN_KEY),
            Some(body),
        )
    });

    arrived1
        .recv_timeout(Duration::from_secs(5))
        .expect("scale reached first terminate");

    let (rb_sent_tx, rb_sent_rx) = mpsc::channel();
    let (rb_done_tx, rb_done_rx) = mpsc::channel();
    let key_rb = h.key_a.clone();
    let rollback_handle = thread::spawn(move || {
        let res = send_notify_written(
            addr,
            "POST",
            "/v1/functions/race-scale/rollback",
            Some(&key_rb),
            Some(r#"{"revision":1}"#),
            rb_sent_tx,
        );
        let _ = rb_done_tx.send(res);
    });

    rb_sent_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("rollback request written");
    release1.send(()).expect("release first terminate");

    arrived2
        .recv_timeout(Duration::from_secs(5))
        .expect("scale reached second terminate");
    assert!(
        rb_done_rx.try_recv().is_err(),
        "rollback must block until scale finishes"
    );
    release2.send(()).expect("release second terminate");

    let (scale_st, scale_body) = scale_handle.join().expect("scale thread");
    rollback_handle.join().expect("rollback thread");
    let (rb_st, rb_body) = rb_done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("rollback result");

    assert_eq!(scale_st, 200, "scale body={scale_body}");
    assert_eq!(rb_st, 200, "rollback body={rb_body}");

    // Immediately after both calls return (with no follow-up scale post), rev 1 is current
    // and holds at least min_replicas active replicas.
    let (st, status_body) = send(
        addr,
        "GET",
        "/v1/functions/race-scale/status",
        Some(&h.key_a),
        None,
    );
    assert_eq!(st, 200, "status={status_body}");
    let rev1 = status_revision_item(&status_body, 1);
    assert!(rev1.contains(r#""current":true"#), "rev1={rev1}");
    let desired = extract_u64_field(rev1, "desired");
    let starting = extract_u64_field(rev1, "starting");
    let ready = extract_u64_field(rev1, "ready");
    assert!(desired >= 2, "desired below min_replicas: {rev1}");
    assert!(
        starting + ready >= 2,
        "active replicas below min_replicas immediately after race: {rev1}"
    );
}

#[test]
fn patch_target_concurrency_preserves_higher_max_concurrency() {
    let (api, key_a, _) = start_api();
    let addr = api.local_addr();

    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_a),
        Some(&format!(
            r#"{{"name":"conc","spec_digest":"{SPEC_HEX_A}","target_concurrency":2,"max_concurrency":10}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");
    assert!(body.contains(r#""target_concurrency":2"#), "body={body}");
    assert!(body.contains(r#""max_concurrency":10"#), "body={body}");

    // Raising target without naming max_concurrency keeps the higher stored maximum.
    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/conc",
        Some(&key_a),
        Some(r#"{"target_concurrency":4}"#),
    );
    assert_eq!(st, 200, "body={body}");
    assert!(body.contains(r#""target_concurrency":4"#), "body={body}");
    assert!(body.contains(r#""max_concurrency":10"#), "body={body}");

    // Raising target above stored maximum lifts maximum to the new target.
    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/conc",
        Some(&key_a),
        Some(r#"{"target_concurrency":12}"#),
    );
    assert_eq!(st, 200, "body={body}");
    assert!(body.contains(r#""target_concurrency":12"#), "body={body}");
    assert!(body.contains(r#""max_concurrency":12"#), "body={body}");

    // Naming max_concurrency below target is refused with 400.
    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/conc",
        Some(&key_a),
        Some(r#"{"target_concurrency":4,"max_concurrency":3}"#),
    );
    assert_eq!(st, 400, "body={body}");

    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/conc",
        Some(&key_a),
        Some(r#"{"target_concurrency":4}"#),
    );
    assert_eq!(st, 200, "body={body}");
    assert!(body.contains(r#""max_concurrency":12"#), "body={body}");

    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/conc",
        Some(&key_a),
        Some(r#"{"max_concurrency":3}"#),
    );
    assert_eq!(st, 400, "body={body}");
}

struct DropCreateReplyProxy {
    addr: SocketAddr,
    drop_create_reply: Arc<AtomicBool>,
    dropped_replies: Arc<AtomicUsize>,
    create_attempts: Arc<AtomicUsize>,
    shorten_next_deadline: Arc<AtomicBool>,
    expire_all_creates: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl DropCreateReplyProxy {
    fn start(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind log proxy");
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let drop_create_reply = Arc::new(AtomicBool::new(false));
        let dropped_replies = Arc::new(AtomicUsize::new(0));
        let create_attempts = Arc::new(AtomicUsize::new(0));
        let shorten_next_deadline = Arc::new(AtomicBool::new(false));
        let expire_all_creates = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));

        let drop_bg = Arc::clone(&drop_create_reply);
        let count_bg = Arc::clone(&dropped_replies);
        let attempts_bg = Arc::clone(&create_attempts);
        let shorten_bg = Arc::clone(&shorten_next_deadline);
        let expired_after_bg = Arc::new(AtomicU64::new(0));
        let expire_all_bg = Arc::clone(&expire_all_creates);
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            let mut conns = Vec::new();
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut client, _)) => {
                        let drop_c = Arc::clone(&drop_bg);
                        let count_c = Arc::clone(&count_bg);
                        let attempts_c = Arc::clone(&attempts_bg);
                        let shorten_c = Arc::clone(&shorten_bg);
                        let expired_after_c = Arc::clone(&expired_after_bg);
                        let expire_all_c = Arc::clone(&expire_all_bg);
                        let stop_c = Arc::clone(&stop_bg);
                        conns.push(thread::spawn(move || {
                            let Ok(mut up) = TcpStream::connect(upstream) else {
                                return;
                            };
                            let _ = client.set_nodelay(true);
                            let _ = up.set_nodelay(true);
                            let _ = client.set_read_timeout(Some(Duration::from_millis(200)));
                            let _ = up.set_read_timeout(Some(Duration::from_secs(5)));
                            while !stop_c.load(Ordering::Acquire) {
                                let (hdr, mut msg) = match read_control_frame(&mut client) {
                                    Ok(pair) => pair,
                                    Err(RpcError::Io(e))
                                        if e.kind() == std::io::ErrorKind::WouldBlock
                                            || e.kind() == std::io::ErrorKind::TimedOut =>
                                    {
                                        continue;
                                    }
                                    Err(_) => break,
                                };
                                let is_create = matches!(msg, ControlMessage::AppendCreate { .. });
                                if let ControlMessage::AppendCreate {
                                    ref mut request,
                                    ref mut now_unix_ms,
                                    ..
                                } = msg
                                {
                                    attempts_c.fetch_add(1, Ordering::AcqRel);
                                    if expire_all_c.load(Ordering::Acquire) {
                                        *now_unix_ms = request.deadline_unix_ms.saturating_add(1);
                                    } else if shorten_c.swap(false, Ordering::AcqRel) {
                                        request.deadline_unix_ms = *now_unix_ms;
                                        expired_after_c.store(*now_unix_ms, Ordering::Release);
                                    } else {
                                        let saved = expired_after_c.load(Ordering::Acquire);
                                        if saved > 0 {
                                            *now_unix_ms =
                                                (*now_unix_ms).max(saved.saturating_add(1));
                                        }
                                    }
                                }
                                if write_control_frame(&mut up, hdr.correlation_id, &msg).is_err() {
                                    break;
                                }
                                let Ok((rhdr, reply)) = read_control_frame(&mut up) else {
                                    break;
                                };
                                if is_create && drop_c.load(Ordering::Acquire) {
                                    count_c.fetch_add(1, Ordering::AcqRel);
                                    break;
                                }
                                if write_control_frame(&mut client, rhdr.correlation_id, &reply)
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for c in conns {
                let _ = c.join();
            }
        });

        Self {
            addr,
            drop_create_reply,
            dropped_replies,
            create_attempts,
            shorten_next_deadline,
            expire_all_creates,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for DropCreateReplyProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn retried_scale_after_dropped_log_reply_deduplicates_and_tracks_job() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let log_server = LogServer::bind("127.0.0.1:0", log.clone()).expect("bind log server");
    let proxy = DropCreateReplyProxy::start(log_server.local_addr());

    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(1, "tenant-a", TenantQuotaMode::HomeShard))
        .unwrap();
    let key_a = tenants.issue_api_key(1, "k-a").unwrap().plaintext_key;

    let cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::RemoteLog(proxy.addr),
    )
    .with_api_key(Some(ADMIN_KEY.into()))
    .with_tenants(tenants);
    let api = ApiServer::start(cfg).expect("start api");
    let addr = api.local_addr();
    let internal_addr = api.internal_addr();

    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_a),
        Some(&format!(
            r#"{{"name":"retry-slot","spec_digest":"{SPEC_HEX_A}","min_replicas":0,"max_replicas":4}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");

    let scale_one = r#"{"tenant_id":1,"name":"retry-slot","revision":1,"desired_replicas":1,"sample":{"queued":1,"in_flight":0,"oldest_queued_age_ms":10,"sampled_at_unix_ms":1700000001000}}"#;

    // Intercept AppendCreate: the log commits the job, then the proxy drops the reply.
    proxy.drop_create_reply.store(true, Ordering::Release);
    let (st, err_body) = send(
        internal_addr,
        "POST",
        "/internal/v1/functions/scale",
        Some(ADMIN_KEY),
        Some(scale_one),
    );
    assert_eq!(st, 503, "expected ambiguous backend failure: {err_body}");
    assert!(proxy.dropped_replies.load(Ordering::Acquire) >= 1);
    assert_eq!(log.list_jobs().len(), 1, "log applied the first create");
    let committed_job_id = log.list_jobs()[0].job_id;

    let (st, status_before) = send(
        addr,
        "GET",
        "/v1/functions/retry-slot/status",
        Some(&key_a),
        None,
    );
    assert_eq!(st, 200, "status={status_before}");
    let rev1_before = status_revision_item(&status_before, 1);
    assert_eq!(extract_u64_field(rev1_before, "starting"), 0);
    assert_eq!(extract_u64_field(rev1_before, "ready"), 0);

    // Repeat succeeds with the same slot request id, deduplicating to the existing job.
    proxy.drop_create_reply.store(false, Ordering::Release);
    let (st, ok_body) = send(
        internal_addr,
        "POST",
        "/internal/v1/functions/scale",
        Some(ADMIN_KEY),
        Some(scale_one),
    );
    assert_eq!(st, 200, "retry body={ok_body}");
    assert!(ok_body.contains(r#""starting":1"#), "retry body={ok_body}");
    assert_eq!(
        log.list_jobs().len(),
        1,
        "retry must reuse the already-committed job, not create a duplicate"
    );

    // Confirm the tracked replica is that exact job by marking it ready in the log.
    log.append_placement(
        LeaderTerm(1),
        PlacementRecord::assigned(
            committed_job_id,
            42,
            Attempt(1),
            PlacementEpoch(1),
            0,
            0,
            1_000,
        ),
    )
    .expect("append placement");
    log.report_ready(ReadyReport {
        job_id: committed_job_id,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        ready: true,
        control_endpoint: "unix:///tmp/fn-retry-0-1.sock".into(),
        error_code: 0,
        error_message: String::new(),
    });
    let (st, status_after) = send(
        addr,
        "GET",
        "/v1/functions/retry-slot/status",
        Some(&key_a),
        None,
    );
    assert_eq!(st, 200, "status={status_after}");
    let rev1_after = status_revision_item(&status_after, 1);
    assert_eq!(extract_u64_field(rev1_after, "starting"), 0);
    assert_eq!(extract_u64_field(rev1_after, "ready"), 1);

    // Scaling to 2 advances to the next slot and creates one new job.
    let scale_two = r#"{"tenant_id":1,"name":"retry-slot","revision":1,"desired_replicas":2,"sample":{"queued":2,"in_flight":0,"oldest_queued_age_ms":10,"sampled_at_unix_ms":1700000002000}}"#;
    let (st, two_body) = send(
        internal_addr,
        "POST",
        "/internal/v1/functions/scale",
        Some(ADMIN_KEY),
        Some(scale_two),
    );
    assert_eq!(st, 200, "scale_two body={two_body}");
    assert_eq!(log.list_jobs().len(), 2);
}

#[test]
fn rollback_does_not_switch_on_quota_full_log_failure_or_missing_spec() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let log_server = LogServer::bind("127.0.0.1:0", log.clone()).expect("bind log server");
    let proxy = DropCreateReplyProxy::start(log_server.local_addr());

    let tenants = TenantRegistry::new();
    let mut rec_a = TenantRecord::new(1, "tenant-a", TenantQuotaMode::HomeShard);
    rec_a.spot = TierQuota::new(2, 100, 131_072);
    tenants.create_tenant(rec_a).unwrap();
    let key_a = tenants.issue_api_key(1, "k-a").unwrap().plaintext_key;

    let cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::RemoteLog(proxy.addr),
    )
    .with_api_key(Some(ADMIN_KEY.into()))
    .with_tenants(tenants);
    let api = ApiServer::start(cfg).expect("start api");
    let addr = api.local_addr();
    let internal_addr = api.internal_addr();

    // 1. Quota full: rev 2 holds 1 live job out of max_concurrent_jobs=2; rolling back to rev 1
    //    with min_replicas=2 creates 1 replica then hits 403 quota_exceeded and leaves rev 2 current.
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_a),
        Some(&format!(
            r#"{{"name":"quota-rb","spec_digest":"{SPEC_HEX_A}","min_replicas":2,"max_replicas":4}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");
    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/quota-rb",
        Some(&key_a),
        Some(&format!(r#"{{"spec_digest":"{SPEC_HEX_B}"}}"#)),
    );
    assert_eq!(st, 200, "body={body}");

    // Fill 1 of 2 quota slots on rev 2 (using desired=1 clamped to min_replicas=2 would hit 2,
    // so temporarily set min_replicas=1, start 1 on rev 2, then raise min_replicas=2).
    let (st, _) = send(
        addr,
        "PATCH",
        "/v1/functions/quota-rb",
        Some(&key_a),
        Some(r#"{"min_replicas":1}"#),
    );
    assert_eq!(st, 200);
    let scale_rev2 = r#"{"tenant_id":1,"name":"quota-rb","revision":2,"desired_replicas":1,"sample":{"queued":1,"in_flight":0,"oldest_queued_age_ms":5,"sampled_at_unix_ms":1700000010000}}"#;
    let (st, body) = send(
        internal_addr,
        "POST",
        "/internal/v1/functions/scale",
        Some(ADMIN_KEY),
        Some(scale_rev2),
    );
    assert_eq!(st, 200, "body={body}");
    let (st, _) = send(
        addr,
        "PATCH",
        "/v1/functions/quota-rb",
        Some(&key_a),
        Some(r#"{"min_replicas":2}"#),
    );
    assert_eq!(st, 200);

    let (st, rb_err) = send(
        addr,
        "POST",
        "/v1/functions/quota-rb/rollback",
        Some(&key_a),
        Some(r#"{"revision":1}"#),
    );
    assert_eq!(st, 403, "expected quota error: {rb_err}");
    assert!(rb_err.contains("quota_exceeded"), "body={rb_err}");
    let (st, get_body) = send(addr, "GET", "/v1/functions/quota-rb", Some(&key_a), None);
    assert_eq!(st, 200, "body={get_body}");
    assert!(
        get_body.contains(r#""revision":2"#),
        "previous revision must remain current: {get_body}"
    );
    let (st, status_body) = send(
        addr,
        "GET",
        "/v1/functions/quota-rb/status",
        Some(&key_a),
        None,
    );
    assert_eq!(st, 200, "status={status_body}");
    let rev1_status = status_revision_item(&status_body, 1);
    assert!(rev1_status.contains(r#""current":false"#), "{rev1_status}");
    assert_eq!(extract_u64_field(rev1_status, "desired"), 0);
    assert_eq!(extract_u64_field(rev1_status, "starting"), 1);

    // A second rollback with quota completely full (2/2 used) fails immediately and keeps rev 2.
    let (st, rb_err2) = send(
        addr,
        "POST",
        "/v1/functions/quota-rb/rollback",
        Some(&key_a),
        Some(r#"{"revision":1}"#),
    );
    assert_eq!(st, 403, "expected quota error: {rb_err2}");
    assert!(rb_err2.contains("quota_exceeded"), "body={rb_err2}");
    let (st, get_body) = send(addr, "GET", "/v1/functions/quota-rb", Some(&key_a), None);
    assert_eq!(st, 200);
    assert!(get_body.contains(r#""revision":2"#), "body={get_body}");

    // Free the two live jobs so subsequent sub-cases have quota headroom.
    for j in log.list_jobs() {
        log.append_placement(
            LeaderTerm(1),
            PlacementRecord::assigned(j.job_id, 42, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
        )
        .unwrap();
        log.append_exit(
            LeaderTerm(1),
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: j.job_id,
                reason: ExitReason::Exited,
                worker_id: 42,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 1_700_000_010_500,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap();
    }

    // 2. Log create failure: proxy drops create replies -> 503 and rev 2 remains current.
    let (st, _) = send(
        addr,
        "PATCH",
        "/v1/functions/quota-rb",
        Some(&key_a),
        Some(r#"{"min_replicas":1}"#),
    );
    assert_eq!(st, 200);
    proxy.drop_create_reply.store(true, Ordering::Release);
    let (st, log_err) = send(
        addr,
        "POST",
        "/v1/functions/quota-rb/rollback",
        Some(&key_a),
        Some(r#"{"revision":1}"#),
    );
    assert_eq!(st, 503, "expected log failure: {log_err}");
    proxy.drop_create_reply.store(false, Ordering::Release);
    let (st, get_body) = send(addr, "GET", "/v1/functions/quota-rb", Some(&key_a), None);
    assert_eq!(st, 200);
    assert!(
        get_body.contains(r#""revision":2"#),
        "previous revision must remain current after log failure: {get_body}"
    );

    // 3. Missing spec_digest: min_replicas=1 returns 409 without switching; min_replicas=0 succeeds.
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_a),
        Some(
            r#"{"name":"nospec-rb","image":"registry.local/nospec:v1","min_replicas":1,"max_replicas":4}"#,
        ),
    );
    assert_eq!(st, 201, "body={body}");
    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/nospec-rb",
        Some(&key_a),
        Some(&format!(r#"{{"spec_digest":"{SPEC_HEX_B}"}}"#)),
    );
    assert_eq!(st, 200, "body={body}");

    let (st, err_409) = send(
        addr,
        "POST",
        "/v1/functions/nospec-rb/rollback",
        Some(&key_a),
        Some(r#"{"revision":1}"#),
    );
    assert_eq!(st, 409, "expected 409 missing_spec_digest: {err_409}");
    assert!(err_409.contains("missing_spec_digest"), "body={err_409}");
    let (st, get_body) = send(addr, "GET", "/v1/functions/nospec-rb", Some(&key_a), None);
    assert_eq!(st, 200);
    assert!(
        get_body.contains(r#""revision":2"#),
        "rev 2 must remain current after 409: {get_body}"
    );

    let (st, _) = send(
        addr,
        "PATCH",
        "/v1/functions/nospec-rb",
        Some(&key_a),
        Some(r#"{"min_replicas":0}"#),
    );
    assert_eq!(st, 200);
    let (st, ok_body) = send(
        addr,
        "POST",
        "/v1/functions/nospec-rb/rollback",
        Some(&key_a),
        Some(r#"{"revision":1}"#),
    );
    assert_eq!(st, 200, "body={ok_body}");
    assert!(ok_body.contains(r#""revision":1"#), "body={ok_body}");
    let (st, get_body) = send(addr, "GET", "/v1/functions/nospec-rb", Some(&key_a), None);
    assert_eq!(st, 200);
    assert!(get_body.contains(r#""revision":1"#), "body={get_body}");
}

#[test]
fn dedup_to_exited_replica_advances_slot_and_creates_live_replacement() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let log_server = LogServer::bind("127.0.0.1:0", log.clone()).expect("bind log server");
    let proxy = DropCreateReplyProxy::start(log_server.local_addr());

    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(1, "tenant-a", TenantQuotaMode::HomeShard))
        .unwrap();
    let key_a = tenants.issue_api_key(1, "k-a").unwrap().plaintext_key;

    let cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::RemoteLog(proxy.addr),
    )
    .with_api_key(Some(ADMIN_KEY.into()))
    .with_tenants(tenants);
    let api = ApiServer::start(cfg).expect("start api");
    let addr = api.local_addr();
    let internal_addr = api.internal_addr();

    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_a),
        Some(&format!(
            r#"{{"name":"exited-dedup","spec_digest":"{SPEC_HEX_A}","min_replicas":0,"max_replicas":4}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");

    let scale_one = r#"{"tenant_id":1,"name":"exited-dedup","revision":1,"desired_replicas":1,"sample":{"queued":1,"in_flight":0,"oldest_queued_age_ms":10,"sampled_at_unix_ms":1700000020000}}"#;

    // First create commits job 0:1 in the log, then the proxy drops the reply.
    proxy.drop_create_reply.store(true, Ordering::Release);
    let (st, err_body) = send(
        internal_addr,
        "POST",
        "/internal/v1/functions/scale",
        Some(ADMIN_KEY),
        Some(scale_one),
    );
    assert_eq!(st, 503, "expected dropped-reply 503: {err_body}");
    assert_eq!(log.list_jobs().len(), 1);
    let exited_job = log.list_jobs()[0].job_id;

    // The committed job exits before the retry arrives.
    log.append_placement(
        LeaderTerm(1),
        PlacementRecord::assigned(exited_job, 42, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
    )
    .unwrap();
    log.append_exit(
        LeaderTerm(1),
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id: exited_job,
            reason: ExitReason::Exited,
            worker_id: 42,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 1_700_000_020_100,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
    )
    .unwrap();

    // Retry hits dedup on the exited job, skips that slot, and spawns a fresh live job.
    proxy.drop_create_reply.store(false, Ordering::Release);
    let (st, ok_body) = send(
        internal_addr,
        "POST",
        "/internal/v1/functions/scale",
        Some(ADMIN_KEY),
        Some(scale_one),
    );
    assert_eq!(st, 200, "retry body={ok_body}");
    assert_eq!(extract_u64_field(&ok_body, "starting"), 1, "body={ok_body}");
    assert_eq!(extract_u64_field(&ok_body, "ready"), 0, "body={ok_body}");

    let jobs = log.list_jobs();
    assert_eq!(jobs.len(), 2, "expected exited job + fresh replacement");
    let live_job = jobs[1].job_id;
    assert_ne!(live_job, exited_job);

    // Confirm the single tracked replica is the replacement job.
    log.append_placement(
        LeaderTerm(1),
        PlacementRecord::assigned(live_job, 42, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
    )
    .unwrap();
    log.report_ready(ReadyReport {
        job_id: live_job,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        ready: true,
        control_endpoint: "unix:///tmp/fn-exited-dedup-0-2.sock".into(),
        error_code: 0,
        error_message: String::new(),
    });
    let (st, status_body) = send(
        addr,
        "GET",
        "/v1/functions/exited-dedup/status",
        Some(&key_a),
        None,
    );
    assert_eq!(st, 200, "status={status_body}");
    let rev1 = status_revision_item(&status_body, 1);
    assert_eq!(extract_u64_field(rev1, "starting"), 0);
    assert_eq!(extract_u64_field(rev1, "ready"), 1);
}

#[test]
fn expired_slot_request_id_advances_slot_and_bounds_retries() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let log_server = LogServer::bind("127.0.0.1:0", log.clone()).expect("bind log server");
    let proxy = DropCreateReplyProxy::start(log_server.local_addr());

    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(1, "tenant-a", TenantQuotaMode::HomeShard))
        .unwrap();
    let key_a = tenants.issue_api_key(1, "k-a").unwrap().plaintext_key;

    let cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::RemoteLog(proxy.addr),
    )
    .with_api_key(Some(ADMIN_KEY.into()))
    .with_tenants(tenants);
    let api = ApiServer::start(cfg).expect("start api");
    let addr = api.local_addr();
    let internal_addr = api.internal_addr();

    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_a),
        Some(&format!(
            r#"{{"name":"expired-slot","spec_digest":"{SPEC_HEX_A}","min_replicas":0,"max_replicas":4}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");

    let scale_one = r#"{"tenant_id":1,"name":"expired-slot","revision":1,"desired_replicas":1,"sample":{"queued":1,"in_flight":0,"oldest_queued_age_ms":10,"sampled_at_unix_ms":1700000030000}}"#;

    // Commit slot 0 with deadline == now_unix_ms and drop the reply so the retry expires in ShardLog.
    proxy.shorten_next_deadline.store(true, Ordering::Release);
    proxy.drop_create_reply.store(true, Ordering::Release);
    let (st, err_body) = send(
        internal_addr,
        "POST",
        "/internal/v1/functions/scale",
        Some(ADMIN_KEY),
        Some(scale_one),
    );
    assert_eq!(st, 503, "expected dropped-reply 503: {err_body}");
    assert_eq!(log.list_jobs().len(), 1);
    let expired_job = log.list_jobs()[0].job_id;

    // Retry: proxy advances now_unix_ms past slot 0's deadline, so ShardLog answers RequestExpired
    // for slot 0 and accepts slot 1 with a fresh request id.
    proxy.drop_create_reply.store(false, Ordering::Release);
    let (st, ok_body) = send(
        internal_addr,
        "POST",
        "/internal/v1/functions/scale",
        Some(ADMIN_KEY),
        Some(scale_one),
    );
    assert_eq!(st, 200, "retry after expiry must succeed: {ok_body}");
    assert_eq!(extract_u64_field(&ok_body, "starting"), 1, "body={ok_body}");
    let jobs = log.list_jobs();
    assert_eq!(jobs.len(), 2);
    let fresh_job = jobs[1].job_id;
    assert_ne!(fresh_job, expired_job);

    log.append_placement(
        LeaderTerm(1),
        PlacementRecord::assigned(fresh_job, 42, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
    )
    .unwrap();
    log.report_ready(ReadyReport {
        job_id: fresh_job,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        ready: true,
        control_endpoint: "unix:///tmp/fn-expired-0-2.sock".into(),
        error_code: 0,
        error_message: String::new(),
    });
    let (st, status_body) = send(
        addr,
        "GET",
        "/v1/functions/expired-slot/status",
        Some(&key_a),
        None,
    );
    assert_eq!(st, 200, "status={status_body}");
    let rev1 = status_revision_item(&status_body, 1);
    assert_eq!(extract_u64_field(rev1, "starting"), 0);
    assert_eq!(extract_u64_field(rev1, "ready"), 1);

    // Pathological continuous expiry stops at count + MAX_REPLICA_SLOT_SKIPS (1 + 8 = 9) with 503.
    let attempts_before = proxy.create_attempts.load(Ordering::Acquire);
    proxy.expire_all_creates.store(true, Ordering::Release);
    let scale_two = r#"{"tenant_id":1,"name":"expired-slot","revision":1,"desired_replicas":2,"sample":{"queued":2,"in_flight":0,"oldest_queued_age_ms":10,"sampled_at_unix_ms":1700000031000}}"#;
    let (st, bound_body) = send(
        internal_addr,
        "POST",
        "/internal/v1/functions/scale",
        Some(ADMIN_KEY),
        Some(scale_two),
    );
    assert_eq!(st, 503, "expected bounded 503: {bound_body}");
    assert!(
        bound_body.contains("replica_spawn_exhausted"),
        "body={bound_body}"
    );
    assert_eq!(
        proxy.create_attempts.load(Ordering::Acquire) - attempts_before,
        9,
        "expected exactly count(1) + MAX_REPLICA_SLOT_SKIPS(8) attempts"
    );
}

#[test]
fn rollback_composes_with_exited_dedup_and_expired_slot() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let log_server = LogServer::bind("127.0.0.1:0", log.clone()).expect("bind log server");
    let proxy = DropCreateReplyProxy::start(log_server.local_addr());

    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(1, "tenant-a", TenantQuotaMode::HomeShard))
        .unwrap();
    let key_a = tenants.issue_api_key(1, "k-a").unwrap().plaintext_key;

    let cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::RemoteLog(proxy.addr),
    )
    .with_api_key(Some(ADMIN_KEY.into()))
    .with_tenants(tenants);
    let api = ApiServer::start(cfg).expect("start api");
    let addr = api.local_addr();

    // Create rev 1 (min_replicas=1) and deploy rev 2.
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_a),
        Some(&format!(
            r#"{{"name":"compose-rb","spec_digest":"{SPEC_HEX_A}","min_replicas":1,"max_replicas":4}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");
    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/compose-rb",
        Some(&key_a),
        Some(&format!(r#"{{"spec_digest":"{SPEC_HEX_B}"}}"#)),
    );
    assert_eq!(st, 200, "body={body}");

    // Drop rev 1 slot 0 reply on a failed rollback, then exit that committed job.
    proxy.drop_create_reply.store(true, Ordering::Release);
    let (st, _) = send(
        addr,
        "POST",
        "/v1/functions/compose-rb/rollback",
        Some(&key_a),
        Some(r#"{"revision":1}"#),
    );
    assert_eq!(st, 503);
    assert_eq!(log.list_jobs().len(), 1);
    let rev1_exited = log.list_jobs()[0].job_id;
    log.append_placement(
        LeaderTerm(1),
        PlacementRecord::assigned(rev1_exited, 42, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
    )
    .unwrap();
    log.append_exit(
        LeaderTerm(1),
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id: rev1_exited,
            reason: ExitReason::Exited,
            worker_id: 42,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 1_700_000_040_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
    )
    .unwrap();

    // Retrying rollback to rev 1 skips the exited dedup slot, creates a live job, and switches.
    proxy.drop_create_reply.store(false, Ordering::Release);
    let (st, rb1_body) = send(
        addr,
        "POST",
        "/v1/functions/compose-rb/rollback",
        Some(&key_a),
        Some(r#"{"revision":1}"#),
    );
    assert_eq!(st, 200, "rb1 body={rb1_body}");
    assert!(rb1_body.contains(r#""revision":1"#), "body={rb1_body}");
    assert_eq!(log.list_jobs().len(), 2);
    let rev1_live = log.list_jobs()[1].job_id;
    assert_ne!(rev1_live, rev1_exited);
    let (st, status1) = send(
        addr,
        "GET",
        "/v1/functions/compose-rb/status",
        Some(&key_a),
        None,
    );
    assert_eq!(st, 200, "status={status1}");
    let r1 = status_revision_item(&status1, 1);
    assert!(r1.contains(r#""current":true"#), "{r1}");
    assert_eq!(extract_u64_field(r1, "starting"), 1);

    // Drop rev 2 slot 0 with shortened deadline, then retry rollback to rev 2 after expiry.
    proxy.shorten_next_deadline.store(true, Ordering::Release);
    proxy.drop_create_reply.store(true, Ordering::Release);
    let (st, _) = send(
        addr,
        "POST",
        "/v1/functions/compose-rb/rollback",
        Some(&key_a),
        Some(r#"{"revision":2}"#),
    );
    assert_eq!(st, 503);
    assert_eq!(log.list_jobs().len(), 3);
    let rev2_expired = log.list_jobs()[2].job_id;

    proxy.drop_create_reply.store(false, Ordering::Release);
    let (st, rb2_body) = send(
        addr,
        "POST",
        "/v1/functions/compose-rb/rollback",
        Some(&key_a),
        Some(r#"{"revision":2}"#),
    );
    assert_eq!(st, 200, "rb2 body={rb2_body}");
    assert!(rb2_body.contains(r#""revision":2"#), "body={rb2_body}");
    assert_eq!(log.list_jobs().len(), 4);
    let rev2_live = log.list_jobs()[3].job_id;
    assert_ne!(rev2_live, rev2_expired);
    let (st, status2) = send(
        addr,
        "GET",
        "/v1/functions/compose-rb/status",
        Some(&key_a),
        None,
    );
    assert_eq!(st, 200, "status={status2}");
    let r2 = status_revision_item(&status2, 2);
    assert!(r2.contains(r#""current":true"#), "{r2}");
    assert_eq!(extract_u64_field(r2, "starting"), 1);
}
