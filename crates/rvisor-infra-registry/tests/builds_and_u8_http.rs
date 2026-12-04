#![forbid(unsafe_code)]

//! End-to-end HTTP + GC integration tests for M8 U6 warden builds
//! (`/v1/builds`, `/v1/builds/<version>`, `/v1/builds/<version>/active`)
//! and M8 U8 template schema-epoch upgrade/pin/range-resolution routes
//! (`/v1/templates/<name>/upgrade`, `/v1/templates/<name>/pin`,
//! `GET /v1/templates/<name>?min_epoch=...&max_epoch=...`).

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rvisor_blob::{
    BlobId, BlobStore, IndexEnvelope, IndexKind, LocalDirStore, format_key, split_fixed,
};
use rvisor_infra_registry::{
    GarbageCollector, GcConfig, HttpRequest, InMemoryLiveRootSource, InMemoryVolumeRootSource,
    ManifestRegistry, ManualClock, RegistryHttpHandler, RegistryHttpServer,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-reg-builds-u8-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn http_request(addr: SocketAddr, method: &str, target: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    let req = format!(
        "{method} {target} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).expect("write request");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read response");
    let status_line = raw.lines().next().unwrap_or("");
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .expect("parse HTTP status");
    let resp_body = raw
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    (code, resp_body)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time")
        .as_millis() as u64
}

fn test_gc_config() -> GcConfig {
    GcConfig::default()
}

fn put_manifest(store: &LocalDirStore, payload: &[u8], tag: &[u8]) -> (BlobId, BlobId) {
    let (data_id, _) = store.put_data(payload).expect("put data blob");
    let env = IndexEnvelope::new(IndexKind::Manifest, vec![data_id], tag.to_vec());
    let (manifest_id, _) = store.put_index(&env).expect("put manifest index");
    (manifest_id, data_id)
}

fn spawn_test_server(
    store: Arc<LocalDirStore>,
    registry: Arc<ManifestRegistry>,
    clock: Arc<ManualClock>,
    gc_cfg: GcConfig,
) -> SocketAddr {
    let live_roots = Arc::new(InMemoryLiveRootSource::default());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::default());
    let gc = Arc::new(
        GarbageCollector::new(
            gc_cfg,
            Arc::clone(&registry),
            store,
            live_roots,
            volume_roots,
            clock,
        )
        .expect("create GC"),
    );
    let server =
        RegistryHttpServer::bind("127.0.0.1:0", registry, gc).expect("bind test HTTP server");
    let addr = server.local_addr().expect("local_addr");
    thread::spawn(move || {
        let _ = server.serve_forever();
    });
    addr
}

#[test]
fn m8_u6_warden_builds_http_gc_and_restart_lifecycle() {
    let dir = TempDir::new("u6-builds");
    let blob_dir = dir.path().join("blobs");
    let state_dir = dir.path().join("state");

    let gc_cfg = test_gc_config();
    let clock = Arc::new(ManualClock::new(now_unix_ms()));
    let store = Arc::new(LocalDirStore::open(&blob_dir).expect("open LocalDirStore"));
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(&state_dir, clock.clone()).expect("open registry"),
    );
    let addr = spawn_test_server(
        Arc::clone(&store),
        Arc::clone(&registry),
        Arc::clone(&clock),
        gc_cfg.clone(),
    );

    // Build two synthetic warden binaries that share their first chunk and differ in the second.
    let cap = 4096usize;
    let shared_prefix = vec![0xAAu8; cap];
    let mut bin_v1 = shared_prefix.clone();
    bin_v1.extend_from_slice(&vec![0x11u8; cap + 256]);
    let mut bin_v2 = shared_prefix;
    bin_v2.extend_from_slice(&vec![0x22u8; cap + 512]);

    let slices_v1 = split_fixed(&*store, &bin_v1, cap).expect("split v1");
    let slices_v2 = split_fixed(&*store, &bin_v2, cap).expect("split v2");
    assert_eq!(slices_v1.len(), 3);
    assert_eq!(slices_v2.len(), 3);
    assert_eq!(slices_v1[0].blob_id, slices_v2[0].blob_id);
    assert_ne!(slices_v1[1].blob_id, slices_v2[1].blob_id);

    let shared_chunk = slices_v1[0].blob_id;
    let v1_unique_chunks: Vec<BlobId> = slices_v1[1..].iter().map(|s| s.blob_id).collect();
    let v2_unique_chunks: Vec<BlobId> = slices_v2[1..].iter().map(|s| s.blob_id).collect();

    let env_v1 = IndexEnvelope::new(
        IndexKind::BuildIndex,
        slices_v1.iter().map(|s| s.blob_id).collect(),
        b"warden-v1.0.0".to_vec(),
    );
    let (idx_v1, _) = store.put_index(&env_v1).expect("put build index v1");

    let env_v2 = IndexEnvelope::new(
        IndexKind::BuildIndex,
        slices_v2.iter().map(|s| s.blob_id).collect(),
        b"warden-v2.0.0".to_vec(),
    );
    let (idx_v2, _) = store.put_index(&env_v2).expect("put build index v2");

    let key_v1 = format_key(&idx_v1).expect("format key v1");
    let key_v2 = format_key(&idx_v2).expect("format key v2");

    // Initially empty list.
    let (code, body) = http_request(addr, "GET", "/v1/builds", "");
    assert_eq!(code, 200, "body={body}");
    assert_eq!(body.trim(), r#"{"builds":[]}"#);

    // Register v1.0.0 with explicit active=true, and v2.0.0 omitting active (defaults to true).
    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/builds/v1.0.0",
        &format!(
            r#"{{"build_index":"{key_v1}","min_schema_epoch":1,"max_schema_epoch":2,"active":true}}"#
        ),
    );
    assert_eq!(code, 200, "body={body}");
    assert!(body.contains(r#""build_version":"v1.0.0""#));
    assert!(body.contains(&format!(r#""build_index":"{key_v1}""#)));
    assert!(body.contains(r#""min_schema_epoch":1"#));
    assert!(body.contains(r#""max_schema_epoch":2"#));
    assert!(body.contains(r#""active":true"#));

    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/builds/v2.0.0",
        &format!(r#"{{"build_index":"{key_v2}","min_schema_epoch":2,"max_schema_epoch":3}}"#),
    );
    assert_eq!(code, 200, "body={body}");
    assert!(body.contains(r#""build_version":"v2.0.0""#));
    assert!(body.contains(r#""active":true"#));

    // Verify GET /v1/builds returns deterministic version order (v1.0.0 before v2.0.0).
    let (code, body) = http_request(addr, "GET", "/v1/builds", "");
    assert_eq!(code, 200, "body={body}");
    let pos_v1 = body.find(r#""build_version":"v1.0.0""#).expect("v1 listed");
    let pos_v2 = body.find(r#""build_version":"v2.0.0""#).expect("v2 listed");
    assert!(pos_v1 < pos_v2, "builds must be sorted by version: {body}");

    // Verify GET /v1/builds/v1.0.0.
    let (code, body) = http_request(addr, "GET", "/v1/builds/v1.0.0", "");
    assert_eq!(code, 200, "body={body}");
    assert!(body.contains(&format!(r#""build_index":"{key_v1}""#)));

    // Advance clock past grace period and run GC: BOTH active builds & all chunks must survive.
    clock.advance(gc_cfg.grace_period_g_ms + 5_000);
    let (code, body) = http_request(addr, "POST", "/v1/gc/run", "");
    assert_eq!(code, 200, "body={body}");
    assert!(
        body.contains(r#""deleted_count":0"#),
        "unexpected GC: {body}"
    );
    assert!(store.head(&idx_v1).expect("head").is_some());
    assert!(store.head(&idx_v2).expect("head").is_some());
    assert!(store.head(&shared_chunk).expect("head").is_some());
    for chunk in &v1_unique_chunks {
        assert!(store.head(chunk).expect("head").is_some());
    }
    for chunk in &v2_unique_chunks {
        assert!(store.head(chunk).expect("head").is_some());
    }

    // Deactivate v1.0.0 via POST /v1/builds/v1.0.0/active.
    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/builds/v1.0.0/active",
        r#"{"active":false}"#,
    );
    assert_eq!(code, 200, "body={body}");
    assert!(body.contains(r#""build_version":"v1.0.0""#));
    assert!(body.contains(r#""active":false"#));

    // Advance clock past grace period and run GC:
    // v1.0.0's build index and unique chunks must be swept, while shared_chunk and v2.0.0 survive.
    clock.advance(gc_cfg.grace_period_g_ms + 5_000);
    let (code, body) = http_request(addr, "POST", "/v1/gc/run", "");
    assert_eq!(code, 200, "body={body}");
    assert!(
        store.head(&idx_v1).expect("head").is_none(),
        "inactive build index v1 must be swept"
    );
    for chunk in &v1_unique_chunks {
        assert!(
            store.head(chunk).expect("head").is_none(),
            "inactive build unique chunk must be swept"
        );
    }
    assert!(
        store.head(&shared_chunk).expect("head").is_some(),
        "shared chunk must survive while v2 is active"
    );
    assert!(
        store.head(&idx_v2).expect("head").is_some(),
        "active build index v2 must survive"
    );
    for chunk in &v2_unique_chunks {
        assert!(
            store.head(chunk).expect("head").is_some(),
            "active build v2 unique chunk must survive"
        );
    }

    // Delete v1.0.0: first DELETE -> 200, second DELETE -> 404, GET -> 404.
    let (code, body) = http_request(addr, "DELETE", "/v1/builds/v1.0.0", "");
    assert_eq!(code, 200, "body={body}");
    assert!(body.contains(r#""deleted":true"#));

    let (code, body) = http_request(addr, "DELETE", "/v1/builds/v1.0.0", "");
    assert_eq!(code, 404, "body={body}");
    assert!(body.contains(r#""deleted":false"#));

    let (code, _) = http_request(addr, "GET", "/v1/builds/v1.0.0", "");
    assert_eq!(code, 404);

    // Restart registry from the same state_dir and verify v2.0.0 persisted and v1.0.0 is gone.
    let reopened = Arc::new(
        ManifestRegistry::open_with_clock(&state_dir, clock.clone()).expect("reopen registry"),
    );
    let addr2 = spawn_test_server(store, reopened, clock, gc_cfg);

    let (code, body) = http_request(addr2, "GET", "/v1/builds", "");
    assert_eq!(code, 200, "body={body}");
    assert!(!body.contains("v1.0.0"));
    assert!(body.contains(r#""build_version":"v2.0.0""#));
    assert!(body.contains(&format!(r#""build_index":"{key_v2}""#)));
}

#[test]
fn m8_u8_template_upgrade_pin_range_gc_and_restart_lifecycle() {
    let dir = TempDir::new("u8-templates");
    let blob_dir = dir.path().join("blobs");
    let state_dir = dir.path().join("state");

    let gc_cfg = test_gc_config();
    let clock = Arc::new(ManualClock::new(now_unix_ms()));
    let store = Arc::new(LocalDirStore::open(&blob_dir).expect("open LocalDirStore"));
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(&state_dir, clock.clone()).expect("open registry"),
    );
    let addr = spawn_test_server(
        Arc::clone(&store),
        Arc::clone(&registry),
        Arc::clone(&clock),
        gc_cfg.clone(),
    );

    let (m1, d1) = put_manifest(&store, b"ubuntu-py-epoch-1", b"e1");
    let (m1_alt, d1_alt) = put_manifest(&store, b"ubuntu-py-epoch-1-alt", b"e1-alt");
    let (m2, d2) = put_manifest(&store, b"ubuntu-py-epoch-2", b"e2");
    let (m3, d3) = put_manifest(&store, b"ubuntu-py-epoch-3", b"e3");

    let k1 = format_key(&m1).expect("k1");
    let k1_alt = format_key(&m1_alt).expect("k1_alt");
    let k2 = format_key(&m2).expect("k2");
    let k3 = format_key(&m3).expect("k3");

    // 1. Register template at schema_epoch = 1 with metadata.
    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/templates/ubuntu-py",
        &format!(r#"{{"manifest":"{k1}","schema_epoch":1,"shape_class":7,"min_build":"1.0.0"}}"#),
    );
    assert_eq!(code, 200, "body={body}");
    assert!(body.contains(&format!(r#""current_manifest":"{k1}""#)));
    assert!(body.contains(r#""schema_epoch":1"#));
    assert!(body.contains(r#""shape_class":7"#));

    // 2. Upgrade to schema_epoch = 2, then schema_epoch = 3.
    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/templates/ubuntu-py/upgrade",
        &format!(r#"{{"manifest":"{k2}","schema_epoch":2,"shape_class":8,"min_build":"2.0.0"}}"#),
    );
    assert_eq!(code, 200, "body={body}");
    assert!(body.contains(&format!(r#""current_manifest":"{k2}""#)));
    assert!(body.contains(r#""schema_epoch":2"#));
    assert!(body.contains(&format!(r#"{{"schema_epoch":1,"manifest":"{k1}"}}"#)));

    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/templates/ubuntu-py/upgrade",
        &format!(r#"{{"manifest":"{k3}","schema_epoch":3,"shape_class":9,"min_build":"3.0.0"}}"#),
    );
    assert_eq!(code, 200, "body={body}");
    assert!(body.contains(&format!(r#""current_manifest":"{k3}""#)));
    assert!(body.contains(r#""schema_epoch":3"#));

    // 3. Pin an alternate manifest for older epoch 1.
    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/templates/ubuntu-py/pin",
        &format!(r#"{{"manifest":"{k1_alt}","schema_epoch":1}}"#),
    );
    assert_eq!(code, 200, "body={body}");
    assert!(body.contains(&format!(r#""current_manifest":"{k3}""#)));
    assert!(body.contains(&format!(r#"{{"schema_epoch":1,"manifest":"{k1_alt}"}}"#)));

    // 4. Verify backwards-compatible GET without query and with ?epoch=<u32>.
    let (code, body) = http_request(addr, "GET", "/v1/templates/ubuntu-py", "");
    assert_eq!(code, 200, "body={body}");
    assert!(body.contains(&format!(r#""current_manifest":"{k3}""#)));

    let (code, body) = http_request(addr, "GET", "/v1/templates/ubuntu-py?epoch=2", "");
    assert_eq!(code, 200, "body={body}");
    assert!(body.contains(&format!(r#""manifest":"{k2}""#)));
    assert!(body.contains(r#""schema_epoch":2"#));
    assert!(body.contains(r#""shape_class":8"#));
    assert!(body.contains(r#""min_build":"2.0.0""#));

    // 5. Verify range resolution (?min_epoch=&max_epoch=).
    let (code, body) = http_request(
        addr,
        "GET",
        "/v1/templates/ubuntu-py?min_epoch=1&max_epoch=2",
        "",
    );
    assert_eq!(code, 200, "body={body}");
    assert!(body.contains(r#""schema_epoch":2"#));
    assert!(body.contains(&format!(r#""manifest":"{k2}""#)));
    assert!(body.contains(r#""shape_class":8"#));

    let (code, body) = http_request(
        addr,
        "GET",
        "/v1/templates/ubuntu-py?min_epoch=1&max_epoch=1",
        "",
    );
    assert_eq!(code, 200, "body={body}");
    assert!(body.contains(r#""schema_epoch":1"#));
    assert!(body.contains(&format!(r#""manifest":"{k1_alt}""#)));

    let (code, body) = http_request(
        addr,
        "GET",
        "/v1/templates/ubuntu-py?min_epoch=2&max_epoch=3",
        "",
    );
    assert_eq!(code, 200, "body={body}");
    assert!(body.contains(r#""schema_epoch":3"#));
    assert!(body.contains(&format!(r#""manifest":"{k3}""#)));
    assert!(body.contains(r#""shape_class":9"#));

    let (code, _) = http_request(
        addr,
        "GET",
        "/v1/templates/ubuntu-py?min_epoch=4&max_epoch=5",
        "",
    );
    assert_eq!(code, 404);

    // 6. Retire epoch 1, advance clock past grace period, run GC:
    //    both m1 (replaced by pin) and m1_alt (retired) must be swept while m2 and m3 survive.
    let (code, body) = http_request(addr, "DELETE", "/v1/templates/ubuntu-py?epoch=1", "");
    assert_eq!(code, 200, "body={body}");
    assert!(body.contains(r#""retired":true"#));

    clock.advance(gc_cfg.grace_period_g_ms + 5_000);
    let (code, body) = http_request(addr, "POST", "/v1/gc/run", "");
    assert_eq!(code, 200, "body={body}");

    assert!(store.head(&m1).expect("head").is_none());
    assert!(store.head(&d1).expect("head").is_none());
    assert!(store.head(&m1_alt).expect("head").is_none());
    assert!(store.head(&d1_alt).expect("head").is_none());
    assert!(store.head(&m2).expect("head").is_some());
    assert!(store.head(&d2).expect("head").is_some());
    assert!(store.head(&m3).expect("head").is_some());
    assert!(store.head(&d3).expect("head").is_some());

    // 7. Reopen registry from disk and verify state survived restart.
    let reopened = Arc::new(
        ManifestRegistry::open_with_clock(&state_dir, clock.clone()).expect("reopen registry"),
    );
    let addr2 = spawn_test_server(store, reopened, clock, gc_cfg);

    let (code, _) = http_request(
        addr2,
        "GET",
        "/v1/templates/ubuntu-py?min_epoch=1&max_epoch=1",
        "",
    );
    assert_eq!(code, 404);

    let (code, body) = http_request(
        addr2,
        "GET",
        "/v1/templates/ubuntu-py?min_epoch=1&max_epoch=2",
        "",
    );
    assert_eq!(code, 200, "body={body}");
    assert!(body.contains(&format!(r#""manifest":"{k2}""#)));
}

#[test]
fn builds_and_u8_http_input_hardening() {
    let dir = TempDir::new("hardening");
    let blob_dir = dir.path().join("blobs");
    let clock = Arc::new(ManualClock::new(now_unix_ms()));
    let store = Arc::new(LocalDirStore::open(&blob_dir).expect("open store"));
    let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
    let live_roots = Arc::new(InMemoryLiveRootSource::default());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::default());
    let gc = Arc::new(
        GarbageCollector::new(
            test_gc_config(),
            Arc::clone(&registry),
            Arc::clone(&store) as Arc<dyn BlobStore>,
            live_roots,
            volume_roots,
            clock,
        )
        .expect("create GC"),
    );
    let handler = RegistryHttpHandler::new(registry, gc);

    let (manifest_id, data_id) = put_manifest(&store, b"payload", b"meta");
    let manifest_key = format_key(&manifest_id).expect("manifest key");
    let data_key = format_key(&data_id).expect("data key");

    let send = |method: &str, path: &str, query: Option<&str>, body: &str| {
        handler.handle(&HttpRequest {
            method: method.to_owned(),
            path: path.to_owned(),
            query: query.map(str::to_owned),
            body: body.as_bytes().to_vec(),
            peer_role: None,
        })
    };

    // Seed a valid template so query hardening tests reach query validation cleanly.
    let resp = send(
        "POST",
        "/v1/templates/demo",
        None,
        &format!(r#"{{"manifest":"{manifest_key}","schema_epoch":2}}"#),
    );
    assert_eq!(resp.status, 200);

    // min_schema_epoch > max_schema_epoch -> 400.
    let resp = send(
        "POST",
        "/v1/builds/v1",
        None,
        &format!(r#"{{"build_index":"{manifest_key}","min_schema_epoch":5,"max_schema_epoch":2}}"#),
    );
    assert_eq!(resp.status, 400);

    // Data blob key used as build_index -> 400 (must be BlobClass::Index).
    let resp = send(
        "POST",
        "/v1/builds/v1",
        None,
        &format!(r#"{{"build_index":"{data_key}","min_schema_epoch":1,"max_schema_epoch":2}}"#),
    );
    assert_eq!(resp.status, 400);

    // Duplicate JSON keys -> 400.
    let resp = send(
        "POST",
        "/v1/builds/v1",
        None,
        &format!(
            r#"{{"build_index":"{manifest_key}","min_schema_epoch":1,"min_schema_epoch":1,"max_schema_epoch":2}}"#
        ),
    );
    assert_eq!(resp.status, 400);

    // Unknown JSON key -> 400.
    let resp = send(
        "POST",
        "/v1/builds/v1",
        None,
        &format!(
            r#"{{"build_index":"{manifest_key}","min_schema_epoch":1,"max_schema_epoch":2,"extra":true}}"#
        ),
    );
    assert_eq!(resp.status, 400);

    // Malformed JSON -> 400.
    let resp = send("POST", "/v1/builds/v1", None, "{bad");
    assert_eq!(resp.status, 400);

    // Non-existent build operations -> 404.
    assert_eq!(send("GET", "/v1/builds/missing", None, "").status, 404);
    assert_eq!(
        send(
            "POST",
            "/v1/builds/missing/active",
            None,
            r#"{"active":false}"#
        )
        .status,
        404
    );
    assert_eq!(send("DELETE", "/v1/builds/missing", None, "").status, 404);

    // Malformed active body -> 400.
    assert_eq!(
        send(
            "POST",
            "/v1/builds/missing/active",
            None,
            r#"{"active":"no"}"#
        )
        .status,
        400
    );
    assert_eq!(
        send(
            "POST",
            "/v1/builds/missing/active",
            None,
            r#"{"active":true,"extra":1}"#
        )
        .status,
        400
    );

    // Non-existent template upgrade / pin -> 404.
    assert_eq!(
        send(
            "POST",
            "/v1/templates/missing/upgrade",
            None,
            &format!(r#"{{"manifest":"{manifest_key}","schema_epoch":2}}"#),
        )
        .status,
        404
    );
    assert_eq!(
        send(
            "POST",
            "/v1/templates/missing/pin",
            None,
            &format!(r#"{{"manifest":"{manifest_key}","schema_epoch":1}}"#),
        )
        .status,
        404
    );

    // Query parameter hardening on GET /v1/templates/demo:
    // min_epoch > max_epoch -> 400.
    assert_eq!(
        send(
            "GET",
            "/v1/templates/demo",
            Some("min_epoch=3&max_epoch=2"),
            ""
        )
        .status,
        400
    );
    // Mixing epoch with min_epoch / max_epoch -> 400.
    assert_eq!(
        send(
            "GET",
            "/v1/templates/demo",
            Some("epoch=2&min_epoch=1&max_epoch=2"),
            ""
        )
        .status,
        400
    );
    assert_eq!(
        send("GET", "/v1/templates/demo", Some("epoch=2&min_epoch=1"), "").status,
        400
    );
    // Partial range -> 400.
    assert_eq!(
        send("GET", "/v1/templates/demo", Some("min_epoch=1"), "").status,
        400
    );
    assert_eq!(
        send("GET", "/v1/templates/demo", Some("max_epoch=2"), "").status,
        400
    );
    // HPP duplicate query keys and percent-encoded keys -> 400.
    assert_eq!(
        send("GET", "/v1/templates/demo", Some("epoch=1&epoch=2"), "").status,
        400
    );
    assert_eq!(
        send(
            "GET",
            "/v1/templates/demo",
            Some("min_epoch=1&min_epoch=1&max_epoch=2"),
            ""
        )
        .status,
        400
    );
    assert_eq!(
        send("GET", "/v1/templates/demo", Some("%65poch=2"), "").status,
        400
    );
    assert_eq!(
        send("GET", "/v1/templates/demo", Some("unknown=1"), "").status,
        400
    );
    // Leading '+' in query integers -> 400.
    assert_eq!(
        send("GET", "/v1/templates/demo", Some("epoch=+2"), "").status,
        400
    );
    assert_eq!(
        send(
            "GET",
            "/v1/templates/demo",
            Some("min_epoch=+1&max_epoch=2"),
            ""
        )
        .status,
        400
    );
    assert_eq!(
        send(
            "GET",
            "/v1/templates/demo",
            Some("min_epoch=1&max_epoch=+2"),
            ""
        )
        .status,
        400
    );
    // DELETE query hardening (leading '+' and duplicate key).
    assert_eq!(
        send("DELETE", "/v1/templates/demo", Some("epoch=+1"), "").status,
        400
    );
    assert_eq!(
        send("DELETE", "/v1/templates/demo", Some("epoch=1&epoch=1"), "").status,
        400
    );

    // Invalid segments, traversal '..', control chars, overly long segments, extra trailing slash.
    assert_eq!(send("GET", "/v1/builds/..", None, "").status, 400);
    assert_eq!(send("GET", "/v1/builds/../secret", None, "").status, 400);
    assert_eq!(send("GET", "/v1/builds/", None, "").status, 400);
    assert_eq!(send("GET", "/v1/builds/v1/", None, "").status, 400);
    assert_eq!(send("GET", "/v1/builds/v1\x01", None, "").status, 400);
    let long_seg = "a".repeat(300);
    assert_eq!(
        send("GET", &format!("/v1/builds/{long_seg}"), None, "").status,
        400
    );
    assert_eq!(
        send("POST", "/v1/templates/../upgrade", None, "{}").status,
        400
    );
    assert_eq!(send("POST", "/v1/templates/demo/", None, "{}").status, 400);
    assert_eq!(
        send("POST", "/v1/templates/demo/upgrade/extra", None, "{}").status,
        404
    );

    // Unsupported HTTP methods -> 405.
    assert_eq!(send("POST", "/v1/builds", None, "{}").status, 405);
    assert_eq!(send("PUT", "/v1/builds/v1", None, "{}").status, 405);
    assert_eq!(send("GET", "/v1/builds/v1/active", None, "").status, 405);
    assert_eq!(
        send("GET", "/v1/templates/demo/upgrade", None, "").status,
        405
    );
    assert_eq!(
        send("DELETE", "/v1/templates/demo/pin", None, "").status,
        405
    );
}

#[test]
fn template_empty_min_build_and_zero_manifest_rejected_without_mutation() {
    let dir = TempDir::new("empty-min-build");
    let blob_dir = dir.path().join("blobs");
    let clock = Arc::new(ManualClock::new(now_unix_ms()));
    let store = Arc::new(LocalDirStore::open(&blob_dir).expect("open store"));
    let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
    let live_roots = Arc::new(InMemoryLiveRootSource::default());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::default());
    let gc = Arc::new(
        GarbageCollector::new(
            test_gc_config(),
            Arc::clone(&registry),
            Arc::clone(&store) as Arc<dyn BlobStore>,
            live_roots,
            volume_roots,
            clock,
        )
        .expect("create GC"),
    );
    let handler = RegistryHttpHandler::new(Arc::clone(&registry), gc);

    let (m1, _) = put_manifest(&store, b"epoch-1", b"m1");
    let (m2, _) = put_manifest(&store, b"epoch-2", b"m2");
    let k1 = format_key(&m1).expect("k1");
    let k2 = format_key(&m2).expect("k2");
    let zero_index_key = format!("i/{}", "0".repeat(64));

    let send = |method: &str, path: &str, body: &str| {
        handler.handle(&HttpRequest {
            method: method.to_owned(),
            path: path.to_owned(),
            query: None,
            body: body.as_bytes().to_vec(),
            peer_role: None,
        })
    };

    // POST /v1/templates/<name> with empty min_build -> 400 and template NOT created.
    let resp = send(
        "POST",
        "/v1/templates/fresh",
        &format!(r#"{{"manifest":"{k1}","schema_epoch":1,"shape_class":1,"min_build":""}}"#),
    );
    assert_eq!(resp.status, 400);
    assert!(registry.get_template("fresh").is_none());

    // POST /v1/templates/<name> with zero-digest index key -> 400 and template NOT created.
    let resp = send(
        "POST",
        "/v1/templates/fresh-zero",
        &format!(
            r#"{{"manifest":"{zero_index_key}","schema_epoch":1,"shape_class":1,"min_build":"1.0.0"}}"#
        ),
    );
    assert_eq!(resp.status, 400);
    assert!(registry.get_template("fresh-zero").is_none());

    // Seed a valid template.
    let resp = send(
        "POST",
        "/v1/templates/existing",
        &format!(r#"{{"manifest":"{k1}","schema_epoch":1,"shape_class":1,"min_build":"1.0.0"}}"#),
    );
    assert_eq!(resp.status, 200);
    let before = registry.get_template("existing").expect("seeded template");

    // POST /v1/templates/<name>/upgrade with empty min_build -> 400 and template NOT mutated.
    let resp = send(
        "POST",
        "/v1/templates/existing/upgrade",
        &format!(r#"{{"manifest":"{k2}","schema_epoch":2,"shape_class":1,"min_build":""}}"#),
    );
    assert_eq!(resp.status, 400);
    assert_eq!(registry.get_template("existing"), Some(before.clone()));
    assert!(registry.get_manifest_metadata(&m2).is_none());

    // POST /v1/templates/<name>/pin with empty min_build -> 400 and template NOT mutated.
    let resp = send(
        "POST",
        "/v1/templates/existing/pin",
        &format!(r#"{{"manifest":"{k2}","schema_epoch":0,"shape_class":1,"min_build":""}}"#),
    );
    assert_eq!(resp.status, 400);
    assert_eq!(registry.get_template("existing"), Some(before));
    assert!(registry.get_manifest_metadata(&m2).is_none());
}

#[test]
fn template_data_blob_manifest_rejected_without_mutation() {
    let dir = TempDir::new("data-blob-manifest");
    let blob_dir = dir.path().join("blobs");
    let clock = Arc::new(ManualClock::new(now_unix_ms()));
    let store = Arc::new(LocalDirStore::open(&blob_dir).expect("open store"));
    let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
    let live_roots = Arc::new(InMemoryLiveRootSource::default());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::default());
    let gc = Arc::new(
        GarbageCollector::new(
            test_gc_config(),
            Arc::clone(&registry),
            Arc::clone(&store) as Arc<dyn BlobStore>,
            live_roots,
            volume_roots,
            clock,
        )
        .expect("create GC"),
    );
    let handler = RegistryHttpHandler::new(Arc::clone(&registry), gc);

    let (m1, d1) = put_manifest(&store, b"epoch-1", b"m1");
    let k1 = format_key(&m1).expect("k1");
    let data_key = format_key(&d1).expect("data_key");
    assert!(data_key.starts_with("d/"));

    let send = |method: &str, path: &str, body: &str| {
        handler.handle(&HttpRequest {
            method: method.to_owned(),
            path: path.to_owned(),
            query: None,
            body: body.as_bytes().to_vec(),
            peer_role: None,
        })
    };

    // POST /v1/templates/<name> with data blob key -> 400 and template NOT created.
    let resp = send(
        "POST",
        "/v1/templates/fresh-data",
        &format!(r#"{{"manifest":"{data_key}","schema_epoch":1}}"#),
    );
    assert_eq!(resp.status, 400);
    assert!(registry.get_template("fresh-data").is_none());

    // Seed a valid template.
    let resp = send(
        "POST",
        "/v1/templates/existing-data",
        &format!(r#"{{"manifest":"{k1}","schema_epoch":1}}"#),
    );
    assert_eq!(resp.status, 200);
    let before = registry
        .get_template("existing-data")
        .expect("seeded template");

    // POST /v1/templates/<name>/upgrade with data blob key -> 400 and template NOT mutated.
    let resp = send(
        "POST",
        "/v1/templates/existing-data/upgrade",
        &format!(r#"{{"manifest":"{data_key}","schema_epoch":2}}"#),
    );
    assert_eq!(resp.status, 400);
    assert_eq!(registry.get_template("existing-data"), Some(before.clone()));

    // POST /v1/templates/<name>/pin with data blob key -> 400 and template NOT mutated.
    let resp = send(
        "POST",
        "/v1/templates/existing-data/pin",
        &format!(r#"{{"manifest":"{data_key}","schema_epoch":0}}"#),
    );
    assert_eq!(resp.status, 400);
    assert_eq!(registry.get_template("existing-data"), Some(before));
}

#[test]
fn http_version_endpoint_header_and_binary_version_flag() {
    let bin = env!("CARGO_BIN_EXE_rvisor-infra-registry");
    let expected_cli = format!(
        "rvisor-infra-registry {}\n",
        rvisor_protocol::BINARY_VERSION_TAG
    );
    for flag in ["-V", "--version"] {
        let out = std::process::Command::new(bin)
            .arg(flag)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run rvisor-infra-registry version");
        assert!(
            out.status.success(),
            "flag {flag} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8(out.stdout).unwrap(), expected_cli);
    }

    let tmp = TempDir::new("version-http");
    let store = Arc::new(LocalDirStore::open(tmp.path().join("blobs")).unwrap());
    let clock = Arc::new(ManualClock::new(now_unix_ms()));
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(tmp.path().join("state"), clock.clone()).unwrap(),
    );
    let addr = spawn_test_server(store, registry, clock, test_gc_config());

    let send_raw = |method: &str, target: &str| -> String {
        let mut stream =
            TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        let req =
            format!("{method} {target} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).expect("write request");
        let mut raw = String::new();
        stream.read_to_string(&mut raw).expect("read response");
        raw
    };

    let expected_hdr = format!(
        "{}: {}\r\n",
        rvisor_protocol::X_RVISOR_BINARY_VERSION_HEADER,
        rvisor_protocol::BINARY_VERSION_TAG
    );

    let ver_raw = send_raw("GET", "/v1/version");
    assert!(
        ver_raw.starts_with("HTTP/1.1 200 OK\r\n"),
        "unexpected /v1/version response: {ver_raw}"
    );
    assert!(
        ver_raw.contains(&expected_hdr),
        "missing version header in /v1/version: {ver_raw}"
    );
    let (_, ver_body) = ver_raw.split_once("\r\n\r\n").unwrap();
    assert_eq!(
        ver_body,
        format!("{}\n", rvisor_protocol::BINARY_VERSION_TAG)
    );

    let health_raw = send_raw("GET", "/healthz");
    assert!(health_raw.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(
        health_raw.contains(&expected_hdr),
        "missing version header in /healthz: {health_raw}"
    );

    let (post_status, _) = http_request(addr, "POST", "/v1/version", "");
    assert_eq!(post_status, 405);
}
