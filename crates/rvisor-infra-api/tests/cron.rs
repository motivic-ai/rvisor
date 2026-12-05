#![forbid(unsafe_code)]

//! HTTP integration tests for Roadmap Step 4 `/v1/triggers/cron` and
//! `/internal/v1/triggers/cron` (Part of #216 / #210).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use rvisor_common::id::{ID_PREFIX_CRON, parse_opaque_id_u64};
use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, TenantQuotaMode, TenantRecord, TenantRegistry,
};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::{LeaderTerm, ProjectId, deterministic_cron_firing_id};

const ADMIN_KEY: &str = "cron-admin-secret";
const ADMIN_AUTH: &str = "Bearer cron-admin-secret";

struct Resp {
    status: u16,
    body: String,
}

fn http(addr: SocketAddr, method: &str, path: &str, auth: Option<&str>, body: &str) -> Resp {
    let mut stream = TcpStream::connect(addr).expect("connect api server");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set read timeout");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n");
    if let Some(a) = auth {
        req.push_str(&format!("Authorization: {a}\r\n"));
    }
    req.push_str(&format!(
        "Content-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    stream.write_all(req.as_bytes()).expect("write request");

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).expect("read status");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("u16 status");

    let mut content_len = 0usize;
    loop {
        let mut hdr = String::new();
        reader.read_line(&mut hdr).expect("read header");
        let hdr = hdr.trim_end();
        if hdr.is_empty() {
            break;
        }
        if let Some((k, v)) = hdr.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().expect("content-length");
        }
    }

    let mut buf = vec![0u8; content_len];
    reader.read_exact(&mut buf).expect("read body");
    Resp {
        status,
        body: String::from_utf8(buf).expect("utf-8 body"),
    }
}

fn json_u64(body: &str, key: &str) -> Option<u64> {
    let pat = format!(r#""{key}":"#);
    let start = body.find(&pat)? + pat.len();
    let digits: String = body[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

fn json_bool(body: &str, key: &str) -> Option<bool> {
    let pat = format!(r#""{key}":"#);
    let rest = &body[body.find(&pat)? + pat.len()..];
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn json_str(body: &str, key: &str) -> Option<String> {
    let pat = format!(r#""{key}":""#);
    let start = body.find(&pat)? + pat.len();
    let end = body[start..].find('"')?;
    Some(body[start..start + end].to_owned())
}

fn start_server_with_tenants() -> (ApiServer, String, String) {
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(
            10,
            "tenant-alpha",
            TenantQuotaMode::HomeShard,
        ))
        .expect("tenant 10");
    tenants
        .create_tenant(TenantRecord::new(
            20,
            "tenant-beta",
            TenantQuotaMode::HomeShard,
        ))
        .expect("tenant 20");
    let key_a = tenants
        .issue_api_key(10, "alpha-key")
        .expect("issue key 10")
        .plaintext_key;
    let key_b = tenants
        .issue_api_key(20, "beta-key")
        .expect("issue key 20")
        .plaintext_key;

    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let cfg = ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
        .with_api_key(Some(ADMIN_KEY.to_owned()))
        .with_tenants(tenants);
    let srv = ApiServer::start(cfg).expect("start api server");
    (srv, format!("Bearer {key_a}"), format!("Bearer {key_b}"))
}

#[test]
fn cron_http_crud_lifecycle_and_validation() {
    let (srv, auth_a, _) = start_server_with_tenants();
    let addr = srv.local_addr();
    let iaddr = srv.internal_addr();

    // 1. Create -> 201 Created
    let r = http(
        addr,
        "POST",
        "/v1/triggers/cron",
        Some(&auth_a),
        r#"{"name":"nightly-backup","expr":"0 2 * * *","target_function":"backup-fn"}"#,
    );
    assert_eq!(r.status, 201, "body: {}", r.body);
    assert!(
        !r.body.contains(r#""spec_digest""#),
        "public cron response must omit internal spec_digest: {}",
        r.body
    );
    let cron_id = json_str(&r.body, "id").expect("id");
    assert!(cron_id.starts_with(ID_PREFIX_CRON), "id: {cron_id}");
    assert_eq!(
        json_str(&r.body, "schedule_id").as_deref(),
        Some(cron_id.as_str())
    );
    let sid = parse_opaque_id_u64(ID_PREFIX_CRON, &cron_id).expect("parse cron id");
    assert!(sid >= 1);
    assert_eq!(json_u64(&r.body, "tenant_id"), Some(10));
    assert_eq!(json_str(&r.body, "name").as_deref(), Some("nightly-backup"));
    assert_eq!(json_str(&r.body, "expr").as_deref(), Some("0 2 * * *"));
    assert_eq!(
        json_str(&r.body, "target_function").as_deref(),
        Some("backup-fn")
    );
    assert_eq!(json_bool(&r.body, "at_least_once"), Some(true));
    assert_eq!(json_bool(&r.body, "cancel_existing_run"), Some(false));
    assert_eq!(json_bool(&r.body, "enabled"), Some(true));
    assert!(json_u64(&r.body, "next_firing_unix_ms").is_some());
    assert!(r.body.contains(r#""last_fired_unix_ms":null"#));
    assert!(!r.body.contains("next_firing_unix_sec"));
    assert!(!r.body.contains("last_fired_unix_sec"));

    // 2. Duplicate (tenant_id, name) -> 409 Conflict
    let dup = http(
        addr,
        "POST",
        "/v1/triggers/cron",
        Some(&auth_a),
        r#"{"name":"nightly-backup","expr":"*/5 * * * *","target_function":"backup-fn"}"#,
    );
    assert_eq!(dup.status, 409, "body: {}", dup.body);
    assert_eq!(
        json_str(&dup.body, "error").as_deref(),
        Some("already_exists")
    );

    // 3. Invalid cron expression / missing target / invalid name / removed `argv` -> 400 Bad Request
    for bad_body in [
        r#"{"name":"bad-step","expr":"*/0 * * * *","target_function":"fn"}"#,
        r#"{"name":"bad-fields","expr":"* * * *","target_function":"fn"}"#,
        r#"{"name":"no-target","expr":"*/5 * * * *"}"#,
        r#"{"name":"-leading-dash","expr":"*/5 * * * *","target_function":"fn"}"#,
        r#"{"name":"UPPER","expr":"*/5 * * * *","target_function":"fn"}"#,
        r#"{"name":"feb-31","expr":"0 0 31 2 *","target_function":"fn"}"#,
        r#"{"name":"bad-type","expr":5,"target_function":"fn"}"#,
        r#"{"name":"bad-flag","expr":"* * * * *","target_function":"fn","enabled":"yes"}"#,
        r#"{"name":"tenant-zero","tenant_id":0,"expr":"* * * * *","target_function":"fn"}"#,
        r#"{"name":"with-argv","expr":"* * * * *","target_function":"fn","argv":["/bin/true"]}"#,
        r#"not json"#,
    ] {
        let resp = http(addr, "POST", "/v1/triggers/cron", Some(&auth_a), bad_body);
        assert_eq!(resp.status, 400, "body `{bad_body}` -> {}", resp.body);
        assert_eq!(
            json_str(&resp.body, "error").as_deref(),
            Some("invalid_request")
        );
    }
    let long_expr = format!(
        r#"{{"name":"long-expr","expr":"0 0 * * *{}","target_function":"fn"}}"#,
        " ".repeat(300)
    );
    let resp = http(addr, "POST", "/v1/triggers/cron", Some(&auth_a), &long_expr);
    assert_eq!(resp.status, 400, "{}", resp.body);

    // Removed public `/v1/internal/triggers/cron` route -> 404 Not Found.
    let removed_internal = http(
        addr,
        "GET",
        "/v1/internal/triggers/cron",
        Some(ADMIN_AUTH),
        "",
    );
    assert_eq!(
        removed_internal.status, 404,
        "body: {}",
        removed_internal.body
    );
    assert_eq!(
        json_str(&removed_internal.body, "error").as_deref(),
        Some("not_found")
    );

    // Unsupported methods -> 405
    assert_eq!(
        http(addr, "PUT", "/v1/triggers/cron", Some(&auth_a), "{}").status,
        405
    );
    assert_eq!(
        http(
            addr,
            "POST",
            &format!("/v1/triggers/cron/{cron_id}"),
            Some(&auth_a),
            "{}"
        )
        .status,
        405
    );
    assert_eq!(
        http(
            iaddr,
            "POST",
            "/internal/v1/triggers/cron",
            Some(ADMIN_AUTH),
            "{}"
        )
        .status,
        405
    );

    // 4. GET single & list -> 200 OK (addressed by opaque `cron-*` id, not name)
    let by_name = http(
        addr,
        "GET",
        "/v1/triggers/cron/nightly-backup",
        Some(&auth_a),
        "",
    );
    assert_eq!(
        by_name.status, 400,
        "name lookup must fail: {}",
        by_name.body
    );

    let got = http(
        addr,
        "GET",
        &format!("/v1/triggers/cron/{cron_id}"),
        Some(&auth_a),
        "",
    );
    assert_eq!(got.status, 200, "body: {}", got.body);
    assert_eq!(json_str(&got.body, "id").as_deref(), Some(cron_id.as_str()));
    assert_eq!(
        json_str(&got.body, "schedule_id").as_deref(),
        Some(cron_id.as_str())
    );

    let list = http(addr, "GET", "/v1/triggers/cron", Some(&auth_a), "");
    assert_eq!(list.status, 200, "body: {}", list.body);
    assert!(list.body.contains(r#""name":"nightly-backup""#));

    // 5. PATCH atomically updates expr, flags, target & recomputes next_firing_unix_ms
    let patch_argv = http(
        addr,
        "PATCH",
        &format!("/v1/triggers/cron/{cron_id}"),
        Some(&auth_a),
        r#"{"argv":["/bin/true"]}"#,
    );
    assert_eq!(patch_argv.status, 400, "body: {}", patch_argv.body);

    let patched = http(
        addr,
        "PATCH",
        &format!("/v1/triggers/cron/{cron_id}"),
        Some(&auth_a),
        r#"{"expr":"*/15 * * * *","at_least_once":false,"cancel_existing_run":true,"target_function":null,"target_image":"ghcr.io/rvisor/backup:v2"}"#,
    );
    assert_eq!(patched.status, 200, "body: {}", patched.body);
    assert_eq!(
        json_str(&patched.body, "expr").as_deref(),
        Some("*/15 * * * *")
    );
    assert_eq!(json_bool(&patched.body, "at_least_once"), Some(false));
    assert_eq!(json_bool(&patched.body, "cancel_existing_run"), Some(true));
    assert_eq!(
        json_str(&patched.body, "target_image").as_deref(),
        Some("ghcr.io/rvisor/backup:v2")
    );
    let next_ts_ms =
        json_u64(&patched.body, "next_firing_unix_ms").expect("recomputed next firing");
    assert_eq!(next_ts_ms % (15 * 60 * 1000), 0);

    // PATCH clearing the only remaining target -> 400 Bad Request
    let bad_patch = http(
        addr,
        "PATCH",
        &format!("/v1/triggers/cron/{cron_id}"),
        Some(&auth_a),
        r#"{"target_image":null}"#,
    );
    assert_eq!(bad_patch.status, 400, "body: {}", bad_patch.body);

    // PATCH disabling sets next_firing_unix_ms to null
    let disabled = http(
        addr,
        "PATCH",
        &format!("/v1/triggers/cron/{cron_id}"),
        Some(&auth_a),
        r#"{"enabled":false}"#,
    );
    assert_eq!(disabled.status, 200, "body: {}", disabled.body);
    assert_eq!(json_bool(&disabled.body, "enabled"), Some(false));
    assert!(disabled.body.contains(r#""next_firing_unix_ms":null"#));

    // 6. DELETE -> 200 OK {"deleted":true,"id":"cron-*"}, then 404
    let del = http(
        addr,
        "DELETE",
        &format!("/v1/triggers/cron/{cron_id}"),
        Some(&auth_a),
        "",
    );
    assert_eq!(del.status, 200, "body: {}", del.body);
    assert_eq!(json_bool(&del.body, "deleted"), Some(true));
    assert_eq!(json_str(&del.body, "id").as_deref(), Some(cron_id.as_str()));

    let after_del = http(
        addr,
        "GET",
        &format!("/v1/triggers/cron/{cron_id}"),
        Some(&auth_a),
        "",
    );
    assert_eq!(after_del.status, 404);
    let del_again = http(
        addr,
        "DELETE",
        &format!("/v1/triggers/cron/{cron_id}"),
        Some(&auth_a),
        "",
    );
    assert_eq!(del_again.status, 404);
}

#[test]
fn cron_tenant_isolation_and_auth_fail_closed() {
    let (srv, auth_a, auth_b) = start_server_with_tenants();
    let addr = srv.local_addr();
    let iaddr = srv.internal_addr();

    // Unauthenticated requests -> 401
    for (target_addr, method, path) in [
        (addr, "GET", "/v1/triggers/cron"),
        (addr, "POST", "/v1/triggers/cron"),
        (addr, "GET", "/v1/triggers/cron/cron-0000000000000001"),
        (iaddr, "GET", "/internal/v1/triggers/cron"),
    ] {
        let r = http(target_addr, method, path, None, "{}");
        assert_eq!(r.status, 401, "{method} {path} -> {}", r.body);
    }

    // Tenant A creates `shared-name`.
    let r_a = http(
        addr,
        "POST",
        "/v1/triggers/cron",
        Some(&auth_a),
        r#"{"name":"shared-name","expr":"0 * * * *","target_function":"fn-a"}"#,
    );
    assert_eq!(r_a.status, 201, "body: {}", r_a.body);
    let cron_id_a = json_str(&r_a.body, "id").expect("cron id A");

    // Tenant B gets 404 (zero cross-tenant existence oracle) on GET / PATCH / DELETE.
    assert_eq!(
        http(
            addr,
            "GET",
            &format!("/v1/triggers/cron/{cron_id_a}"),
            Some(&auth_b),
            ""
        )
        .status,
        404
    );
    assert_eq!(
        http(
            addr,
            "PATCH",
            &format!("/v1/triggers/cron/{cron_id_a}"),
            Some(&auth_b),
            r#"{"enabled":false}"#
        )
        .status,
        404
    );
    assert_eq!(
        http(
            addr,
            "DELETE",
            &format!("/v1/triggers/cron/{cron_id_a}"),
            Some(&auth_b),
            ""
        )
        .status,
        404
    );
    // Tenant B list is empty.
    let list_b = http(addr, "GET", "/v1/triggers/cron", Some(&auth_b), "");
    assert_eq!(list_b.status, 200);
    assert_eq!(list_b.body.trim(), r#"{"triggers":[]}"#);

    // Tenant B passing Tenant A's tenant_id -> 403 Forbidden.
    assert_eq!(
        http(
            addr,
            "POST",
            "/v1/triggers/cron",
            Some(&auth_b),
            r#"{"tenant_id":10,"name":"hijack","expr":"* * * * *","target_function":"fn"}"#
        )
        .status,
        403
    );
    assert_eq!(
        http(
            addr,
            "GET",
            "/v1/triggers/cron?tenant_id=10",
            Some(&auth_b),
            ""
        )
        .status,
        403
    );

    // Tenant keys cannot access `/internal/v1/triggers/cron` -> 403 Forbidden.
    assert_eq!(
        http(
            iaddr,
            "GET",
            "/internal/v1/triggers/cron",
            Some(&auth_a),
            ""
        )
        .status,
        403
    );

    // Tenant B can create its own `shared-name` independently.
    let r_b = http(
        addr,
        "POST",
        "/v1/triggers/cron",
        Some(&auth_b),
        r#"{"name":"shared-name","expr":"*/10 * * * *","spec_digest":"sha256:abc"}"#,
    );
    assert_eq!(r_b.status, 201, "body: {}", r_b.body);
    let cron_id_b = json_str(&r_b.body, "id").expect("cron id B");
    assert_ne!(cron_id_a, cron_id_b);

    // Admin sees both triggers sorted deterministically by (tenant_id, name) on both public & internal routes.
    for (target_addr, path) in [
        (addr, "/v1/triggers/cron"),
        (iaddr, "/internal/v1/triggers/cron"),
    ] {
        let all = http(target_addr, "GET", path, Some(ADMIN_AUTH), "");
        assert_eq!(all.status, 200, "{path} -> {}", all.body);
        let pos_10 = all.body.find(r#""tenant_id":10"#).expect("tenant 10");
        let pos_20 = all.body.find(r#""tenant_id":20"#).expect("tenant 20");
        assert!(
            pos_10 < pos_20,
            "expected deterministic (tenant_id, name) sort"
        );
    }

    // Admin `?tenant_id=20` filters to tenant 20 only.
    let only_20 = http(
        addr,
        "GET",
        "/v1/triggers/cron?tenant_id=20",
        Some(ADMIN_AUTH),
        "",
    );
    assert_eq!(only_20.status, 200);
    assert!(!only_20.body.contains(r#""tenant_id":10"#));
    assert!(only_20.body.contains(r#""tenant_id":20"#));
}

#[test]
fn cron_fail_closed_when_no_auth_configured() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let srv = ApiServer::start(ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(log),
    ))
    .expect("start unauth server");
    let addr = srv.local_addr();
    let iaddr = srv.internal_addr();

    assert_eq!(http(addr, "GET", "/v1/triggers/cron", None, "").status, 401);
    assert_eq!(
        http(iaddr, "GET", "/internal/v1/triggers/cron", None, "").status,
        401
    );
}

#[test]
fn cron_all_four_flag_combinations_roundtrip_and_plan_deterministic_ids() {
    let (srv, auth_a, _) = start_server_with_tenants();
    let addr = srv.local_addr();

    let combos = [
        ("combo-tf", true, false),
        ("combo-tt", true, true),
        ("combo-ff", false, false),
        ("combo-ft", false, true),
    ];

    let mut schedule_ids: Vec<(String, u64, bool, bool)> = Vec::new();
    for (name, at_least_once, cancel_existing_run) in combos {
        let body = format!(
            r#"{{"name":"{name}","expr":"*/5 * * * *","target_function":"fn-{name}","at_least_once":{at_least_once},"cancel_existing_run":{cancel_existing_run}}}"#
        );
        let created = http(addr, "POST", "/v1/triggers/cron", Some(&auth_a), &body);
        assert_eq!(created.status, 201, "{name}: {}", created.body);
        assert_eq!(
            json_bool(&created.body, "at_least_once"),
            Some(at_least_once)
        );
        assert_eq!(
            json_bool(&created.body, "cancel_existing_run"),
            Some(cancel_existing_run)
        );
        let cron_id = json_str(&created.body, "id").expect("id");
        let sid = parse_opaque_id_u64(ID_PREFIX_CRON, &cron_id).expect("schedule_id");
        schedule_ids.push((name.to_owned(), sid, at_least_once, cancel_existing_run));

        // GET round-trip preserves exact orthogonal flags.
        let fetched = http(
            addr,
            "GET",
            &format!("/v1/triggers/cron/{cron_id}"),
            Some(&auth_a),
            "",
        );
        assert_eq!(fetched.status, 200);
        assert_eq!(
            json_bool(&fetched.body, "at_least_once"),
            Some(at_least_once)
        );
        assert_eq!(
            json_bool(&fetched.body, "cancel_existing_run"),
            Some(cancel_existing_run)
        );
    }

    // Plan due firings 15 minutes past the latest trigger's first firing so
    // the test never flakes if the loop above straddles a 5-minute wall-clock
    // boundary.
    let mut trigger_nexts: Vec<(String, u64, bool, bool, u64)> = Vec::new();
    let mut max_next = 0u64;
    for (name, sid, at_least_once, cancel_existing_run) in schedule_ids {
        let next_ts = srv
            .cron_triggers()
            .get(10 as ProjectId, &name)
            .expect("trigger exists")
            .next_firing_unix_sec
            .expect("next_firing");
        max_next = max_next.max(next_ts);
        trigger_nexts.push((name, sid, at_least_once, cancel_existing_run, next_ts));
    }
    let target_now = max_next + 15 * 60; // at least 4 five-minute slots: +0, +5, +10, +15
    let planned = srv.cron_triggers().plan_due_firings(target_now);

    for (name, sid, at_least_once, cancel_existing_run, next_ts) in trigger_nexts {
        let items: Vec<_> = planned.iter().filter(|p| p.name == name).collect();
        let expected_len = if at_least_once {
            ((target_now - next_ts) / (5 * 60) + 1) as usize
        } else {
            1
        };
        assert_eq!(items.len(), expected_len, "trigger {name}");
        for item in items {
            assert_eq!(item.schedule_id, sid);
            assert_eq!(item.tenant_id, 10);
            assert_eq!(item.cancel_existing_run, cancel_existing_run);
            assert_eq!(
                item.firing_request_id,
                deterministic_cron_firing_id(sid, item.scheduled_unix_sec)
            );
        }
    }
}
