#![forbid(unsafe_code)]

//! Black-box HTTP integration tests for tenant-scoped Named Images (`/v1/images/*`),
//! Named Snapshots (`/v1/snapshots/*`), and `ImageRecipe` builds (`POST /v1/image-builds`).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rvisor_blob::{BlobId, BlobStore, LocalDirStore, hash_index};
use rvisor_common::id::{ID_PREFIX_IMAGE, ID_PREFIX_SNAP, validate_opaque_id};
use rvisor_image::{ImageBuildSpec, ImageReader};
use rvisor_infra_api::image_builds::parse_build_id;
use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, SpecStore, TenantQuotaMode, TenantRecord, TenantRegistry,
    format_blob_id_hex,
};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_infra_registry::{ManifestRegistry, ManualClock};
use rvisor_protocol::LeaderTerm;

fn temp_dir(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-api-named-{label}-"))
        .tempdir()
        .expect("create temp dir")
}

#[derive(Debug)]
struct Resp {
    status: u16,
    body: String,
}

impl Resp {
    fn field(&self, key: &str) -> Option<&str> {
        let needle = format!("\"{key}\":\"");
        let start = self.body.find(&needle)? + needle.len();
        let rest = &self.body[start..];
        let mut end = 0usize;
        let bytes = rest.as_bytes();
        while end < bytes.len() {
            if bytes[end] == b'\\' {
                end += 2;
                continue;
            }
            if bytes[end] == b'"' {
                return Some(&rest[..end]);
            }
            end += 1;
        }
        None
    }

    fn error(&self) -> Option<&str> {
        self.field("error")
    }
}

fn send_http(addr: SocketAddr, method: &str, path: &str, token: Option<&str>, body: &str) -> Resp {
    let mut stream = TcpStream::connect(addr).expect("connect to API");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();

    let mut head =
        format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\n");
    if let Some(tok) = token {
        head.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    if !body.is_empty() || method == "POST" || method == "PUT" {
        head.push_str("Content-Type: application/json\r\n");
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).expect("write head");
    if !body.is_empty() {
        stream.write_all(body.as_bytes()).expect("write body");
    }

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).expect("read status");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("parse status");

    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).expect("read header");
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_length = v.trim().parse().ok();
        }
    }

    let mut raw_body = Vec::new();
    if let Some(len) = content_length {
        raw_body.resize(len, 0);
        reader.read_exact(&mut raw_body).expect("read exact body");
    } else {
        reader.read_to_end(&mut raw_body).expect("read body");
    }

    Resp {
        status,
        body: String::from_utf8(raw_body).expect("utf8 body"),
    }
}

struct TestHarness {
    _tmp: tempfile::TempDir,
    server: ApiServer,
    log: SharedShardLog,
    blob_store: Arc<LocalDirStore>,
    now_ms: Arc<AtomicU64>,
    reg_clock: Arc<ManualClock>,
    admin_key: String,
    key_a: String,
    key_b: String,
}

impl TestHarness {
    fn start(label: &str) -> Self {
        let tmp = temp_dir(label);
        let blob_store =
            Arc::new(LocalDirStore::open(tmp.path().join("blobs")).expect("open blob store"));
        let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));

        let tenants = TenantRegistry::new();
        tenants
            .create_tenant(TenantRecord::new(1, "tenant-a", TenantQuotaMode::HomeShard))
            .unwrap();
        let key_a = tenants.issue_api_key(1, "key-a").unwrap().plaintext_key;
        tenants
            .create_tenant(TenantRecord::new(2, "tenant-b", TenantQuotaMode::HomeShard))
            .unwrap();
        let key_b = tenants.issue_api_key(2, "key-b").unwrap().plaintext_key;
        let admin_key = "rvk_admin_named_registry_test_key".to_owned();

        let now_ms = Arc::new(AtomicU64::new(1_700_000_000_000));
        let clock_ref = Arc::clone(&now_ms);
        let reg_clock = Arc::new(ManualClock::new(1_700_000_000_000));
        let registry = Arc::new(ManifestRegistry::in_memory(reg_clock.clone()));

        let config = ApiConfig::new(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            ApiBackend::EmbeddedLog(log.clone()),
        )
        .with_api_key(Some(admin_key.clone()))
        .with_tenants(tenants)
        .with_spec_store(SpecStore::new(blob_store.clone()))
        .with_clock(Arc::new(move || clock_ref.load(Ordering::Acquire)))
        .with_named_registry(registry);

        let server = ApiServer::start(config).expect("start ApiServer");

        Self {
            _tmp: tmp,
            server,
            log,
            blob_store,
            now_ms,
            reg_clock,
            admin_key,
            key_a,
            key_b,
        }
    }

    fn addr(&self) -> SocketAddr {
        self.server.local_addr()
    }

    fn advance_ms(&self, delta: u64) {
        let next = self.now_ms.fetch_add(delta, Ordering::AcqRel) + delta;
        self.reg_clock.set(next);
    }

    fn store_dummy_index(&self, seed: &[u8]) -> BlobId {
        let id = hash_index(seed);
        self.blob_store.put(&id, seed).expect("put dummy index");
        id
    }
}

#[test]
fn named_images_crud_and_tenant_isolation() {
    let h = TestHarness::start("images");
    let img_blob = h.store_dummy_index(b"ubuntu-dev-v1");
    let img_hex = format_blob_id_hex(&img_blob);

    // Tenant caller attempting raw `image_blob` registration fails closed with 403.
    let tenant_raw = send_http(
        h.addr(),
        "PUT",
        "/v1/images/ubuntu-dev",
        Some(&h.key_a),
        &format!(r#"{{"image_blob":"{img_hex}"}}"#),
    );
    assert_eq!(tenant_raw.status, 403, "{}", tenant_raw.body);
    assert_eq!(tenant_raw.error(), Some("forbidden"));

    // Admin registers `ubuntu-dev` for Tenant A using raw `image_blob`.
    let put = send_http(
        h.addr(),
        "PUT",
        "/v1/images/ubuntu-dev?tenant_id=1",
        Some(&h.admin_key),
        &format!(
            r#"{{"image_blob":"{img_hex}","description":"Ubuntu dev v1","labels":{{"env":"dev"}}}}"#
        ),
    );
    assert_eq!(put.status, 200, "{}", put.body);
    assert_eq!(put.field("name"), Some("ubuntu-dev"));
    assert_eq!(put.field("description"), Some("Ubuntu dev v1"));
    let opaque_id = put.field("image_id").expect("image_id");
    assert!(validate_opaque_id(ID_PREFIX_IMAGE, opaque_id).is_ok());

    // GET /v1/images lists Tenant A's named images, empty for Tenant B.
    let list_a = send_http(h.addr(), "GET", "/v1/images", Some(&h.key_a), "");
    assert_eq!(list_a.status, 200, "{}", list_a.body);
    assert!(list_a.body.contains("\"ubuntu-dev\""), "{}", list_a.body);

    let list_b = send_http(h.addr(), "GET", "/v1/images", Some(&h.key_b), "");
    assert_eq!(list_b.status, 200, "{}", list_b.body);
    assert_eq!(list_b.body.trim(), r#"{"images":[]}"#);

    // GET /v1/images/ubuntu-dev succeeds for Tenant A, 404 for Tenant B.
    let get_a = send_http(h.addr(), "GET", "/v1/images/ubuntu-dev", Some(&h.key_a), "");
    assert_eq!(get_a.status, 200, "{}", get_a.body);
    assert_eq!(get_a.field("image_id"), Some(opaque_id));

    let get_b = send_http(h.addr(), "GET", "/v1/images/ubuntu-dev", Some(&h.key_b), "");
    assert_eq!(get_b.status, 404, "{}", get_b.body);
    assert_eq!(get_b.error(), Some("named_image_not_found"));

    // Update description & labels for Tenant A (via admin for raw blob).
    h.advance_ms(5_000);
    let update = send_http(
        h.addr(),
        "PUT",
        "/v1/images/ubuntu-dev?tenant_id=1",
        Some(&h.admin_key),
        &format!(
            r#"{{"image_blob":"{img_hex}","description":"Ubuntu dev v2","labels":{{"env":"staging"}}}}"#
        ),
    );
    assert_eq!(update.status, 200, "{}", update.body);
    assert_eq!(update.field("description"), Some("Ubuntu dev v2"));
    assert!(update.body.contains("\"staging\""), "{}", update.body);

    // Tenant B cannot delete Tenant A's named image (404).
    let del_b = send_http(
        h.addr(),
        "DELETE",
        "/v1/images/ubuntu-dev",
        Some(&h.key_b),
        "",
    );
    assert_eq!(del_b.status, 404, "{}", del_b.body);

    // Tenant A deletes it -> 200 {"deleted":true,"name":"ubuntu-dev"}, then 404 on GET/DELETE.
    let del_a = send_http(
        h.addr(),
        "DELETE",
        "/v1/images/ubuntu-dev",
        Some(&h.key_a),
        "",
    );
    assert_eq!(del_a.status, 200, "{}", del_a.body);
    assert!(del_a.body.contains("\"deleted\":true"), "{}", del_a.body);
    assert_eq!(del_a.field("name"), Some("ubuntu-dev"));

    let get_after = send_http(h.addr(), "GET", "/v1/images/ubuntu-dev", Some(&h.key_a), "");
    assert_eq!(get_after.status, 404, "{}", get_after.body);
}

#[test]
fn named_snapshots_crud_ttl_expiry_isolation_and_clone_routing() {
    let h = TestHarness::start("snapshots");
    let snap_blob = h.store_dummy_index(b"warm-vllm-manifest");
    let snap_hex = format_blob_id_hex(&snap_blob);

    // Tenant caller attempting raw `manifest_blob` fails closed with 403, and
    // `snap-`-prefixed names are rejected with 400 so DELETE routing is never ambiguous.
    let tenant_raw = send_http(
        h.addr(),
        "PUT",
        "/v1/snapshots/warm-vllm",
        Some(&h.key_a),
        &format!(r#"{{"manifest_blob":"{snap_hex}"}}"#),
    );
    assert_eq!(tenant_raw.status, 403, "{}", tenant_raw.body);
    assert_eq!(tenant_raw.error(), Some("forbidden"));

    let reserved_prefix = send_http(
        h.addr(),
        "PUT",
        "/v1/snapshots/snap-v1?tenant_id=1",
        Some(&h.admin_key),
        &format!(r#"{{"manifest_blob":"{snap_hex}"}}"#),
    );
    assert_eq!(reserved_prefix.status, 400, "{}", reserved_prefix.body);
    assert_eq!(reserved_prefix.error(), Some("invalid_request"));

    // PUT /v1/snapshots/warm-vllm with 10s TTL for Tenant A (via admin raw blob).
    let put = send_http(
        h.addr(),
        "PUT",
        "/v1/snapshots/warm-vllm?tenant_id=1",
        Some(&h.admin_key),
        &format!(
            r#"{{"manifest_blob":"{snap_hex}","ttl_ms":10000,"description":"Warm vLLM weights","labels":{{"gpu":"h100"}}}}"#
        ),
    );
    assert_eq!(put.status, 200, "{}", put.body);
    assert_eq!(put.field("name"), Some("warm-vllm"));
    assert_eq!(put.field("description"), Some("Warm vLLM weights"));
    let sid = put.field("snapshot_id").expect("snapshot_id");
    assert!(validate_opaque_id(ID_PREFIX_SNAP, sid).is_ok());

    // GET /v1/snapshots lists it for Tenant A, empty for Tenant B.
    let list_a = send_http(h.addr(), "GET", "/v1/snapshots", Some(&h.key_a), "");
    assert_eq!(list_a.status, 200, "{}", list_a.body);
    assert!(list_a.body.contains("\"warm-vllm\""), "{}", list_a.body);

    let list_b = send_http(h.addr(), "GET", "/v1/snapshots", Some(&h.key_b), "");
    assert_eq!(list_b.status, 200, "{}", list_b.body);
    assert_eq!(list_b.body.trim(), r#"{"snapshots":[]}"#);

    // Cross-tenant GET/DELETE returns 404.
    let get_b = send_http(
        h.addr(),
        "GET",
        "/v1/snapshots/warm-vllm",
        Some(&h.key_b),
        "",
    );
    assert_eq!(get_b.status, 404, "{}", get_b.body);
    let del_b = send_http(
        h.addr(),
        "DELETE",
        "/v1/snapshots/warm-vllm",
        Some(&h.key_b),
        "",
    );
    assert_eq!(del_b.status, 404, "{}", del_b.body);

    // Confirm 3-segment /v1/snapshots/<snap_id>/clone still routes to clone handler.
    let clone_resp = send_http(
        h.addr(),
        "POST",
        &format!("/v1/snapshots/{sid}/clone"),
        Some(&h.key_a),
        "{}",
    );
    assert_eq!(clone_resp.status, 404, "{}", clone_resp.body);
    assert_eq!(clone_resp.error(), Some("snapshot_not_found"));

    // Advance past 10s TTL: GET returns 404 and list filters it out.
    h.advance_ms(10_000);
    let get_expired = send_http(
        h.addr(),
        "GET",
        "/v1/snapshots/warm-vllm",
        Some(&h.key_a),
        "",
    );
    assert_eq!(get_expired.status, 404, "{}", get_expired.body);
    assert_eq!(get_expired.error(), Some("named_snapshot_not_found"));

    let list_expired = send_http(h.addr(), "GET", "/v1/snapshots", Some(&h.key_a), "");
    assert_eq!(list_expired.status, 200, "{}", list_expired.body);
    assert_eq!(list_expired.body.trim(), r#"{"snapshots":[]}"#);

    // Re-register without TTL and delete explicitly.
    let put2 = send_http(
        h.addr(),
        "PUT",
        "/v1/snapshots/warm-vllm?tenant_id=1",
        Some(&h.admin_key),
        &format!(r#"{{"manifest_blob":"{snap_hex}"}}"#),
    );
    assert_eq!(put2.status, 200, "{}", put2.body);

    let del_a = send_http(
        h.addr(),
        "DELETE",
        "/v1/snapshots/warm-vllm",
        Some(&h.key_a),
        "",
    );
    assert_eq!(del_a.status, 200, "{}", del_a.body);
    assert!(del_a.body.contains("\"deleted\":true"), "{}", del_a.body);
    assert_eq!(del_a.field("name"), Some("warm-vllm"));
}

#[test]
fn image_build_with_multistage_recipe_resolves_named_image_and_isolates_tenants() {
    let h = TestHarness::start("recipe-build");
    let base_blob = h.store_dummy_index(b"ubuntu-dev-base-image");
    let base_hex = format_blob_id_hex(&base_blob);

    // Register `ubuntu-dev` for Tenant A via admin.
    let put = send_http(
        h.addr(),
        "PUT",
        "/v1/images/ubuntu-dev?tenant_id=1",
        Some(&h.admin_key),
        &format!(r#"{{"image_blob":"{base_hex}"}}"#),
    );
    assert_eq!(put.status, 200, "{}", put.body);

    let recipe_payload = r#"{
        "recipe": {
            "platform": "linux/amd64",
            "target_stage": "runtime",
            "stages": [
                {
                    "name": "builder",
                    "base": {"named_image": "ubuntu-dev"},
                    "steps": [
                        {"kind": "workdir", "path": "/app"},
                        {
                            "kind": "run",
                            "command": "pip install torch",
                            "caches": [{"id": "pip-cache", "target": "/root/.cache/pip", "sharing": "locked"}]
                        }
                    ]
                },
                {
                    "name": "runtime",
                    "base": "scratch",
                    "steps": [
                        {"kind": "copy_from", "stage": "builder", "sources": ["/app"], "dest": "/app"},
                        {"kind": "entrypoint", "argv": ["/app/run"]}
                    ]
                }
            ]
        }
    }"#;

    // Tenant A submits build with recipe -> 202 Accepted with valid `build-*` ID.
    let build_a = send_http(
        h.addr(),
        "POST",
        "/v1/image-builds",
        Some(&h.key_a),
        recipe_payload,
    );
    assert_eq!(build_a.status, 202, "{}", build_a.body);
    let build_id_str = build_a.field("id").expect("build id");
    let job_id = parse_build_id(build_id_str).expect("valid build-* id");

    // Verify stored ImageBuildSpec pins `rvisor-image://ubuntu-dev` -> `base_blob`
    // and materializes a valid RVIM context containing the rendered Dockerfile.
    let status = h.log.query_job(job_id);
    let create_req = status.create_request.expect("create_request");
    let spec_id = BlobId::new(create_req.blob_tag, create_req.spec_digest);
    let spec = ImageBuildSpec::load(h.blob_store.as_ref(), &spec_id).expect("load ImageBuildSpec");
    assert_eq!(
        spec.stage_base_blobs.get("rvisor-image://ubuntu-dev"),
        Some(&base_blob)
    );
    assert_eq!(spec.target_stage.as_deref(), Some("runtime"));
    let _reader = ImageReader::load(h.blob_store.as_ref(), &spec.context_blob)
        .expect("materialized recipe context is a valid RVIM image");

    // Tenant B referencing Tenant A's named image fails closed with 404.
    let build_b = send_http(
        h.addr(),
        "POST",
        "/v1/image-builds",
        Some(&h.key_b),
        recipe_payload,
    );
    assert_eq!(build_b.status, 404, "{}", build_b.body);
    assert_eq!(build_b.error(), Some("named_image_not_found"));
}
