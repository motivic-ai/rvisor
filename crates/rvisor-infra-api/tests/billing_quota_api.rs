#![forbid(unsafe_code)]

//! End-to-end integration test for Wave 2B tenant billing & quota admission (`#2903`):
//! - Live WAL-backed `rvisor-infra-data` server (`Opcode::DictDebit`) + `DataClientBillingStore`
//! - Dual-listener `ApiServer` (`with_billing_enforced`) on ephemeral `127.0.0.1:0`
//! - `402 Payment Required` (`quota_exhausted`) fail-closed admission on `POST /v1/sandboxes`
//! - Internal-only `POST /internal/v1/billing/credits` and `POST /internal/v1/billing/debits`
//!   (refused with `404` on the public listener and `403` for tenant keys)
//! - Exact-once `debit_id` deduplication, saturating floor exhaustion, and tenant-isolated
//!   `GET /v1/billing/usage` + paginated `GET /v1/billing/ledger`.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, BillingStoreHandle, DEFAULT_BILLING_DICT,
    DataClientBillingStore, TenantQuotaMode, TenantRecord, TenantRegistry,
};
use rvisor_infra_data::{
    DataClient, DataServer, DataService, DataServiceConfig, DurabilityMode, ListenEndpoint,
    LocalWalDataLog, SystemClock,
};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::LeaderTerm;

struct RawResponse {
    status: u16,
    body: String,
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
    let status_line = head.split("\r\n").next().expect("status line");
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

fn extract_json_string<'a>(body: &'a str, key: &str) -> &'a str {
    let marker = format!("\"{key}\":\"");
    let start = body
        .find(&marker)
        .unwrap_or_else(|| panic!("missing `{key}` in {body}"))
        + marker.len();
    let end = start + body[start..].find('"').expect("closing quote");
    &body[start..end]
}

#[test]
fn billing_quota_admission_dict_debit_lifecycle_and_tenant_isolation() {
    let dir = tempfile::Builder::new()
        .prefix("rvisor-api-billing-quota-")
        .tempdir()
        .expect("create temp dir");
    let state_dir = dir.path().join("state");
    let blob_dir = dir.path().join("blobs");
    fs::create_dir_all(&state_dir).expect("create state dir");
    fs::create_dir_all(&blob_dir).expect("create blob dir");

    // 1. Start live WAL-backed rvisor-infra-data server supporting Opcode::DictDebit.
    let wal = Arc::new(
        LocalWalDataLog::open(&state_dir, DurabilityMode::WalFdatasyncGroupCommit)
            .expect("open WAL"),
    );
    let blobs: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&blob_dir).expect("open blobs"));
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            wal,
            blobs,
            Arc::new(SystemClock::new()),
        )
        .expect("open data service"),
    );
    svc.start_serving().expect("start_serving");
    let data_server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .expect("bind data server")
        .spawn();
    let data_client = DataClient::connect(data_server.bound_addr()).expect("connect data server");
    let billing_store = DataClientBillingStore::open_or_create(data_client, DEFAULT_BILLING_DICT)
        .expect("open billing dict");

    // 2. Start dual-listener ApiServer with credit admission enforcement enabled.
    let shard_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(
            10,
            "tenant-a",
            TenantQuotaMode::HomeShard,
        ))
        .expect("create tenant A");
    tenants
        .create_tenant(TenantRecord::new(
            20,
            "tenant-b",
            TenantQuotaMode::HomeShard,
        ))
        .expect("create tenant B");
    let key_a = tenants
        .issue_api_key(10, "key-a")
        .expect("issue key A")
        .plaintext_key;
    let key_b = tenants
        .issue_api_key(20, "key-b")
        .expect("issue key B")
        .plaintext_key;
    let auth_a = format!("Bearer {key_a}");
    let auth_b = format!("Bearer {key_b}");
    let auth_admin = "Bearer admin-billing-test-key";

    let cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(shard_log),
    )
    .with_api_key(Some("admin-billing-test-key".into()))
    .with_tenants(tenants)
    .with_billing_enforced(BillingStoreHandle::new(billing_store));
    let api = ApiServer::start(cfg).expect("start api");
    let pub_addr = api.local_addr();
    let int_addr = api.internal_addr();

    // 3. Tenant A has 0 / missing credit balance -> POST /v1/sandboxes fails closed with 402.
    let denied_initial = http_send(
        pub_addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "billing-denied-1"),
        ],
        "{}",
    );
    assert_eq!(
        denied_initial.status, 402,
        "expected 402 quota_exhausted, got {}: {}",
        denied_initial.status, denied_initial.body
    );
    assert!(
        denied_initial
            .body
            .contains("\"error\":\"quota_exhausted\""),
        "body={}",
        denied_initial.body
    );

    // 4. Public listener MUST reject /internal/v1/billing/credits with 404.
    let credits_on_public = http_send(
        pub_addr,
        "POST",
        "/internal/v1/billing/credits",
        &[
            ("Authorization", auth_admin),
            ("Content-Type", "application/json"),
        ],
        r#"{"tenant_id":10,"amount_micros":1000,"credit_id":101}"#,
    );
    assert_eq!(
        credits_on_public.status, 404,
        "public listener must reject internal credits: {}",
        credits_on_public.body
    );

    // Tenant API key MUST be refused (403) on internal listener.
    let credits_tenant_key = http_send(
        int_addr,
        "POST",
        "/internal/v1/billing/credits",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"tenant_id":10,"amount_micros":1000,"credit_id":101}"#,
    );
    assert_eq!(
        credits_tenant_key.status, 403,
        "tenant key must be forbidden on internal credits: {}",
        credits_tenant_key.body
    );

    // 5. Admin tops up tenant A via internal listener (1000 micro-credits).
    let topup = http_send(
        int_addr,
        "POST",
        "/internal/v1/billing/credits",
        &[
            ("Authorization", auth_admin),
            ("Content-Type", "application/json"),
        ],
        r#"{"tenant_id":10,"amount_micros":1000,"credit_id":101}"#,
    );
    assert_eq!(topup.status, 200, "topup body={}", topup.body);
    assert!(
        topup.body.contains("\"credit_balance_micros\":1000"),
        "body={}",
        topup.body
    );

    // 6. Tenant A POST /v1/sandboxes now succeeds (201 Created).
    let admitted = http_send(
        pub_addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "billing-admitted-1"),
        ],
        "{}",
    );
    assert_eq!(admitted.status, 201, "admitted body={}", admitted.body);

    // 7. Simulate heartbeat debits via POST /internal/v1/billing/debits, including exact-once
    //    duplicate debit_id retry, until balance hits 0 (exhausted: true).
    let debit1 = http_send(
        int_addr,
        "POST",
        "/internal/v1/billing/debits",
        &[
            ("Authorization", auth_admin),
            ("Content-Type", "application/json"),
        ],
        r#"{"tenant_id":10,"amount_micros":600,"job_id":"job-a1","resource":"compute","cpu_ms":1500,"memory_mib_ms":768000,"debit_id":9001}"#,
    );
    assert_eq!(debit1.status, 200, "debit1 body={}", debit1.body);
    assert!(debit1.body.contains("\"status\":\"applied\""));
    assert!(debit1.body.contains("\"deduplicated\":false"));
    assert!(debit1.body.contains("\"exhausted\":false"));
    assert!(debit1.body.contains("\"credit_balance_micros\":400"));

    // Duplicate retry of debit_id 9001 -> deduplicated: true, balance still 400.
    let debit1_dup = http_send(
        int_addr,
        "POST",
        "/internal/v1/billing/debits",
        &[
            ("Authorization", auth_admin),
            ("Content-Type", "application/json"),
        ],
        r#"{"tenant_id":10,"amount_micros":600,"job_id":"job-a1","resource":"compute","cpu_ms":1500,"memory_mib_ms":768000,"debit_id":9001}"#,
    );
    assert_eq!(
        debit1_dup.status, 200,
        "debit1_dup body={}",
        debit1_dup.body
    );
    assert!(
        debit1_dup.body.contains("\"deduplicated\":true"),
        "body={}",
        debit1_dup.body
    );
    assert!(
        debit1_dup.body.contains("\"credit_balance_micros\":400"),
        "body={}",
        debit1_dup.body
    );

    // Second debit drains remaining 400 (saturating debit of 500 -> actual 400, balance 0).
    let debit2 = http_send(
        int_addr,
        "POST",
        "/internal/v1/billing/debits",
        &[
            ("Authorization", auth_admin),
            ("Content-Type", "application/json"),
        ],
        r#"{"tenant_id":10,"amount_micros":500,"job_id":"job-a1","resource":"compute","cpu_ms":2500,"memory_mib_ms":1024000,"debit_id":9002}"#,
    );
    assert_eq!(debit2.status, 200, "debit2 body={}", debit2.body);
    assert!(debit2.body.contains("\"status\":\"applied\""));
    assert!(debit2.body.contains("\"deduplicated\":false"));
    assert!(debit2.body.contains("\"crossed_floor\":true"));
    assert!(debit2.body.contains("\"exhausted\":true"));
    assert!(debit2.body.contains("\"credit_balance_micros\":0"));
    assert!(debit2.body.contains("\"total_debited_micros\":1000"));

    // 8. Verify GET /v1/billing/usage and paginated GET /v1/billing/ledger for tenant A.
    let usage_a = http_send(
        pub_addr,
        "GET",
        "/v1/billing/usage",
        &[("Authorization", &auth_a)],
        "",
    );
    assert_eq!(usage_a.status, 200, "usage_a body={}", usage_a.body);
    assert!(
        usage_a.body.contains("\"tenant_id\":\"10\""),
        "body={}",
        usage_a.body
    );
    assert!(
        usage_a.body.contains("\"credit_balance_micros\":0"),
        "body={}",
        usage_a.body
    );
    assert!(
        usage_a.body.contains("\"total_cost_micros\":1000"),
        "body={}",
        usage_a.body
    );
    assert!(
        usage_a.body.contains("\"cpu_ms\":4000"),
        "body={}",
        usage_a.body
    );

    // Tenant A ledger has 3 entries (1 credit + 2 debits); paginate with limit=2.
    let ledger_p1 = http_send(
        pub_addr,
        "GET",
        "/v1/billing/ledger?limit=2",
        &[("Authorization", &auth_a)],
        "",
    );
    assert_eq!(ledger_p1.status, 200, "ledger_p1 body={}", ledger_p1.body);
    assert!(
        ledger_p1.body.contains("\"credit-1\""),
        "{}",
        ledger_p1.body
    );
    assert!(ledger_p1.body.contains("\"debit-2\""), "{}", ledger_p1.body);
    let cursor = extract_json_string(&ledger_p1.body, "next_cursor").to_owned();

    let ledger_p2 = http_send(
        pub_addr,
        "GET",
        &format!("/v1/billing/ledger?limit=2&cursor={cursor}"),
        &[("Authorization", &auth_a)],
        "",
    );
    assert_eq!(ledger_p2.status, 200, "ledger_p2 body={}", ledger_p2.body);
    assert!(ledger_p2.body.contains("\"debit-3\""), "{}", ledger_p2.body);
    assert!(
        ledger_p2.body.contains("\"next_cursor\":null"),
        "{}",
        ledger_p2.body
    );

    // Tenant B sees strictly its own zero usage and empty ledger.
    let usage_b = http_send(
        pub_addr,
        "GET",
        "/v1/billing/usage",
        &[("Authorization", &auth_b)],
        "",
    );
    assert_eq!(usage_b.status, 200, "usage_b body={}", usage_b.body);
    assert!(
        usage_b.body.contains("\"tenant_id\":\"20\""),
        "body={}",
        usage_b.body
    );
    assert!(
        usage_b.body.contains("\"total_cost_micros\":0"),
        "body={}",
        usage_b.body
    );
    assert!(
        usage_b.body.contains("\"credit_balance_micros\":null"),
        "body={}",
        usage_b.body
    );

    let ledger_b = http_send(
        pub_addr,
        "GET",
        "/v1/billing/ledger",
        &[("Authorization", &auth_b)],
        "",
    );
    assert_eq!(ledger_b.status, 200, "ledger_b body={}", ledger_b.body);
    assert!(
        ledger_b.body.contains("\"items\":[]"),
        "tenant B must have empty ledger: {}",
        ledger_b.body
    );

    // Malformed query params return 400 invalid_request.
    let bad_range = http_send(
        pub_addr,
        "GET",
        "/v1/billing/usage?start_unix_ms=200&end_unix_ms=100",
        &[("Authorization", &auth_a)],
        "",
    );
    assert_eq!(bad_range.status, 400, "bad_range body={}", bad_range.body);

    // 9. Subsequent POST /v1/sandboxes fails closed with 402 quota_exhausted until topped up.
    let denied_after_drain = http_send(
        pub_addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "billing-denied-2"),
        ],
        "{}",
    );
    assert_eq!(
        denied_after_drain.status, 402,
        "expected 402 after drain: {}",
        denied_after_drain.body
    );
    assert!(
        denied_after_drain
            .body
            .contains("\"error\":\"quota_exhausted\""),
        "body={}",
        denied_after_drain.body
    );

    // Top up tenant A again -> POST /v1/sandboxes succeeds (201 Created).
    let topup2 = http_send(
        int_addr,
        "POST",
        "/internal/v1/billing/credits",
        &[
            ("Authorization", auth_admin),
            ("Content-Type", "application/json"),
        ],
        r#"{"tenant_id":10,"amount_micros":500,"credit_id":102}"#,
    );
    assert_eq!(topup2.status, 200, "topup2 body={}", topup2.body);
    assert!(topup2.body.contains("\"credit_balance_micros\":500"));

    let admitted2 = http_send(
        pub_addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "billing-admitted-2"),
        ],
        "{}",
    );
    assert_eq!(admitted2.status, 201, "admitted2 body={}", admitted2.body);

    drop(api);
    drop(data_server);
}
