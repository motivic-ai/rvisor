#![forbid(unsafe_code)]

//! End-to-end integration tests for Wave 2B #2900:
//! 1. `init_snapshot`, `init_snapshot_id`, and `base_snapshot_id` warm-pool fields on Functions.
//! 2. `/v1/server-templates` & `/v1/server-templates/<name>/pools/<variant>` CRUD + tenant isolation.
//! 3. `GET /internal/v1/ingress/lookup` multi-variant JSON emission matching `rvisor-infra-edge`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use rvisor_common::id::{ID_PREFIX_SNAP, format_opaque_id_u64};
use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, TenantQuotaMode, TenantRecord, TenantRegistry,
};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::{JobKind, LeaderTerm};

const ADMIN_KEY: &str = "admin-variant-pools-test-key";

struct RawResponse {
    status: u16,
    body: String,
}

fn temp_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .expect("create temp dir")
}

fn http_send(
    addr: SocketAddr,
    token: Option<&str>,
    method: &str,
    path: &str,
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
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(tok) = token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    stream.write_all(req.as_bytes()).expect("write request");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body_part) = text.split_once("\r\n\r\n").expect("http framing");
    let status_line = head.lines().next().expect("status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse::<u16>()
        .expect("numeric status");
    RawResponse {
        status,
        body: body_part.to_owned(),
    }
}

fn start_test_api_with_log() -> (tempfile::TempDir, ApiServer, SharedShardLog, String, String) {
    let dir = temp_dir("rvisor-api-variant-pools-");
    let log = SharedShardLog::new(
        ShardLog::open(dir.path(), 0, LeaderTerm(1)).expect("open WAL ShardLog"),
    );
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(
            10,
            "tenant-a",
            TenantQuotaMode::HomeShard,
        ))
        .expect("create tenant 10");
    tenants
        .create_tenant(TenantRecord::new(
            20,
            "tenant-b",
            TenantQuotaMode::HomeShard,
        ))
        .expect("create tenant 20");
    let key_a = tenants
        .issue_api_key(10, "key-a")
        .expect("issue key a")
        .plaintext_key;
    let key_b = tenants
        .issue_api_key(20, "key-b")
        .expect("issue key b")
        .plaintext_key;

    let cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(log.clone()),
    )
    .with_api_key(Some(ADMIN_KEY.to_owned()))
    .with_tenants(tenants);
    let api = ApiServer::start(cfg).expect("start ApiServer");
    (dir, api, log, key_a, key_b)
}

fn start_test_api() -> (tempfile::TempDir, ApiServer, String, String) {
    let (dir, api, _log, key_a, key_b) = start_test_api_with_log();
    (dir, api, key_a, key_b)
}

fn extract_json_str<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!(r#""{key}":"#);
    let start = body.find(&needle)? + needle.len();
    let rest = body.get(start..)?;
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(&rest[..end])
}

#[test]
fn function_init_snapshot_fields_and_bare_runtime_rejection() {
    let (_dir, api, key_a, _key_b) = start_test_api();
    let addr = api.local_addr();
    let int_addr = api.internal_addr();

    let base_snap = format_opaque_id_u64(ID_PREFIX_SNAP, 0x1001);
    let warm_snap = format_opaque_id_u64(ID_PREFIX_SNAP, 0x2002);

    // 1. Create a function with init_snapshot: true and base_snapshot_id.
    let create_body = format!(
        r#"{{"name":"embed-fn","image":"registry.local/embed:v1","init_snapshot":true,"base_snapshot_id":"{base_snap}"}}"#
    );
    let create_resp = http_send(addr, Some(&key_a), "POST", "/v1/functions", &create_body);
    assert_eq!(create_resp.status, 201, "body={}", create_resp.body);
    assert!(
        create_resp.body.contains(r#""init_snapshot":true"#),
        "body={}",
        create_resp.body
    );
    assert!(
        create_resp
            .body
            .contains(&format!(r#""base_snapshot_id":"{base_snap}""#)),
        "body={}",
        create_resp.body
    );

    // 2. Attach captured warm init_snapshot_id via POST /v1/functions/<name>/init-snapshot.
    let set_snap_body = format!(r#"{{"init_snapshot_id":"{warm_snap}"}}"#);
    let set_snap = http_send(
        addr,
        Some(&key_a),
        "POST",
        "/v1/functions/embed-fn/init-snapshot",
        &set_snap_body,
    );
    assert_eq!(set_snap.status, 200, "body={}", set_snap.body);
    assert!(
        set_snap
            .body
            .contains(&format!(r#""init_snapshot_id":"{warm_snap}""#)),
        "body={}",
        set_snap.body
    );

    // 3. GET /v1/functions/<name> exposes init_snapshot, base_snapshot_id, and init_snapshot_id.
    let get_resp = http_send(addr, Some(&key_a), "GET", "/v1/functions/embed-fn", "");
    assert_eq!(get_resp.status, 200, "body={}", get_resp.body);
    assert!(get_resp.body.contains(r#""init_snapshot":true"#));
    assert!(
        get_resp
            .body
            .contains(&format!(r#""base_snapshot_id":"{base_snap}""#))
    );
    assert!(
        get_resp
            .body
            .contains(&format!(r#""init_snapshot_id":"{warm_snap}""#))
    );

    // 4. GET /internal/v1/functions exposes the same warm-pool fields to the autoscaler/workers.
    let int_list = http_send(
        int_addr,
        Some(ADMIN_KEY),
        "GET",
        "/internal/v1/functions",
        "",
    );
    assert_eq!(int_list.status, 200, "body={}", int_list.body);
    assert!(int_list.body.contains(r#""init_snapshot":true"#));
    assert!(
        int_list
            .body
            .contains(&format!(r#""base_snapshot_id":"{base_snap}""#))
    );
    assert!(
        int_list
            .body
            .contains(&format!(r#""init_snapshot_id":"{warm_snap}""#))
    );

    // 5. Invalid snapshot ID is rejected with 400.
    let bad_snap = http_send(
        addr,
        Some(&key_a),
        "POST",
        "/v1/functions/embed-fn/init-snapshot",
        r#"{"init_snapshot_id":"not-a-valid-snap-id"}"#,
    );
    assert_eq!(bad_snap.status, 400, "body={}", bad_snap.body);

    // 6. init_snapshot: true on runtime "bare" is rejected with 400.
    let bare_resp = http_send(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/functions",
        r#"{"name":"bare-fn","image":"registry.local/bare:v1","runtime":"bare","init_snapshot":true}"#,
    );
    assert_eq!(bare_resp.status, 400, "body={}", bare_resp.body);
}

#[test]
fn server_template_variant_pools_isolation_and_ingress_lookup_wire_contract() {
    let (_dir, api, key_a, key_b) = start_test_api();
    let addr = api.local_addr();
    let int_addr = api.internal_addr();

    let base_snap = format_opaque_id_u64(ID_PREFIX_SNAP, 0x3001);
    let snap_8b = format_opaque_id_u64(ID_PREFIX_SNAP, 0x3002);
    let snap_70b = format_opaque_id_u64(ID_PREFIX_SNAP, 0x3003);

    // 1. Create a ServerTemplate bound to service_id "svc-llm" with HeaderExact + PathPrefix rules.
    let ver_before = api.ingress().directory_version();
    let tpl_body = format!(
        r#"{{
            "name": "llm-shell",
            "service_id": "svc-llm",
            "base_image": "registry.local/vllm:v1",
            "base_snapshot_id": "{base_snap}",
            "init_snapshot": true,
            "default_variant": "llama-8b",
            "variant_rules": [
                {{"kind": "header_exact", "header_name": "X-Model", "value": "llama-70b", "variant": "llama-70b"}},
                {{"kind": "path_prefix", "prefix": "/llama-70b/", "strip_prefix": true, "variant": "llama-70b"}}
            ]
        }}"#
    );
    let create_tpl = http_send(
        addr,
        Some(&key_a),
        "POST",
        "/v1/server-templates",
        &tpl_body,
    );
    assert_eq!(create_tpl.status, 201, "body={}", create_tpl.body);
    assert!(
        api.ingress().directory_version() > ver_before,
        "creating a server template must bump directory_version"
    );

    // 2. Attach two variant pools with hierarchical init_snapshot_ids.
    let pool_8b_body = format!(
        r#"{{
            "service_id": "svc-llm--llama-8b",
            "init_snapshot": true,
            "init_snapshot_id": "{snap_8b}",
            "env": {{"MODEL_ID": "meta-llama/Llama-3.1-8B"}},
            "gpu_kind": "a100",
            "gpu_count": 1
        }}"#
    );
    let put_8b = http_send(
        addr,
        Some(&key_a),
        "PUT",
        "/v1/server-templates/llm-shell/pools/llama-8b",
        &pool_8b_body,
    );
    assert_eq!(put_8b.status, 201, "body={}", put_8b.body);

    let pool_70b_body = format!(
        r#"{{
            "service_id": "svc-llm--llama-70b",
            "init_snapshot": true,
            "init_snapshot_id": "{snap_70b}",
            "env": {{"MODEL_ID": "meta-llama/Llama-3.1-70B"}},
            "gpu_kind": "h100",
            "gpu_count": 4
        }}"#
    );
    let put_70b = http_send(
        addr,
        Some(&key_a),
        "PUT",
        "/v1/server-templates/llm-shell/pools/llama-70b",
        &pool_70b_body,
    );
    assert_eq!(put_70b.status, 201, "body={}", put_70b.body);

    // 2b. Single source of truth: both variant pools live directly in FunctionPoolRecord.variants[]
    //     in FunctionPoolStore (no shadow VariantPoolRegistry).
    let stored_rec = api
        .functions()
        .get(10, "llm-shell")
        .expect("ServerTemplate must be stored as a FunctionPoolRecord");
    assert_eq!(stored_rec.service_id.as_deref(), Some("svc-llm"));
    assert_eq!(stored_rec.default_variant.as_deref(), Some("llama-8b"));
    assert_eq!(stored_rec.variant_rules.len(), 2);
    assert_eq!(stored_rec.variants.len(), 2);
    assert_eq!(stored_rec.variants[0].variant, "llama-70b");
    assert_eq!(stored_rec.variants[1].variant, "llama-8b");

    // 3. Cross-tenant isolation: tenant B gets 404 on tenant A's template and pools.
    let cross_get = http_send(
        addr,
        Some(&key_b),
        "GET",
        "/v1/server-templates/llm-shell",
        "",
    );
    assert_eq!(cross_get.status, 404, "body={}", cross_get.body);

    let cross_pools = http_send(
        addr,
        Some(&key_b),
        "GET",
        "/v1/server-templates/llm-shell/pools",
        "",
    );
    assert_eq!(cross_pools.status, 404, "body={}", cross_pools.body);

    let cross_pool = http_send(
        addr,
        Some(&key_b),
        "GET",
        "/v1/server-templates/llm-shell/pools/llama-8b",
        "",
    );
    assert_eq!(cross_pool.status, 404, "body={}", cross_pool.body);

    let cross_del = http_send(
        addr,
        Some(&key_b),
        "DELETE",
        "/v1/server-templates/llm-shell",
        "",
    );
    assert_eq!(cross_del.status, 404, "body={}", cross_del.body);

    // 4. Register the parent ingress route (`llm.apps.rvisor.local` -> `svc-llm`),
    //    a live backing pool route for `svc-llm--llama-70b` with a replica endpoint,
    //    and an unrelated single-pool route (`plain.apps.rvisor.local` -> `svc-plain`).
    let reg_parent = http_send(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"llm.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-llm","tenant_id":10,"balancing_policy":"least_in_flight","scale_from_zero":true,"drain_timeout_ms":5000,"replicas":[]}}"#,
    );
    assert_eq!(reg_parent.status, 201, "body={}", reg_parent.body);

    let sb_70b = http_send(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/sandboxes",
        r#"{"tenant_id":10,"wait":false}"#,
    );
    assert_eq!(sb_70b.status, 201, "body={}", sb_70b.body);
    let sb_70b_id = sb_70b
        .body
        .split("\"job_id\":\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("created job_id")
        .to_owned();

    let reg_70b_pool = http_send(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        &format!(
            r#"{{"hostname":"llama70b.apps.rvisor.local","tenant_id":10,"target":{{"kind":"replica_pool","service_id":"svc-llm--llama-70b","tenant_id":10,"balancing_policy":"least_in_flight","scale_from_zero":true,"drain_timeout_ms":5000,"replicas":[{{"job_id":"{sb_70b_id}","endpoint":"127.0.0.1:9101","state":"ready"}}]}}}}"#
        ),
    );
    assert_eq!(reg_70b_pool.status, 201, "body={}", reg_70b_pool.body);

    let reg_plain = http_send(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/ingress/routes",
        r#"{"hostname":"plain.apps.rvisor.local","tenant_id":10,"target":{"kind":"replica_pool","service_id":"svc-plain","tenant_id":10,"balancing_policy":"round_robin","scale_from_zero":false,"drain_timeout_ms":5000,"replicas":[]}}"#,
    );
    assert_eq!(reg_plain.status, 201, "body={}", reg_plain.body);

    // 5. Query GET /internal/v1/ingress/lookup?host=llm.apps.rvisor.local and verify exact
    //    `rvisor-infra-edge` multi-variant JSON contract.
    let lookup = http_send(
        int_addr,
        Some(ADMIN_KEY),
        "GET",
        "/internal/v1/ingress/lookup?host=llm.apps.rvisor.local",
        "",
    );
    assert_eq!(lookup.status, 200, "body={}", lookup.body);
    assert!(
        lookup.body.contains(r#""default_variant":"llama-8b""#),
        "body={}",
        lookup.body
    );
    assert!(
        lookup
            .body
            .contains(r#""kind":"header_exact","value":"llama-70b","variant":"llama-70b""#)
            || (lookup.body.contains(r#""kind":"header_exact""#)
                && lookup.body.contains(r#""header_name":"X-Model""#)
                && lookup.body.contains(r#""value":"llama-70b""#)),
        "body={}",
        lookup.body
    );
    assert!(
        lookup.body.contains(r#""kind":"path_prefix""#)
            && lookup.body.contains(r#""prefix":"/llama-70b""#)
            && lookup.body.contains(r#""strip_prefix":true"#),
        "normalized path_prefix rule expected: body={}",
        lookup.body
    );
    assert!(
        lookup.body.contains(r#""variants":["#),
        "variants array expected: body={}",
        lookup.body
    );
    assert!(
        lookup.body.contains(r#""variant":"llama-8b""#)
            && lookup.body.contains(r#""service_id":"svc-llm--llama-8b""#),
        "llama-8b variant target expected: body={}",
        lookup.body
    );
    assert!(
        lookup.body.contains(r#""variant":"llama-70b""#)
            && lookup.body.contains(r#""service_id":"svc-llm--llama-70b""#)
            && lookup.body.contains(r#""endpoint":"127.0.0.1:9101""#),
        "llama-70b variant target with live replica expected: body={}",
        lookup.body
    );

    // 6. Plain non-variant service lookup omits variant_rules, default_variant, and variants.
    let plain_lookup = http_send(
        int_addr,
        Some(ADMIN_KEY),
        "GET",
        "/internal/v1/ingress/lookup?host=plain.apps.rvisor.local",
        "",
    );
    assert_eq!(plain_lookup.status, 200, "body={}", plain_lookup.body);
    assert!(
        !plain_lookup.body.contains("variant_rules")
            && !plain_lookup.body.contains("default_variant")
            && !plain_lookup.body.contains("\"variants\""),
        "plain service must omit variant routing fields: body={}",
        plain_lookup.body
    );

    // 7. Deleting the function pool via DELETE /v1/functions/<name> immediately removes its
    //    ServerTemplate and ingress variant routing (zero dual-store drift).
    let del_fn = http_send(addr, Some(&key_a), "DELETE", "/v1/functions/llm-shell", "");
    assert_eq!(del_fn.status, 200, "body={}", del_fn.body);
    let gone_tpl = http_send(
        addr,
        Some(&key_a),
        "GET",
        "/v1/server-templates/llm-shell",
        "",
    );
    assert_eq!(gone_tpl.status, 404, "body={}", gone_tpl.body);
    let after_del_lookup = http_send(
        int_addr,
        Some(ADMIN_KEY),
        "GET",
        "/internal/v1/ingress/lookup?host=llm.apps.rvisor.local",
        "",
    );
    assert_eq!(
        after_del_lookup.status, 200,
        "body={}",
        after_del_lookup.body
    );
    assert!(
        !after_del_lookup.body.contains("variant_rules")
            && !after_del_lookup.body.contains("\"variants\""),
        "deleting function pool must clear variant routing: body={}",
        after_del_lookup.body
    );
}

#[test]
fn scale_up_function_pool_wires_init_snapshot_id_and_cold_boot_fallback() {
    let (_dir, api, log, key_a, _key_b) = start_test_api_with_log();
    let addr = api.local_addr();
    let int_addr = api.internal_addr();

    let spec_hex = "ab".repeat(32);

    // Helper: create a seed sandbox for tenant 10, record a snapshot manifest owner in the log,
    // and query GET /v1/sandboxes/<id> so the API registers the opaque `snap-*` ID.
    let capture_snap = |manifest: [u8; 32]| -> String {
        let create_sb = http_send(
            addr,
            Some(&key_a),
            "POST",
            "/v1/sandboxes",
            r#"{"wait":false}"#,
        );
        assert_eq!(create_sb.status, 201, "body={}", create_sb.body);
        let job_id_str = extract_json_str(&create_sb.body, "job_id")
            .expect("job_id in sandbox create response")
            .to_owned();
        let job_id: rvisor_protocol::JobId = job_id_str.parse().expect("parse job_id");
        let term = rvisor_protocol::LeaderTerm(1);
        log.append_placement(
            term,
            rvisor_protocol::PlacementRecord::assigned(
                job_id,
                1,
                rvisor_protocol::Attempt(1),
                rvisor_protocol::PlacementEpoch(1),
                0,
                0,
                1_000,
            ),
        )
        .expect("append seed placement");
        let snap_blob = rvisor_protocol::BlobId::new(
            rvisor_protocol::BlobTag::new(
                rvisor_protocol::HashAlgorithm::Sha256Leaf,
                rvisor_protocol::BlobClass::Index,
            ),
            manifest,
        );
        log.append_exit_with_result(
            term,
            rvisor_protocol::ExitRecord {
                record_version: rvisor_protocol::RECORD_VERSION,
                job_id,
                reason: rvisor_protocol::ExitReason::Moved,
                worker_id: 1,
                epoch: rvisor_protocol::PlacementEpoch(1),
                attempt: rvisor_protocol::Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            Some(snap_blob),
        )
        .expect("append seed moved exit");
        log.record_manifest_owner(job_id, manifest, 0)
            .expect("record manifest owner");
        let get_sb = http_send(
            addr,
            Some(&key_a),
            "GET",
            &format!("/v1/sandboxes/{job_id_str}"),
            "",
        );
        assert_eq!(get_sb.status, 200, "body={}", get_sb.body);
        extract_json_str(&get_sb.body, "last_snapshot_id")
            .expect("last_snapshot_id in sandbox GET response")
            .to_owned()
    };

    let pool_manifest = [0xD1u8; 32];
    let variant_manifest = [0xD2u8; 32];
    let pool_snap_id = capture_snap(pool_manifest);
    let variant_snap_id = capture_snap(variant_manifest);

    let scale_fn = |name: &str, desired: u32| -> RawResponse {
        let body = format!(
            r#"{{"tenant_id":10,"name":"{name}","revision":1,"desired_replicas":{desired},"sample":{{"queued":1,"in_flight":0,"oldest_queued_age_ms":10,"sampled_at_unix_ms":1700000000000}}}}"#
        );
        http_send(
            int_addr,
            Some(ADMIN_KEY),
            "POST",
            "/internal/v1/functions/scale",
            &body,
        )
    };

    let fn_job_manifests = || -> Vec<[u8; 32]> {
        log.list_jobs()
            .into_iter()
            .filter_map(|j| {
                let cr = log.query_job(j.job_id).create_request?;
                (cr.kind == JobKind::Function).then_some(cr.manifest_digest)
            })
            .collect()
    };

    // 1. Pool with pool-level init_snapshot_id set boots replicas with resolved manifest_digest.
    let create_warm = http_send(
        addr,
        Some(&key_a),
        "POST",
        "/v1/functions",
        &format!(
            r#"{{"name":"warm-fn","spec_digest":"{spec_hex}","init_snapshot":true,"init_snapshot_id":"{pool_snap_id}"}}"#
        ),
    );
    assert_eq!(create_warm.status, 201, "body={}", create_warm.body);
    let scale_warm = scale_fn("warm-fn", 1);
    assert_eq!(scale_warm.status, 200, "body={}", scale_warm.body);
    assert!(
        fn_job_manifests().contains(&pool_manifest),
        "expected replica create record to carry pool_manifest; got {:?}",
        fn_job_manifests()
    );

    // 2. Variant backing pool inherits per-variant init_snapshot_id from parent template's
    //    FunctionPoolRecord.variants[] when scaling up.
    let create_tpl = http_send(
        addr,
        Some(&key_a),
        "POST",
        "/v1/server-templates",
        r#"{"name":"chat-tpl","service_id":"svc-chat","base_image":"registry.local/chat:v1","init_snapshot":true,"default_variant":"small"}"#,
    );
    assert_eq!(create_tpl.status, 201, "body={}", create_tpl.body);
    let attach_var = http_send(
        addr,
        Some(&key_a),
        "PUT",
        "/v1/server-templates/chat-tpl/pools/small",
        &format!(
            r#"{{"service_id":"svc-chat--small","init_snapshot":true,"init_snapshot_id":"{variant_snap_id}"}}"#
        ),
    );
    assert_eq!(attach_var.status, 201, "body={}", attach_var.body);
    let create_var_fn = http_send(
        addr,
        Some(&key_a),
        "POST",
        "/v1/functions",
        r#"{"name":"svc-chat--small","image":"registry.local/chat:v1"}"#,
    );
    assert_eq!(create_var_fn.status, 201, "body={}", create_var_fn.body);
    let scale_var = scale_fn("svc-chat--small", 1);
    assert_eq!(scale_var.status, 200, "body={}", scale_var.body);
    assert!(
        fn_job_manifests().contains(&variant_manifest),
        "expected variant replica create record to carry variant_manifest; got {:?}",
        fn_job_manifests()
    );

    // 3. Pool without init_snapshot_id cold-boots normally (manifest_digest == [0u8; 32]).
    let create_cold = http_send(
        addr,
        Some(&key_a),
        "POST",
        "/v1/functions",
        &format!(r#"{{"name":"cold-fn","spec_digest":"{spec_hex}"}}"#),
    );
    assert_eq!(create_cold.status, 201, "body={}", create_cold.body);
    let scale_cold = scale_fn("cold-fn", 1);
    assert_eq!(scale_cold.status, 200, "body={}", scale_cold.body);
    assert!(
        fn_job_manifests().contains(&[0u8; 32]),
        "expected cold-boot replica create record to carry zero manifest_digest; got {:?}",
        fn_job_manifests()
    );

    // 4. Pool with an unresolvable init_snapshot_id fails closed with 404 init_snapshot_not_found.
    let missing_snap = format_opaque_id_u64(ID_PREFIX_SNAP, 0xDEAD_BEEF);
    let create_broken = http_send(
        addr,
        Some(&key_a),
        "POST",
        "/v1/functions",
        &format!(
            r#"{{"name":"broken-fn","spec_digest":"{spec_hex}","init_snapshot":true,"init_snapshot_id":"{missing_snap}"}}"#
        ),
    );
    assert_eq!(create_broken.status, 201, "body={}", create_broken.body);
    let count_before = fn_job_manifests().len();
    let scale_broken = scale_fn("broken-fn", 1);
    assert_eq!(scale_broken.status, 404, "body={}", scale_broken.body);
    assert!(
        scale_broken.body.contains("init_snapshot_not_found"),
        "body={}",
        scale_broken.body
    );
    assert_eq!(
        fn_job_manifests().len(),
        count_before,
        "failed init_snapshot_id resolution must not spawn any replica"
    );
}
