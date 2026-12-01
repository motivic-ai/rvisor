#![forbid(unsafe_code)]

//! Integration tests for `/v1/functions*` pool CRUD and `GET /v1/internal/functions`
//! admin discovery (Roadmap Step 4; Part of #216 / #210 / #538).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, TenantQuotaMode, TenantRecord, TenantRegistry,
};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::LeaderTerm;

const ADMIN_KEY: &str = "functions-admin-secret";
const SIGNER_TOKEN: &str = "functions-signer-secret";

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
        Some(r#"{"name":"infer","image":"registry.local/infer:v1","queue_object_id":77}"#),
    );
    assert_eq!(st, 201, "body={body}");
    assert!(body.contains(r#""name":"infer""#), "body={body}");
    assert!(body.contains(r#""tenant_id":1"#), "body={body}");
    assert!(body.contains(r#""queue_object_id":77"#), "body={body}");
    assert!(body.contains(r#""shape_class":0"#), "body={body}");
    assert!(body.contains(r#""cpu_millis":1000"#), "body={body}");
    assert!(body.contains(r#""memory_mib":512"#), "body={body}");
    assert!(body.contains(r#""tier":"spot""#), "body={body}");
    assert!(body.contains(r#""runtime":"rvisor""#), "body={body}");
    assert!(body.contains(r#""target_concurrency":1"#), "body={body}");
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

    // GET /v1/functions/infer
    let (st, body) = send(addr, "GET", "/v1/functions/infer", Some(&key_a), None);
    assert_eq!(st, 200, "body={body}");
    assert!(body.contains(r#""name":"infer""#), "body={body}");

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
                "queue_object_id":88,
                "shape_class":3,
                "cpu_millis":2000,
                "memory_mib":2048,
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
    assert!(body.contains(r#""queue_object_id":88"#), "body={body}");
    assert!(body.contains(r#""shape_class":3"#), "body={body}");
    assert!(body.contains(r#""cpu_millis":2000"#), "body={body}");
    assert!(body.contains(r#""memory_mib":2048"#), "body={body}");
    assert!(body.contains(r#""tier":"on-demand""#), "body={body}");
    assert!(body.contains(r#""target_concurrency":4"#), "body={body}");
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

    // DELETE /v1/functions/infer
    let (st, body) = send(addr, "DELETE", "/v1/functions/infer", Some(&key_a), None);
    assert_eq!(st, 200, "body={body}");
    assert!(body.contains(r#""deleted":true"#), "body={body}");
    assert!(body.contains(r#""name":"infer""#), "body={body}");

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
        Some(r#"{"name":"infer","image":"img-a","queue_object_id":101}"#),
    );
    assert_eq!(st, 201, "body={body}");
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_b),
        Some(r#"{"name":"infer","image":"img-b","queue_object_id":202}"#),
    );
    assert_eq!(st, 201, "body={body}");

    // Tenant A creates "only-a".
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_a),
        Some(r#"{"name":"only-a","image":"img-only-a","queue_object_id":103}"#),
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
        Some(r#"{"name":"spoof","tenant_id":1,"image":"img","queue_object_id":104}"#),
    );
    assert_eq!(st, 403, "body={body}");

    // GET /v1/functions returns only caller's own pools.
    let (st, body_a) = send(addr, "GET", "/v1/functions", Some(&key_a), None);
    assert_eq!(st, 200, "body={body_a}");
    assert!(body_a.contains(r#""queue_object_id":101"#), "body={body_a}");
    assert!(body_a.contains(r#""name":"only-a""#), "body={body_a}");
    assert!(
        !body_a.contains(r#""queue_object_id":202"#),
        "body={body_a}"
    );

    let (st, body_b) = send(addr, "GET", "/v1/functions", Some(&key_b), None);
    assert_eq!(st, 200, "body={body_b}");
    assert!(body_b.contains(r#""queue_object_id":202"#), "body={body_b}");
    assert!(!body_b.contains(r#""name":"only-a""#), "body={body_b}");
    assert!(
        !body_b.contains(r#""queue_object_id":101"#),
        "body={body_b}"
    );

    // Admin sees all pools sorted by (tenant_id, name), and can filter/inspect by ?tenant_id=.
    let (st, admin_all) = send(addr, "GET", "/v1/functions", Some(ADMIN_KEY), None);
    assert_eq!(st, 200, "body={admin_all}");
    let pos_101 = admin_all
        .find(r#""queue_object_id":101"#)
        .expect("tenant 1 infer");
    let pos_103 = admin_all
        .find(r#""queue_object_id":103"#)
        .expect("tenant 1 only-a");
    let pos_202 = admin_all
        .find(r#""queue_object_id":202"#)
        .expect("tenant 2 infer");
    assert!(
        pos_101 < pos_103 && pos_103 < pos_202,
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
        admin_t2.contains(r#""queue_object_id":202"#)
            && !admin_t2.contains(r#""queue_object_id":101"#),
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

    // Unauthenticated gets 401 on public & internal routes.
    let (st, _) = send(addr, "GET", "/v1/functions", None, None);
    assert_eq!(st, 401);
    let (st, _) = send(
        addr,
        "POST",
        "/v1/functions",
        None,
        Some(r#"{"name":"unauth","image":"img","queue_object_id":1}"#),
    );
    assert_eq!(st, 401);
    let (st, _) = send(addr, "GET", "/v1/internal/functions", None, None);
    assert_eq!(st, 401);

    // Scoped ingress signer token gets 403 on both /v1/functions and /v1/internal/functions.
    let (st, _) = send(addr, "GET", "/v1/functions", Some(SIGNER_TOKEN), None);
    assert_eq!(st, 403);
    let (st, _) = send(
        addr,
        "GET",
        "/v1/internal/functions",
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
        Some(r#"{"name":"bare-fn","runtime":"bare","image":"img","queue_object_id":10}"#),
    );
    assert_eq!(st, 403, "body={body}");
    assert!(body.contains("forbidden_runtime"), "body={body}");

    // Admin requesting runtime: "bare" gets 201 (defaults to tenant_id 0).
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(ADMIN_KEY),
        Some(r#"{"name":"bare-fn","runtime":"bare","image":"img","queue_object_id":10}"#),
    );
    assert_eq!(st, 201, "body={body}");
    assert!(body.contains(r#""tenant_id":0"#), "body={body}");
    assert!(body.contains(r#""runtime":"bare""#), "body={body}");

    // Create pools for tenant A and tenant B.
    let (st, _) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_a),
        Some(r#"{"name":"fn-a","image":"img-a","queue_object_id":20}"#),
    );
    assert_eq!(st, 201);
    let (st, _) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_b),
        Some(r#"{"name":"fn-b","spec_digest":"sha256:abcd","queue_object_id":30}"#),
    );
    assert_eq!(st, 201);

    // GET /v1/internal/functions: 403 for tenant key, 200 with all tenants' pools for admin.
    let (st, _) = send(addr, "GET", "/v1/internal/functions", Some(&key_a), None);
    assert_eq!(st, 403);

    let (st, body) = send(addr, "GET", "/v1/internal/functions", Some(ADMIN_KEY), None);
    assert_eq!(st, 200, "body={body}");
    assert!(body.contains(r#""name":"bare-fn""#), "body={body}");
    assert!(body.contains(r#""name":"fn-a""#), "body={body}");
    assert!(body.contains(r#""name":"fn-b""#), "body={body}");
    assert!(body.contains(r#""queue_object_id":10"#), "body={body}");
    assert!(body.contains(r#""queue_object_id":20"#), "body={body}");
    assert!(body.contains(r#""queue_object_id":30"#), "body={body}");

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
        open_api.local_addr(),
        "GET",
        "/v1/internal/functions",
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
        r#"{"name":"","image":"img","queue_object_id":1}"#.to_owned(),
        r#"{"name":"-bad","image":"img","queue_object_id":1}"#.to_owned(),
        r#"{"name":"bad-","image":"img","queue_object_id":1}"#.to_owned(),
        r#"{"name":"BadUpper","image":"img","queue_object_id":1}"#.to_owned(),
        r#"{"name":"bad_under","image":"img","queue_object_id":1}"#.to_owned(),
        format!(r#"{{"name":"{long_name}","image":"img","queue_object_id":1}}"#),
        // queue_object_id == 0
        r#"{"name":"ok","image":"img","queue_object_id":0}"#.to_owned(),
        // min_replicas > max_replicas
        r#"{"name":"ok","image":"img","queue_object_id":1,"min_replicas":5,"max_replicas":4}"#
            .to_owned(),
        // target_concurrency == 0
        r#"{"name":"ok","image":"img","queue_object_id":1,"target_concurrency":0}"#.to_owned(),
        // stale_after_ms == 0
        r#"{"name":"ok","image":"img","queue_object_id":1,"stale_after_ms":0}"#.to_owned(),
        // scaleup_window_ms > 3_600_000
        r#"{"name":"ok","image":"img","queue_object_id":1,"scaleup_window_ms":3600001}"#.to_owned(),
        // scaledown_window_ms > 3_600_000
        r#"{"name":"ok","image":"img","queue_object_id":1,"scaledown_window_ms":3600001}"#
            .to_owned(),
        // queue_age_target_ms == 0
        r#"{"name":"ok","image":"img","queue_object_id":1,"queue_age_target_ms":0}"#.to_owned(),
        // Neither image nor spec_digest
        r#"{"name":"ok","queue_object_id":1}"#.to_owned(),
        // Empty image without spec_digest
        r#"{"name":"ok","image":"   ","queue_object_id":1}"#.to_owned(),
        // cpu_millis == 0 / memory_mib == 0
        r#"{"name":"ok","image":"img","queue_object_id":1,"cpu_millis":0}"#.to_owned(),
        r#"{"name":"ok","image":"img","queue_object_id":1,"memory_mib":0}"#.to_owned(),
        // Invalid tier / runtime
        r#"{"name":"ok","image":"img","queue_object_id":1,"tier":"gold"}"#.to_owned(),
        r#"{"name":"ok","image":"img","queue_object_id":1,"runtime":"vm"}"#.to_owned(),
    ];

    for payload in &bad_payloads {
        let (st, body) = send(addr, "POST", "/v1/functions", Some(&key_a), Some(payload));
        assert_eq!(st, 400, "expected 400 for payload={payload}, body={body}");
    }

    // Create valid pool, then duplicate returns 409.
    let valid = r#"{"name":"dup-fn","image":"img","queue_object_id":9}"#;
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
        ("on-demand", "rvisor"),
        ("spot", "rvisor"),
        ("batch", "rvisor"),
        ("spot", "bare"),
        ("on-demand", "bare"),
        ("batch", "bare"),
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("rt-{idx}");
        let payload = format!(
            r#"{{"name":"{name}","spec_digest":"sha256:000{idx}","queue_object_id":{},"tier":"{tier}","runtime":"{runtime}"}}"#,
            idx + 1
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

    // 1. Create -> revision 1, next_revision 2, revisions has one current entry.
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key_a),
        Some(
            r#"{
                "name":"rev-fn",
                "image":"registry.local/rev:v1",
                "queue_object_id":1001,
                "min_replicas":2,
                "max_replicas":10,
                "buffer_replicas":1
            }"#,
        ),
    );
    assert_eq!(st, 201, "body={body}");
    assert!(body.contains(r#""revision":1"#), "body={body}");
    assert!(body.contains(r#""next_revision":2"#), "body={body}");
    assert!(
        body.contains(r#""revisions":[{"created_at_unix_ms":"#),
        "body={body}"
    );
    assert!(body.contains(r#""current":true"#), "body={body}");

    // GET /v1/functions/rev-fn and GET /v1/functions include revision, next_revision, revisions.
    let (st, get_body) = send(addr, "GET", "/v1/functions/rev-fn", Some(&key_a), None);
    assert_eq!(st, 200, "body={get_body}");
    assert!(get_body.contains(r#""revision":1"#), "body={get_body}");
    assert!(get_body.contains(r#""next_revision":2"#), "body={get_body}");
    assert!(get_body.contains(r#""current":true"#), "body={get_body}");

    let (st, list_body) = send(addr, "GET", "/v1/functions", Some(&key_a), None);
    assert_eq!(st, 200, "body={list_body}");
    assert!(list_body.contains(r#""revision":1"#), "body={list_body}");
    assert!(
        list_body.contains(r#""next_revision":2"#),
        "body={list_body}"
    );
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
    assert!(body.contains(r#""next_revision":2"#), "body={body}");
    assert!(body.contains(r#""min_replicas":3"#), "body={body}");
    assert!(body.contains(r#""buffer_replicas":2"#), "body={body}");

    // 3. Patch with a new image but the same queue -> 400, nothing changed.
    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/rev-fn",
        Some(&key_a),
        Some(r#"{"image":"registry.local/rev:v2"}"#),
    );
    assert_eq!(st, 400, "body={body}");
    assert!(body.contains("queue_object_id"), "body={body}");
    assert!(body.contains("revision 1"), "body={body}");
    let (st, check) = send(addr, "GET", "/v1/functions/rev-fn", Some(&key_a), None);
    assert_eq!(st, 200);
    assert!(check.contains(r#""revision":1"#), "body={check}");
    assert!(
        check.contains(r#""image":"registry.local/rev:v1""#),
        "body={check}"
    );

    // 4. expected_revision: stale or scaling-only -> 409 revision_conflict, nothing changed.
    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/rev-fn",
        Some(&key_a),
        Some(r#"{"image":"registry.local/rev:v2","queue_object_id":1002,"expected_revision":3}"#),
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

    // 5. Patch with new image, new queue, matching expected_revision (2) -> revision 2; rev 1 remembered.
    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/rev-fn",
        Some(&key_a),
        Some(r#"{"image":"registry.local/rev:v2","queue_object_id":1002,"expected_revision":2}"#),
    );
    assert_eq!(st, 200, "body={body}");
    assert!(body.contains(r#""revision":2"#), "body={body}");
    assert!(body.contains(r#""next_revision":3"#), "body={body}");
    assert!(body.contains(r#""queue_object_id":1002"#), "body={body}");
    // Both revisions appear sorted ascending in `revisions`.
    let pos_q1 = body
        .find(r#""queue_object_id":1001"#)
        .expect("rev 1 remembered");
    let pos_rev2_entry = body[pos_q1..]
        .find(r#""queue_object_id":1002"#)
        .expect("rev 2 entry after rev 1");
    assert!(pos_rev2_entry > 0, "body={body}");

    // Reusing queue of remembered revision 1 -> 400, nothing changed.
    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/rev-fn",
        Some(&key_a),
        Some(r#"{"image":"registry.local/rev:v3","queue_object_id":1001}"#),
    );
    assert_eq!(st, 400, "body={body}");
    assert!(body.contains("revision 1"), "body={body}");
    let (st, check) = send(addr, "GET", "/v1/functions/rev-fn", Some(&key_a), None);
    assert_eq!(st, 200);
    assert!(check.contains(r#""revision":2"#), "body={check}");

    // 6. Internal discovery lists both revisions with the right queues; remembered one has
    //    min_replicas 0, buffer_replicas 0, current false.
    let (st, internal) = send(addr, "GET", "/v1/internal/functions", Some(ADMIN_KEY), None);
    assert_eq!(st, 200, "body={internal}");
    let parts = internal_function_items(&internal);
    assert_eq!(parts.len(), 2, "expected 2 revision items, body={internal}");
    let current_item = parts
        .iter()
        .find(|p| p.contains(r#""revision":2"#))
        .expect("rev 2 item");
    assert!(current_item.contains(r#""current":true"#), "{current_item}");
    assert!(
        current_item.contains(r#""queue_object_id":1002"#),
        "{current_item}"
    );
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
    assert!(
        draining_item.contains(r#""queue_object_id":1001"#),
        "{draining_item}"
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

    // 8. Rollback 2 -> 1: record shows revision 1 and queue 1001; rev 2 remembered;
    //    scaling settings preserved; next_revision is 3.
    let (st, rb_body) = send(
        addr,
        "POST",
        "/v1/functions/rev-fn/rollback",
        Some(&key_a),
        Some(r#"{"revision":1}"#),
    );
    assert_eq!(st, 200, "body={rb_body}");
    assert!(rb_body.contains(r#""revision":1"#), "body={rb_body}");
    assert!(rb_body.contains(r#""next_revision":3"#), "body={rb_body}");
    assert!(
        rb_body.contains(r#""queue_object_id":1001"#),
        "body={rb_body}"
    );
    assert!(
        rb_body.contains(r#""image":"registry.local/rev:v1""#),
        "body={rb_body}"
    );
    assert!(rb_body.contains(r#""min_replicas":3"#), "body={rb_body}");
    assert!(rb_body.contains(r#""buffer_replicas":2"#), "body={rb_body}");
    assert!(
        rb_body.contains(r#""queue_object_id":1002"#),
        "rev 2 should remain remembered: {rb_body}"
    );

    // Internal discovery after rollback flips current/min_replicas/buffer_replicas between rev 1 and 2.
    let (st, internal_rb) = send(addr, "GET", "/v1/internal/functions", Some(ADMIN_KEY), None);
    assert_eq!(st, 200, "body={internal_rb}");
    let rb_parts = internal_function_items(&internal_rb);
    assert_eq!(rb_parts.len(), 2, "body={internal_rb}");
    let rb_rev1 = rb_parts
        .iter()
        .find(|p| p.contains(r#""revision":1"#))
        .expect("rev 1 after rollback");
    assert!(rb_rev1.contains(r#""current":true"#), "{rb_rev1}");
    assert!(rb_rev1.contains(r#""min_replicas":3"#), "{rb_rev1}");
    assert!(rb_rev1.contains(r#""buffer_replicas":2"#), "{rb_rev1}");
    let rb_rev2 = rb_parts
        .iter()
        .find(|p| p.contains(r#""revision":2"#))
        .expect("rev 2 after rollback");
    assert!(rb_rev2.contains(r#""current":false"#), "{rb_rev2}");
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

    // Later new revision after rollback is 3, not 2 (and matches next_revision).
    let (st, v3_body) = send(
        addr,
        "PATCH",
        "/v1/functions/rev-fn",
        Some(&key_a),
        Some(r#"{"image":"registry.local/rev:v3","queue_object_id":1003,"expected_revision":3}"#),
    );
    assert_eq!(st, 200, "body={v3_body}");
    assert!(v3_body.contains(r#""revision":3"#), "body={v3_body}");
    assert!(v3_body.contains(r#""next_revision":4"#), "body={v3_body}");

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

    // Changing only spec_digest triggers a new revision (refused without a new queue, succeeds with one).
    let (st, _) = send(
        addr,
        "PATCH",
        "/v1/functions/rev-fn",
        Some(&key_a),
        Some(r#"{"spec_digest":"sha256:rev4"}"#),
    );
    assert_eq!(st, 400);
    let (st, v4_body) = send(
        addr,
        "PATCH",
        "/v1/functions/rev-fn",
        Some(&key_a),
        Some(r#"{"spec_digest":"sha256:rev4","queue_object_id":1004}"#),
    );
    assert_eq!(st, 200, "body={v4_body}");
    assert!(v4_body.contains(r#""revision":4"#), "body={v4_body}");
    assert!(
        v4_body.contains(r#""spec_digest":"sha256:rev4""#),
        "body={v4_body}"
    );
    assert!(
        v4_body.contains(r#""image":"registry.local/rev:v3""#),
        "body={v4_body}"
    );

    // Changing only queue_object_id creates a new revision, and a retired revision's queue (1002)
    // may be reused.
    let (st, v5_body) = send(
        addr,
        "PATCH",
        "/v1/functions/rev-fn",
        Some(&key_a),
        Some(r#"{"queue_object_id":1002}"#),
    );
    assert_eq!(st, 200, "body={v5_body}");
    assert!(v5_body.contains(r#""revision":5"#), "body={v5_body}");
    assert!(
        v5_body.contains(r#""queue_object_id":1002"#),
        "body={v5_body}"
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
    // Currently rev-fn has 4 retained revisions (1, 3, 4, 5); create 12 more -> 16 total.
    for i in 0..12u64 {
        let q = 2000 + i;
        let payload = format!(r#"{{"image":"registry.local/rev:c{i}","queue_object_id":{q}}}"#);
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
        Some(r#"{"image":"registry.local/rev:too-many","queue_object_id":9999}"#),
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
        Some(r#"{"name":"rev-fn","image":"registry.local/rev:v1","queue_object_id":1001}"#),
    );
    assert_eq!(st, 201);
    let (st, _) = send(
        addr,
        "PATCH",
        "/v1/functions/rev-fn",
        Some(&key_a),
        Some(r#"{"image":"registry.local/rev:v2","queue_object_id":1002}"#),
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
