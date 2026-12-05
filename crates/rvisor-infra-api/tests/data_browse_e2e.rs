#![forbid(unsafe_code)]

//! End-to-end integration tests for `#1580` tenant-scoped data-browse HTTP routes over
//! `ControlStore` / `rvisor-infra-data`:
//! - `GET /v1/data/objects`
//! - `GET /v1/data/objects/{namespace}/{key}`
//! - `GET /v1/data/dicts/{namespace}/{name}`
//! - `GET /v1/data/queues/{namespace}/{name}/peek`

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_common::base64::encode_std;
use rvisor_infra_api::{ApiBackend, ApiConfig, ApiServer, TenantRecord, TenantRegistry, TierQuota};
use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataServer, DataServerHandle, DataService, DataServiceConfig,
    DurabilityMode, ListenEndpoint, LocalWalDataLog, ObjectKind, SystemClock,
};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::LeaderTerm;

const ADMIN_KEY: &str = "data-browse-admin-key";

struct RawResponse {
    status: u16,
    headers: String,
    body: String,
}

fn http_send(addr: SocketAddr, method: &str, path: &str, bearer: Option<&str>) -> RawResponse {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");

    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(tok) = bearer {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).expect("write request");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body_part) = text.split_once("\r\n\r\n").expect("http framing");
    let status_line = head.split("\r\n").next().expect("status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse::<u16>()
        .expect("numeric status");
    RawResponse {
        status,
        headers: head.to_owned(),
        body: body_part.to_owned(),
    }
}

fn start_data_server(dir: &std::path::Path) -> DataServerHandle {
    let wal_dir = dir.join("data-wal");
    let blob_dir = dir.join("data-blobs");
    fs::create_dir_all(&wal_dir).expect("create wal dir");
    fs::create_dir_all(&blob_dir).expect("create blob dir");
    let wal =
        Arc::new(LocalWalDataLog::open(&wal_dir, DurabilityMode::InMemory).expect("open data wal"));
    let blobs: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(&blob_dir).expect("open data blobs"));
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            wal,
            blobs,
            Arc::new(SystemClock::new()),
        )
        .expect("open data service"),
    );
    DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .expect("bind data server")
        .spawn()
}

fn make_tenant(tenant_id: u64, name: &str) -> TenantRecord {
    TenantRecord {
        tenant_id,
        name: name.to_owned(),
        quota_mode: rvisor_infra_api::router::TenantQuotaMode::HomeShard,
        enabled: true,
        on_demand: TierQuota::default_on_demand(),
        spot: TierQuota::default_spot(),
        batch: TierQuota::default_batch(),
        global_rate_limit: None,
        created_at_unix_ms: 1_700_000_000_000,
    }
}

fn embedded_backend(dir: &std::path::Path, label: &str) -> ApiBackend {
    let log_dir = dir.join(format!("log-{label}"));
    fs::create_dir_all(&log_dir).expect("create log dir");
    let shard = ShardLog::open(&log_dir, 0, LeaderTerm(1)).expect("open shard log");
    ApiBackend::EmbeddedLog(SharedShardLog::new(shard))
}

fn extract_json_str(body: &str, key: &str) -> Option<String> {
    let needle = format!(r#""{key}":"#);
    let idx = body.find(&needle)? + needle.len();
    let rest = &body[idx..];
    if rest.starts_with("null") {
        return None;
    }
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

#[test]
fn data_browse_e2e_covers_all_routes_pagination_security_and_errors() {
    let dir = tempfile::Builder::new()
        .prefix("rvisor-data-browse-e2e-")
        .tempdir()
        .expect("tempdir");
    let data_server = start_data_server(dir.path());
    let data_addr = data_server.bound_addr().to_string();

    // Seed objects in tenant-1, tenant-1/sub, tenant-2, and rvisor.control directly.
    let mut client = DataClient::connect_str(&data_addr).expect("connect data client");
    let dict_t1 = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "tenant-1",
            "config-dict",
        ))
        .expect("create dict");
    let queue_t1 = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "tenant-1",
            "jobs-queue",
        ))
        .expect("create queue");
    let _counter_t1 = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "tenant-1",
            "req-counter",
        ))
        .expect("create counter");
    let _sub_dict = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "tenant-1/sub",
            "nested",
        ))
        .expect("create sub dict");
    let _dict_t2 = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "tenant-2",
            "secret-t2",
        ))
        .expect("create t2 dict");
    let _ctrl_dict = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "rvisor.control",
            "internal",
        ))
        .expect("create rvisor.control dict");

    // Populate dict with UTF-8 + non-UTF-8 binary keys.
    let bin_key: Vec<u8> = vec![0xff, 0x00, 0xfe];
    let bin_val: Vec<u8> = vec![0x80, 0x81, 0x82, 0x83];
    client
        .dict_put(
            dict_t1.object_id,
            &[
                (b"alpha".as_slice(), b"one".as_slice()),
                (b"beta".as_slice(), b"two-long-value".as_slice()),
                (b"gamma".as_slice(), b"three".as_slice()),
                (bin_key.as_slice(), bin_val.as_slice()),
            ],
            false,
        )
        .expect("dict_put");

    // Populate queue with 3 messages, lease 1 as in-flight.
    client
        .queue_put_batch(
            queue_t1.object_id,
            &[
                b"msg-1".as_slice(),
                b"msg-2".as_slice(),
                b"msg-3".as_slice(),
            ],
            false,
        )
        .expect("queue_put_batch");
    let leased = client
        .queue_get(queue_t1.object_id, "worker-a", 1, 0, 30_000, false)
        .expect("queue_get");
    assert_eq!(leased.len(), 1);

    let tenants = TenantRegistry::new();
    tenants.create_tenant(make_tenant(1, "t1")).unwrap();
    tenants.create_tenant(make_tenant(2, "t2")).unwrap();
    let key_t1 = tenants.issue_api_key(1, "k1").unwrap().plaintext_key;
    let key_t2 = tenants.issue_api_key(2, "k2").unwrap().plaintext_key;

    let mut api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            embedded_backend(dir.path(), "browse"),
        )
        .with_api_key(Some(ADMIN_KEY.to_owned()))
        .with_tenants(tenants)
        .with_data_addrs(vec![data_addr]),
    )
    .expect("start api");
    let addr = api.local_addr();

    // 1. GET /v1/data/objects defaults to tenant-1 for tenant 1, with pagination.
    let page1 = http_send(addr, "GET", "/v1/data/objects?limit=2", Some(&key_t1));
    assert_eq!(page1.status, 200, "{}", page1.body);
    assert!(
        page1.body.contains(r#""namespace":"tenant-1""#),
        "{}",
        page1.body
    );
    assert!(page1.body.contains(r#""done":false"#), "{}", page1.body);
    let cursor = extract_json_str(&page1.body, "cursor").expect("cursor");
    assert!(!cursor.is_empty());

    let page2 = http_send(
        addr,
        "GET",
        &format!("/v1/data/objects?limit=2&after={cursor}"),
        Some(&key_t1),
    );
    assert_eq!(page2.status, 200, "{}", page2.body);
    assert!(page2.body.contains(r#""done":true"#), "{}", page2.body);

    // Filter by kind + sub-namespace with URL-encoded slash (`tenant-1%2Fsub`).
    let sub_resp = http_send(
        addr,
        "GET",
        "/v1/data/objects?namespace=tenant-1%2Fsub&kind=dict",
        Some(&key_t1),
    );
    assert_eq!(sub_resp.status, 200, "{}", sub_resp.body);
    assert!(
        sub_resp.body.contains(r#""name":"nested""#),
        "{}",
        sub_resp.body
    );

    // 2. GET /v1/data/objects/{namespace}/{key} never leaks read_token or write_token.
    let obj_resp = http_send(
        addr,
        "GET",
        "/v1/data/objects/tenant-1/config-dict?kind=dict",
        Some(&key_t1),
    );
    assert_eq!(obj_resp.status, 200, "{}", obj_resp.body);
    assert!(
        obj_resp.body.contains(r#""kind":"dict""#),
        "{}",
        obj_resp.body
    );
    assert!(
        !obj_resp.body.contains("read_token") && !obj_resp.body.contains("write_token"),
        "tokens must never be exposed: {}",
        obj_resp.body
    );

    // Kind mismatch -> 409 Conflict; missing object -> 404 Not Found.
    let mismatch = http_send(
        addr,
        "GET",
        "/v1/data/objects/tenant-1/config-dict?kind=queue",
        Some(&key_t1),
    );
    assert_eq!(mismatch.status, 409, "{}", mismatch.body);
    let missing = http_send(
        addr,
        "GET",
        "/v1/data/objects/tenant-1/does-not-exist",
        Some(&key_t1),
    );
    assert_eq!(missing.status, 404, "{}", missing.body);

    // 3. GET /v1/data/dicts/{namespace}/{name} pagination + binary keys + preview truncation.
    let dict_p1 = http_send(
        addr,
        "GET",
        "/v1/data/dicts/tenant-1/config-dict?limit=2&preview_bytes=4",
        Some(&key_t1),
    );
    assert_eq!(dict_p1.status, 200, "{}", dict_p1.body);
    assert!(dict_p1.body.contains(r#""done":false"#), "{}", dict_p1.body);
    assert!(dict_p1.body.contains(r#""live_len":4"#), "{}", dict_p1.body);
    assert!(
        dict_p1.body.contains(r#""key":"alpha""#),
        "{}",
        dict_p1.body
    );
    assert!(
        dict_p1.body.contains(r#""preview_utf8":"two-""#),
        "{}",
        dict_p1.body
    );
    let next_cur = extract_json_str(&dict_p1.body, "next_cursor_b64").expect("next_cursor_b64");

    let dict_p2 = http_send(
        addr,
        "GET",
        &format!("/v1/data/dicts/tenant-1/config-dict?limit=10&after_b64={next_cur}"),
        Some(&key_t1),
    );
    assert_eq!(dict_p2.status, 200, "{}", dict_p2.body);
    assert!(dict_p2.body.contains(r#""done":true"#), "{}", dict_p2.body);
    assert!(
        dict_p2.body.contains(r#""next_cursor_b64":null"#),
        "{}",
        dict_p2.body
    );
    assert!(dict_p2.body.contains(r#""key":null"#), "{}", dict_p2.body);
    assert!(
        dict_p2
            .body
            .contains(&format!(r#""key_b64":"{}""#, encode_std(&bin_key))),
        "{}",
        dict_p2.body
    );
    assert!(
        dict_p2.body.contains(r#""preview_utf8":null"#),
        "{}",
        dict_p2.body
    );

    // Mutually exclusive prefix + prefix_b64 -> 400.
    let bad_dict = http_send(
        addr,
        "GET",
        "/v1/data/dicts/tenant-1/config-dict?prefix=a&prefix_b64=YQ==",
        Some(&key_t1),
    );
    assert_eq!(bad_dict.status, 400, "{}", bad_dict.body);

    // 4. GET /v1/data/queues/{namespace}/{name}/peek is non-consuming and paginates.
    let q_p1 = http_send(
        addr,
        "GET",
        "/v1/data/queues/tenant-1/jobs-queue/peek?limit=2",
        Some(&key_t1),
    );
    assert_eq!(q_p1.status, 200, "{}", q_p1.body);
    assert!(q_p1.body.contains(r#""queued":2"#), "{}", q_p1.body);
    assert!(q_p1.body.contains(r#""in_flight":1"#), "{}", q_p1.body);
    assert!(
        q_p1.body.contains(r#""state":"in_flight""#),
        "{}",
        q_p1.body
    );
    assert!(q_p1.body.contains(r#""state":"waiting""#), "{}", q_p1.body);
    assert!(
        q_p1.body.contains(r#""consumer_id":"worker-a""#),
        "{}",
        q_p1.body
    );
    assert!(q_p1.body.contains(r#""done":false"#), "{}", q_p1.body);

    // Verify queue_peek did NOT consume any messages.
    let stats = client.queue_stats(queue_t1.object_id).expect("queue_stats");
    assert_eq!(stats.queued, 2);
    assert_eq!(stats.in_flight, 1);

    // 5. Security invariants: rvisor.* refused with 403 for BOTH tenant AND admin.
    for bearer in [key_t1.as_str(), ADMIN_KEY] {
        for path in [
            "/v1/data/objects?namespace=rvisor.control",
            "/v1/data/objects/rvisor.control/internal",
            "/v1/data/dicts/rvisor.control/internal",
            "/v1/data/queues/rvisor.control/internal/peek",
        ] {
            let resp = http_send(addr, "GET", path, Some(bearer));
            assert_eq!(resp.status, 403, "{path} should be 403: {}", resp.body);
        }
    }

    // Cross-tenant access refused with 403.
    for path in [
        "/v1/data/objects?namespace=tenant-2",
        "/v1/data/objects/tenant-2/secret-t2",
        "/v1/data/dicts/tenant-2/secret-t2",
    ] {
        let resp = http_send(addr, "GET", path, Some(&key_t1));
        assert_eq!(resp.status, 403, "cross-tenant {path}: {}", resp.body);
    }
    // Tenant 2 can read its own namespace.
    let t2_ok = http_send(
        addr,
        "GET",
        "/v1/data/objects/tenant-2/secret-t2",
        Some(&key_t2),
    );
    assert_eq!(t2_ok.status, 200, "{}", t2_ok.body);

    // Method not allowed returns 405 with Allow: GET, HEAD.
    let bad_method = http_send(addr, "POST", "/v1/data/objects", Some(&key_t1));
    assert_eq!(bad_method.status, 405, "{}", bad_method.body);
    assert!(
        bad_method.headers.contains("Allow: GET, HEAD"),
        "{}",
        bad_method.headers
    );

    // 6. Without data_addrs configured, routes return 501 Not Implemented.
    let mut api_no_data = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            embedded_backend(dir.path(), "nodata"),
        )
        .with_api_key(Some(ADMIN_KEY.to_owned())),
    )
    .expect("start api without data");
    let no_data_resp = http_send(
        api_no_data.local_addr(),
        "GET",
        "/v1/data/objects?namespace=tenant-1",
        Some(ADMIN_KEY),
    );
    assert_eq!(no_data_resp.status, 501, "{}", no_data_resp.body);

    api_no_data.shutdown();
    api.shutdown();
    data_server.shutdown();
}
