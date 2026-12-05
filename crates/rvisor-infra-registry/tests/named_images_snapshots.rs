#![forbid(unsafe_code)]

//! Integration tests for tenant-scoped named images and named snapshots in
//! `rvisor-infra-registry` (`#2897`):
//! 1. Full HTTP CRUD (`PUT`, `GET`, `LIST`, `DELETE`) accepting both `i/<64-hex>` and canonical
//!    66-hex `BlobId`s, while preserving existing `/v1/snapshots/<id>` POST/GET/DELETE behavior.
//! 2. Strict tenant isolation across `PUT`, `GET`, `LIST`, and `DELETE`.
//! 3. Update semantics: updating pointer/metadata advances `updated_unix_ms` while preserving
//!    `created_unix_ms`.
//! 4. Durable crash-safe v3 persistence across standalone `ManifestRegistry::open` and unified
//!    `open_unified_registries` restarts (including embedded family state).
//! 5. GC root protection: blobs referenced by named images and non-expired named snapshots
//!    survive `GarbageCollector::collect`, and are swept once deleted or expired.
//! 6. End-to-end mTLS 1.3 X.509-SVID RBAC enforcement (`Api` vs `Worker`).
//! 7. Strict input validation on names, blob classes, query parameters, JSON keys, and bounds.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustls_pki_types::ServerName;
use rvisor_blob::{
    BlobId, BlobStore, IndexEnvelope, IndexKind, LocalDirStore, format_blob_id_hex, format_key,
    hash_data, hash_index,
};
use rvisor_infra_registry::{
    GarbageCollector, GcConfig, HttpRequest, InMemoryLiveRootSource, InMemoryVolumeRootSource,
    ManifestRegistry, ManualClock, NamedImageEntry, NamedSnapshotEntry, RegistryHttpHandler,
    RegistryHttpServer, RegistryMtlsClient, STATE_FILE_NAME, STATE_VERSION,
    open_unified_registries,
};
use rvisor_infra_svid::{
    AllowedPeers, DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS,
    PeerPolicy, RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TrustBundleStore,
    TwoLoopAuthority, build_mtls_client_config, build_mtls_server_config, now_unix_secs,
};
use tempfile::TempDir;

const TRUST_DOMAIN: &str = "rvisor.test";
const CLIENT_TIMEOUT: Duration = Duration::from_secs(5);

fn tempdir(label: &str) -> TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-reg-named-{label}-"))
        .tempdir()
        .expect("create temp dir")
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_millis() as u64
}

fn index_blob(seed: u8) -> BlobId {
    let env = IndexEnvelope::new(IndexKind::Manifest, Vec::new(), vec![seed; 16]);
    hash_index(&env.encode().expect("encode envelope"))
}

fn put_index_with_data(store: &LocalDirStore, payload: &[u8], tag: &[u8]) -> (BlobId, BlobId) {
    let (data_id, _) = store.put_data(payload).expect("put data blob");
    let env = IndexEnvelope::new(IndexKind::Manifest, vec![data_id], tag.to_vec());
    let (index_id, _) = store.put_index(&env).expect("put index blob");
    (index_id, data_id)
}

fn make_handler(
    dir: &TempDir,
    clock: Arc<ManualClock>,
) -> (
    Arc<LocalDirStore>,
    Arc<ManifestRegistry>,
    Arc<GarbageCollector>,
    RegistryHttpHandler,
) {
    let store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open store"));
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(dir.path().join("state"), clock.clone())
            .expect("open registry"),
    );
    let gc_cfg = GcConfig::new(1_000, 1_000, 1_000, 5_000).expect("gc config");
    let gc = Arc::new(
        GarbageCollector::new(
            gc_cfg,
            Arc::clone(&registry),
            Arc::clone(&store) as Arc<dyn BlobStore>,
            Arc::new(InMemoryLiveRootSource::default()),
            Arc::new(InMemoryVolumeRootSource::default()),
            clock,
        )
        .expect("create gc"),
    );
    let handler = RegistryHttpHandler::new(Arc::clone(&registry), Arc::clone(&gc));
    (store, registry, gc, handler)
}

fn http_req(method: &str, path: &str, query: Option<&str>, body: &str) -> HttpRequest {
    HttpRequest {
        method: method.to_owned(),
        path: path.to_owned(),
        query: query.map(str::to_owned),
        headers: Vec::new(),
        body: body.as_bytes().to_vec(),
        peer_role: None,
    }
}

#[test]
fn named_images_and_snapshots_crud_and_legacy_snapshot_compat() {
    let dir = tempdir("crud");
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let (_store, _registry, _gc, handler) = make_handler(&dir, clock.clone());

    let img_v1 = index_blob(0x11);
    let img_v2 = index_blob(0x12);
    let snap_v1 = index_blob(0x21);
    let snap_v2 = index_blob(0x22);
    let legacy_snap = index_blob(0x31);

    let img_v1_key = format_key(&img_v1).expect("img v1 key");
    let img_v2_hex = format_blob_id_hex(&img_v2);
    let img_v2_key = format_key(&img_v2).expect("img v2 key");
    let snap_v1_hex = format_blob_id_hex(&snap_v1);
    let snap_v1_key = format_key(&snap_v1).expect("snap v1 key");
    let snap_v2_key = format_key(&snap_v2).expect("snap v2 key");
    let legacy_snap_key = format_key(&legacy_snap).expect("legacy snap key");

    // 1. PUT /v1/images/<name> with i/<64-hex>
    let resp = handler.handle(&http_req(
        "PUT",
        "/v1/images/ubuntu-24.04",
        None,
        &format!(
            r#"{{"tenant_id":7,"image_blob":"{img_v1_key}","description":"Ubuntu base","labels":{{"env":"prod","arch":"arm64"}}}}"#
        ),
    ));
    assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(&resp.body));
    let body = String::from_utf8(resp.body).expect("utf8");
    assert!(body.contains(r#""tenant_id":7"#), "body={body}");
    assert!(body.contains(r#""name":"ubuntu-24.04""#), "body={body}");
    assert!(
        body.contains(&format!(r#""image_blob":"{img_v1_key}""#)),
        "body={body}"
    );
    assert!(body.contains(r#""created_unix_ms":1700000000000"#));
    assert!(body.contains(r#""updated_unix_ms":1700000000000"#));
    assert!(body.contains(r#""description":"Ubuntu base""#));
    assert!(body.contains(r#""arch":"arm64""#));
    assert!(body.contains(r#""env":"prod""#));

    // 2. Update same named image with 66-hex BlobId after advancing clock -> preserves created_unix_ms.
    clock.advance(5_000);
    let resp = handler.handle(&http_req(
        "PUT",
        "/v1/images/ubuntu-24.04",
        None,
        &format!(r#"{{"tenant_id":7,"image_blob":"{img_v2_hex}","description":"Ubuntu base v2"}}"#),
    ));
    assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(&resp.body));
    let body = String::from_utf8(resp.body).expect("utf8");
    assert!(body.contains(&format!(r#""image_blob":"{img_v2_key}""#)));
    assert!(body.contains(r#""created_unix_ms":1700000000000"#));
    assert!(body.contains(r#""updated_unix_ms":1700000005000"#));

    // 3. GET /v1/images/<name>?tenant_id=7 and LIST /v1/images?tenant_id=7
    let resp = handler.handle(&http_req(
        "GET",
        "/v1/images/ubuntu-24.04",
        Some("tenant_id=7"),
        "",
    ));
    assert_eq!(resp.status, 200);
    let body = String::from_utf8(resp.body).expect("utf8");
    assert!(body.contains(&img_v2_key));

    let resp = handler.handle(&http_req("GET", "/v1/images", Some("tenant_id=7"), ""));
    assert_eq!(resp.status, 200);
    let body = String::from_utf8(resp.body).expect("utf8");
    assert!(body.contains(r#""tenant_id":7"#));
    assert!(body.contains(r#""name":"ubuntu-24.04""#));

    // 4. DELETE /v1/images/<name>?tenant_id=7
    let resp = handler.handle(&http_req(
        "DELETE",
        "/v1/images/ubuntu-24.04",
        Some("tenant_id=7"),
        "",
    ));
    assert_eq!(resp.status, 200);
    let body = String::from_utf8(resp.body).expect("utf8");
    assert!(body.contains(r#""deleted":true"#));

    let resp = handler.handle(&http_req(
        "DELETE",
        "/v1/images/ubuntu-24.04",
        Some("tenant_id=7"),
        "",
    ));
    assert_eq!(resp.status, 404);
    let body = String::from_utf8(resp.body).expect("utf8");
    assert!(body.contains(r#""deleted":false"#));

    // 5. PUT /v1/snapshots/<name> with 66-hex BlobId
    let resp = handler.handle(&http_req(
        "PUT",
        "/v1/snapshots/test-foo",
        None,
        &format!(
            r#"{{"tenant_id":7,"manifest":"{snap_v1_hex}","snapshot_id":"snap-001","expires_unix_ms":1700000099000,"labels":{{"kind":"warm"}}}}"#
        ),
    ));
    assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(&resp.body));
    let body = String::from_utf8(resp.body).expect("utf8");
    assert!(body.contains(r#""name":"test-foo""#));
    assert!(body.contains(&format!(r#""manifest":"{snap_v1_key}""#)));
    assert!(body.contains(r#""snapshot_id":"snap-001""#));
    assert!(body.contains(r#""created_unix_ms":1700000005000"#));
    assert!(body.contains(r#""updated_unix_ms":1700000005000"#));
    assert!(body.contains(r#""expires_unix_ms":1700000099000"#));

    // 6. Update named snapshot preserves created_unix_ms and advances updated_unix_ms.
    clock.advance(7_000);
    let resp = handler.handle(&http_req(
        "PUT",
        "/v1/snapshots/test-foo",
        None,
        &format!(r#"{{"tenant_id":7,"manifest":"{snap_v2_key}"}}"#),
    ));
    assert_eq!(resp.status, 200);
    let body = String::from_utf8(resp.body).expect("utf8");
    assert!(body.contains(&format!(r#""manifest":"{snap_v2_key}""#)));
    assert!(body.contains(r#""created_unix_ms":1700000005000"#));
    assert!(body.contains(r#""updated_unix_ms":1700000012000"#));

    // 7. GET /v1/snapshots/<name>?tenant_id=7 and GET /v1/snapshots?tenant_id=7
    let resp = handler.handle(&http_req(
        "GET",
        "/v1/snapshots/test-foo",
        Some("tenant_id=7"),
        "",
    ));
    assert_eq!(resp.status, 200);
    assert!(String::from_utf8(resp.body).unwrap().contains(&snap_v2_key));

    let resp = handler.handle(&http_req("GET", "/v1/snapshots", Some("tenant_id=7"), ""));
    assert_eq!(resp.status, 200);
    let body = String::from_utf8(resp.body).expect("utf8");
    assert!(body.contains(r#""name":"test-foo""#));

    // 8. Legacy POST/GET/DELETE /v1/snapshots/<id> (no query param) remains 100% compatible.
    let resp = handler.handle(&http_req(
        "POST",
        "/v1/snapshots/test-foo",
        None,
        &format!(r#"{{"manifest":"{legacy_snap_key}","tenant_id":7}}"#),
    ));
    assert_eq!(resp.status, 200);
    let resp = handler.handle(&http_req("GET", "/v1/snapshots/test-foo", None, ""));
    assert_eq!(resp.status, 200);
    assert!(
        String::from_utf8(resp.body)
            .unwrap()
            .contains(&legacy_snap_key)
    );

    // Deleting legacy snapshot does NOT delete tenant-scoped named snapshot, and vice versa.
    let resp = handler.handle(&http_req("DELETE", "/v1/snapshots/test-foo", None, ""));
    assert_eq!(resp.status, 200);
    let resp = handler.handle(&http_req(
        "GET",
        "/v1/snapshots/test-foo",
        Some("tenant_id=7"),
        "",
    ));
    assert_eq!(resp.status, 200);

    let resp = handler.handle(&http_req(
        "DELETE",
        "/v1/snapshots/test-foo",
        Some("tenant_id=7"),
        "",
    ));
    assert_eq!(resp.status, 200);
    let resp = handler.handle(&http_req(
        "GET",
        "/v1/snapshots/test-foo",
        Some("tenant_id=7"),
        "",
    ));
    assert_eq!(resp.status, 404);
}

#[test]
fn strict_tenant_isolation_for_named_images_and_snapshots() {
    let dir = tempdir("isolation");
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let (_store, _registry, _gc, handler) = make_handler(&dir, clock);

    let t1_img = index_blob(0x41);
    let t2_img = index_blob(0x42);
    let t1_snap = index_blob(0x43);
    let t2_snap = index_blob(0x44);

    let t1_img_key = format_key(&t1_img).unwrap();
    let t2_img_key = format_key(&t2_img).unwrap();
    let t1_snap_key = format_key(&t1_snap).unwrap();
    let t2_snap_key = format_key(&t2_snap).unwrap();

    // Both tenants register the exact same image & snapshot names pointing to different blobs.
    assert_eq!(
        handler
            .handle(&http_req(
                "PUT",
                "/v1/images/ubuntu-latest",
                None,
                &format!(r#"{{"tenant_id":1,"image_blob":"{t1_img_key}"}}"#),
            ))
            .status,
        200
    );
    assert_eq!(
        handler
            .handle(&http_req(
                "PUT",
                "/v1/images/ubuntu-latest",
                None,
                &format!(r#"{{"tenant_id":2,"image_blob":"{t2_img_key}"}}"#),
            ))
            .status,
        200
    );
    assert_eq!(
        handler
            .handle(&http_req(
                "PUT",
                "/v1/snapshots/test-foo",
                None,
                &format!(r#"{{"tenant_id":1,"manifest":"{t1_snap_key}"}}"#),
            ))
            .status,
        200
    );
    assert_eq!(
        handler
            .handle(&http_req(
                "PUT",
                "/v1/snapshots/test-foo",
                None,
                &format!(r#"{{"tenant_id":2,"manifest":"{t2_snap_key}"}}"#),
            ))
            .status,
        200
    );

    // Tenant 1 only sees tenant 1's blobs; tenant 2 only sees tenant 2's blobs; tenant 3 sees none.
    let t1_get = handler.handle(&http_req(
        "GET",
        "/v1/images/ubuntu-latest",
        Some("tenant_id=1"),
        "",
    ));
    assert_eq!(t1_get.status, 200);
    let t1_get_body = String::from_utf8(t1_get.body).unwrap();
    assert!(t1_get_body.contains(&t1_img_key));
    assert!(!t1_get_body.contains(&t2_img_key));

    let t3_get = handler.handle(&http_req(
        "GET",
        "/v1/images/ubuntu-latest",
        Some("tenant_id=3"),
        "",
    ));
    assert_eq!(t3_get.status, 404);

    let t1_list = handler.handle(&http_req("GET", "/v1/images", Some("tenant_id=1"), ""));
    assert_eq!(t1_list.status, 200);
    let t1_list_body = String::from_utf8(t1_list.body).unwrap();
    assert!(t1_list_body.contains(&t1_img_key));
    assert!(!t1_list_body.contains(&t2_img_key));

    let t2_snap_list = handler.handle(&http_req("GET", "/v1/snapshots", Some("tenant_id=2"), ""));
    assert_eq!(t2_snap_list.status, 200);
    let t2_snap_list_body = String::from_utf8(t2_snap_list.body).unwrap();
    assert!(t2_snap_list_body.contains(&t2_snap_key));
    assert!(!t2_snap_list_body.contains(&t1_snap_key));

    // Tenant 1 deleting its entries must NOT affect tenant 2's entries.
    assert_eq!(
        handler
            .handle(&http_req(
                "DELETE",
                "/v1/images/ubuntu-latest",
                Some("tenant_id=1"),
                "",
            ))
            .status,
        200
    );
    assert_eq!(
        handler
            .handle(&http_req(
                "DELETE",
                "/v1/snapshots/test-foo",
                Some("tenant_id=1"),
                "",
            ))
            .status,
        200
    );

    assert_eq!(
        handler
            .handle(&http_req(
                "GET",
                "/v1/images/ubuntu-latest",
                Some("tenant_id=2"),
                "",
            ))
            .status,
        200
    );
    assert_eq!(
        handler
            .handle(&http_req(
                "GET",
                "/v1/snapshots/test-foo",
                Some("tenant_id=2"),
                "",
            ))
            .status,
        200
    );
}

#[test]
fn durable_v3_persistence_across_restart_standalone_and_unified() {
    let dir = tempdir("persist");
    let state_dir = dir.path().join("state");
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));

    let img_blob = index_blob(0x51);
    let snap_blob = index_blob(0x52);
    let fam_base = index_blob(0x53);

    let mut img_labels = BTreeMap::new();
    img_labels.insert("team".into(), "storage".into());
    let mut snap_labels = BTreeMap::new();
    snap_labels.insert("checkpoint".into(), "warm".into());

    let fam_id = {
        let (manifests, families) =
            open_unified_registries(&state_dir, clock.clone()).expect("open unified v3");
        manifests
            .put_named_image(NamedImageEntry {
                tenant_id: 10,
                name: "py312-ml".into(),
                image_blob: img_blob,
                created_unix_ms: 0,
                updated_unix_ms: 0,
                description: Some("Python 3.12 ML image".into()),
                labels: img_labels.clone(),
            })
            .expect("put named image");
        manifests
            .put_named_snapshot(NamedSnapshotEntry {
                tenant_id: 10,
                name: "warm-ckpt".into(),
                manifest: snap_blob,
                snapshot_id: Some("snap-abc".into()),
                created_unix_ms: 0,
                updated_unix_ms: 0,
                expires_unix_ms: Some(1_700_000_999_000),
                labels: snap_labels.clone(),
            })
            .expect("put named snapshot");
        families
            .try_create_family(Some(fam_base))
            .expect("create family")
    };

    // Verify on-disk header carries STATE_VERSION = 3.
    let raw = std::fs::read(state_dir.join(STATE_FILE_NAME)).expect("read registry.state");
    assert_eq!(u16::from_le_bytes([raw[4], raw[5]]), STATE_VERSION);
    assert_eq!(STATE_VERSION, 3);

    // Reload via unified opener and verify both named objects and family survived atomically.
    let (reloaded_m, reloaded_f) =
        open_unified_registries(&state_dir, clock.clone()).expect("reopen unified v3");
    let got_img = reloaded_m
        .get_named_image(10, "py312-ml")
        .expect("reloaded named image");
    assert_eq!(got_img.image_blob, img_blob);
    assert_eq!(got_img.description.as_deref(), Some("Python 3.12 ML image"));
    assert_eq!(got_img.labels, img_labels);

    let got_snap = reloaded_m
        .get_named_snapshot(10, "warm-ckpt")
        .expect("reloaded named snapshot");
    assert_eq!(got_snap.manifest, snap_blob);
    assert_eq!(got_snap.snapshot_id.as_deref(), Some("snap-abc"));
    assert_eq!(got_snap.expires_unix_ms, Some(1_700_000_999_000));
    assert_eq!(got_snap.labels, snap_labels);

    let got_fam = reloaded_f.get_family(fam_id).expect("reloaded family");
    assert_eq!(got_fam.base_image, Some(fam_base));

    // Also verify standalone ManifestRegistry::open_with_clock reloads v3 cleanly.
    let standalone =
        ManifestRegistry::open_with_clock(&state_dir, clock).expect("open standalone v3");
    assert_eq!(
        standalone
            .get_named_image(10, "py312-ml")
            .unwrap()
            .image_blob,
        img_blob
    );
    assert_eq!(
        standalone
            .get_named_snapshot(10, "warm-ckpt")
            .unwrap()
            .manifest,
        snap_blob
    );
}

#[test]
fn gc_roots_named_images_and_non_expired_named_snapshots() {
    let dir = tempdir("gc-roots");
    let base_now = now_unix_ms() + 10_000;
    let clock = Arc::new(ManualClock::new(base_now));
    let (store, registry, gc, _handler) = make_handler(&dir, clock.clone());

    let (img_idx, img_data) = put_index_with_data(&store, b"named-image-data", b"img");
    let (snap_idx, snap_data) = put_index_with_data(&store, b"named-snap-data", b"snap");
    let (orphan_idx, orphan_data) = put_index_with_data(&store, b"orphan-data", b"orphan");

    registry
        .put_named_image(NamedImageEntry {
            tenant_id: 1,
            name: "base-img".into(),
            image_blob: img_idx,
            created_unix_ms: 0,
            updated_unix_ms: 0,
            description: None,
            labels: BTreeMap::new(),
        })
        .expect("put named image");

    let snap_expiry = base_now + 60_000;
    registry
        .put_named_snapshot(NamedSnapshotEntry {
            tenant_id: 1,
            name: "expiring-snap".into(),
            manifest: snap_idx,
            snapshot_id: None,
            created_unix_ms: 0,
            updated_unix_ms: 0,
            expires_unix_ms: Some(snap_expiry),
            labels: BTreeMap::new(),
        })
        .expect("put named snapshot");

    // Cycle 1: past grace period (5s), before snap_expiry (60s).
    // Orphan blobs are deleted; named image & named snapshot blobs survive!
    clock.advance(20_000);
    let r1 = gc.collect().expect("gc cycle 1");
    assert!(r1.dangling_refs.is_empty());
    assert_eq!(r1.deleted_count, 2);
    assert!(store.head(&orphan_idx).unwrap().is_none());
    assert!(store.head(&orphan_data).unwrap().is_none());
    assert!(store.head(&img_idx).unwrap().is_some());
    assert!(store.head(&img_data).unwrap().is_some());
    assert!(store.head(&snap_idx).unwrap().is_some());
    assert!(store.head(&snap_data).unwrap().is_some());

    // Cycle 2: advance past snap_expiry -> named snapshot blobs are swept, named image survives!
    clock.advance(50_000);
    let r2 = gc.collect().expect("gc cycle 2");
    assert!(r2.dangling_refs.is_empty());
    assert_eq!(r2.deleted_count, 2);
    assert!(store.head(&snap_idx).unwrap().is_none());
    assert!(store.head(&snap_data).unwrap().is_none());
    assert!(store.head(&img_idx).unwrap().is_some());
    assert!(store.head(&img_data).unwrap().is_some());

    // prune_expired_snapshots removes the expired named snapshot entry.
    let pruned = registry.prune_expired_snapshots().expect("prune expired");
    assert_eq!(pruned, 1);
    assert!(registry.get_named_snapshot(1, "expiring-snap").is_none());

    // Cycle 3: delete named image -> image blobs are swept!
    assert!(registry.delete_named_image(1, "base-img").unwrap());
    let r3 = gc.collect().expect("gc cycle 3");
    assert!(r3.dangling_refs.is_empty());
    assert_eq!(r3.deleted_count, 2);
    assert!(store.head(&img_idx).unwrap().is_none());
    assert!(store.head(&img_data).unwrap().is_none());
}

#[test]
fn mtls_svid_rbac_enforced_for_named_images_and_snapshots() {
    let dir = tempdir("mtls-rbac");
    let now = now_unix_secs();
    let authority = TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("create authority");
    let trust_bundle: TrustBundleStore = authority.trust_bundle_store();

    let server_svid_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::api("us-west", "registry-named"))
            .expect("server svid");
    let server_leaf = authority
        .issue_leaf(&server_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue server leaf");
    let server_store = Arc::new(RotatingSvidStore::new(&server_leaf).expect("server store"));
    let server_policy: PeerPolicy = AllowedPeers::roles_in_trust_domain(
        TRUST_DOMAIN,
        [SvidRoleKind::Worker, SvidRoleKind::Api],
    );
    let server_tls = build_mtls_server_config(server_store, trust_bundle.clone(), server_policy)
        .expect("server tls");

    let clock = Arc::new(ManualClock::new(now_unix_ms()));
    let store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open store"));
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(dir.path().join("state"), clock.clone())
            .expect("open registry"),
    );
    let gc = Arc::new(
        GarbageCollector::new(
            GcConfig::default(),
            Arc::clone(&registry),
            store as Arc<dyn BlobStore>,
            Arc::new(InMemoryLiveRootSource::default()),
            Arc::new(InMemoryVolumeRootSource::default()),
            clock,
        )
        .expect("gc"),
    );
    let server = RegistryHttpServer::bind("127.0.0.1:0", registry, gc)
        .expect("bind")
        .with_tls_config(server_tls)
        .spawn_until_stopped()
        .expect("spawn");

    let make_client = |role: SvidRole| {
        let svid = SvidId::from_role(TRUST_DOMAIN, &role).expect("client svid");
        let leaf = authority
            .issue_leaf(&svid, now, DEFAULT_LEAF_TTL_SECS)
            .expect("client leaf");
        let store = Arc::new(RotatingSvidStore::new(&leaf).expect("client store"));
        let policy = PeerPolicy::exact(server_svid_id.clone());
        let tls =
            build_mtls_client_config(store, trust_bundle.clone(), policy).expect("client tls");
        RegistryMtlsClient::new(
            server.local_addr(),
            ServerName::try_from("registry.internal").expect("server name"),
            tls,
            CLIENT_TIMEOUT,
        )
        .expect("client")
    };

    let api_client = make_client(SvidRole::api("us-west", "api-1"));
    let worker_client = make_client(SvidRole::worker("us-west", "worker-1"));

    let img_key = format_key(&index_blob(0x61)).unwrap();
    let snap_key = format_key(&index_blob(0x62)).unwrap();
    let img_body = format!(r#"{{"tenant_id":5,"image_blob":"{img_key}"}}"#);
    let snap_body = format!(r#"{{"tenant_id":5,"manifest":"{snap_key}"}}"#);

    // Worker MUST get 403 Forbidden on PUT and DELETE for named images and named snapshots.
    assert_eq!(
        worker_client
            .request("PUT", "/v1/images/rbac-img", img_body.as_bytes())
            .unwrap()
            .status,
        403
    );
    assert_eq!(
        worker_client
            .request("PUT", "/v1/snapshots/rbac-snap", snap_body.as_bytes())
            .unwrap()
            .status,
        403
    );

    // Api succeeds on PUT.
    assert_eq!(
        api_client
            .request("PUT", "/v1/images/rbac-img", img_body.as_bytes())
            .unwrap()
            .status,
        200
    );
    assert_eq!(
        api_client
            .request("PUT", "/v1/snapshots/rbac-snap", snap_body.as_bytes())
            .unwrap()
            .status,
        200
    );

    // Worker CAN read via GET (list and single get).
    assert_eq!(
        worker_client
            .request("GET", "/v1/images/rbac-img?tenant_id=5", &[])
            .unwrap()
            .status,
        200
    );
    assert_eq!(
        worker_client
            .request("GET", "/v1/images?tenant_id=5", &[])
            .unwrap()
            .status,
        200
    );
    assert_eq!(
        worker_client
            .request("GET", "/v1/snapshots/rbac-snap?tenant_id=5", &[])
            .unwrap()
            .status,
        200
    );
    assert_eq!(
        worker_client
            .request("GET", "/v1/snapshots?tenant_id=5", &[])
            .unwrap()
            .status,
        200
    );

    // Worker gets 403 Forbidden on DELETE; Api succeeds.
    assert_eq!(
        worker_client
            .request("DELETE", "/v1/images/rbac-img?tenant_id=5", &[])
            .unwrap()
            .status,
        403
    );
    assert_eq!(
        worker_client
            .request("DELETE", "/v1/snapshots/rbac-snap?tenant_id=5", &[])
            .unwrap()
            .status,
        403
    );
    assert_eq!(
        api_client
            .request("DELETE", "/v1/images/rbac-img?tenant_id=5", &[])
            .unwrap()
            .status,
        200
    );
    assert_eq!(
        api_client
            .request("DELETE", "/v1/snapshots/rbac-snap?tenant_id=5", &[])
            .unwrap()
            .status,
        200
    );
}

#[test]
fn named_routes_input_validation() {
    let dir = tempdir("validation");
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let (_store, _registry, _gc, handler) = make_handler(&dir, clock);

    let valid_idx = format_key(&index_blob(0x71)).unwrap();
    let data_blob = format_key(&hash_data(b"not-an-index")).unwrap();
    let data_hex = format_blob_id_hex(&hash_data(b"not-an-index-hex"));
    let valid_img_body = format!(r#"{{"tenant_id":1,"image_blob":"{valid_idx}"}}"#);
    let valid_snap_body = format!(r#"{{"tenant_id":1,"manifest":"{valid_idx}"}}"#);

    // 1. Invalid object names (empty, .., /, leading '-', contains '..', >128 bytes).
    let long_name = "a".repeat(129);
    for bad_name in ["", "..", "a/b", "-leading", "foo..bar", long_name.as_str()] {
        assert_eq!(
            handler
                .handle(&http_req(
                    "PUT",
                    &format!("/v1/images/{bad_name}"),
                    None,
                    &valid_img_body,
                ))
                .status,
            400,
            "expected 400 for bad image name {bad_name:?}"
        );
        assert_eq!(
            handler
                .handle(&http_req(
                    "PUT",
                    &format!("/v1/snapshots/{bad_name}"),
                    None,
                    &valid_snap_body,
                ))
                .status,
            400,
            "expected 400 for bad snapshot name {bad_name:?}"
        );
    }

    // 2. Non-index BlobClass::Data rejected with 400.
    for bad_blob in [data_blob.as_str(), data_hex.as_str()] {
        assert_eq!(
            handler
                .handle(&http_req(
                    "PUT",
                    "/v1/images/bad-class",
                    None,
                    &format!(r#"{{"tenant_id":1,"image_blob":"{bad_blob}"}}"#),
                ))
                .status,
            400
        );
        assert_eq!(
            handler
                .handle(&http_req(
                    "PUT",
                    "/v1/snapshots/bad-class",
                    None,
                    &format!(r#"{{"tenant_id":1,"manifest":"{bad_blob}"}}"#),
                ))
                .status,
            400
        );
    }

    // 3. Missing tenant_id query parameter rejected with 400.
    assert_eq!(
        handler
            .handle(&http_req("GET", "/v1/images", None, ""))
            .status,
        400
    );
    assert_eq!(
        handler
            .handle(&http_req("GET", "/v1/images/some-img", None, ""))
            .status,
        400
    );
    assert_eq!(
        handler
            .handle(&http_req("DELETE", "/v1/images/some-img", None, ""))
            .status,
        400
    );
    assert_eq!(
        handler
            .handle(&http_req("GET", "/v1/snapshots", None, ""))
            .status,
        400
    );

    // 4. Unknown JSON keys and duplicate JSON keys rejected with 400.
    assert_eq!(
        handler
            .handle(&http_req(
                "PUT",
                "/v1/images/extra-key",
                None,
                &format!(r#"{{"tenant_id":1,"image_blob":"{valid_idx}","bogus":123}}"#),
            ))
            .status,
        400
    );
    assert_eq!(
        handler
            .handle(&http_req(
                "PUT",
                "/v1/images/dup-key",
                None,
                &format!(r#"{{"tenant_id":1,"tenant_id":2,"image_blob":"{valid_idx}"}}"#),
            ))
            .status,
        400
    );
    assert_eq!(
        handler
            .handle(&http_req(
                "PUT",
                "/v1/snapshots/extra-key",
                None,
                &format!(r#"{{"tenant_id":1,"manifest":"{valid_idx}","bogus":true}}"#),
            ))
            .status,
        400
    );
    assert_eq!(
        handler
            .handle(&http_req(
                "PUT",
                "/v1/snapshots/dup-key",
                None,
                &format!(r#"{{"tenant_id":1,"manifest":"{valid_idx}","manifest":"{valid_idx}"}}"#),
            ))
            .status,
        400
    );

    // 5. Over-limit description (>1024) and labels (>64) rejected with 400.
    let long_desc = "x".repeat(1025);
    assert_eq!(
        handler
            .handle(&http_req(
                "PUT",
                "/v1/images/long-desc",
                None,
                &format!(
                    r#"{{"tenant_id":1,"image_blob":"{valid_idx}","description":"{long_desc}"}}"#
                ),
            ))
            .status,
        400
    );
    let mut labels_json = String::from("{");
    for i in 0..65 {
        if i > 0 {
            labels_json.push(',');
        }
        labels_json.push_str(&format!(r#""k{i}":"v{i}""#));
    }
    labels_json.push('}');
    assert_eq!(
        handler
            .handle(&http_req(
                "PUT",
                "/v1/snapshots/too-many-labels",
                None,
                &format!(r#"{{"tenant_id":1,"manifest":"{valid_idx}","labels":{labels_json}}}"#),
            ))
            .status,
        400
    );
}
