#![forbid(unsafe_code)]

//! End-to-end integration tests for `/v1/secrets` CRUD, internal-only
//! `/internal/v1/secrets/resolve` worker resolution, and WAL-backed encrypted `Dict`
//! persistence via `DataClientSecretStore` (`#2896`).

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_common::id::{ID_PREFIX_SECRET, validate_opaque_id};
use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, CreateOrUpdateSecretRequest, DataClientSecretStore,
    SecretMountMode, SecretStoreBackend, SecretStoreError, SecretStoreHandle, TenantQuotaMode,
    TenantRecord, TenantRegistry,
};
use rvisor_infra_data::{
    DataClient, DataServer, DataService, DataServiceConfig, DurabilityMode, KeyRing,
    ListenEndpoint, LocalWalDataLog, SystemClock,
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

fn key_bytes(seed: u8) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = seed.wrapping_add(i as u8).wrapping_mul(37);
    }
    out
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn assert_no_plaintext_on_disk(root: &Path, needles: &[&[u8]]) -> usize {
    let mut scanned = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                let bytes = fs::read(&path).unwrap_or_default();
                scanned += 1;
                for &needle in needles {
                    assert!(
                        !contains_subslice(&bytes, needle),
                        "plaintext secret {:?} leaked on disk in {}",
                        String::from_utf8_lossy(needle),
                        path.display()
                    );
                }
            }
        }
    }
    scanned
}

#[test]
fn public_crud_tenant_isolation_and_internal_resolve_listener_boundary() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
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
        .expect("key A")
        .plaintext_key;
    let key_b = tenants
        .issue_api_key(20, "key-b")
        .expect("key B")
        .plaintext_key;
    let auth_a = format!("Bearer {key_a}");
    let auth_b = format!("Bearer {key_b}");
    let auth_admin = "Bearer admin-secrets-test-key";

    let cfg = ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
        .with_api_key(Some("admin-secrets-test-key".into()))
        .with_tenants(tenants);
    let api = ApiServer::start(cfg).expect("start api");
    let pub_addr = api.local_addr();
    let int_addr = api.internal_addr();

    let v1_plaintext = "sk-live-alpha-initial-plaintext-1111";
    let v2_plaintext = "sk-live-alpha-rotated-plaintext-2222";

    // 1. POST /v1/secrets creates secret and never returns plaintext value.
    let create = http_send(
        pub_addr,
        "POST",
        "/v1/secrets",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"name":"OPENAI_API_KEY","value":"{v1_plaintext}","mode":"egress","allowed_hosts":["API.OpenAI.COM","*.openai.com"]}}"#
        ),
    );
    assert_eq!(create.status, 201, "create body={}", create.body);
    assert!(
        !create.body.contains(v1_plaintext),
        "POST /v1/secrets leaked value: {}",
        create.body
    );
    assert!(
        !create.body.contains("\"value\""),
        "POST /v1/secrets must not include value field: {}",
        create.body
    );
    let secret_id = extract_json_string(&create.body, "id").to_owned();
    assert!(
        validate_opaque_id(ID_PREFIX_SECRET, &secret_id).is_ok(),
        "id={secret_id}"
    );
    assert!(create.body.contains("\"version\":1"), "{}", create.body);
    assert!(
        create
            .body
            .contains("\"allowed_hosts\":[\"api.openai.com\",\"*.openai.com\"]"),
        "{}",
        create.body
    );
    assert!(
        create.body.contains("\"created_unix_ms\":")
            && create.body.contains("\"updated_unix_ms\":")
            && !create.body.contains("\"created_at_unix_ms\""),
        "{}",
        create.body
    );

    // Duplicate POST returns 409 Conflict.
    let dup = http_send(
        pub_addr,
        "POST",
        "/v1/secrets",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"name":"OPENAI_API_KEY","value":"other","mode":"egress","allowed_hosts":["api.openai.com"]}"#,
    );
    assert_eq!(dup.status, 409, "dup body={}", dup.body);

    // Invalid mode / host / empty value return 400 Bad Request.
    let bad_env = http_send(
        pub_addr,
        "POST",
        "/v1/secrets",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"name":"BAD_ENV","value":"v","mode":"env","inject_body":true}"#,
    );
    assert_eq!(bad_env.status, 400, "bad_env body={}", bad_env.body);

    // 2. GET /v1/secrets lists metadata without plaintext.
    let list_a = http_send(
        pub_addr,
        "GET",
        "/v1/secrets",
        &[("Authorization", &auth_a)],
        "",
    );
    assert_eq!(list_a.status, 200, "list_a body={}", list_a.body);
    assert!(list_a.body.contains("\"items\":["), "{}", list_a.body);
    assert!(list_a.body.contains("OPENAI_API_KEY"));
    assert!(!list_a.body.contains(v1_plaintext));
    assert!(!list_a.body.contains("\"value\""));

    // 3. GET /v1/secrets/<name> returns metadata for tenant A and 404 for tenant B.
    let get_a = http_send(
        pub_addr,
        "GET",
        "/v1/secrets/OPENAI_API_KEY",
        &[("Authorization", &auth_a)],
        "",
    );
    assert_eq!(get_a.status, 200, "get_a body={}", get_a.body);
    assert!(!get_a.body.contains(v1_plaintext));
    assert!(!get_a.body.contains("\"value\""));

    let get_b = http_send(
        pub_addr,
        "GET",
        "/v1/secrets/OPENAI_API_KEY",
        &[("Authorization", &auth_b)],
        "",
    );
    assert_eq!(get_b.status, 404, "tenant B must get 404: {}", get_b.body);

    // 4. PUT /v1/secrets/<name> rotates value, bumps version, preserves id, never returns value.
    let put_rotate = http_send(
        pub_addr,
        "PUT",
        "/v1/secrets/OPENAI_API_KEY",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        &format!(
            r#"{{"value":"{v2_plaintext}","mode":"egress","allowed_hosts":["api.openai.com"],"inject_headers":true,"inject_body":true}}"#
        ),
    );
    assert_eq!(
        put_rotate.status, 200,
        "put_rotate body={}",
        put_rotate.body
    );
    assert_eq!(extract_json_string(&put_rotate.body, "id"), secret_id);
    assert!(
        put_rotate.body.contains("\"version\":2"),
        "{}",
        put_rotate.body
    );
    assert!(
        !put_rotate.body.contains(v2_plaintext),
        "PUT leaked plaintext: {}",
        put_rotate.body
    );

    // PUT on a new name creates with 201 Created.
    let put_new = http_send(
        pub_addr,
        "PUT",
        "/v1/secrets/DB_PASSWORD",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"value":"pg-pass-secret","mode":"env"}"#,
    );
    assert_eq!(put_new.status, 201, "put_new body={}", put_new.body);
    assert!(!put_new.body.contains("pg-pass-secret"));

    // 5. Internal-only /internal/v1/secrets/resolve returns decrypted value on internal listener.
    let resolve_ok = http_send(
        int_addr,
        "POST",
        "/internal/v1/secrets/resolve",
        &[
            ("Authorization", auth_admin),
            ("Content-Type", "application/json"),
        ],
        r#"{"tenant_id":10,"names":["OPENAI_API_KEY","DB_PASSWORD"]}"#,
    );
    assert_eq!(
        resolve_ok.status, 200,
        "resolve_ok body={}",
        resolve_ok.body
    );
    assert!(
        resolve_ok.body.contains(v2_plaintext),
        "{}",
        resolve_ok.body
    );
    assert!(
        resolve_ok.body.contains("pg-pass-secret"),
        "{}",
        resolve_ok.body
    );
    assert!(
        resolve_ok.body.contains("\"version\":2"),
        "{}",
        resolve_ok.body
    );

    // Internal resolve enforces tenant isolation: tenant 20 cannot resolve tenant 10's secret.
    let resolve_wrong_tenant = http_send(
        int_addr,
        "POST",
        "/internal/v1/secrets/resolve",
        &[
            ("Authorization", auth_admin),
            ("Content-Type", "application/json"),
        ],
        r#"{"tenant_id":20,"names":["OPENAI_API_KEY"]}"#,
    );
    assert_eq!(
        resolve_wrong_tenant.status, 404,
        "wrong tenant resolve body={}",
        resolve_wrong_tenant.body
    );

    // Tenant API key is refused (403) on internal listener.
    let resolve_tenant_key = http_send(
        int_addr,
        "POST",
        "/internal/v1/secrets/resolve",
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
        ],
        r#"{"tenant_id":10,"names":["OPENAI_API_KEY"]}"#,
    );
    assert_eq!(
        resolve_tenant_key.status, 403,
        "tenant key must be forbidden on internal resolve: {}",
        resolve_tenant_key.body
    );

    // Public listener MUST reject /internal/v1/secrets/resolve with 404.
    let resolve_on_public = http_send(
        pub_addr,
        "POST",
        "/internal/v1/secrets/resolve",
        &[
            ("Authorization", auth_admin),
            ("Content-Type", "application/json"),
        ],
        r#"{"tenant_id":10,"names":["OPENAI_API_KEY"]}"#,
    );
    assert_eq!(
        resolve_on_public.status, 404,
        "public listener must reject internal resolve: {}",
        resolve_on_public.body
    );

    // 6. DELETE /v1/secrets/<name> deletes tenant A's secret; tenant B gets 404.
    let del_b = http_send(
        pub_addr,
        "DELETE",
        "/v1/secrets/OPENAI_API_KEY",
        &[("Authorization", &auth_b)],
        "",
    );
    assert_eq!(del_b.status, 404, "del_b body={}", del_b.body);

    let del_a = http_send(
        pub_addr,
        "DELETE",
        "/v1/secrets/OPENAI_API_KEY",
        &[("Authorization", &auth_a)],
        "",
    );
    assert_eq!(del_a.status, 200, "del_a body={}", del_a.body);
    assert!(del_a.body.contains("\"deleted\":true"));
    assert!(del_a.body.contains("\"id\":\"OPENAI_API_KEY\""));

    let get_after_del = http_send(
        pub_addr,
        "GET",
        "/v1/secrets/OPENAI_API_KEY",
        &[("Authorization", &auth_a)],
        "",
    );
    assert_eq!(get_after_del.status, 404);
}

#[test]
fn data_client_secret_store_wal_encrypted_at_rest_and_survives_restart() {
    let dir = tempfile::Builder::new()
        .prefix("rvisor-api-secrets-data-")
        .tempdir()
        .expect("create temp dir");
    let state_dir = dir.path().join("state");
    let blob_dir = dir.path().join("blobs");
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&blob_dir).unwrap();

    let ring = Arc::new(RwLock::new(
        KeyRing::single(1, key_bytes(77)).expect("keyring"),
    ));

    let secret_t1_v1 = "sk-wal-encrypted-tenant1-v1-AAAA";
    let secret_t1_v2 = "sk-wal-encrypted-tenant1-v2-BBBB";
    let secret_t2 = "sk-wal-encrypted-tenant2-CCCC";
    let secret_deleted = "sk-wal-encrypted-deleted-DDDD";

    let saved_id: String;

    // Boot #1: create, rotate, delete, and verify via DataClientSecretStore + ApiServer.
    {
        let log = Arc::new(
            LocalWalDataLog::open(&state_dir, DurabilityMode::WalFdatasyncGroupCommit)
                .expect("open WAL"),
        );
        let blobs: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&blob_dir).expect("blobs"));
        let cfg = DataServiceConfig {
            encryption_key_ring: Some(Arc::clone(&ring)),
            ..DataServiceConfig::default()
        };
        let svc = Arc::new(
            DataService::open(cfg, log, blobs, Arc::new(SystemClock::new())).expect("open service"),
        );
        svc.start_serving().expect("start_serving");
        let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
            .expect("bind data server")
            .spawn();
        let client = DataClient::connect(server.bound_addr()).expect("connect data server");

        let store =
            DataClientSecretStore::open_or_create(client, "rvisor.secrets").expect("open store");

        let created = store
            .create(
                100,
                &CreateOrUpdateSecretRequest {
                    name: "OPENAI_API_KEY".into(),
                    value: secret_t1_v1.into(),
                    mode: SecretMountMode::Egress,
                    allow_hosts: vec!["api.openai.com".into()],
                    inject_headers: true,
                    inject_body: false,
                },
                10_000,
            )
            .expect("create t1");
        assert_eq!(created.version, 1);
        saved_id = created.id.clone();

        // Rotate via upsert.
        let (rotated, was_created) = store
            .upsert(
                100,
                "OPENAI_API_KEY",
                &CreateOrUpdateSecretRequest {
                    name: "OPENAI_API_KEY".into(),
                    value: secret_t1_v2.into(),
                    mode: SecretMountMode::Egress,
                    allow_hosts: vec!["api.openai.com".into(), "*.openai.com".into()],
                    inject_headers: true,
                    inject_body: true,
                },
                20_000,
            )
            .expect("upsert rotate");
        assert!(!was_created);
        assert_eq!(rotated.id, saved_id);
        assert_eq!(rotated.version, 2);
        assert_eq!(rotated.created_at_unix_ms, 10_000);
        assert_eq!(rotated.updated_at_unix_ms, 20_000);

        // Create and delete an ephemeral secret.
        store
            .create(
                100,
                &CreateOrUpdateSecretRequest {
                    name: "EPHEMERAL_TOKEN".into(),
                    value: secret_deleted.into(),
                    mode: SecretMountMode::Env,
                    allow_hosts: Vec::new(),
                    inject_headers: false,
                    inject_body: false,
                },
                21_000,
            )
            .expect("create ephemeral");
        assert!(store.delete(100, "EPHEMERAL_TOKEN").expect("delete"));
        assert!(!store.delete(100, "EPHEMERAL_TOKEN").expect("delete again"));

        // Second tenant secret with same name stays strictly isolated.
        store
            .create(
                200,
                &CreateOrUpdateSecretRequest {
                    name: "OPENAI_API_KEY".into(),
                    value: secret_t2.into(),
                    mode: SecretMountMode::Egress,
                    allow_hosts: vec!["api.anthropic.com".into()],
                    inject_headers: true,
                    inject_body: false,
                },
                22_000,
            )
            .expect("create t2");

        // Resolve for tenant 100 and tenant 200.
        let r1 = store
            .resolve_for_worker(100, &["OPENAI_API_KEY".into()])
            .expect("resolve t1");
        assert_eq!(r1.len(), 1);
        assert_eq!(r1[0].value, secret_t1_v2);
        assert_eq!(r1[0].version, 2);

        let r2 = store
            .resolve_for_worker(200, &["OPENAI_API_KEY".into()])
            .expect("resolve t2");
        assert_eq!(r2.len(), 1);
        assert_eq!(r2[0].value, secret_t2);

        assert!(matches!(
            store.resolve_for_worker(100, &["EPHEMERAL_TOKEN".into()]),
            Err(SecretStoreError::NotFound(_))
        ));

        drop(store);
        drop(server);
    }

    // Verify zero plaintext secret bytes appear anywhere on disk (WAL or blob store).
    let needles: &[&[u8]] = &[
        secret_t1_v1.as_bytes(),
        secret_t1_v2.as_bytes(),
        secret_t2.as_bytes(),
        secret_deleted.as_bytes(),
    ];
    let state_files = assert_no_plaintext_on_disk(&state_dir, needles);
    assert!(state_files > 0, "expected WAL files in state_dir");
    let _ = assert_no_plaintext_on_disk(&blob_dir, needles);

    // Boot #2: reopen WAL-backed DataServer and wire DataClientSecretStore into ApiServer.
    {
        let log = Arc::new(
            LocalWalDataLog::open(&state_dir, DurabilityMode::WalFdatasyncGroupCommit)
                .expect("reopen WAL"),
        );
        let blobs: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&blob_dir).expect("blobs"));
        let cfg = DataServiceConfig {
            encryption_key_ring: Some(Arc::clone(&ring)),
            ..DataServiceConfig::default()
        };
        let svc = Arc::new(
            DataService::open(cfg, log, blobs, Arc::new(SystemClock::new()))
                .expect("reopen service"),
        );
        svc.start_serving().expect("start_serving");
        let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
            .expect("bind data server")
            .spawn();
        let client = DataClient::connect(server.bound_addr()).expect("connect data server");

        let store =
            DataClientSecretStore::open_or_create(client, "rvisor.secrets").expect("reopen store");

        let list_t1 = store.list_metadata(100).expect("list t1 after restart");
        assert_eq!(list_t1.len(), 1);
        assert_eq!(list_t1[0].id, saved_id);
        assert_eq!(list_t1[0].version, 2);

        // Wire into live ApiServer and verify internal resolve decrypts persisted ciphertext.
        let shard_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let api_cfg = ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(shard_log),
        )
        .with_api_key(Some("admin-restart-key".into()))
        .with_secrets(SecretStoreHandle::new(store));
        let api = ApiServer::start(api_cfg).expect("start api");

        let resolved = http_send(
            api.internal_addr(),
            "POST",
            "/internal/v1/secrets/resolve",
            &[
                ("Authorization", "Bearer admin-restart-key"),
                ("Content-Type", "application/json"),
            ],
            r#"{"tenant_id":100,"names":["OPENAI_API_KEY"]}"#,
        );
        assert_eq!(resolved.status, 200, "resolved body={}", resolved.body);
        assert!(resolved.body.contains(secret_t1_v2), "{}", resolved.body);
        assert!(
            !resolved.body.contains(secret_t2),
            "must not leak tenant 200 secret"
        );
    }
}
