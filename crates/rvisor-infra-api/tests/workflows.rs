#![forbid(unsafe_code)]

//! Integration tests for Step 4 `/v1/workflows` CRUD, durable step-state run tracking,
//! tenant isolation, and `/v1/internal/workflows` admin discovery.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, MAX_DESCRIPTION_LEN, MAX_STEP_ERROR_LEN,
    MAX_WORKFLOWS_PER_TENANT, TenantQuotaMode, TenantRecord, TenantRegistry,
};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::LeaderTerm;

const ADMIN_KEY: &str = "workflows-admin-key-01";
const TENANT_A: u64 = 10;
const TENANT_B: u64 = 20;
const KEY_A: &str = "workflows-tenant-a-key";
const KEY_B: &str = "workflows-tenant-b-key";

fn start_server() -> ApiServer {
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(
            TENANT_A,
            "tenant-a",
            TenantQuotaMode::HomeShard,
        ))
        .expect("create tenant A");
    tenants
        .create_tenant(TenantRecord::new(
            TENANT_B,
            "tenant-b",
            TenantQuotaMode::HomeShard,
        ))
        .expect("create tenant B");
    tenants
        .register_api_key(TENANT_A, "key-a", KEY_A)
        .expect("insert key A");
    tenants
        .register_api_key(TENANT_B, "key-b", KEY_B)
        .expect("insert key B");

    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let cfg = ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
        .with_api_key(Some(ADMIN_KEY.to_owned()))
        .with_tenants(tenants);
    ApiServer::start(cfg).expect("start api server")
}

fn start_unconfigured_auth_server() -> ApiServer {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let cfg = ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log));
    ApiServer::start(cfg).expect("start open api server")
}

fn http_req_with_headers(
    addr: SocketAddr,
    token: Option<&str>,
    extra_headers: &[(&str, &str)],
    method: &str,
    path: &str,
    body: &str,
) -> (u16, String) {
    let mut s = TcpStream::connect(addr).expect("connect api");
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let auth = match token {
        Some(t) => format!("Authorization: Bearer {t}\r\n"),
        None => String::new(),
    };
    let mut extra = String::new();
    for (k, v) in extra_headers {
        extra.push_str(&format!("{k}: {v}\r\n"));
    }
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{auth}{extra}Accept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    let (head, resp_body) = raw.split_once("\r\n\r\n").expect("http response");
    let status = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u16>()
        .unwrap();
    (status, resp_body.to_owned())
}

fn http_req(
    addr: SocketAddr,
    token: Option<&str>,
    method: &str,
    path: &str,
    body: &str,
) -> (u16, String) {
    http_req_with_headers(addr, token, &[], method, path, body)
}

fn json_str(body: &str, key: &str) -> Option<String> {
    let needle = format!(r#""{key}":"#);
    let start = body.find(&needle)? + needle.len();
    let rest = body[start..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

#[test]
fn workflow_crud_lifecycle_and_delete_cancels_active_runs() {
    let srv = start_server();
    let addr = srv.local_addr();

    // Create workflow for tenant A.
    let (st, body) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows",
        r#"{"name":"nightly-etl","description":"extract and load","entry_function":"etl-main","steps":["extract","load"],"max_retries":5,"timeout_ms":120000,"tier":"spot"}"#,
    );
    assert_eq!(st, 201, "create failed: {body}");
    assert_eq!(json_str(&body, "name").as_deref(), Some("nightly-etl"));
    assert_eq!(json_str(&body, "tier").as_deref(), Some("spot"));
    assert_eq!(json_str(&body, "runtime").as_deref(), Some("rvisor"));
    assert!(body.contains(r#""enabled":true"#), "body: {body}");

    // Duplicate create fails with 409.
    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows",
        r#"{"name":"nightly-etl"}"#,
    );
    assert_eq!(st, 409);

    // List and Get.
    let (st, body) = http_req(addr, Some(KEY_A), "GET", "/v1/workflows", "");
    assert_eq!(st, 200);
    assert!(body.contains(r#""count":1"#), "body: {body}");
    assert!(body.contains(r#""name":"nightly-etl""#), "body: {body}");

    let (st, body) = http_req(addr, Some(KEY_A), "GET", "/v1/workflows/nightly-etl", "");
    assert_eq!(st, 200);
    assert_eq!(
        json_str(&body, "entry_function").as_deref(),
        Some("etl-main")
    );

    // Patch: disable workflow, update tier and description, clear entry_function.
    let (st, body) = http_req(
        addr,
        Some(KEY_A),
        "PATCH",
        "/v1/workflows/nightly-etl",
        r#"{"description":"updated","entry_function":null,"enabled":false,"tier":"batch","max_retries":2,"timeout_ms":60000}"#,
    );
    assert_eq!(st, 200, "patch failed: {body}");
    assert_eq!(json_str(&body, "description").as_deref(), Some("updated"));
    assert_eq!(json_str(&body, "tier").as_deref(), Some("batch"));
    assert!(body.contains(r#""enabled":false"#), "body: {body}");
    assert!(!body.contains("entry_function"), "body: {body}");

    // Disabled workflow refuses starting a new run with 409.
    let (st, body) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows/nightly-etl/runs",
        "{}",
    );
    assert_eq!(st, 409, "expected 409 for disabled workflow: {body}");
    assert!(body.contains("workflow_disabled"), "body: {body}");

    // Re-enable workflow and start a run.
    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "PATCH",
        "/v1/workflows/nightly-etl",
        r#"{"enabled":true}"#,
    );
    assert_eq!(st, 200);

    let (st, run_body) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows/nightly-etl/runs",
        "",
    );
    assert_eq!(st, 201, "start run failed: {run_body}");
    let run_id = json_str(&run_body, "run_id").expect("run_id");

    // Delete workflow: removes definition and cleanly cancels the active run.
    let (st, del_body) = http_req(addr, Some(KEY_A), "DELETE", "/v1/workflows/nightly-etl", "");
    assert_eq!(st, 200, "delete failed: {del_body}");
    assert!(del_body.contains(r#""deleted":true"#), "body: {del_body}");
    assert!(
        del_body.contains(r#""cancelled_runs":1"#),
        "body: {del_body}"
    );

    // Definition is gone (404), and new runs cannot be started (404).
    let (st, _) = http_req(addr, Some(KEY_A), "GET", "/v1/workflows/nightly-etl", "");
    assert_eq!(st, 404);
    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows/nightly-etl/runs",
        "{}",
    );
    assert_eq!(st, 404);

    // Historical run remains queryable by owning tenant with status=cancelled.
    let (st, get_run) = http_req(
        addr,
        Some(KEY_A),
        "GET",
        &format!("/v1/workflows/nightly-etl/runs/{run_id}"),
        "",
    );
    assert_eq!(st, 200, "historical run query failed: {get_run}");
    assert_eq!(json_str(&get_run, "status").as_deref(), Some("cancelled"));

    // Further step mutation on that cancelled run is refused with 409.
    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        &format!("/v1/workflows/nightly-etl/runs/{run_id}/steps/extract"),
        r#"{"status":"running"}"#,
    );
    assert_eq!(st, 409);
}

#[test]
fn run_lifecycle_idempotency_steps_and_cancel() {
    let srv = start_server();
    let addr = srv.local_addr();

    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows",
        r#"{"name":"pipeline","steps":["s1","s2"]}"#,
    );
    assert_eq!(st, 201);

    // Start with idempotency_key in JSON body.
    let (st, b1) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows/pipeline/runs",
        r#"{"idempotency_key":"idem-001"}"#,
    );
    assert_eq!(st, 201, "start run: {b1}");
    let run_id = json_str(&b1, "run_id").expect("run_id");
    assert_eq!(json_str(&b1, "status").as_deref(), Some("running"));
    assert!(b1.contains(r#""created_at_unix_ms":"#), "body: {b1}");

    // Retry with same idempotency_key via header returns existing run_id without duplicate.
    let (st, b2) = http_req_with_headers(
        addr,
        Some(KEY_A),
        &[("Idempotency-Key", "idem-001")],
        "POST",
        "/v1/workflows/pipeline/runs",
        "{}",
    );
    assert_eq!(st, 200, "idempotent retry: {b2}");
    assert_eq!(json_str(&b2, "run_id").as_deref(), Some(run_id.as_str()));

    let (st, list_body) = http_req(addr, Some(KEY_A), "GET", "/v1/workflows/pipeline/runs", "");
    assert_eq!(st, 200);
    assert!(list_body.contains(r#""count":1"#), "list: {list_body}");

    // Record step checkpoints: pending -> running -> succeeded with 64-hex digest.
    let digest = "0123456789abcdef".repeat(4);
    let step_path = format!("/v1/workflows/pipeline/runs/{run_id}/steps/s1");

    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        &step_path,
        r#"{"status":"pending","attempt":1}"#,
    );
    assert_eq!(st, 200);

    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        &step_path,
        r#"{"status":"running","attempt":1}"#,
    );
    assert_eq!(st, 200);

    let payload = format!(r#"{{"status":"succeeded","attempt":1,"output_digest":"{digest}"}}"#);
    let (st, sb) = http_req(addr, Some(KEY_A), "POST", &step_path, &payload);
    assert_eq!(st, 200, "step succeed: {sb}");
    assert_eq!(
        json_str(&sb, "output_digest").as_deref(),
        Some(digest.as_str())
    );

    // Duplicate exact step submission is idempotent (200).
    let (st, _) = http_req(addr, Some(KEY_A), "POST", &step_path, &payload);
    assert_eq!(st, 200);

    // Conflicting digest on same attempt rejected (409).
    let other_digest = "fedcba9876543210".repeat(4);
    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        &step_path,
        &format!(r#"{{"status":"succeeded","attempt":1,"output_digest":"{other_digest}"}}"#),
    );
    assert_eq!(st, 409);

    // Complete run via step s2 with complete_run="succeeded".
    let (st, done_body) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        &format!("/v1/workflows/pipeline/runs/{run_id}/steps/s2"),
        r#"{"status":"succeeded","attempt":1,"complete_run":"succeeded"}"#,
    );
    assert_eq!(st, 200, "complete run: {done_body}");
    assert_eq!(
        json_str(&done_body, "run_status").as_deref(),
        Some("succeeded")
    );

    // GET run shows both steps and succeeded status.
    let (st, run_get) = http_req(
        addr,
        Some(KEY_A),
        "GET",
        &format!("/v1/workflows/pipeline/runs/{run_id}"),
        "",
    );
    assert_eq!(st, 200);
    assert_eq!(json_str(&run_get, "status").as_deref(), Some("succeeded"));
    assert!(run_get.contains(r#""step_key":"s1""#));
    assert!(run_get.contains(r#""step_key":"s2""#));

    // Step mutation on terminal succeeded run returns 409.
    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        &format!("/v1/workflows/pipeline/runs/{run_id}/steps/s3"),
        r#"{"status":"pending"}"#,
    );
    assert_eq!(st, 409);

    // Cancelling already-succeeded run returns 409.
    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        &format!("/v1/workflows/pipeline/runs/{run_id}/cancel"),
        "",
    );
    assert_eq!(st, 409);

    // Start a second run and cancel it idempotently.
    let (st, r2_body) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows/pipeline/runs",
        "{}",
    );
    assert_eq!(st, 201);
    let r2_id = json_str(&r2_body, "run_id").expect("run_id 2");

    let (st, c1) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        &format!("/v1/workflows/pipeline/runs/{r2_id}/cancel"),
        "",
    );
    assert_eq!(st, 200);
    assert_eq!(json_str(&c1, "status").as_deref(), Some("cancelled"));

    // Second cancel is idempotent (200).
    let (st, c2) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        &format!("/v1/workflows/pipeline/runs/{r2_id}/cancel"),
        "",
    );
    assert_eq!(st, 200);
    assert_eq!(json_str(&c2, "status").as_deref(), Some("cancelled"));

    // Step mutation on cancelled run returns 409.
    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        &format!("/v1/workflows/pipeline/runs/{r2_id}/steps/s1"),
        r#"{"status":"running"}"#,
    );
    assert_eq!(st, 409);

    // Start a third run and complete it as failed; cancel must return 409.
    let (st, r3_body) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows/pipeline/runs",
        "{}",
    );
    assert_eq!(st, 201);
    let r3_id = json_str(&r3_body, "run_id").expect("run_id 3");

    let (st, f_body) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        &format!("/v1/workflows/pipeline/runs/{r3_id}/steps/s1"),
        r#"{"status":"failed","error":"boom","complete_run":"failed"}"#,
    );
    assert_eq!(st, 200, "fail run: {f_body}");
    assert_eq!(json_str(&f_body, "run_status").as_deref(), Some("failed"));

    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        &format!("/v1/workflows/pipeline/runs/{r3_id}/cancel"),
        "",
    );
    assert_eq!(st, 409);
}

#[test]
fn strict_tenant_isolation_and_fail_closed_auth() {
    // 1. Fail-closed even when NO auth (no admin key, no tenants) is configured!
    let open_srv = start_unconfigured_auth_server();
    let open_addr = open_srv.local_addr();
    let (st, _) = http_req(open_addr, None, "GET", "/v1/workflows", "");
    assert_eq!(st, 401, "must fail closed with 401 when auth unconfigured");
    let (st, _) = http_req(
        open_addr,
        None,
        "POST",
        "/v1/workflows",
        r#"{"name":"open-test"}"#,
    );
    assert_eq!(st, 401);
    let (st, _) = http_req(open_addr, None, "GET", "/v1/internal/workflows", "");
    assert_eq!(st, 401);
    drop(open_srv);

    // 2. Configured multi-tenant server.
    let srv = start_server();
    let addr = srv.local_addr();

    // Unauthenticated requests -> 401.
    let (st, _) = http_req(addr, None, "GET", "/v1/workflows", "");
    assert_eq!(st, 401);
    let (st, _) = http_req(addr, Some("bogus-key"), "GET", "/v1/workflows", "");
    assert_eq!(st, 401);

    // Tenant A creates workflow + starts run.
    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows",
        r#"{"name":"secret-wf"}"#,
    );
    assert_eq!(st, 201);
    let (st, run_body) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows/secret-wf/runs",
        "{}",
    );
    assert_eq!(st, 201);
    let run_id = json_str(&run_body, "run_id").expect("run_id");

    // Cross-tenant zero existence oracle: Tenant B gets 404 on every operation against Tenant A's workflow/run.
    let (st, b_get) = http_req(addr, Some(KEY_B), "GET", "/v1/workflows/secret-wf", "");
    assert_eq!(st, 404);
    let (st, b_missing) = http_req(addr, Some(KEY_B), "GET", "/v1/workflows/nonexistent", "");
    assert_eq!(st, 404);
    // Error code is identical ("not_found").
    assert_eq!(json_str(&b_get, "code"), json_str(&b_missing, "code"));

    let (st, _) = http_req(
        addr,
        Some(KEY_B),
        "PATCH",
        "/v1/workflows/secret-wf",
        r#"{"enabled":false}"#,
    );
    assert_eq!(st, 404);
    let (st, _) = http_req(addr, Some(KEY_B), "DELETE", "/v1/workflows/secret-wf", "");
    assert_eq!(st, 404);
    let (st, _) = http_req(
        addr,
        Some(KEY_B),
        "POST",
        "/v1/workflows/secret-wf/runs",
        "{}",
    );
    assert_eq!(st, 404);
    let (st, _) = http_req(addr, Some(KEY_B), "GET", "/v1/workflows/secret-wf/runs", "");
    assert_eq!(st, 404);
    let (st, _) = http_req(
        addr,
        Some(KEY_B),
        "GET",
        &format!("/v1/workflows/secret-wf/runs/{run_id}"),
        "",
    );
    assert_eq!(st, 404);
    let (st, _) = http_req(
        addr,
        Some(KEY_B),
        "POST",
        &format!("/v1/workflows/secret-wf/runs/{run_id}/cancel"),
        "",
    );
    assert_eq!(st, 404);
    let (st, _) = http_req(
        addr,
        Some(KEY_B),
        "POST",
        &format!("/v1/workflows/secret-wf/runs/{run_id}/steps/s1"),
        r#"{"status":"running"}"#,
    );
    assert_eq!(st, 404);

    // Cross-tenant tenant_id override -> 403 Forbidden.
    let (st, _) = http_req(
        addr,
        Some(KEY_B),
        "POST",
        "/v1/workflows",
        &format!(r#"{{"name":"hijack","tenant_id":{TENANT_A}}}"#),
    );
    assert_eq!(st, 403);
    let (st, _) = http_req(
        addr,
        Some(KEY_B),
        "GET",
        &format!("/v1/workflows?tenant_id={TENANT_A}"),
        "",
    );
    assert_eq!(st, 403);
    let (st, _) = http_req(
        addr,
        Some(KEY_B),
        "GET",
        &format!("/v1/workflows/secret-wf?tenant_id={TENANT_A}"),
        "",
    );
    assert_eq!(st, 403);
    let (st, _) = http_req(
        addr,
        Some(KEY_B),
        "PATCH",
        "/v1/workflows/secret-wf",
        &format!(r#"{{"tenant_id":{TENANT_A},"enabled":false}}"#),
    );
    assert_eq!(st, 403);
    let (st, _) = http_req(
        addr,
        Some(KEY_B),
        "DELETE",
        &format!("/v1/workflows/secret-wf?tenant_id={TENANT_A}"),
        "",
    );
    assert_eq!(st, 403);
    let (st, _) = http_req(
        addr,
        Some(KEY_B),
        "POST",
        &format!("/v1/workflows/secret-wf/runs/{run_id}/cancel"),
        &format!(r#"{{"tenant_id":{TENANT_A}}}"#),
    );
    assert_eq!(st, 403);
}

#[test]
fn admin_discovery_bare_runtime_gating_tiers_and_validation() {
    let srv = start_server();
    let addr = srv.local_addr();

    // Non-admin cannot create or patch runtime=bare (403).
    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows",
        r#"{"name":"bare-attempt","runtime":"bare"}"#,
    );
    assert_eq!(st, 403);

    // Tenant A creates workflows with all 3 JobTier variants (on-demand, spot, batch).
    for (name, tier) in [
        ("wf-od", "on-demand"),
        ("wf-spot", "spot"),
        ("wf-batch", "batch"),
    ] {
        let (st, body) = http_req(
            addr,
            Some(KEY_A),
            "POST",
            "/v1/workflows",
            &format!(r#"{{"name":"{name}","tier":"{tier}"}}"#),
        );
        assert_eq!(st, 201, "create {name}: {body}");
        assert_eq!(json_str(&body, "tier").as_deref(), Some(tier));
        assert_eq!(json_str(&body, "runtime").as_deref(), Some("rvisor"));
    }

    // Tenant A cannot PATCH runtime to bare (403).
    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "PATCH",
        "/v1/workflows/wf-od",
        r#"{"runtime":"bare"}"#,
    );
    assert_eq!(st, 403);

    // Admin CAN create runtime=bare workflow (for Tenant B) and patch runtime=bare.
    let (st, body) = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/workflows",
        &format!(
            r#"{{"name":"ops-wf","tenant_id":{TENANT_B},"runtime":"bare","tier":"on-demand"}}"#
        ),
    );
    assert_eq!(st, 201, "admin bare create: {body}");
    assert_eq!(json_str(&body, "runtime").as_deref(), Some("bare"));

    // GET /v1/internal/workflows: 401 unauth, 403 tenant, 200 admin with all 4 workflows.
    let (st, _) = http_req(addr, None, "GET", "/v1/internal/workflows", "");
    assert_eq!(st, 401);
    let (st, _) = http_req(addr, Some(KEY_A), "GET", "/v1/internal/workflows", "");
    assert_eq!(st, 403);

    let (st, body) = http_req(addr, Some(ADMIN_KEY), "GET", "/v1/internal/workflows", "");
    assert_eq!(st, 200, "internal workflows: {body}");
    assert!(body.contains(r#""count":4"#), "body: {body}");
    assert!(body.contains(r#""name":"wf-od""#));
    assert!(body.contains(r#""name":"ops-wf""#));

    // Admin GET /v1/workflows lists all or filtered by tenant_id.
    let (st, body) = http_req(addr, Some(ADMIN_KEY), "GET", "/v1/workflows", "");
    assert_eq!(st, 200);
    assert!(body.contains(r#""count":4"#), "body: {body}");

    let (st, body) = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        &format!("/v1/workflows?tenant_id={TENANT_B}"),
        "",
    );
    assert_eq!(st, 200);
    assert!(body.contains(r#""count":1"#), "body: {body}");
    assert!(body.contains(r#""name":"ops-wf""#));

    // Validation rejections (400).
    let long_desc = "x".repeat(MAX_DESCRIPTION_LEN + 1);
    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows",
        &format!(r#"{{"name":"ok-name","description":"{long_desc}"}}"#),
    );
    assert_eq!(st, 400);

    for bad_payload in [
        r#"{"name":"-bad"}"#,
        r#"{"name":"bad-"}"#,
        r#"{"name":"BadCase"}"#,
        r#"{"name":"ok-1","tier":"unknown"}"#,
        r#"{"name":"ok-2","runtime":"kvm"}"#,
        r#"{"name":"ok-3","timeout_ms":0}"#,
        r#"{"name":"ok-4","max_retries":101}"#,
    ] {
        let (st, _) = http_req(addr, Some(KEY_A), "POST", "/v1/workflows", bad_payload);
        assert_eq!(st, 400, "expected 400 for {bad_payload}");
    }

    // Step validation rejections (oversized error, bad digest, attempt=0).
    let (st, run_body) = http_req(addr, Some(KEY_A), "POST", "/v1/workflows/wf-od/runs", "{}");
    assert_eq!(st, 201);
    let run_id = json_str(&run_body, "run_id").expect("run_id");

    let long_err = "e".repeat(MAX_STEP_ERROR_LEN + 1);
    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        &format!("/v1/workflows/wf-od/runs/{run_id}/steps/s1"),
        &format!(r#"{{"status":"failed","error":"{long_err}"}}"#),
    );
    assert_eq!(st, 400);

    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        &format!("/v1/workflows/wf-od/runs/{run_id}/steps/s1"),
        r#"{"status":"succeeded","output_digest":"not-hex"}"#,
    );
    assert_eq!(st, 400);

    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        &format!("/v1/workflows/wf-od/runs/{run_id}/steps/s1"),
        r#"{"status":"running","attempt":0}"#,
    );
    assert_eq!(st, 400);

    // Quota enforcement over HTTP (429 Too Many Requests).
    for i in 0..(MAX_WORKFLOWS_PER_TENANT - 3) {
        let (st, body) = http_req(
            addr,
            Some(KEY_A),
            "POST",
            "/v1/workflows",
            &format!(r#"{{"name":"q-{i}"}}"#),
        );
        assert_eq!(st, 201, "create q-{i} failed: {body}");
    }
    let (st, body) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows",
        r#"{"name":"q-overflow"}"#,
    );
    assert_eq!(st, 429, "expected 429 on workflow quota overflow: {body}");
}
