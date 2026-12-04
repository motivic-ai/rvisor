#![forbid(unsafe_code)]

//! Integration tests for signed `vN` warden build delivery in `rvisor-infra-registry`.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_blob::split::{
    WardenBuildManifest, WardenBuildMetadata, WardenBuildSigner, WardenBuildTrustStore,
    package_signed_warden_build,
};
use rvisor_blob::{BlobStore, IndexEnvelope, IndexKind, LocalDirStore, format_key, hash_index};
use rvisor_infra_registry::{
    GarbageCollector, GcConfig, HttpRequest, InMemoryLiveRootSource, InMemoryVolumeRootSource,
    ManifestRegistry, ManualClock, RegistryError, RegistryHttpHandler,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rvisor-reg-m8-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn req(method: &str, path: &str, query: Option<&str>, body: &str) -> HttpRequest {
    HttpRequest {
        method: method.to_owned(),
        path: path.to_owned(),
        query: query.map(str::to_owned),
        body: body.as_bytes().to_vec(),
        peer_role: None,
    }
}

fn make_test_handler(
    tmp: &TempDir,
    trust_store: Option<Arc<WardenBuildTrustStore>>,
) -> (
    Arc<ManifestRegistry>,
    Arc<LocalDirStore>,
    RegistryHttpHandler,
) {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let blob_store = Arc::new(LocalDirStore::open(tmp.0.join("blobs")).expect("open blob store"));
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(tmp.0.join("reg"), clock.clone()).expect("open registry"),
    );
    let gc = Arc::new(
        GarbageCollector::new(
            GcConfig::default(),
            Arc::clone(&registry),
            Arc::clone(&blob_store) as Arc<dyn BlobStore>,
            Arc::new(InMemoryLiveRootSource::default()),
            Arc::new(InMemoryVolumeRootSource::default()),
            clock,
        )
        .expect("new gc"),
    );
    let mut handler = RegistryHttpHandler::new(Arc::clone(&registry), gc);
    if let Some(ts) = trust_store {
        handler = handler.with_build_trust_store(ts, Arc::clone(&blob_store) as Arc<dyn BlobStore>);
    }
    (registry, blob_store, handler)
}

#[test]
fn signed_v1_v2_builds_template_upgrade_and_pin_end_to_end() {
    let tmp = TempDir::new("signed-e2e");
    let signer_v1 = WardenBuildSigner::generate("key-v1").expect("gen signer v1");
    let mut trust = WardenBuildTrustStore::new();
    trust
        .add_key(signer_v1.key_id(), signer_v1.public_key())
        .expect("add key-v1");

    let (registry, blob_store, handler) = make_test_handler(&tmp, Some(Arc::new(trust)));

    // Package signed v1 warden build (schema epochs [1..=1]).
    let bin_v1 = vec![0x7f, b'E', b'L', b'F', 1, 2, 3, 4, 5, 6, 7, 8];
    let (v1_index_id, _v1_manifest) = package_signed_warden_build(
        blob_store.as_ref(),
        &bin_v1,
        WardenBuildMetadata {
            build_version: "v1".into(),
            target_arch: "x86_64".into(),
            min_schema_epoch: 1,
            max_schema_epoch: 1,
        },
        4096,
        &signer_v1,
    )
    .expect("package v1");
    let v1_key = format_key(&v1_index_id).expect("format v1 key");

    // Register v1 via POST /v1/builds/v1.
    let resp = handler.handle(&req(
        "POST",
        "/v1/builds/v1",
        None,
        &format!(
            "{{\"build_index\":\"{v1_key}\",\"min_schema_epoch\":1,\"max_schema_epoch\":1,\"active\":true}}"
        ),
    ));
    assert_eq!(
        resp.status,
        200,
        "v1 register failed: {}",
        String::from_utf8_lossy(&resp.body)
    );

    // Package signed v2 warden build (schema epochs [1..=2]).
    let bin_v2 = vec![0x7f, b'E', b'L', b'F', 2, 2, 3, 4, 5, 6, 7, 8, 9, 10];
    let (v2_index_id, _v2_manifest) = package_signed_warden_build(
        blob_store.as_ref(),
        &bin_v2,
        WardenBuildMetadata {
            build_version: "v2".into(),
            target_arch: "x86_64".into(),
            min_schema_epoch: 1,
            max_schema_epoch: 2,
        },
        4096,
        &signer_v1,
    )
    .expect("package v2");
    let v2_key = format_key(&v2_index_id).expect("format v2 key");

    let resp = handler.handle(&req(
        "POST",
        "/v1/builds/v2",
        None,
        &format!(
            "{{\"build_index\":\"{v2_key}\",\"min_schema_epoch\":1,\"max_schema_epoch\":2,\"active\":true}}"
        ),
    ));
    assert_eq!(
        resp.status,
        200,
        "v2 register failed: {}",
        String::from_utf8_lossy(&resp.body)
    );

    // GET /v1/builds lists both v1 and v2.
    let list_resp = handler.handle(&req("GET", "/v1/builds", None, ""));
    assert_eq!(list_resp.status, 200);
    let list_body = String::from_utf8_lossy(&list_resp.body);
    assert!(list_body.contains("\"build_version\":\"v1\""));
    assert!(list_body.contains("\"build_version\":\"v2\""));
    assert!(list_body.contains(&v1_key));
    assert!(list_body.contains(&v2_key));

    // Register template at schema_epoch 1, upgrade to schema_epoch 2, and pin an epoch 0 fallback.
    let (m_ep0, _) = blob_store
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![],
            b"ep0".to_vec(),
        ))
        .expect("put ep0");
    let (m_ep1, _) = blob_store
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![],
            b"ep1".to_vec(),
        ))
        .expect("put ep1");
    let (m_ep2, _) = blob_store
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![],
            b"ep2".to_vec(),
        ))
        .expect("put ep2");

    let k_ep0 = format_key(&m_ep0).unwrap();
    let k_ep1 = format_key(&m_ep1).unwrap();
    let k_ep2 = format_key(&m_ep2).unwrap();

    let r = handler.handle(&req(
        "POST",
        "/v1/templates/python-base",
        None,
        &format!("{{\"manifest\":\"{k_ep1}\",\"schema_epoch\":1}}"),
    ));
    assert_eq!(r.status, 200);

    let r = handler.handle(&req(
        "POST",
        "/v1/templates/python-base/upgrade",
        None,
        &format!("{{\"manifest\":\"{k_ep2}\",\"schema_epoch\":2}}"),
    ));
    assert_eq!(r.status, 200);

    let r = handler.handle(&req(
        "POST",
        "/v1/templates/python-base/pin",
        None,
        &format!("{{\"manifest\":\"{k_ep0}\",\"schema_epoch\":0}}"),
    ));
    assert_eq!(r.status, 200);

    // Build v1 ([1..=1]) resolves epoch 1; build v2 ([1..=2]) resolves epoch 2.
    assert_eq!(
        registry.resolve_template_for_build("python-base", "v1"),
        Some((1, m_ep1))
    );
    assert_eq!(
        registry.resolve_template_for_build("python-base", "v2"),
        Some((2, m_ep2))
    );

    // HTTP epoch-range query matches v1 and v2 windows.
    let r_v1 = handler.handle(&req(
        "GET",
        "/v1/templates/python-base",
        Some("min_epoch=1&max_epoch=1"),
        "",
    ));
    assert_eq!(r_v1.status, 200);
    assert!(String::from_utf8_lossy(&r_v1.body).contains(&k_ep1));

    let r_v2 = handler.handle(&req(
        "GET",
        "/v1/templates/python-base",
        Some("min_epoch=1&max_epoch=2"),
        "",
    ));
    assert_eq!(r_v2.status, 200);
    assert!(String::from_utf8_lossy(&r_v2.body).contains(&k_ep2));
}

#[test]
fn key_rotation_overlap_and_revocation() {
    let tmp = TempDir::new("key-rotation");
    let signer_v1 = WardenBuildSigner::generate("key-v1").expect("gen key-v1");
    let signer_v2 = WardenBuildSigner::generate("key-v2").expect("gen key-v2");

    // Phase 1: overlap trust store contains both key-v1 and key-v2.
    let mut trust = WardenBuildTrustStore::new();
    trust
        .add_key(signer_v1.key_id(), signer_v1.public_key())
        .unwrap();
    trust
        .add_key(signer_v2.key_id(), signer_v2.public_key())
        .unwrap();

    let (registry, blob_store, handler) = make_test_handler(&tmp, Some(Arc::new(trust.clone())));

    // v1 signed by key-v1 -> accepted.
    let (v1_id, _) = package_signed_warden_build(
        blob_store.as_ref(),
        b"warden-binary-v1",
        WardenBuildMetadata {
            build_version: "v1".into(),
            target_arch: "x86_64".into(),
            min_schema_epoch: 1,
            max_schema_epoch: 1,
        },
        4096,
        &signer_v1,
    )
    .unwrap();
    let r1 = handler.handle(&req(
        "POST",
        "/v1/builds/v1",
        None,
        &format!(
            "{{\"build_index\":\"{}\",\"min_schema_epoch\":1,\"max_schema_epoch\":1}}",
            format_key(&v1_id).unwrap()
        ),
    ));
    assert_eq!(r1.status, 200);

    // v2 signed by key-v2 during overlap -> accepted.
    let (v2_id, _) = package_signed_warden_build(
        blob_store.as_ref(),
        b"warden-binary-v2",
        WardenBuildMetadata {
            build_version: "v2".into(),
            target_arch: "x86_64".into(),
            min_schema_epoch: 1,
            max_schema_epoch: 2,
        },
        4096,
        &signer_v2,
    )
    .unwrap();
    let r2 = handler.handle(&req(
        "POST",
        "/v1/builds/v2",
        None,
        &format!(
            "{{\"build_index\":\"{}\",\"min_schema_epoch\":1,\"max_schema_epoch\":2}}",
            format_key(&v2_id).unwrap()
        ),
    ));
    assert_eq!(r2.status, 200);

    // Phase 2: revoke key-v1 and hot-swap trust store on the live registry.
    assert!(trust.revoke_key("key-v1"));
    registry.set_build_trust_store(
        Arc::new(trust),
        Arc::clone(&blob_store) as Arc<dyn BlobStore>,
    );

    // v3 signed by key-v2 -> accepted.
    let (v3_id, _) = package_signed_warden_build(
        blob_store.as_ref(),
        b"warden-binary-v3",
        WardenBuildMetadata {
            build_version: "v3".into(),
            target_arch: "x86_64".into(),
            min_schema_epoch: 2,
            max_schema_epoch: 3,
        },
        4096,
        &signer_v2,
    )
    .unwrap();
    let r3 = handler.handle(&req(
        "POST",
        "/v1/builds/v3",
        None,
        &format!(
            "{{\"build_index\":\"{}\",\"min_schema_epoch\":2,\"max_schema_epoch\":3}}",
            format_key(&v3_id).unwrap()
        ),
    ));
    assert_eq!(r3.status, 200);

    // v4 signed by revoked key-v1 -> rejected with 403 Forbidden and zero state mutation!
    let (v4_revoked_id, _) = package_signed_warden_build(
        blob_store.as_ref(),
        b"warden-binary-v4-revoked",
        WardenBuildMetadata {
            build_version: "v4".into(),
            target_arch: "x86_64".into(),
            min_schema_epoch: 2,
            max_schema_epoch: 4,
        },
        4096,
        &signer_v1,
    )
    .unwrap();
    let r4 = handler.handle(&req(
        "POST",
        "/v1/builds/v4",
        None,
        &format!(
            "{{\"build_index\":\"{}\",\"min_schema_epoch\":2,\"max_schema_epoch\":4}}",
            format_key(&v4_revoked_id).unwrap()
        ),
    ));
    assert_eq!(
        r4.status,
        403,
        "revoked key must return 403: {}",
        String::from_utf8_lossy(&r4.body)
    );
    assert!(registry.get_build("v4").is_none());
    assert_eq!(registry.list_builds().len(), 3);
}

#[test]
fn tampered_wrong_key_missing_blob_and_regression_rejected_without_mutation() {
    let tmp = TempDir::new("reject-invalid");
    let trusted_signer = WardenBuildSigner::generate("trusted-key").unwrap();
    let rogue_signer = WardenBuildSigner::generate("rogue-key").unwrap();

    let mut trust = WardenBuildTrustStore::new();
    trust
        .add_key(trusted_signer.key_id(), trusted_signer.public_key())
        .unwrap();

    let (registry, blob_store, handler) = make_test_handler(&tmp, Some(Arc::new(trust)));

    // 1. Missing manifest blob -> 400 Bad Request, zero state mutation.
    let missing_id = hash_index(b"nonexistent-manifest-blob");
    let r_missing = handler.handle(&req(
        "POST",
        "/v1/builds/v2",
        None,
        &format!(
            "{{\"build_index\":\"{}\",\"min_schema_epoch\":1,\"max_schema_epoch\":2}}",
            format_key(&missing_id).unwrap()
        ),
    ));
    assert_eq!(r_missing.status, 400);
    assert!(registry.list_builds().is_empty());

    // 2. Wrong / untrusted signing key -> 403 Forbidden, zero state mutation.
    let (rogue_id, _) = package_signed_warden_build(
        blob_store.as_ref(),
        b"rogue-warden-bin",
        WardenBuildMetadata {
            build_version: "v2".into(),
            target_arch: "x86_64".into(),
            min_schema_epoch: 1,
            max_schema_epoch: 2,
        },
        4096,
        &rogue_signer,
    )
    .unwrap();
    let r_rogue = handler.handle(&req(
        "POST",
        "/v1/builds/v2",
        None,
        &format!(
            "{{\"build_index\":\"{}\",\"min_schema_epoch\":1,\"max_schema_epoch\":2}}",
            format_key(&rogue_id).unwrap()
        ),
    ));
    assert_eq!(r_rogue.status, 403);
    assert!(registry.list_builds().is_empty());

    // 3. Tampered manifest payload (bit flipped in signature/payload) -> 403 Forbidden.
    let (valid_v2_id, mut tampered_manifest) = package_signed_warden_build(
        blob_store.as_ref(),
        b"legit-warden-bin-v2",
        WardenBuildMetadata {
            build_version: "v2".into(),
            target_arch: "x86_64".into(),
            min_schema_epoch: 1,
            max_schema_epoch: 2,
        },
        4096,
        &trusted_signer,
    )
    .unwrap();
    tampered_manifest.binary_sha256[0] ^= 0xff;
    let tampered_payload = tampered_manifest.encode().unwrap();
    let tampered_refs: Vec<_> = tampered_manifest.chunks.iter().map(|s| s.blob_id).collect();
    let (tampered_id, _) = blob_store
        .put_index(&IndexEnvelope::new(
            IndexKind::BuildIndex,
            tampered_refs,
            tampered_payload,
        ))
        .unwrap();
    let r_tampered = handler.handle(&req(
        "POST",
        "/v1/builds/v2",
        None,
        &format!(
            "{{\"build_index\":\"{}\",\"min_schema_epoch\":1,\"max_schema_epoch\":2}}",
            format_key(&tampered_id).unwrap()
        ),
    ));
    assert_eq!(r_tampered.status, 403);
    assert!(registry.list_builds().is_empty());

    // 4. Version mismatch in request path vs signed manifest -> 400 Bad Request.
    let r_ver_mismatch = handler.handle(&req(
        "POST",
        "/v1/builds/v99",
        None,
        &format!(
            "{{\"build_index\":\"{}\",\"min_schema_epoch\":1,\"max_schema_epoch\":2}}",
            format_key(&valid_v2_id).unwrap()
        ),
    ));
    assert_eq!(r_ver_mismatch.status, 400);
    assert!(registry.list_builds().is_empty());

    // 5. Schema epoch mismatch vs signed manifest -> 400 Bad Request.
    let r_epoch_mismatch = handler.handle(&req(
        "POST",
        "/v1/builds/v2",
        None,
        &format!(
            "{{\"build_index\":\"{}\",\"min_schema_epoch\":1,\"max_schema_epoch\":9}}",
            format_key(&valid_v2_id).unwrap()
        ),
    ));
    assert_eq!(r_epoch_mismatch.status, 400);
    assert!(registry.list_builds().is_empty());

    // Register legitimate v2 cleanly.
    let r_ok = handler.handle(&req(
        "POST",
        "/v1/builds/v2",
        None,
        &format!(
            "{{\"build_index\":\"{}\",\"min_schema_epoch\":1,\"max_schema_epoch\":2}}",
            format_key(&valid_v2_id).unwrap()
        ),
    ));
    assert_eq!(r_ok.status, 200);
    assert_eq!(registry.list_builds().len(), 1);

    // 6. Monotonic regression: registering active v1 after active v2 -> 400 Bad Request.
    let (valid_v1_id, _) = package_signed_warden_build(
        blob_store.as_ref(),
        b"legit-warden-bin-v1",
        WardenBuildMetadata {
            build_version: "v1".into(),
            target_arch: "x86_64".into(),
            min_schema_epoch: 1,
            max_schema_epoch: 1,
        },
        4096,
        &trusted_signer,
    )
    .unwrap();
    let r_downgrade = handler.handle(&req(
        "POST",
        "/v1/builds/v1",
        None,
        &format!(
            "{{\"build_index\":\"{}\",\"min_schema_epoch\":1,\"max_schema_epoch\":1,\"active\":true}}",
            format_key(&valid_v1_id).unwrap()
        ),
    ));
    assert_eq!(r_downgrade.status, 400);
    assert!(registry.get_build("v1").is_none());

    // 7. Mutating already-registered v2 to a different build_index -> 400 Bad Request.
    let (alt_v2_id, _) = package_signed_warden_build(
        blob_store.as_ref(),
        b"different-warden-bin-v2",
        WardenBuildMetadata {
            build_version: "v2".into(),
            target_arch: "x86_64".into(),
            min_schema_epoch: 1,
            max_schema_epoch: 2,
        },
        4096,
        &trusted_signer,
    )
    .unwrap();
    let r_overwrite = handler.handle(&req(
        "POST",
        "/v1/builds/v2",
        None,
        &format!(
            "{{\"build_index\":\"{}\",\"min_schema_epoch\":1,\"max_schema_epoch\":2}}",
            format_key(&alt_v2_id).unwrap()
        ),
    ));
    assert_eq!(r_overwrite.status, 400);
    assert_eq!(registry.get_build("v2").unwrap().build_index, valid_v2_id);

    // Verify canonical manifest decode still works on valid_v2_id.
    let raw = blob_store.get(&valid_v2_id).unwrap();
    let env = IndexEnvelope::decode(&raw).unwrap();
    let decoded = WardenBuildManifest::decode(&env.payload).unwrap();
    assert_eq!(decoded.build_version, "v2");
}

#[test]
fn without_trust_store_preserves_backward_compatibility() {
    let tmp = TempDir::new("no-trust-store");
    let (registry, _blob_store, handler) = make_test_handler(&tmp, None);

    let unuploaded_id = hash_index(b"unverified-legacy-build");
    let r = handler.handle(&req(
        "POST",
        "/v1/builds/v1",
        None,
        &format!(
            "{{\"build_index\":\"{}\",\"min_schema_epoch\":1,\"max_schema_epoch\":2}}",
            format_key(&unuploaded_id).unwrap()
        ),
    ));
    assert_eq!(r.status, 200);
    assert_eq!(registry.get_build("v1").unwrap().build_index, unuploaded_id);
}

#[test]
fn anti_downgrade_enforced_across_inactive_staging_and_activation_paths() {
    let tmp = TempDir::new("anti-downgrade-bypass");
    let signer = WardenBuildSigner::generate("trusted-key").unwrap();
    let mut trust = WardenBuildTrustStore::new();
    trust.add_key(signer.key_id(), signer.public_key()).unwrap();

    let (registry, blob_store, handler) = make_test_handler(&tmp, Some(Arc::new(trust)));

    let (v2_id, _) = package_signed_warden_build(
        blob_store.as_ref(),
        b"warden-bin-v2",
        WardenBuildMetadata {
            build_version: "v2".into(),
            target_arch: "x86_64".into(),
            min_schema_epoch: 1,
            max_schema_epoch: 2,
        },
        4096,
        &signer,
    )
    .unwrap();
    let r_v2 = handler.handle(&req(
        "POST",
        "/v1/builds/v2",
        None,
        &format!(
            "{{\"build_index\":\"{}\",\"min_schema_epoch\":1,\"max_schema_epoch\":2,\"active\":true}}",
            format_key(&v2_id).unwrap()
        ),
    ));
    assert_eq!(r_v2.status, 200);

    // Stage signed v1 with active: false while v2 is active.
    let (v1_id, _) = package_signed_warden_build(
        blob_store.as_ref(),
        b"warden-bin-v1",
        WardenBuildMetadata {
            build_version: "v1".into(),
            target_arch: "x86_64".into(),
            min_schema_epoch: 1,
            max_schema_epoch: 1,
        },
        4096,
        &signer,
    )
    .unwrap();
    let v1_key = format_key(&v1_id).unwrap();
    let r_v1_inactive = handler.handle(&req(
        "POST",
        "/v1/builds/v1",
        None,
        &format!(
            "{{\"build_index\":\"{v1_key}\",\"min_schema_epoch\":1,\"max_schema_epoch\":1,\"active\":false}}"
        ),
    ));
    assert_eq!(r_v1_inactive.status, 200);
    assert!(!registry.get_build("v1").unwrap().active);

    // Bypass attempt 1: POST /v1/builds/v1/active with {"active":true} -> 400 Bad Request.
    let r_activate = handler.handle(&req(
        "POST",
        "/v1/builds/v1/active",
        None,
        "{\"active\":true}",
    ));
    assert_eq!(
        r_activate.status,
        400,
        "set_build_active(v1, true) must be rejected: {}",
        String::from_utf8_lossy(&r_activate.body)
    );
    assert!(matches!(
        registry.set_build_active("v1", true),
        Err(RegistryError::BuildVerificationFailed(_))
    ));
    assert!(!registry.get_build("v1").unwrap().active);

    // Bypass attempt 2: re-POST /v1/builds/v1 with active: true -> 400 Bad Request.
    let r_reregister = handler.handle(&req(
        "POST",
        "/v1/builds/v1",
        None,
        &format!(
            "{{\"build_index\":\"{v1_key}\",\"min_schema_epoch\":1,\"max_schema_epoch\":1,\"active\":true}}"
        ),
    ));
    assert_eq!(
        r_reregister.status,
        400,
        "re-registering v1 with active:true must be rejected: {}",
        String::from_utf8_lossy(&r_reregister.body)
    );
    assert!(!registry.get_build("v1").unwrap().active);
    assert!(registry.get_build("v2").unwrap().active);
}

#[test]
fn unparseable_and_non_canonical_signed_build_versions_rejected_fail_closed() {
    let tmp = TempDir::new("canonical-versions");
    let signer = WardenBuildSigner::generate("trusted-key").unwrap();
    let mut trust = WardenBuildTrustStore::new();
    trust.add_key(signer.key_id(), signer.public_key()).unwrap();

    let (registry, blob_store, handler) = make_test_handler(&tmp, Some(Arc::new(trust)));

    // Register canonical signed v2 first.
    let (v2_id, _) = package_signed_warden_build(
        blob_store.as_ref(),
        b"warden-bin-v2",
        WardenBuildMetadata {
            build_version: "v2".into(),
            target_arch: "x86_64".into(),
            min_schema_epoch: 1,
            max_schema_epoch: 2,
        },
        4096,
        &signer,
    )
    .unwrap();
    let r_v2 = handler.handle(&req(
        "POST",
        "/v1/builds/v2",
        None,
        &format!(
            "{{\"build_index\":\"{}\",\"min_schema_epoch\":1,\"max_schema_epoch\":2,\"active\":true}}",
            format_key(&v2_id).unwrap()
        ),
    ));
    assert_eq!(r_v2.status, 200);

    // Unparseable signed versions must fail closed (HTTP 400), whether active or inactive.
    for (bad_ver, active) in [
        ("v1-rc1", true),
        ("v1-rc1", false),
        ("custom", true),
        ("v1.0.0-alpha", true),
    ] {
        let (bad_id, _) = package_signed_warden_build(
            blob_store.as_ref(),
            format!("bin-{bad_ver}-{active}").as_bytes(),
            WardenBuildMetadata {
                build_version: bad_ver.into(),
                target_arch: "x86_64".into(),
                min_schema_epoch: 1,
                max_schema_epoch: 2,
            },
            4096,
            &signer,
        )
        .unwrap();
        let resp = handler.handle(&req(
            "POST",
            &format!("/v1/builds/{bad_ver}"),
            None,
            &format!(
                "{{\"build_index\":\"{}\",\"min_schema_epoch\":1,\"max_schema_epoch\":2,\"active\":{active}}}",
                format_key(&bad_id).unwrap()
            ),
        ));
        assert_eq!(
            resp.status,
            400,
            "unparseable version '{bad_ver}' (active={active}) must fail closed: {}",
            String::from_utf8_lossy(&resp.body)
        );
        assert!(registry.get_build(bad_ver).is_none());
    }

    // Non-canonical spellings and numeric aliases of already-registered "v2" must ALL be rejected.
    for alias in ["v02", "V2", "2", "v2.00", "v2.0", "v2.0.0"] {
        let (alias_id, _) = package_signed_warden_build(
            blob_store.as_ref(),
            format!("bin-alias-{alias}").as_bytes(),
            WardenBuildMetadata {
                build_version: alias.into(),
                target_arch: "x86_64".into(),
                min_schema_epoch: 1,
                max_schema_epoch: 2,
            },
            4096,
            &signer,
        )
        .unwrap();
        let resp = handler.handle(&req(
            "POST",
            &format!("/v1/builds/{alias}"),
            None,
            &format!(
                "{{\"build_index\":\"{}\",\"min_schema_epoch\":1,\"max_schema_epoch\":2,\"active\":true}}",
                format_key(&alias_id).unwrap()
            ),
        ));
        assert_eq!(
            resp.status,
            400,
            "non-canonical/alias version '{alias}' must be rejected: {}",
            String::from_utf8_lossy(&resp.body)
        );
        assert!(registry.get_build(alias).is_none());
    }

    assert_eq!(registry.list_builds().len(), 1);
    assert_eq!(registry.get_build("v2").unwrap().build_index, v2_id);
}

#[test]
fn cli_build_trust_keys_enforces_live_build_signature_verification() {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::process::{Child, Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let tmp = TempDir::new("cli-trust-keys");
    let blob_dir = tmp.0.join("blobs");
    let state_dir = tmp.0.join("state");
    let addr_file = tmp.0.join("registry.addr");
    let keys_file = tmp.0.join("trust-keys.txt");

    let blob_store = LocalDirStore::open(&blob_dir).expect("open blob store");
    let trusted_signer = WardenBuildSigner::generate("prod-key-1").expect("gen trusted signer");
    let rogue_signer = WardenBuildSigner::generate("rogue-key").expect("gen rogue signer");

    fs::write(
        &keys_file,
        format!(
            "# trusted warden build signers\n{}={}\n",
            trusted_signer.key_id(),
            rvisor_blob::hex_encode(&trusted_signer.public_key()),
        ),
    )
    .expect("write trust keys file");

    let (trusted_id, _) = package_signed_warden_build(
        &blob_store,
        b"trusted-warden-binary-v1",
        WardenBuildMetadata {
            build_version: "v1".into(),
            target_arch: "x86_64".into(),
            min_schema_epoch: 1,
            max_schema_epoch: 2,
        },
        4096,
        &trusted_signer,
    )
    .expect("package trusted build");

    let (rogue_id, _) = package_signed_warden_build(
        &blob_store,
        b"rogue-warden-binary-v2",
        WardenBuildMetadata {
            build_version: "v2".into(),
            target_arch: "x86_64".into(),
            min_schema_epoch: 1,
            max_schema_epoch: 2,
        },
        4096,
        &rogue_signer,
    )
    .expect("package rogue build");

    let child = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-registry"))
        .arg("--listen=127.0.0.1:0")
        .arg(format!("--blob-dir={}", blob_dir.display()))
        .arg(format!("--state-dir={}", state_dir.display()))
        .arg(format!("--addr-file={}", addr_file.display()))
        .arg(format!("--build-trust-keys={}", keys_file.display()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rvisor-infra-registry");
    let _guard = ChildGuard(child);

    let deadline = Instant::now() + Duration::from_secs(10);
    let addr: SocketAddr = loop {
        if let Ok(raw) = fs::read_to_string(&addr_file)
            && !raw.trim().is_empty()
        {
            break raw.trim().parse().expect("parse bound addr");
        }
        assert!(Instant::now() < deadline, "timed out waiting for addr file");
        thread::sleep(Duration::from_millis(20));
    };

    let send_post = |path: &str, body: &str| -> (u16, String) {
        let mut s = TcpStream::connect(addr).expect("connect");
        let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).expect("write");
        let mut raw = String::new();
        s.read_to_string(&mut raw).expect("read");
        let status: u16 = raw
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, raw)
    };

    let (ok_status, ok_raw) = send_post(
        "/v1/builds/v1",
        &format!(
            "{{\"build_index\":\"{}\",\"min_schema_epoch\":1,\"max_schema_epoch\":2,\"active\":true}}",
            format_key(&trusted_id).unwrap()
        ),
    );
    assert_eq!(
        ok_status, 200,
        "trusted signed build must succeed: {ok_raw}"
    );

    let (deny_status, deny_raw) = send_post(
        "/v1/builds/v2",
        &format!(
            "{{\"build_index\":\"{}\",\"min_schema_epoch\":1,\"max_schema_epoch\":2,\"active\":true}}",
            format_key(&rogue_id).unwrap()
        ),
    );
    assert_eq!(
        deny_status, 403,
        "untrusted signed build must be rejected with 403: {deny_raw}"
    );
}
