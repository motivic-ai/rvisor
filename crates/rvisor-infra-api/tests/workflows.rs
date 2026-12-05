#![forbid(unsafe_code)]

//! Integration tests for Step 4 `/v1/workflows` CRUD, durable step-state run tracking,
//! tenant isolation, and `/internal/v1/workflows` admin discovery.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, MAX_DESCRIPTION_LEN, MAX_RUNS_PER_WORKFLOW,
    MAX_STEP_ERROR_LEN, MAX_WORKFLOWS_PER_TENANT, TenantQuotaMode, TenantRecord, TenantRegistry,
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
    let iaddr = srv.internal_addr();

    // Create workflow for tenant A.
    let (st, body) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows",
        r#"{"name":"nightly-etl","description":"extract and load","entry_function":"etl-main","steps":["extract","load"],"max_retries":5,"timeout_ms":120000,"tier":"spot"}"#,
    );
    assert_eq!(st, 201, "create failed: {body}");
    let wf_id = json_str(&body, "id").expect("workflow id");
    assert!(wf_id.starts_with("wf-"), "expected wf-* id: {wf_id}");
    assert_eq!(json_str(&body, "name").as_deref(), Some("nightly-etl"));
    assert_eq!(json_str(&body, "tier").as_deref(), Some("spot"));
    assert_eq!(json_str(&body, "runtime").as_deref(), Some("warden"));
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
    assert!(
        run_id.starts_with("wf-run-"),
        "expected wf-run-* id: {run_id}"
    );

    // Delete workflow: removes definition and cleanly cancels the active run.
    let (st, del_body) = http_req(addr, Some(KEY_A), "DELETE", "/v1/workflows/nightly-etl", "");
    assert_eq!(st, 200, "delete failed: {del_body}");
    assert!(del_body.contains(r#""deleted":true"#), "body: {del_body}");
    assert_eq!(
        json_str(&del_body, "id").as_deref(),
        Some(wf_id.as_str()),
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

    // Public step mutation route is removed (404).
    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        &format!("/v1/workflows/nightly-etl/runs/{run_id}/steps/extract"),
        r#"{"status":"running"}"#,
    );
    assert_eq!(st, 404);

    // Further internal step mutation on that cancelled run is refused with 409.
    let (st, _) = http_req(
        iaddr,
        Some(KEY_A),
        "POST",
        &format!("/internal/v1/workflows/nightly-etl/runs/{run_id}/steps/extract"),
        r#"{"status":"running"}"#,
    );
    assert_eq!(st, 409);
}

#[test]
fn run_lifecycle_idempotency_steps_and_cancel() {
    let srv = start_server();
    let addr = srv.local_addr();
    let iaddr = srv.internal_addr();

    let (st, wf_body) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows",
        r#"{"name":"pipeline","steps":["s1","s2"]}"#,
    );
    assert_eq!(st, 201, "create workflow: {wf_body}");
    assert!(
        json_str(&wf_body, "id")
            .as_deref()
            .is_some_and(|id| id.starts_with("wf-")),
        "body: {wf_body}"
    );
    // Default tier is "spot" when omitted.
    assert_eq!(json_str(&wf_body, "tier").as_deref(), Some("spot"));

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
    assert!(
        run_id.starts_with("wf-run-"),
        "expected wf-run-* id: {run_id}"
    );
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

    // Record step checkpoints on internal listener: pending -> running -> succeeded with 64-hex digest.
    let digest = "0123456789abcdef".repeat(4);
    let step_path = format!("/internal/v1/workflows/pipeline/runs/{run_id}/steps/s1");

    // Public step endpoint is removed (404).
    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        &format!("/v1/workflows/pipeline/runs/{run_id}/steps/s1"),
        r#"{"status":"pending","attempt":1}"#,
    );
    assert_eq!(st, 404);

    let (st, _) = http_req(
        iaddr,
        Some(KEY_A),
        "POST",
        &step_path,
        r#"{"status":"pending","attempt":1}"#,
    );
    assert_eq!(st, 200);

    let (st, _) = http_req(
        iaddr,
        Some(KEY_A),
        "POST",
        &step_path,
        r#"{"status":"running","attempt":1}"#,
    );
    assert_eq!(st, 200);

    let payload = format!(r#"{{"status":"succeeded","attempt":1,"output_digest":"{digest}"}}"#);
    let (st, sb) = http_req(iaddr, Some(KEY_A), "POST", &step_path, &payload);
    assert_eq!(st, 200, "step succeed: {sb}");
    assert_eq!(
        json_str(&sb, "output_digest").as_deref(),
        Some(digest.as_str())
    );

    // Duplicate exact step submission is idempotent (200).
    let (st, _) = http_req(iaddr, Some(KEY_A), "POST", &step_path, &payload);
    assert_eq!(st, 200);

    // Conflicting digest on same attempt rejected (409).
    let other_digest = "fedcba9876543210".repeat(4);
    let (st, _) = http_req(
        iaddr,
        Some(KEY_A),
        "POST",
        &step_path,
        &format!(r#"{{"status":"succeeded","attempt":1,"output_digest":"{other_digest}"}}"#),
    );
    assert_eq!(st, 409);

    // Complete run via step s2 with complete_run="succeeded".
    let (st, done_body) = http_req(
        iaddr,
        Some(KEY_A),
        "POST",
        &format!("/internal/v1/workflows/pipeline/runs/{run_id}/steps/s2"),
        r#"{"status":"succeeded","attempt":1,"complete_run":"succeeded"}"#,
    );
    assert_eq!(st, 200, "complete run: {done_body}");
    assert_eq!(
        json_str(&done_body, "run_status").as_deref(),
        Some("succeeded")
    );

    // GET run shows both steps and succeeded status, and strips internal fields (`attempt`, `output_digest`).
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
    assert!(
        !run_get.contains(r#""attempt""#),
        "public run must strip attempt: {run_get}"
    );
    assert!(
        !run_get.contains(r#""output_digest""#),
        "public run must strip output_digest: {run_get}"
    );

    // Step mutation on terminal succeeded run returns 409.
    let (st, _) = http_req(
        iaddr,
        Some(KEY_A),
        "POST",
        &format!("/internal/v1/workflows/pipeline/runs/{run_id}/steps/s3"),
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
        iaddr,
        Some(KEY_A),
        "POST",
        &format!("/internal/v1/workflows/pipeline/runs/{r2_id}/steps/s1"),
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
        iaddr,
        Some(KEY_A),
        "POST",
        &format!("/internal/v1/workflows/pipeline/runs/{r3_id}/steps/s1"),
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
fn runner_claims_takeover_and_step_job_ids_over_http() {
    let srv = start_server();
    let addr = srv.local_addr();
    let iaddr = srv.internal_addr();
    let post = |key: &str, path: &str, body: &str| http_req(addr, Some(key), "POST", path, body);
    let ipost = |key: &str, path: &str, body: &str| http_req(iaddr, Some(key), "POST", path, body);

    let (st, _) = post(
        KEY_A,
        "/v1/workflows",
        r#"{"name":"two-step","steps":["a","b"]}"#,
    );
    assert_eq!(st, 201);
    let (st, started) = post(KEY_A, "/v1/workflows/two-step/runs", "{}");
    assert_eq!(st, 201, "{started}");
    let run_id = json_str(&started, "run_id").expect("run_id");
    assert!(!started.contains("runner_job_id"), "{started}");
    let runner = format!("/internal/v1/workflows/two-step/runs/{run_id}/runner");
    let step_a = format!("/internal/v1/workflows/two-step/runs/{run_id}/steps/a");
    let run_path = format!("/v1/workflows/two-step/runs/{run_id}");

    // Public runner claim and step endpoints are removed (404).
    let (st, _) = post(
        KEY_A,
        &format!("/v1/workflows/two-step/runs/{run_id}/runner"),
        r#"{"job_id":"job-0000000000000007","attempt":1}"#,
    );
    assert_eq!(st, 404);
    let (st, _) = post(
        KEY_A,
        &format!("/v1/workflows/two-step/runs/{run_id}/steps/a"),
        r#"{"status":"succeeded","attempt":1,"job_id":"job-0000000000000007"}"#,
    );
    assert_eq!(st, 404);

    // The first runner claims the run and commits step `a` on internal listener.
    let (st, body) = ipost(
        KEY_A,
        &runner,
        r#"{"job_id":"job-0000000000000007","attempt":1}"#,
    );
    assert_eq!(st, 200, "{body}");
    assert_eq!(
        json_str(&body, "runner_job_id").as_deref(),
        Some("job-0000000000000007")
    );
    assert!(body.contains(r#""runner_attempt":1"#), "{body}");
    let (st, body) = ipost(
        KEY_A,
        &step_a,
        r#"{"status":"succeeded","attempt":1,"job_id":"job-0000000000000007"}"#,
    );
    assert_eq!(st, 200, "{body}");
    assert_eq!(
        json_str(&body, "job_id").as_deref(),
        Some("job-0000000000000007")
    );

    // A second job cannot hold the same attempt; it takes over with the next one.
    let (st, body) = ipost(
        KEY_A,
        &runner,
        r#"{"job_id":"job-0000000000000009","attempt":1}"#,
    );
    assert_eq!(st, 409, "{body}");
    assert!(body.contains(r#""error":"runner_conflict""#), "{body}");
    let (st, body) = ipost(
        KEY_A,
        &runner,
        r#"{"job_id":"job-0000000000000009","attempt":2}"#,
    );
    assert_eq!(st, 200, "{body}");
    assert!(body.contains(r#""runner_attempt":2"#), "{body}");
    let (st, body) = ipost(
        KEY_A,
        &runner,
        r#"{"job_id":"job-0000000000000007","attempt":1}"#,
    );
    assert_eq!(st, 409, "{body}");
    assert!(body.contains(r#""error":"stale_runner_attempt""#), "{body}");

    // The public read shows who runs it now and who committed the step, without internal fields.
    let (st, body) = http_req(addr, Some(KEY_A), "GET", &run_path, "");
    assert_eq!(st, 200, "{body}");
    assert_eq!(
        json_str(&body, "runner_job_id").as_deref(),
        Some("job-0000000000000009")
    );
    assert!(!body.contains(r#""runner_attempt""#), "{body}");
    assert!(!body.contains(r#""attempt""#), "{body}");
    assert_eq!(
        json_str(&body, "job_id").as_deref(),
        Some("job-0000000000000007")
    );

    // Malformed claims, another tenant, and the method.
    for bad in [
        r#"{"attempt":1}"#,
        r#"{"job_id":7,"attempt":1}"#,
        r#"{"job_id":"seven","attempt":1}"#,
        r#"{"job_id":"0:7","attempt":1}"#,
        r#"{"job_id":"job-0000000000000007"}"#,
        r#"{"job_id":"job-0000000000000007","attempt":0}"#,
    ] {
        let (st, body) = ipost(KEY_A, &runner, bad);
        assert_eq!(st, 400, "{bad}: {body}");
    }
    let (st, body) = ipost(KEY_A, &step_a, r#"{"status":"succeeded","job_id":7}"#);
    assert_eq!(st, 400, "{body}");
    let (st, _) = ipost(
        KEY_B,
        &runner,
        r#"{"job_id":"job-0000000000000009","attempt":3}"#,
    );
    assert_eq!(st, 404);
    let (st, _) = http_req(iaddr, Some(KEY_A), "GET", &runner, "");
    assert_eq!(st, 405);
}

#[test]
fn strict_tenant_isolation_and_fail_closed_auth() {
    // 1. Fail-closed even when NO auth (no admin key, no tenants) is configured!
    let open_srv = start_unconfigured_auth_server();
    let open_addr = open_srv.local_addr();
    let open_iaddr = open_srv.internal_addr();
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
    let (st, _) = http_req(open_iaddr, None, "GET", "/internal/v1/workflows", "");
    assert_eq!(st, 401);
    drop(open_srv);

    // 2. Configured multi-tenant server.
    let srv = start_server();
    let addr = srv.local_addr();
    let iaddr = srv.internal_addr();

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
    assert_eq!(json_str(&b_get, "error").as_deref(), Some("not_found"));
    assert_eq!(json_str(&b_get, "error"), json_str(&b_missing, "error"));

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
        iaddr,
        Some(KEY_B),
        "POST",
        &format!("/internal/v1/workflows/secret-wf/runs/{run_id}/steps/s1"),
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
    let iaddr = srv.internal_addr();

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
        assert_eq!(json_str(&body, "runtime").as_deref(), Some("warden"));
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

    // Removed public `/v1/internal/workflows` -> 404 Not Found.
    let (st, _) = http_req(addr, Some(ADMIN_KEY), "GET", "/v1/internal/workflows", "");
    assert_eq!(st, 404);

    // GET /internal/v1/workflows on internal listener: 401 unauth, 403 tenant, 200 admin with all 4 workflows.
    let (st, _) = http_req(iaddr, None, "GET", "/internal/v1/workflows", "");
    assert_eq!(st, 401);
    let (st, _) = http_req(iaddr, Some(KEY_A), "GET", "/internal/v1/workflows", "");
    assert_eq!(st, 403);

    let (st, body) = http_req(iaddr, Some(ADMIN_KEY), "GET", "/internal/v1/workflows", "");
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
        iaddr,
        Some(KEY_A),
        "POST",
        &format!("/internal/v1/workflows/wf-od/runs/{run_id}/steps/s1"),
        &format!(r#"{{"status":"failed","error":"{long_err}"}}"#),
    );
    assert_eq!(st, 400);

    let (st, _) = http_req(
        iaddr,
        Some(KEY_A),
        "POST",
        &format!("/internal/v1/workflows/wf-od/runs/{run_id}/steps/s1"),
        r#"{"status":"succeeded","output_digest":"not-hex"}"#,
    );
    assert_eq!(st, 400);

    let (st, _) = http_req(
        iaddr,
        Some(KEY_A),
        "POST",
        &format!("/internal/v1/workflows/wf-od/runs/{run_id}/steps/s1"),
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

#[test]
fn delete_and_recreate_isolates_idempotency_runs_and_quota() {
    let srv = start_server();
    let addr = srv.local_addr();

    // 1. Create workflow and start a run with an idempotency key.
    let (st, def1) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows",
        r#"{"name":"ephemeral-wf","steps":["s1"]}"#,
    );
    assert_eq!(st, 201, "create gen 1: {def1}");
    let wf_id1 = json_str(&def1, "id").expect("gen 1 wf id");
    assert!(wf_id1.starts_with("wf-"), "body: {def1}");

    let (st, r1_body) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows/ephemeral-wf/runs",
        r#"{"idempotency_key":"shared-idem-key"}"#,
    );
    assert_eq!(st, 201, "start run gen 1: {r1_body}");
    let old_run_id = json_str(&r1_body, "run_id").expect("old run_id");
    assert_eq!(json_str(&r1_body, "status").as_deref(), Some("running"));

    // Fill the remainder of gen 1's run quota so gen 1 is completely saturated.
    for _ in 1..MAX_RUNS_PER_WORKFLOW {
        srv.workflows()
            .start_run(TENANT_A, "ephemeral-wf", None, 1_000)
            .expect("fill gen 1 quota");
    }
    let (st, quota_body) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows/ephemeral-wf/runs",
        "{}",
    );
    assert_eq!(
        st, 429,
        "gen 1 should hit run quota before delete: {quota_body}"
    );

    // 2. Delete workflow (cancels all active runs in gen 1).
    let (st, del_body) = http_req(
        addr,
        Some(KEY_A),
        "DELETE",
        "/v1/workflows/ephemeral-wf",
        "",
    );
    assert_eq!(st, 200, "delete gen 1: {del_body}");
    assert!(del_body.contains(r#""deleted":true"#), "body: {del_body}");
    assert_eq!(
        json_str(&del_body, "id").as_deref(),
        Some(wf_id1.as_str()),
        "body: {del_body}"
    );

    // 3. Recreate workflow with the exact same name.
    let (st, def2) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows",
        r#"{"name":"ephemeral-wf","steps":["s1"]}"#,
    );
    assert_eq!(st, 201, "recreate gen 2: {def2}");

    // list_runs on recreated workflow has zero leakage from deleted gen 1.
    let (st, list_empty) = http_req(
        addr,
        Some(KEY_A),
        "GET",
        "/v1/workflows/ephemeral-wf/runs",
        "",
    );
    assert_eq!(st, 200, "list_runs after recreate: {list_empty}");
    assert!(
        list_empty.contains(r#""count":0"#),
        "deleted workflow runs leaked into recreated workflow: {list_empty}"
    );

    // 4. Start a run with the SAME idempotency_key: creates a fresh running run (201),
    //    proving both idempotency isolation and fresh per-generation quota.
    let (st, r2_body) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows/ephemeral-wf/runs",
        r#"{"idempotency_key":"shared-idem-key"}"#,
    );
    assert_eq!(
        st, 201,
        "recreated workflow must create fresh run with reused idempotency_key: {r2_body}"
    );
    let new_run_id = json_str(&r2_body, "run_id").expect("new run_id");
    assert_ne!(new_run_id, old_run_id);
    assert_eq!(json_str(&r2_body, "status").as_deref(), Some("running"));

    // Idempotent replay within gen 2 returns new_run_id with 200.
    let (st, r2_replay) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows/ephemeral-wf/runs",
        r#"{"idempotency_key":"shared-idem-key"}"#,
    );
    assert_eq!(st, 200, "gen 2 idempotent replay: {r2_replay}");
    assert_eq!(
        json_str(&r2_replay, "run_id").as_deref(),
        Some(new_run_id.as_str())
    );

    // list_runs returns ONLY gen 2's run (count=1, no old_run_id).
    let (st, list_gen2) = http_req(
        addr,
        Some(KEY_A),
        "GET",
        "/v1/workflows/ephemeral-wf/runs",
        "",
    );
    assert_eq!(st, 200, "list gen 2 runs: {list_gen2}");
    assert!(list_gen2.contains(r#""count":1"#), "body: {list_gen2}");
    assert!(list_gen2.contains(&new_run_id), "body: {list_gen2}");
    assert!(!list_gen2.contains(&old_run_id), "body: {list_gen2}");

    // Old historical run_id remains individually queryable as cancelled.
    let (st, old_get) = http_req(
        addr,
        Some(KEY_A),
        "GET",
        &format!("/v1/workflows/ephemeral-wf/runs/{old_run_id}"),
        "",
    );
    assert_eq!(st, 200, "get historical run: {old_get}");
    assert_eq!(json_str(&old_get, "status").as_deref(), Some("cancelled"));
}

#[test]
fn admin_tenant_id_targeting_disambiguates_shared_workflow_name() {
    let srv = start_server();
    let addr = srv.local_addr();

    // Both Tenant A and Tenant B create a workflow with the same name.
    let (st, body_a_create) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows",
        r#"{"name":"shared-wf","description":"owned-by-a"}"#,
    );
    assert_eq!(st, 201);
    let wf_a_id = json_str(&body_a_create, "id").expect("wf_a_id");
    let (st, _) = http_req(
        addr,
        Some(KEY_B),
        "POST",
        "/v1/workflows",
        r#"{"name":"shared-wf","description":"owned-by-b"}"#,
    );
    assert_eq!(st, 201);

    let (st, run_a_body) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows/shared-wf/runs",
        "{}",
    );
    assert_eq!(st, 201);
    let run_a = json_str(&run_a_body, "run_id").expect("run_a");

    let (st, run_b_body) = http_req(
        addr,
        Some(KEY_B),
        "POST",
        "/v1/workflows/shared-wf/runs",
        "{}",
    );
    assert_eq!(st, 201);
    let run_b = json_str(&run_b_body, "run_id").expect("run_b");

    // Admin GET targets each tenant cleanly via ?tenant_id=.
    let (st, body_a) = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        &format!("/v1/workflows/shared-wf?tenant_id={TENANT_A}"),
        "",
    );
    assert_eq!(st, 200, "admin get A: {body_a}");
    assert_eq!(
        json_str(&body_a, "description").as_deref(),
        Some("owned-by-a")
    );
    assert!(body_a.contains(&format!(r#""tenant_id":{TENANT_A}"#)));

    let (st, body_b) = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        &format!("/v1/workflows/shared-wf?tenant_id={TENANT_B}"),
        "",
    );
    assert_eq!(st, 200, "admin get B: {body_b}");
    assert_eq!(
        json_str(&body_b, "description").as_deref(),
        Some("owned-by-b")
    );
    assert!(body_b.contains(&format!(r#""tenant_id":{TENANT_B}"#)));

    // Admin PATCH targeting Tenant B does not mutate Tenant A's workflow.
    let (st, patched_b) = http_req(
        addr,
        Some(ADMIN_KEY),
        "PATCH",
        &format!("/v1/workflows/shared-wf?tenant_id={TENANT_B}"),
        r#"{"description":"patched-by-admin"}"#,
    );
    assert_eq!(st, 200, "admin patch B: {patched_b}");
    assert_eq!(
        json_str(&patched_b, "description").as_deref(),
        Some("patched-by-admin")
    );

    let (st, check_a) = http_req(addr, Some(KEY_A), "GET", "/v1/workflows/shared-wf", "");
    assert_eq!(st, 200);
    assert_eq!(
        json_str(&check_a, "description").as_deref(),
        Some("owned-by-a")
    );

    // Admin list_runs and get_run respect ?tenant_id= strictly.
    let (st, runs_a) = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        &format!("/v1/workflows/shared-wf/runs?tenant_id={TENANT_A}"),
        "",
    );
    assert_eq!(st, 200);
    assert!(runs_a.contains(&run_a) && !runs_a.contains(&run_b));

    let (st, _) = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        &format!("/v1/workflows/shared-wf/runs/{run_a}?tenant_id={TENANT_B}"),
        "",
    );
    assert_eq!(st, 404);

    // Admin cancel targeting Tenant B cancels only run_b; run_a remains running.
    let (st, cancel_b) = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        &format!("/v1/workflows/shared-wf/runs/{run_b}/cancel?tenant_id={TENANT_B}"),
        "",
    );
    assert_eq!(st, 200, "admin cancel B: {cancel_b}");
    assert_eq!(json_str(&cancel_b, "status").as_deref(), Some("cancelled"));

    let (st, get_a) = http_req(
        addr,
        Some(KEY_A),
        "GET",
        &format!("/v1/workflows/shared-wf/runs/{run_a}"),
        "",
    );
    assert_eq!(st, 200);
    assert_eq!(json_str(&get_a, "status").as_deref(), Some("running"));

    // Admin DELETE targeting Tenant A leaves Tenant B's workflow intact.
    let (st, del_a) = http_req(
        addr,
        Some(ADMIN_KEY),
        "DELETE",
        &format!("/v1/workflows/shared-wf?tenant_id={TENANT_A}"),
        "",
    );
    assert_eq!(st, 200, "admin delete A: {del_a}");
    assert!(del_a.contains(r#""deleted":true"#), "body: {del_a}");
    assert_eq!(
        json_str(&del_a, "id").as_deref(),
        Some(wf_a_id.as_str()),
        "body: {del_a}"
    );
    let (st, get_a_after) = http_req(
        addr,
        Some(KEY_A),
        "GET",
        &format!("/v1/workflows/shared-wf/runs/{run_a}"),
        "",
    );
    assert_eq!(st, 200);
    assert_eq!(
        json_str(&get_a_after, "status").as_deref(),
        Some("cancelled")
    );

    let (st, still_b) = http_req(addr, Some(KEY_B), "GET", "/v1/workflows/shared-wf", "");
    assert_eq!(st, 200, "tenant B workflow should remain: {still_b}");
}

#[test]
fn url_path_edge_cases_return_404() {
    let srv = start_server();
    let addr = srv.local_addr();

    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/workflows",
        r#"{"name":"wf"}"#,
    );
    assert_eq!(st, 201);
    let (st, run_body) = http_req(addr, Some(KEY_A), "POST", "/v1/workflows/wf/runs", "{}");
    assert_eq!(st, 201);
    let run_id = json_str(&run_body, "run_id").expect("run_id");

    // Trailing slashes and extra/empty segments must all return 404.
    let edge_paths: Vec<(&str, String, &str)> = vec![
        ("GET", "/v1/workflows/".to_owned(), ""),
        ("GET", "/v1/workflows/wf/".to_owned(), ""),
        ("GET", "/v1/workflows/wf/runs/".to_owned(), ""),
        ("GET", format!("/v1/workflows/wf/runs/{run_id}/"), ""),
        (
            "POST",
            format!("/v1/workflows/wf/runs/{run_id}/cancel/"),
            "",
        ),
        (
            "POST",
            format!("/v1/workflows/wf/runs/{run_id}/steps/s1/"),
            r#"{"status":"running"}"#,
        ),
        ("GET", "/v1/workflows/wf/unknown".to_owned(), ""),
        ("GET", format!("/v1/workflows/wf/runs/{run_id}/extra"), ""),
        (
            "POST",
            format!("/v1/workflows/wf/runs/{run_id}/steps"),
            r#"{"status":"running"}"#,
        ),
        (
            "POST",
            format!("/v1/workflows/wf/runs/{run_id}/steps/s1/extra"),
            r#"{"status":"running"}"#,
        ),
        ("GET", "/v1/workflows//wf".to_owned(), ""),
    ];

    for (method, path, body) in edge_paths {
        let (st, resp) = http_req(addr, Some(KEY_A), method, &path, body);
        assert_eq!(
            st, 404,
            "expected 404 for {method} {path}, got {st}: {resp}"
        );
    }
}
