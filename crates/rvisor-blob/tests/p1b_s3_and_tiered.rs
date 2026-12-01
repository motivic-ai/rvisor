#![forbid(unsafe_code)]

//! Comprehensive integration tests for `rvisor-blob` Package P1b:
//! - AWS SigV4 signing & determinism
//! - `S3Store` + `PlainHttpTransport` + `MockS3Server` (versioned, unversioned, chunked, latency, auth)
//! - Versioned S3 GC serialisation race (`A:F12`)
//! - `MemoryStore` and `TieredStore` (read-through promotion, write-through durability, cross-region fallback)
//! - BYOB `ExternalRangeStore` (`A:F13`, `B:F17`: prefix auth, traversal defense, tenant-keyed cache, VersionId & ETag `If-Match` pinning)

use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobClass, BlobError, BlobStore, BucketMountGrant, Codec, ColdBootSpec, DEFAULT_LEAF_SIZE,
    ExternalPin, ExternalRangeStore, HttpRequest, HttpResponse, HttpTransport, IndexEnvelope,
    IndexKind, LeafManifest, LocalDirStore, MemoryStore, MockS3Server, PlainHttpTransport, S3Api,
    S3Config, S3Credentials, S3RequestCounter, S3Store, SigV4Request, Tier, TieredStore,
    encode_framed, format_key, hash_data, hmac_sha256, sign_request, validate_key_within_prefix,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn s3_config_for(server: &MockS3Server, bucket: &str, versioned: bool) -> S3Config {
    let mut cfg = S3Config::new(
        server.endpoint(),
        "us-east-1",
        bucket,
        "AKIA_RVISOR_TEST",
        "secret-key-for-testing-only",
    );
    cfg.versioned = versioned;
    cfg.path_style = true;
    cfg
}

/// Custom `HttpTransport` that injects failures on demand for durability testing.
struct ToggleFailTransport {
    inner: PlainHttpTransport,
    fail: Arc<AtomicBool>,
}

impl HttpTransport for ToggleFailTransport {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, BlobError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(BlobError::Io(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "injected transport outage",
            )));
        }
        self.inner.send(req)
    }
}

// ---------------------------------------------------------------------------
// 1. AWS SigV4 determinism, official test vectors, and secret redaction
// ---------------------------------------------------------------------------

#[test]
fn sigv4_official_vectors_determinism_and_secret_redaction() {
    let creds = S3Credentials::new(
        "AKIAIOSFODNN7EXAMPLE",
        "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
    );

    // Official AWS S3 SigV4 GET Object vector (with Range header)
    let req = SigV4Request {
        method: "GET",
        canonical_path: "/test.txt",
        query: &[],
        host: "examplebucket.s3.amazonaws.com",
        extra_headers: &[("Range".into(), "bytes=0-9".into())],
        payload: b"",
        region: "us-east-1",
        service: "s3",
        credentials: &creds,
        amz_date: "20130524T000000Z",
    };
    let s1 = sign_request(&req);
    let s2 = sign_request(&req);
    assert_eq!(s1, s2, "SigV4 signing must be strictly deterministic");
    assert_eq!(
        s1.signature,
        "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
    );
    assert_eq!(
        s1.authorization,
        "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
    );

    // Official AWS S3 SigV4 PUT Object vector (special '$' URI encoding + payload SHA-256)
    let put_signed = sign_request(&SigV4Request {
        method: "PUT",
        canonical_path: "/test$file.text",
        query: &[],
        host: "examplebucket.s3.amazonaws.com",
        extra_headers: &[
            ("Date".into(), "Fri, 24 May 2013 00:00:00 GMT".into()),
            ("x-amz-storage-class".into(), "REDUCED_REDUNDANCY".into()),
        ],
        payload: b"Welcome to Amazon S3.",
        region: "us-east-1",
        service: "s3",
        credentials: &creds,
        amz_date: "20130524T000000Z",
    });
    assert_eq!(
        put_signed.signature,
        "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
    );

    // Official AWS S3 SigV4 ListObjects vector (query parameter sorting)
    let list_signed = sign_request(&SigV4Request {
        method: "GET",
        canonical_path: "/",
        query: &[
            ("prefix".into(), "J".into()),
            ("max-keys".into(), "2".into()),
        ],
        host: "examplebucket.s3.amazonaws.com",
        extra_headers: &[],
        payload: b"",
        region: "us-east-1",
        service: "s3",
        credentials: &creds,
        amz_date: "20130524T000000Z",
    });
    assert_eq!(
        list_signed.signature,
        "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"
    );

    // Session token inclusion and Debug secret redaction.
    let sts_creds = creds.clone().with_session_token("super-secret-sts-token");
    let sts_signed = sign_request(&SigV4Request {
        method: "HEAD",
        canonical_path: "/bucket/key",
        query: &[("versionId".into(), "v1".into())],
        host: "127.0.0.1:9000",
        extra_headers: &[("If-Match".into(), "\"abc\"".into())],
        payload: b"",
        region: "us-west-2",
        service: "s3",
        credentials: &sts_creds,
        amz_date: "20261128T120000Z",
    });
    assert!(
        sts_signed
            .signed_header_names
            .contains("x-amz-security-token")
    );
    assert!(sts_signed.signed_header_names.contains("if-match"));
    assert_eq!(
        sts_signed.x_amz_security_token.as_deref(),
        Some("super-secret-sts-token")
    );

    // HMAC-SHA256 sanity & redaction check.
    assert_ne!(hmac_sha256(b"k1", b"msg"), hmac_sha256(b"k2", b"msg"));
    let dbg_creds = format!("{sts_creds:?}");
    assert!(!dbg_creds.contains("wJalrXUtnFEMI"));
    assert!(!dbg_creds.contains("super-secret-sts-token"));
    assert!(dbg_creds.contains("[REDACTED]"));

    let mut cfg = S3Config::new(
        "http://127.0.0.1:9000",
        "us-east-1",
        "b",
        "AKIA_PUBLIC",
        "TOP_SECRET_KEY",
    );
    cfg.session_token = Some("TOP_SECRET_TOK".into());
    let dbg_cfg = format!("{cfg:?}");
    assert!(!dbg_cfg.contains("TOP_SECRET_KEY"));
    assert!(!dbg_cfg.contains("TOP_SECRET_TOK"));
    assert!(!dbg_cfg.contains("AKIA_PUBLIC"));
    assert!(!format!("{sts_creds:?}").contains(&sts_creds.access_key_id));
}

// ---------------------------------------------------------------------------
// 2. S3Store full BlobStore contract (versioned & unversioned, auth, chunked, latency)
// ---------------------------------------------------------------------------

#[test]
fn s3_store_full_contract_versioned_and_unversioned_with_auth_and_pagination() {
    let server = MockS3Server::start().expect("start mock s3");
    server.create_bucket("blobs-v", true);
    server.create_bucket("blobs-u", false);

    let valid_creds = S3Credentials::new("AKIA_RVISOR_TEST", "secret-key-for-testing-only")
        .with_session_token("sts-tok-42");
    server.add_credentials(valid_creds.clone());
    server.set_require_auth(true);
    // Force multi-page ListObjectsV2 & ListObjectVersions pagination.
    server.set_max_list_keys(2);

    for (bucket, versioned) in [("blobs-v", true), ("blobs-u", false)] {
        let mut cfg = s3_config_for(&server, bucket, versioned);
        cfg.session_token = valid_creds.session_token.clone();
        cfg.prefix = Some("cluster-a/blobs".into());
        let store = S3Store::new(cfg).expect("create S3Store");

        // Wrong credentials must be rejected with HTTP 403 by MockS3Server's SigV4 check.
        let mut bad_cfg = s3_config_for(&server, bucket, versioned);
        bad_cfg.secret_access_key = "wrong-secret".into();
        bad_cfg.session_token = valid_creds.session_token.clone();
        let bad_store = S3Store::new(bad_cfg).expect("bad store");
        let probe_id = hash_data(b"auth-probe");
        assert!(matches!(
            bad_store.put(&probe_id, b"auth-probe"),
            Err(BlobError::HttpStatus { status: 403, .. })
        ));

        // Store 5 data blobs + 1 index envelope + 1 cold-boot spec = 7 blobs (spans >=4 pages).
        let mut data_ids = Vec::new();
        for i in 0u8..5 {
            let payload = vec![i.wrapping_mul(17).wrapping_add(3); 1024 + (i as usize) * 137];
            let (id, meta) = store.put_data(&payload).expect("put_data");
            assert_eq!(meta.size, payload.len() as u64);
            assert!(meta.version_id.is_some());
            assert!(meta.last_written_unix_ms > 0);
            assert_eq!(store.get(&id).expect("get"), payload);
            assert_eq!(store.get_verified(&id).expect("get_verified"), payload);

            // Ranged reads: middle, start, end, zero-length, and out-of-bounds.
            assert_eq!(store.get_range(&id, 100, 250).unwrap(), payload[100..350]);
            assert_eq!(store.get_range(&id, 0, 16).unwrap(), payload[..16]);
            let tail_off = (payload.len() - 32) as u64;
            assert_eq!(
                store.get_range(&id, tail_off, 32).unwrap(),
                payload[payload.len() - 32..]
            );
            assert!(
                store
                    .get_range(&id, payload.len() as u64, 0)
                    .unwrap()
                    .is_empty()
            );

            // Range partially past EOF (HTTP 206 clamping) must return OutOfBounds.
            assert!(matches!(
                store.get_range(&id, tail_off, 64),
                Err(BlobError::OutOfBounds { total, .. }) if total == payload.len() as u64
            ));
            // Range starting at/past EOF (HTTP 416) must return OutOfBounds.
            assert!(matches!(
                store.get_range(&id, payload.len() as u64, 1),
                Err(BlobError::OutOfBounds { total, .. }) if total == payload.len() as u64
            ));
            // Zero-length range past EOF must return OutOfBounds.
            assert!(matches!(
                store.get_range(&id, payload.len() as u64 + 1, 0),
                Err(BlobError::OutOfBounds { .. })
            ));

            // HEAD metadata matches PUT metadata.
            let head_meta = store.head(&id).expect("head").expect("exists");
            assert_eq!(head_meta.size, meta.size);
            assert_eq!(head_meta.version_id, meta.version_id);
            assert!(head_meta.last_written_unix_ms > 0);

            data_ids.push((id, payload, meta));
        }

        // IndexEnvelope + ColdBootSpec roundtrips.
        let env = IndexEnvelope::new(
            IndexKind::Manifest,
            vec![data_ids[0].0, data_ids[1].0],
            b"s3-manifest-payload".to_vec(),
        );
        let (env_id, _) = store.put_index(&env).expect("put_index");
        assert_eq!(store.get_index(&env_id).expect("get_index"), env);

        let spec = ColdBootSpec {
            image: data_ids[2].0,
            argv: vec!["/bin/app".into(), "--serve".into()],
            env: vec!["MODE=s3".into()],
            tty: false,
            options: Default::default(),
        };
        let (spec_id, _) = store.put_cold_boot_spec(&spec).expect("put_cold_boot_spec");
        assert_eq!(
            store
                .get_cold_boot_spec(&spec_id)
                .expect("get_cold_boot_spec"),
            spec
        );

        // Missing blob behavior.
        let absent = hash_data(b"never-uploaded-to-s3");
        assert!(matches!(store.get(&absent), Err(BlobError::NotFound(id)) if id == absent));
        assert!(matches!(
            store.get_range(&absent, 0, 8),
            Err(BlobError::NotFound(id)) if id == absent
        ));
        assert_eq!(store.head(&absent).expect("head absent"), None);
        assert!(!store.delete(&absent, None).expect("delete absent"));

        // Paginated listings by class and across all classes.
        server.reset_request_count();
        let listed_data = store.list(Some(BlobClass::Data)).expect("list data");
        assert_eq!(listed_data.len(), 5);
        assert!(
            server.request_count() >= 3,
            "5 keys with max_list_keys=2 must take at least 3 paginated requests"
        );
        let listed_idx = store.list(Some(BlobClass::Index)).expect("list index");
        assert_eq!(listed_idx.len(), 2);
        let listed_all = store.list(None).expect("list all");
        assert_eq!(listed_all.len(), 7);
        assert!(listed_all.windows(2).all(|w| w[0].0 < w[1].0));

        // Leaf manifest sidecar roundtrip + fallback + tamper rejection.
        let big_payload: Vec<u8> = (0..(DEFAULT_LEAF_SIZE as usize * 2 + 123))
            .map(|i| (i.wrapping_mul(31) & 0xFF) as u8)
            .collect();
        let (big_id, manifest) =
            LeafManifest::compute(BlobClass::Data, &big_payload, DEFAULT_LEAF_SIZE)
                .expect("compute manifest");
        store.put(&big_id, &big_payload).expect("put big blob");

        // Before storing sidecar, fallback derives and verifies manifest from stored blob.
        assert_eq!(
            store.get_leaf_manifest(&big_id).expect("fallback manifest"),
            manifest
        );

        // Explicit sidecar roundtrip.
        store
            .put_leaf_manifest(&big_id, &manifest)
            .expect("put_leaf_manifest");
        assert_eq!(
            store.get_leaf_manifest(&big_id).expect("sidecar manifest"),
            manifest
        );

        // Framed blob manifest fallback (without sidecar).
        let framed_src = vec![0x42u8; DEFAULT_LEAF_SIZE as usize + 500];
        let (framed_id, framed_manifest, framed_bytes) =
            encode_framed(BlobClass::Data, &framed_src, DEFAULT_LEAF_SIZE, Codec::Lz4)
                .expect("encode framed");
        store
            .put(&framed_id, &framed_bytes)
            .expect("put framed blob");
        assert_eq!(
            store
                .get_leaf_manifest(&framed_id)
                .expect("framed fallback manifest"),
            framed_manifest
        );

        // Tamper sidecar bytes on server -> get_leaf_manifest MUST reject!
        let lm_key = store.leaf_manifest_key(&big_id).expect("lm key");
        let mut tampered_lm = manifest.encode();
        let last = tampered_lm.len() - 1;
        tampered_lm[last] ^= 0xFF;
        server
            .put_raw_object(bucket, lm_key, tampered_lm)
            .expect("tamper sidecar");
        assert!(matches!(
            store.get_leaf_manifest(&big_id),
            Err(BlobError::BlobIdMismatch { .. })
        ));

        // Unversioned conditional delete check.
        if !versioned {
            let (id0, _, meta0) = &data_ids[0];
            assert!(matches!(
                store.delete(id0, Some("wrong-etag")),
                Err(BlobError::VersionMismatch { .. })
            ));
            assert!(store.head(id0).unwrap().is_some());
            assert!(
                store
                    .delete(id0, meta0.version_id.as_deref())
                    .expect("conditional delete matching etag")
            );
            assert!(store.head(id0).unwrap().is_none());
        }
    }
}

#[test]
fn s3_store_chunked_encoding_latency_injection_clock_offset_and_https_rejection() {
    let server = MockS3Server::start_with_bucket("chunked-bkt", true).expect("start mock s3");
    server.set_chunked_responses(true);

    let store = S3Store::new(s3_config_for(&server, "chunked-bkt", true)).expect("store");

    // Backdate server clock by 10 minutes for GC grace timestamp testing.
    server.set_clock_offset_ms(-600_000);
    let payload: Vec<u8> = (0..20_000).map(|i| ((i * 7) & 0xFF) as u8).collect();
    let (id, meta_old) = store.put_data(&payload).expect("put chunked");

    server.set_clock_offset_ms(0);
    let (_, meta_new) = store.put_data(b"fresh-blob").expect("put fresh");
    assert!(
        meta_new.last_written_unix_ms >= meta_old.last_written_unix_ms + 500_000,
        "clock offset should shift Last-Modified by ~10 minutes: old={}, new={}",
        meta_old.last_written_unix_ms,
        meta_new.last_written_unix_ms
    );

    // Chunked GET, GET range, and ListObjectsV2 all decode identically.
    assert_eq!(store.get(&id).expect("chunked get"), payload);
    assert_eq!(
        store.get_range(&id, 5000, 4321).expect("chunked range"),
        payload[5000..9321]
    );
    assert_eq!(
        store
            .list(Some(BlobClass::Data))
            .expect("chunked list")
            .len(),
        2
    );

    // Latency injection verification.
    server.set_latency(Duration::from_millis(40));
    let start = Instant::now();
    let got = store.get(&id).expect("delayed get");
    let elapsed = start.elapsed();
    assert_eq!(got, payload);
    assert!(
        elapsed >= Duration::from_millis(35),
        "expected injected latency >= 35ms, measured {elapsed:?}"
    );
    server.set_latency(Duration::ZERO);

    // PlainHttpTransport rejects https:// cleanly with InvalidConfig.
    let https_cfg = S3Config::new("https://s3.example.invalid", "us-east-1", "bkt", "ak", "sk");
    let https_store = S3Store::new(https_cfg).expect("parse https config");
    assert!(matches!(
        https_store.head(&id),
        Err(BlobError::InvalidConfig(_))
    ));
}

// ---------------------------------------------------------------------------
// 3. Versioned S3 GC serialisation race (A:F12)
// ---------------------------------------------------------------------------

#[test]
fn versioned_s3_gc_delete_by_version_id_preserves_concurrent_rewrite() {
    let server = MockS3Server::start_with_bucket("gc-bucket", true).expect("start mock s3");
    server.set_max_list_keys(1);
    let store = S3Store::new(s3_config_for(&server, "gc-bucket", true)).expect("store");

    let payload = b"shared-template-layer-bytes-rewritten-for-freshness".to_vec();
    let (id, m1) = store.put_data(&payload).expect("put v1");
    let v1 = m1.version_id.clone().expect("v1 version_id");
    let key = format_key(&id).expect("format key");

    // Store sidecar manifest as well to verify stale v1 delete does not break sidecar reads.
    let (_, manifest) =
        LeafManifest::compute(BlobClass::Data, &payload, DEFAULT_LEAF_SIZE).expect("manifest");
    store
        .put_leaf_manifest(&id, &manifest)
        .expect("put sidecar");

    // Concurrent uploader rewrites IDENTICAL bytes to refresh freshness timestamp -> creates v2.
    let (id2, m2) = store.put_data(&payload).expect("put v2");
    assert_eq!(id2, id);
    let v2 = m2.version_id.clone().expect("v2 version_id");
    assert_ne!(
        v1, v2,
        "versioned S3 must allocate a distinct VersionId on identical rewrite"
    );
    assert_eq!(server.version_count("gc-bucket", &key), 2);

    // list_versions sees both v1 (is_latest=false) and v2 (is_latest=true) across pagination.
    let versions = store
        .list_versions(Some(BlobClass::Data))
        .expect("list_versions");
    assert_eq!(versions.len(), 2);
    assert!(
        versions
            .iter()
            .any(|v| v.meta.version_id.as_deref() == Some(&v1) && !v.is_latest)
    );
    assert!(
        versions
            .iter()
            .any(|v| v.meta.version_id.as_deref() == Some(&v2) && v.is_latest)
    );

    // Stale garbage collector sweeps old version v1 via DELETE ?versionId=v1.
    assert!(
        store.delete(&id, Some(&v1)).expect("delete stale v1"),
        "deleting old version v1 should reclaim v1"
    );

    // CRITICAL A:F12 INVARIANT: v2 MUST still exist and be readable byte-for-byte!
    assert_eq!(server.version_count("gc-bucket", &key), 1);
    let live_meta = store
        .head(&id)
        .expect("head after stale gc")
        .expect("v2 must survive");
    assert_eq!(live_meta.version_id.as_deref(), Some(v2.as_str()));
    assert_eq!(store.get(&id).expect("get v2"), payload);
    assert_eq!(store.get_verified(&id).expect("get_verified v2"), payload);
    assert_eq!(
        store.get_leaf_manifest(&id).expect("sidecar survives"),
        manifest
    );

    // Retrying delete of already-swept v1 (or bogus version) returns VersionMismatch while v2 lives.
    assert!(matches!(
        store.delete(&id, Some(&v1)),
        Err(BlobError::VersionMismatch { actual, .. }) if actual.as_deref() == Some(v2.as_str())
    ));
    assert!(matches!(
        store.delete(&id, Some("v-nonexistent")),
        Err(BlobError::VersionMismatch { .. })
    ));
    assert_eq!(store.get(&id).expect("v2 still intact"), payload);

    // Deleting the actual current version v2 removes the object completely.
    assert!(store.delete(&id, Some(&v2)).expect("delete v2"));
    assert_eq!(store.head(&id).expect("head after v2 delete"), None);
    assert!(matches!(store.get(&id), Err(BlobError::NotFound(_))));
    assert!(
        !store
            .delete(&id, Some(&v2))
            .expect("repeat delete returns false")
    );
}

#[test]
fn versioned_s3_gc_concurrent_rewrite_vs_stale_sweep_stress() {
    let server = MockS3Server::start_with_bucket("gc-race", true).expect("start mock s3");
    let store = Arc::new(S3Store::new(s3_config_for(&server, "gc-race", true)).expect("store"));

    let payload = b"hot-dedupe-blob-payload".to_vec();
    let (id, initial) = store.put_data(&payload).expect("initial put");

    // Repeatedly rewrite to get a new version, then let a concurrent sweeper thread delete
    // ONLY the previous version while readers assert the blob is never missing.
    let mut prev_ver = initial.version_id.expect("initial version");
    for _ in 0..16 {
        let (_, next_meta) = store.put_data(&payload).expect("rewrite");
        let next_ver = next_meta.version_id.expect("next version");
        let stale = prev_ver;
        prev_ver = next_ver;

        let s_del = Arc::clone(&store);
        let s_read = Arc::clone(&store);
        let t_del = thread::spawn(move || s_del.delete(&id, Some(&stale)));
        let t_read = thread::spawn(move || s_read.get_verified(&id));

        assert!(t_del.join().unwrap().expect("stale version delete"));
        assert_eq!(
            t_read
                .join()
                .unwrap()
                .expect("live version must never vanish"),
            payload
        );
    }
    assert_eq!(store.get_verified(&id).expect("final read"), payload);
}

// ---------------------------------------------------------------------------
// 4. TieredStore: read-through promotion, write-through durability, cross-region fallback
// ---------------------------------------------------------------------------

#[test]
fn tiered_store_promotion_durability_cross_region_fallback_and_merged_list() {
    let tmp = TempDir::new("rvisor-blob-p1b-tiered");
    let local_disk = Arc::new(LocalDirStore::open(&tmp.0).expect("open LocalDirStore"));
    let ram = Arc::new(MemoryStore::new());

    let regional_srv =
        MockS3Server::start_with_bucket("region-a", true).expect("start regional s3");
    let remote_srv = MockS3Server::start_with_bucket("region-b", true).expect("start remote s3");

    let fail_regional = Arc::new(AtomicBool::new(false));
    let regional_s3 = Arc::new(
        S3Store::with_transport(
            s3_config_for(&regional_srv, "region-a", true),
            Arc::new(ToggleFailTransport {
                inner: PlainHttpTransport::default(),
                fail: Arc::clone(&fail_regional),
            }),
        )
        .expect("regional S3Store"),
    );
    let remote_s3 = Arc::new(
        S3Store::new(s3_config_for(&remote_srv, "region-b", true)).expect("remote S3Store"),
    );

    let tiered = TieredStore::new(vec![
        Tier::cache("ram", ram.clone()),
        Tier::cache("local-disk", local_disk.clone()),
        Tier::durable("regional-s3", regional_s3.clone()).with_populate_on_read(true),
        Tier::fallback("remote-region-s3", remote_s3.clone()),
    ])
    .expect("create TieredStore");

    // 1. Write-through durability: writes durable S3 + LocalDir + RAM, NOT remote fallback;
    //    returns durable tier's BlobMeta (S3 version_id starting with "v").
    let local_bytes = b"locally-created-snapshot-extent".to_vec();
    let (local_id, meta) = tiered.put_data(&local_bytes).expect("tiered put");
    assert!(
        meta.version_id
            .as_deref()
            .is_some_and(|v| v.starts_with('v')),
        "expected durable S3 version_id, got {:?}",
        meta.version_id
    );
    assert!(ram.head(&local_id).unwrap().is_some());
    assert!(local_disk.head(&local_id).unwrap().is_some());
    assert!(regional_s3.head(&local_id).unwrap().is_some());
    assert!(
        remote_s3.head(&local_id).unwrap().is_none(),
        "fallback cross-region tier must not receive local writes"
    );

    // 2. Durability failure must fail put AND must NOT pollute RAM or LocalDir caches!
    fail_regional.store(true, Ordering::SeqCst);
    let failed_bytes = b"must-not-pollute-upper-caches".to_vec();
    let failed_id = hash_data(&failed_bytes);
    assert!(matches!(
        tiered.put(&failed_id, &failed_bytes),
        Err(BlobError::DurabilityNotMet(_))
    ));
    assert!(ram.head(&failed_id).unwrap().is_none());
    assert!(local_disk.head(&failed_id).unwrap().is_none());
    fail_regional.store(false, Ordering::SeqCst);

    // 3. Read-through promotion from regional S3 -> LocalDir + RAM.
    let regional_only_bytes = b"stored-directly-in-regional-s3".to_vec();
    let (reg_id, _) = regional_s3
        .put_data(&regional_only_bytes)
        .expect("seed regional s3");
    assert!(ram.head(&reg_id).unwrap().is_none());
    assert!(local_disk.head(&reg_id).unwrap().is_none());

    // Range read does NOT promote partial bytes as a full blob into upper tiers!
    assert_eq!(
        tiered.get_range(&reg_id, 7, 8).expect("tiered range read"),
        &regional_only_bytes[7..15]
    );
    assert!(ram.head(&reg_id).unwrap().is_none());
    assert!(local_disk.head(&reg_id).unwrap().is_none());

    // Full read hits regional-s3 and promotes into local-disk and ram.
    let (bytes, src) = tiered.get_with_source(&reg_id).expect("first full get");
    assert_eq!(bytes, regional_only_bytes);
    assert_eq!(src, "regional-s3");
    assert!(local_disk.head(&reg_id).unwrap().is_some());
    assert!(ram.head(&reg_id).unwrap().is_some());

    // Subsequent read hits RAM with ZERO S3 requests!
    regional_srv.reset_request_count();
    let (bytes2, src2) = tiered.get_with_source(&reg_id).expect("cached ram get");
    assert_eq!(bytes2, regional_only_bytes);
    assert_eq!(src2, "ram");
    assert_eq!(regional_srv.request_count(), 0);

    // Evict ONLY from RAM -> served from local-disk and re-promoted into RAM with 0 S3 requests!
    assert!(
        tiered
            .delete_from_tier("ram", &reg_id, None)
            .expect("evict ram")
    );
    assert!(ram.head(&reg_id).unwrap().is_none());
    let (bytes3, src3) = tiered.get_with_source(&reg_id).expect("disk hit");
    assert_eq!(bytes3, regional_only_bytes);
    assert_eq!(src3, "local-disk");
    assert!(ram.head(&reg_id).unwrap().is_some());
    assert_eq!(regional_srv.request_count(), 0);

    // 4. Cross-region fallback read (S:D2.2): blob exists ONLY in remote-region-s3!
    let remote_bytes = b"base-image-blob-originating-in-region-b".to_vec();
    let (remote_id, _) = remote_s3.put_data(&remote_bytes).expect("seed region-b");
    let (got_remote, remote_src) = tiered
        .get_with_source(&remote_id)
        .expect("cross-region fallback read");
    assert_eq!(got_remote, remote_bytes);
    assert_eq!(remote_src, "remote-region-s3");
    // Promoted into regional-s3, local-disk, and ram (all have populate_on_read=true)!
    assert!(regional_s3.head(&remote_id).unwrap().is_some());
    assert!(local_disk.head(&remote_id).unwrap().is_some());
    assert!(ram.head(&remote_id).unwrap().is_some());

    // 5. Merged listing across all tiers (deduplicated, sorted, durable metadata preferred).
    let remote_only_bytes = b"unpromoted-region-b-blob".to_vec();
    let (remote_only_id, _) = remote_s3
        .put_data(&remote_only_bytes)
        .expect("seed unpromoted region-b");
    let merged = tiered.list(Some(BlobClass::Data)).expect("merged list");
    assert_eq!(merged.len(), 4);
    assert!(merged.iter().any(|(id, _)| *id == local_id));
    assert!(merged.iter().any(|(id, _)| *id == reg_id));
    assert!(merged.iter().any(|(id, _)| *id == remote_id));
    assert!(merged.iter().any(|(id, _)| *id == remote_only_id));
    assert!(merged.windows(2).all(|w| w[0].0 < w[1].0));

    // 6. Full-stack conditional delete verifies durable version and evicts upper caches.
    let dur_meta = tiered
        .head_durable(&local_id)
        .expect("head_durable")
        .expect("exists in durable");
    assert!(matches!(
        tiered.delete(&local_id, Some("v-stale-mismatch")),
        Err(BlobError::VersionMismatch { .. })
    ));
    // Upper cache stays intact when conditional durable delete fails.
    assert!(ram.head(&local_id).unwrap().is_some());

    assert!(
        tiered
            .delete(&local_id, dur_meta.version_id.as_deref())
            .expect("delete with durable version")
    );
    assert!(regional_s3.head(&local_id).unwrap().is_none());
    assert!(local_disk.head(&local_id).unwrap().is_none());
    assert!(ram.head(&local_id).unwrap().is_none());

    // 7. Configurable min_durable_writes = 2 enforcement.
    let dual_durable = TieredStore::new(vec![
        Tier::durable("d1", Arc::new(MemoryStore::new())),
        Tier::durable("d2", regional_s3.clone()),
    ])
    .unwrap()
    .with_min_durable_writes(2)
    .expect("min_durable=2");
    fail_regional.store(true, Ordering::SeqCst);
    assert!(matches!(
        dual_durable.put_data(b"needs-two-durable"),
        Err(BlobError::DurabilityNotMet(_))
    ));
    fail_regional.store(false, Ordering::SeqCst);
    assert!(dual_durable.put_data(b"needs-two-durable").is_ok());
}

// ---------------------------------------------------------------------------
// 5. BYOB ExternalRangeStore (A:F13, B:F17)
// ---------------------------------------------------------------------------

#[test]
fn external_range_store_prefix_auth_and_traversal_rejection() {
    // Direct unit checks on prefix validation.
    assert!(validate_key_within_prefix("tenant-a/", "tenant-a/file.bin").is_ok());
    assert!(validate_key_within_prefix("tenant-a/", "tenant-a/sub/dir/file.bin").is_ok());
    assert!(validate_key_within_prefix("tenant-a", "tenant-a/file.bin").is_ok());
    assert!(validate_key_within_prefix("tenant-a", "tenant-a").is_ok());
    assert!(validate_key_within_prefix("", "any/key.bin").is_ok());

    for bad_key in [
        "",
        "tenant-a/",
        "/tenant-a/file.bin",
        "tenant-b/secret.bin",
        "tenant-a-evil/secret.bin",
        "tenant-a/../tenant-b/secret.bin",
        "tenant-a/sub/../../tenant-b/secret.bin",
        "tenant-a/./file.bin",
        "tenant-a//file.bin",
        "tenant-a\\..\\tenant-b\\secret.bin",
        "tenant-a/%2e%2e/tenant-b/secret.bin",
        "tenant-a/%2E%2E/tenant-b/secret.bin",
        "tenant-a/file\0.bin",
        "tenant-a/file?versionId=1",
    ] {
        assert!(
            matches!(
                validate_key_within_prefix("tenant-a", bad_key),
                Err(BlobError::Unauthorized(_))
            ),
            "expected Unauthorized for bad key {bad_key:?}"
        );
    }

    let server = MockS3Server::start_with_bucket("byob", false).expect("start mock s3");
    server.put_raw_object("byob", "tenant-a/ok.bin", b"allowed-bytes".to_vec());
    server.put_raw_object("byob", "tenant-b/secret.bin", b"secret-bytes".to_vec());

    let ext = ExternalRangeStore::new();
    ext.register_grant(BucketMountGrant {
        tenant_id: 100,
        grant_id: 1,
        bucket: "byob".into(),
        prefix: "tenant-a/".into(),
        endpoint: server.endpoint(),
        region: "us-east-1".into(),
        credentials: S3Credentials::new("ak-a", "sk-a"),
        read_only: true,
    })
    .expect("register tenant A grant");

    // Authorized read succeeds.
    let (obj_ref, meta) = ext
        .head_and_pin(100, 1, "tenant-a/ok.bin")
        .expect("head allowed key");
    assert_eq!(meta.size, 13);
    assert_eq!(
        ext.get_range(100, &obj_ref, 0, 7).expect("read allowed"),
        b"allowed"
    );

    // Prefix escape and traversal rejected with Unauthorized without hitting server.
    server.reset_request_count();
    assert!(matches!(
        ext.head_and_pin(100, 1, "tenant-b/secret.bin"),
        Err(BlobError::Unauthorized(_))
    ));
    assert!(matches!(
        ext.head_and_pin(100, 1, "tenant-a/../tenant-b/secret.bin"),
        Err(BlobError::Unauthorized(_))
    ));
    // Another tenant (200) trying to use tenant 100's grant_id=1 is rejected!
    assert!(matches!(
        ext.head_and_pin(200, 1, "tenant-a/ok.bin"),
        Err(BlobError::Unauthorized(_))
    ));
    assert!(matches!(
        ext.get_range(200, &obj_ref, 0, 7),
        Err(BlobError::Unauthorized(_))
    ));
    // Read-only grant rejects writes!
    assert!(matches!(
        ext.put_object(100, 1, "tenant-a/new.bin", b"nope"),
        Err(BlobError::Unauthorized(_))
    ));
    assert_eq!(
        server.request_count(),
        0,
        "all unauthorized requests must fail locally before touching S3"
    );
}

#[test]
fn external_range_store_tenant_keyed_cache_isolation() {
    let server = MockS3Server::start_with_bucket("corp-data", true).expect("start mock s3");
    let tenant_a_creds = S3Credentials::new("AKIA_TENANT_A", "secret-tenant-a");
    let tenant_c_creds = S3Credentials::new("AKIA_TENANT_C", "secret-tenant-c");
    server.add_credentials(tenant_a_creds.clone());
    server.add_credentials(tenant_c_creds.clone());
    server.set_require_auth(true);

    let secret_payload = b"confidential-dataset-for-authorized-tenants-only".to_vec();
    server.put_raw_object("corp-data", "datasets/model.bin", secret_payload.clone());

    let ext = ExternalRangeStore::new();
    // Tenant 1: legitimate credentials.
    ext.register_grant(BucketMountGrant {
        tenant_id: 1,
        grant_id: 10,
        bucket: "corp-data".into(),
        prefix: "datasets/".into(),
        endpoint: server.endpoint(),
        region: "us-east-1".into(),
        credentials: tenant_a_creds,
        read_only: true,
    })
    .unwrap();
    // Tenant 2: mounts the EXACT SAME bucket & prefix, but with INVALID credentials!
    ext.register_grant(BucketMountGrant {
        tenant_id: 2,
        grant_id: 10,
        bucket: "corp-data".into(),
        prefix: "datasets/".into(),
        endpoint: server.endpoint(),
        region: "us-east-1".into(),
        credentials: S3Credentials::new("AKIA_ATTACKER", "invalid-secret"),
        read_only: true,
    })
    .unwrap();
    // Tenant 3: legitimate credentials for the same bucket.
    ext.register_grant(BucketMountGrant {
        tenant_id: 3,
        grant_id: 10,
        bucket: "corp-data".into(),
        prefix: "datasets/".into(),
        endpoint: server.endpoint(),
        region: "us-east-1".into(),
        credentials: tenant_c_creds,
        read_only: true,
    })
    .unwrap();

    // Tenant 1 pins and populates the tenant-keyed cache.
    let (obj_ref, _) = ext
        .head_and_pin(1, 10, "datasets/model.bin")
        .expect("tenant 1 head");
    let slice1 = ext
        .get_range_cached(1, &obj_ref, 0, 16)
        .expect("tenant 1 cached fetch");
    assert_eq!(slice1, &secret_payload[..16]);
    assert_eq!(ext.cache_len(), 1);

    // Tenant 1's second read hits its own cache with zero S3 requests.
    server.reset_request_count();
    let slice1_hit = ext
        .get_range_cached(1, &obj_ref, 0, 16)
        .expect("tenant 1 cache hit");
    assert_eq!(slice1_hit, &secret_payload[..16]);
    assert_eq!(server.request_count(), 0);

    // Cache keys for Tenant 1 vs Tenant 2 MUST differ!
    let ck1 = ext.cache_key(1, &obj_ref).unwrap();
    let ck2 = ext.cache_key(2, &obj_ref).unwrap();
    assert_ne!(ck1, ck2);
    assert_eq!(ck1.tenant_id, 1);
    assert_eq!(ck2.tenant_id, 2);

    // Tenant 2 tries to read the EXACT SAME (bucket, key, pin, offset, len) — MUST NOT hit
    // Tenant 1's cache; must fail authentication with Unauthorized!
    assert!(matches!(
        ext.get_range_cached(2, &obj_ref, 0, 16),
        Err(BlobError::Unauthorized(_))
    ));
    assert_eq!(
        server.request_count(),
        1,
        "tenant 2 must miss tenant 1's cache and be rejected by S3 auth"
    );

    // Tenant 3 (valid creds) also misses Tenant 1's cache and populates its own cache entry.
    let slice3 = ext
        .get_range_cached(3, &obj_ref, 0, 16)
        .expect("tenant 3 valid fetch");
    assert_eq!(slice3, &secret_payload[..16]);
    assert_eq!(ext.cache_len(), 2);

    // Revoking Tenant 1 clears ONLY Tenant 1's grants and cache entries.
    ext.revoke_tenant(1);
    assert_eq!(ext.cache_len(), 1);
    assert!(matches!(
        ext.get_range_cached(1, &obj_ref, 0, 16),
        Err(BlobError::Unauthorized(_))
    ));
    assert_eq!(
        ext.get_range_cached(3, &obj_ref, 0, 16).unwrap(),
        &secret_payload[..16]
    );
}

#[test]
fn external_range_store_versioned_pin_survives_overwrite() {
    let server = MockS3Server::start_with_bucket("ext-ver", true).expect("start mock s3");
    let mut v1_data = vec![b'A'; 64];
    v1_data.extend_from_slice(&[b'B'; 64]);
    server.put_raw_object("ext-ver", "weights/shard0.bin", v1_data.clone());

    let ext = ExternalRangeStore::new();
    ext.register_grant(BucketMountGrant {
        tenant_id: 7,
        grant_id: 1,
        bucket: "ext-ver".into(),
        prefix: "weights/".into(),
        endpoint: server.endpoint(),
        region: "us-east-1".into(),
        credentials: S3Credentials::new("ak", "sk"),
        read_only: false,
    })
    .unwrap();

    // Pin object at v1.
    let (ref_v1, meta_v1) = ext
        .head_and_pin(7, 1, "weights/shard0.bin")
        .expect("head_and_pin v1");
    assert_eq!(meta_v1.size, 128);
    assert!(matches!(ref_v1.pin, ExternalPin::VersionId(_)));

    // Read first half from v1.
    assert_eq!(
        ext.get_range(7, &ref_v1, 0, 64).expect("first half v1"),
        &v1_data[0..64]
    );

    // External writer overwrites the key with completely different v2 bytes!
    let mut v2_data = vec![b'X'; 64];
    v2_data.extend_from_slice(&[b'Y'; 64]);
    let ref_v2 = ext
        .put_object(7, 1, "weights/shard0.bin", &v2_data)
        .expect("overwrite v2");
    assert_ne!(ref_v1.pin, ref_v2.pin);

    // Reading second half via original v1 pin STILL returns v1's "BBBB..." — zero torn data!
    assert_eq!(
        ext.get_range(7, &ref_v1, 64, 64).expect("second half v1"),
        &v1_data[64..128]
    );

    // Fresh head_and_pin resolves v2 and reads v2's bytes cleanly.
    let (ref_latest, _) = ext
        .head_and_pin(7, 1, "weights/shard0.bin")
        .expect("head_and_pin latest");
    assert_eq!(ref_latest.pin, ref_v2.pin);
    assert_eq!(
        ext.get_range(7, &ref_latest, 0, 128).expect("full v2"),
        v2_data
    );
}

#[test]
fn external_range_store_unversioned_etag_if_match_detects_mid_read_overwrite() {
    let server = MockS3Server::start_with_bucket("ext-unver", false).expect("start mock s3");
    let mut orig_data = vec![b'1'; 64];
    orig_data.extend_from_slice(&[b'2'; 64]);
    server.put_raw_object("ext-unver", "data/file.img", orig_data.clone());

    let ext = ExternalRangeStore::new();
    ext.register_grant(BucketMountGrant {
        tenant_id: 9,
        grant_id: 2,
        bucket: "ext-unver".into(),
        prefix: "data/".into(),
        endpoint: server.endpoint(),
        region: "us-east-1".into(),
        credentials: S3Credentials::new("ak", "sk"),
        read_only: true,
    })
    .unwrap();

    // Unversioned bucket pins by ETag.
    let (obj_ref, meta) = ext
        .head_and_pin(9, 2, "data/file.img")
        .expect("head_and_pin unversioned");
    assert_eq!(meta.size, 128);
    assert!(matches!(obj_ref.pin, ExternalPin::Etag(_)));

    // First half succeeds while ETag matches.
    assert_eq!(
        ext.get_range(9, &obj_ref, 0, 64).expect("first half"),
        &orig_data[0..64]
    );

    // External writer overwrites the unversioned object mid-read with same length, new content!
    let mut overwritten = vec![b'9'; 64];
    overwritten.extend_from_slice(&[b'8'; 64]);
    server.put_raw_object("ext-unver", "data/file.img", overwritten);

    // CRITICAL A:F13 / B:F17 INVARIANT: second half sends `If-Match: <old-etag>`, receives
    // HTTP 412 Precondition Failed, and MUST return ExternalContentChanged — NEVER torn data!
    assert!(matches!(
        ext.get_range(9, &obj_ref, 64, 64),
        Err(BlobError::ExternalContentChanged { ref bucket, ref key, .. })
            if bucket == "ext-unver" && key == "data/file.img"
    ));
    // Zero-length range check on stale ETag also detects change cleanly!
    assert!(matches!(
        ext.get_range(9, &obj_ref, 0, 0),
        Err(BlobError::ExternalContentChanged { .. })
    ));

    // Deleting the bucket object entirely (recreating empty bucket) -> HTTP 404 on pinned read
    // also maps cleanly to ExternalContentChanged!
    server.create_bucket("ext-unver", false);
    assert!(matches!(
        ext.get_range(9, &obj_ref, 0, 64),
        Err(BlobError::ExternalContentChanged { .. })
    ));
    // Unpinned head_and_pin on missing object returns ExternalNotFound.
    assert!(matches!(
        ext.head_and_pin(9, 2, "data/missing.img"),
        Err(BlobError::ExternalNotFound { ref bucket, ref key })
            if bucket == "ext-unver" && key == "data/missing.img"
    ));
}

#[test]
fn memory_store_and_edge_cases_empty_blob_timeout_fallback_and_vhost() {
    // 1. Direct MemoryStore contract & sidecars.
    let mem = MemoryStore::new();
    assert!(mem.is_empty());
    mem.set_clock_offset_ms(-120_000);
    let data = b"in-memory-blob-payload".to_vec();
    let (id, m1) = mem.put_data(&data).expect("mem put");
    assert_eq!(mem.len(), 1);
    assert_eq!(mem.total_bytes(), data.len() as u64);
    assert_eq!(mem.get(&id).unwrap(), data);
    assert_eq!(mem.get_range(&id, 3, 6).unwrap(), b"memory");
    assert!(mem.get_range(&id, data.len() as u64, 0).unwrap().is_empty());
    assert!(matches!(
        mem.get_range(&id, u64::MAX, 4),
        Err(BlobError::OutOfBounds { .. })
    ));

    let (_, manifest) =
        LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).expect("manifest");
    mem.put_leaf_manifest(&id, &manifest).expect("put lm");
    assert_eq!(mem.get_leaf_manifest(&id).expect("get lm"), manifest);

    mem.set_clock_offset_ms(0);
    let (_, m2) = mem.put_data(&data).expect("mem rewrite");
    assert_ne!(m1.version_id, m2.version_id);
    assert!(m2.last_written_unix_ms >= m1.last_written_unix_ms + 100_000);
    assert!(matches!(
        mem.delete(&id, m1.version_id.as_deref()),
        Err(BlobError::VersionMismatch { .. })
    ));
    assert!(mem.delete(&id, m2.version_id.as_deref()).unwrap());
    assert!(mem.is_empty());

    // 2. Empty blob (0 bytes) on S3Store + IO timeout behavior.
    let server = MockS3Server::start_with_bucket("edge-bkt", true).expect("start mock s3");
    let mut cfg = s3_config_for(&server, "edge-bkt", true);
    cfg.io_timeout = Duration::from_millis(80);
    let store = S3Store::new(cfg).expect("store");

    let (empty_id, empty_meta) = store.put_data(b"").expect("put empty blob");
    assert_eq!(empty_meta.size, 0);
    assert!(store.get(&empty_id).expect("get empty").is_empty());
    assert_eq!(store.head(&empty_id).expect("head empty").unwrap().size, 0);
    assert!(
        store
            .get_range(&empty_id, 0, 0)
            .expect("0-len range")
            .is_empty()
    );
    assert!(matches!(
        store.get_range(&empty_id, 0, 1),
        Err(BlobError::OutOfBounds { total: 0, .. })
    ));
    // Non-blob objects under d/ are ignored cleanly by list().
    server.put_raw_object("edge-bkt", "d/not-a-valid-hex-digest", b"ignore".to_vec());
    assert_eq!(store.list(Some(BlobClass::Data)).expect("list").len(), 1);

    // Timeout test when latency exceeds io_timeout.
    server.set_latency(Duration::from_millis(220));
    assert!(matches!(store.get(&empty_id), Err(BlobError::Io(_))));
    server.set_latency(Duration::ZERO);

    // 3. TieredStore fault-tolerant read fallback during primary S3 outage + invalid config checks.
    assert!(matches!(
        TieredStore::new(vec![]),
        Err(BlobError::InvalidConfig(_))
    ));
    let fail_primary = Arc::new(AtomicBool::new(false));
    let primary = Arc::new(
        S3Store::with_transport(
            s3_config_for(&server, "edge-bkt", true),
            Arc::new(ToggleFailTransport {
                inner: PlainHttpTransport::default(),
                fail: Arc::clone(&fail_primary),
            }),
        )
        .unwrap(),
    );
    let backup = Arc::new(MemoryStore::new());
    let (recover_id, _) = backup.put_data(b"recovered-during-outage").unwrap();
    let resilient = TieredStore::new(vec![
        Tier::durable("primary", primary),
        Tier::fallback("backup", backup),
    ])
    .unwrap();
    fail_primary.store(true, Ordering::SeqCst);
    let (recovered, source) = resilient
        .get_with_source(&recover_id)
        .expect("fall through primary outage to backup");
    assert_eq!(recovered, b"recovered-during-outage");
    assert_eq!(source, "backup");

    // 4. Virtual-hosted style request construction (`path_style: false`) via custom transport.
    struct InspectTransport {
        seen_host: std::sync::Mutex<Option<String>>,
        seen_target: std::sync::Mutex<Option<String>>,
    }
    impl HttpTransport for InspectTransport {
        fn send(&self, req: HttpRequest) -> Result<HttpResponse, BlobError> {
            *self.seen_host.lock().unwrap() = Some(req.host_header);
            *self.seen_target.lock().unwrap() = Some(req.target);
            Ok(HttpResponse {
                status: 404,
                reason: "Not Found".into(),
                headers: Vec::new(),
                body: Vec::new(),
            })
        }
    }
    let inspector = Arc::new(InspectTransport {
        seen_host: std::sync::Mutex::new(None),
        seen_target: std::sync::Mutex::new(None),
    });
    let mut vhost_cfg = S3Config::new(
        "https://s3.us-east-1.amazonaws.com",
        "us-east-1",
        "my-rvisor-bucket",
        "ak",
        "sk",
    );
    vhost_cfg.path_style = false;
    let vhost_store = S3Store::with_transport(vhost_cfg, inspector.clone()).unwrap();
    assert_eq!(vhost_store.head(&recover_id).unwrap(), None);
    assert_eq!(
        inspector.seen_host.lock().unwrap().as_deref(),
        Some("my-rvisor-bucket.s3.us-east-1.amazonaws.com")
    );
    let expected_target = format!("/{}", format_key(&recover_id).unwrap());
    assert_eq!(
        inspector.seen_target.lock().unwrap().as_deref(),
        Some(expected_target.as_str())
    );
}

#[test]
fn review_regressions_versioned_list_fallback_delete_pin_verify_and_revoke_race() {
    // 1. Versioned S3Store::list() returns real VersionIds usable directly in conditional delete().
    let server = MockS3Server::start_with_bucket("ver-gc", true).unwrap();
    let s3 = S3Store::new(s3_config_for(&server, "ver-gc", true)).unwrap();
    let (id, put_meta) = s3.put_data(b"versioned-gc-blob").unwrap();
    let listed = s3.list(Some(BlobClass::Data)).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].0, id);
    assert_eq!(listed[0].1.version_id, put_meta.version_id);
    assert!(s3.delete(&id, listed[0].1.version_id.as_deref()).unwrap());
    assert_eq!(s3.head(&id).unwrap(), None);

    // 2. TieredStore::delete() must NOT delete from read-only fallback tiers.
    let cache = Arc::new(MemoryStore::new());
    let durable = Arc::new(MemoryStore::new());
    let fallback = Arc::new(MemoryStore::new());
    let (fb_id, _) = fallback.put_data(b"cross-region-master-copy").unwrap();
    let tiered = TieredStore::new(vec![
        Tier::cache("ram", cache.clone()),
        Tier::durable("local-s3", durable.clone()),
        Tier::fallback("remote-region", fallback.clone()),
    ])
    .unwrap();
    let (_, meta) = tiered.put_data(b"cross-region-master-copy").unwrap();
    assert!(cache.head(&fb_id).unwrap().is_some());
    assert!(durable.head(&fb_id).unwrap().is_some());
    assert!(tiered.delete(&fb_id, meta.version_id.as_deref()).unwrap());
    assert!(cache.head(&fb_id).unwrap().is_none());
    assert!(durable.head(&fb_id).unwrap().is_none());
    assert!(
        fallback.head(&fb_id).unwrap().is_some(),
        "read-only fallback tier must never be deleted by TieredStore::delete"
    );

    // 3. ExternalRangeStore::get_range rejects response with mismatched ETag even if server ignores If-Match.
    struct LyingProxyTransport;
    impl HttpTransport for LyingProxyTransport {
        fn send(&self, _req: HttpRequest) -> Result<HttpResponse, BlobError> {
            Ok(HttpResponse {
                status: 206,
                reason: "Partial Content".into(),
                headers: vec![
                    ("etag".into(), "\"different-etag-v2\"".into()),
                    ("content-range".into(), "bytes 0-3/4".into()),
                ],
                body: b"v2!!".to_vec(),
            })
        }
    }
    let ext = ExternalRangeStore::with_transport(Arc::new(LyingProxyTransport));
    ext.register_grant(BucketMountGrant {
        tenant_id: 77,
        grant_id: 1,
        bucket: "ext-bkt".into(),
        prefix: "data/".into(),
        endpoint: "http://127.0.0.1:9000".into(),
        region: "us-east-1".into(),
        credentials: S3Credentials::new("ak", "sk"),
        read_only: true,
    })
    .unwrap();
    let obj_ref = rvisor_blob::ExternalObjectRef {
        grant_id: 1,
        key: "data/file.bin".into(),
        pin: ExternalPin::Etag("original-etag-v1".into()),
    };
    let err = ext.get_range(77, &obj_ref, 0, 4).unwrap_err();
    assert!(
        matches!(err, BlobError::ExternalContentChanged { .. }),
        "expected ExternalContentChanged on mismatched ETag header, got {err:?}"
    );

    // 4. Concurrent revoke_grant during in-flight get_range_cached must not leave cached bytes behind.
    struct RevokingTransport {
        store: std::sync::Mutex<Option<Arc<ExternalRangeStore>>>,
    }
    impl HttpTransport for RevokingTransport {
        fn send(&self, _req: HttpRequest) -> Result<HttpResponse, BlobError> {
            if let Some(s) = self.store.lock().unwrap().as_ref() {
                s.revoke_grant(88, 2);
            }
            Ok(HttpResponse {
                status: 206,
                reason: "Partial Content".into(),
                headers: vec![
                    ("etag".into(), "\"etag-ok\"".into()),
                    ("content-range".into(), "bytes 0-3/4".into()),
                ],
                body: b"good".to_vec(),
            })
        }
    }
    let transport = Arc::new(RevokingTransport {
        store: std::sync::Mutex::new(None),
    });
    let race_ext = Arc::new(ExternalRangeStore::with_transport(transport.clone()));
    *transport.store.lock().unwrap() = Some(Arc::clone(&race_ext));
    race_ext
        .register_grant(BucketMountGrant {
            tenant_id: 88,
            grant_id: 2,
            bucket: "race-bkt".into(),
            prefix: String::new(),
            endpoint: "http://127.0.0.1:9000".into(),
            region: "us-east-1".into(),
            credentials: S3Credentials::new("ak", "sk"),
            read_only: true,
        })
        .unwrap();
    let race_ref = rvisor_blob::ExternalObjectRef {
        grant_id: 2,
        key: "secret.bin".into(),
        pin: ExternalPin::Etag("etag-ok".into()),
    };
    let bytes = race_ext.get_range_cached(88, &race_ref, 0, 4).unwrap();
    assert_eq!(bytes, b"good");
    assert_eq!(
        race_ext.cache_len(),
        0,
        "revoked grant must not leave stale entries in ExternalRangeStore cache"
    );
}

#[test]
fn s3_admin_copy_object_rustls_and_paginated_listing() {
    use rvisor_blob::{RustlsHttpTransport, decode_pem_certificates};
    use std::sync::atomic::AtomicUsize;

    let server = MockS3Server::start().expect("start mock s3");
    server.set_require_auth(true);
    server.add_credentials(S3Credentials::new("admin-ak", "admin-sk"));

    // RustlsHttpTransport works transparently for http:// requests too.
    let tls_transport = Arc::new(RustlsHttpTransport::default());
    let mut main_cfg = S3Config::new(
        server.endpoint(),
        "us-east-1",
        "admin-bucket",
        "admin-ak",
        "admin-sk",
    );
    main_cfg.prefix = Some("main".into());
    main_cfg.versioned = true;
    let main_store =
        S3Store::with_transport(main_cfg.clone(), tls_transport.clone()).expect("main store");

    // 1. create_bucket (idempotent) + put_bucket_versioning
    main_store.create_bucket().expect("create bucket");
    main_store
        .create_bucket()
        .expect("create bucket idempotent");
    assert_eq!(server.is_bucket_versioned("admin-bucket"), Some(false));
    main_store
        .put_bucket_versioning(true)
        .expect("enable versioning");
    assert_eq!(server.is_bucket_versioned("admin-bucket"), Some(true));

    // 2. get_bucket_lifecycle (404 -> None), put_bucket_lifecycle (with Content-MD5), round-trip
    assert_eq!(
        main_store
            .get_bucket_lifecycle()
            .expect("get empty lifecycle"),
        None
    );
    let lifecycle_xml = r#"<LifecycleConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Rule><ID>expire-staging</ID><Filter><Prefix>staging/</Prefix></Filter><Status>Enabled</Status><Expiration><Days>1</Days></Expiration></Rule></LifecycleConfiguration>"#;
    main_store
        .put_bucket_lifecycle(lifecycle_xml)
        .expect("put lifecycle");
    let got_lc = main_store
        .get_bucket_lifecycle()
        .expect("get lifecycle")
        .expect("lifecycle present");
    assert!(got_lc.contains("expire-staging"));
    assert!(got_lc.contains("staging/"));

    // 3. Server-side CopyObject: verify ZERO request body bytes traverse client
    struct BodyRecordingTransport {
        inner: RustlsHttpTransport,
        last_put_body_len: AtomicUsize,
    }
    impl HttpTransport for BodyRecordingTransport {
        fn send(&self, req: HttpRequest) -> Result<HttpResponse, BlobError> {
            if req.method == "PUT" {
                self.last_put_body_len
                    .store(req.body.len(), Ordering::SeqCst);
            }
            self.inner.send(req)
        }
    }
    let rec_transport = Arc::new(BodyRecordingTransport {
        inner: RustlsHttpTransport::default(),
        last_put_body_len: AtomicUsize::new(usize::MAX),
    });
    let mut staging_cfg = main_cfg.clone();
    staging_cfg.prefix = Some("staging".into());
    let staging_store =
        S3Store::with_transport(staging_cfg, rec_transport.clone()).expect("staging store");

    let payload = vec![0x5Au8; 16 * 1024];
    let (blob_id, m1) = main_store.put_data(&payload).expect("put main");
    assert!(m1.version_id.is_some());

    let copy_meta = staging_store
        .copy_blob_from(&main_store, &blob_id)
        .expect("copy_blob_from");
    assert_eq!(
        rec_transport.last_put_body_len.load(Ordering::SeqCst),
        0,
        "CopyObject must transmit 0 request body bytes"
    );
    assert!(copy_meta.version_id.is_some());
    assert_ne!(copy_meta.version_id, m1.version_id);
    assert_eq!(staging_store.get(&blob_id).expect("get copied"), payload);

    // CopyObject missing source returns BlobError::NotFound
    let missing_id = hash_data(b"missing-copy-src");
    assert!(matches!(
        staging_store.copy_blob_from(&main_store, &missing_id),
        Err(BlobError::NotFound(id)) if id == missing_id
    ));

    // CopyObject missing bucket returns HttpStatus 404 (not NotFound)
    assert!(matches!(
        staging_store.copy_object("no-such-bucket", "d/abc", &blob_id),
        Err(BlobError::HttpStatus { status: 404, .. })
    ));

    // 4. Paginated listing across multiple pages
    for i in 0..5u32 {
        let data = format!("page-blob-{i}").into_bytes();
        main_store.put_data(&data).expect("put paged");
    }
    let mut v2_count = 0usize;
    let v2_stats = main_store
        .list_objects_v2_paginated("main/d/", Some(2), |page| {
            v2_count += page.len();
            Ok(())
        })
        .expect("list_objects_v2_paginated");
    assert_eq!(v2_count, 6);
    assert_eq!(v2_stats.objects, 6);
    assert_eq!(v2_stats.pages, 3);
    assert!(v2_stats.xml_bytes > 0);

    let mut ver_count = 0usize;
    let ver_stats = main_store
        .list_versions_paginated("main/d/", Some(2), |page, _dm| {
            ver_count += page.len();
            Ok(())
        })
        .expect("list_versions_paginated");
    assert_eq!(ver_count, 6);
    assert_eq!(ver_stats.objects, 6);
    assert_eq!(ver_stats.pages, 3);

    // 5. RustlsHttpTransport custom PEM error handling & scheme validation
    assert!(decode_pem_certificates(b"invalid").is_err());
    assert!(
        RustlsHttpTransport::with_custom_root_certs_pem(
            Duration::from_secs(1),
            Duration::from_secs(1),
            b"not-a-cert"
        )
        .is_err()
    );
    assert!(
        RustlsHttpTransport::with_custom_root_certs_der(
            Duration::from_secs(1),
            Duration::from_secs(1),
            Vec::new()
        )
        .is_err()
    );
    let bad_scheme_req = HttpRequest {
        scheme: "ftp".into(),
        method: "GET".into(),
        url_host: "127.0.0.1:80".into(),
        host_header: "127.0.0.1:80".into(),
        target: "/".into(),
        headers: Vec::new(),
        body: Vec::new(),
    };
    assert!(matches!(
        tls_transport.send(bad_scheme_req),
        Err(BlobError::InvalidConfig(_))
    ));
}

#[test]
fn review_pr189_pagination_loop_guard_copy_object_200_error_and_request_validation() {
    use rvisor_blob::RustlsHttpTransport;
    use std::sync::atomic::AtomicUsize;

    struct StaticXmlTransport {
        body: Vec<u8>,
        calls: AtomicUsize,
    }

    impl StaticXmlTransport {
        fn new(xml: &str) -> Arc<Self> {
            Arc::new(Self {
                body: xml.as_bytes().to_vec(),
                calls: AtomicUsize::new(0),
            })
        }
    }

    impl HttpTransport for StaticXmlTransport {
        fn send(&self, _req: HttpRequest) -> Result<HttpResponse, BlobError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            assert!(n < 5, "pagination failed to terminate on repeated marker");
            Ok(HttpResponse {
                status: 200,
                reason: "OK".into(),
                headers: vec![("content-type".into(), "application/xml".into())],
                body: self.body.clone(),
            })
        }
    }

    // 1. Echoing ListObjectsV2 continuation token terminates with InvalidFormat.
    let v2_echo = StaticXmlTransport::new(
        r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult><IsTruncated>true</IsTruncated><NextContinuationToken>stuck-tok</NextContinuationToken></ListBucketResult>"#,
    );
    let mut unv_cfg = S3Config::new("http://127.0.0.1:9", "us-east-1", "bkt", "ak", "sk");
    unv_cfg.versioned = false;
    let v2_store = S3Store::with_transport(unv_cfg, v2_echo.clone()).unwrap();
    assert!(matches!(
        v2_store.list_objects_v2_paginated("d/", Some(100), |_| Ok(())),
        Err(BlobError::InvalidFormat(_))
    ));
    assert_eq!(v2_echo.calls.load(Ordering::SeqCst), 2);
    v2_echo.calls.store(0, Ordering::SeqCst);
    assert!(matches!(
        v2_store.list(Some(BlobClass::Data)),
        Err(BlobError::InvalidFormat(_))
    ));
    assert_eq!(v2_echo.calls.load(Ordering::SeqCst), 2);

    // 2. Echoing ListObjectVersions markers terminate with InvalidFormat.
    let ver_echo = StaticXmlTransport::new(
        r#"<?xml version="1.0" encoding="UTF-8"?><ListVersionsResult><IsTruncated>true</IsTruncated><NextKeyMarker>d/same</NextKeyMarker><NextVersionIdMarker>v-same</NextVersionIdMarker></ListVersionsResult>"#,
    );
    let mut ver_cfg = S3Config::new("http://127.0.0.1:9", "us-east-1", "bkt", "ak", "sk");
    ver_cfg.versioned = true;
    let ver_store = S3Store::with_transport(ver_cfg.clone(), ver_echo.clone()).unwrap();
    assert!(matches!(
        ver_store.list_versions_paginated("d/", Some(100), |_, _| Ok(())),
        Err(BlobError::InvalidFormat(_))
    ));
    assert_eq!(ver_echo.calls.load(Ordering::SeqCst), 2);
    ver_echo.calls.store(0, Ordering::SeqCst);
    assert!(matches!(
        ver_store.list_versions(Some(BlobClass::Data)),
        Err(BlobError::InvalidFormat(_))
    ));
    assert_eq!(ver_echo.calls.load(Ordering::SeqCst), 2);

    // 3. CopyObject HTTP 200 with <Error xmlns="..."> and missing <CopyObjectResult>.
    let dst_id = hash_data(b"copy-target-blob");

    let err_no_such_key = StaticXmlTransport::new(
        r#"<?xml version="1.0" encoding="UTF-8"?><Error xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Code>NoSuchKey</Code><Message>missing</Message></Error>"#,
    );
    let s = S3Store::with_transport(ver_cfg.clone(), err_no_such_key).unwrap();
    assert!(matches!(
        s.copy_object("bkt", "d/missing", &dst_id),
        Err(BlobError::NotFound(id)) if id == dst_id
    ));

    let err_no_such_ver = StaticXmlTransport::new(
        r#"<Error xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Code>NoSuchVersion</Code></Error>"#,
    );
    let s = S3Store::with_transport(ver_cfg.clone(), err_no_such_ver).unwrap();
    assert!(matches!(
        s.copy_object("bkt", "d/missing", &dst_id),
        Err(BlobError::NotFound(id)) if id == dst_id
    ));

    let err_internal = StaticXmlTransport::new(
        r#"<Error xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Code>InternalError</Code><Message>copy failed mid-stream</Message></Error>"#,
    );
    // A transient code under 200 is retried (tests/s3_retry.rs); with retries off it surfaces.
    let s = S3Store::with_transport(ver_cfg.clone().with_max_retries(0), err_internal).unwrap();
    assert!(matches!(
        s.copy_object("bkt", "d/src", &dst_id),
        Err(BlobError::HttpStatus { status: 200, .. })
    ));

    let missing_result = StaticXmlTransport::new(r#"<UnexpectedXml><Ok/></UnexpectedXml>"#);
    let s = S3Store::with_transport(ver_cfg.clone(), missing_result).unwrap();
    assert!(matches!(
        s.copy_object("bkt", "d/src", &dst_id),
        Err(BlobError::InvalidFormat(_))
    ));

    let valid_ns_result = StaticXmlTransport::new(
        r#"<CopyObjectResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><ETag>"0123456789abcdef"</ETag><LastModified>2026-11-29T00:00:00.000Z</LastModified></CopyObjectResult>"#,
    );
    let s = S3Store::with_transport(ver_cfg, valid_ns_result).unwrap();
    let meta = s.copy_object("bkt", "d/src", &dst_id).unwrap();
    assert_eq!(meta.version_id.as_deref(), Some("0123456789abcdef"));

    // 4. Hardened HTTP/1.1 request validation rejects whitespace in method/target/host and
    //    colon/whitespace/empty in header names before opening any socket.
    let base_req = || HttpRequest {
        scheme: "http".into(),
        method: "GET".into(),
        url_host: "127.0.0.1:1".into(),
        host_header: "127.0.0.1:1".into(),
        target: "/bucket/key".into(),
        headers: vec![("x-amz-date".into(), "20261129T000000Z".into())],
        body: Vec::new(),
    };
    let mut bad_reqs = Vec::new();
    for bad_method in ["", "GET POST", "GET\t"] {
        let mut r = base_req();
        r.method = bad_method.into();
        bad_reqs.push(r);
    }
    for bad_target in ["", "/a b", "/a\tb"] {
        let mut r = base_req();
        r.target = bad_target.into();
        bad_reqs.push(r);
    }
    for bad_host in ["", "evil host:80", "evil\thost"] {
        let mut r = base_req();
        r.host_header = bad_host.into();
        bad_reqs.push(r);
    }
    for bad_hdr in ["", "Bad:Name", "Bad Name", "Bad\tName"] {
        let mut r = base_req();
        r.headers.push((bad_hdr.into(), "val".into()));
        bad_reqs.push(r);
    }

    let plain = PlainHttpTransport::default();
    let tls = RustlsHttpTransport::default();
    for bad in bad_reqs {
        assert!(
            matches!(plain.send(bad.clone()), Err(BlobError::InvalidFormat(_))),
            "PlainHttpTransport must reject malformed request: {bad:?}"
        );
        assert!(
            matches!(tls.send(bad.clone()), Err(BlobError::InvalidFormat(_))),
            "RustlsHttpTransport must reject malformed request: {bad:?}"
        );
    }
}

#[test]
fn s3_request_counter_delete_objects_and_purge_prefix() {
    let server = MockS3Server::start().expect("start mock s3");
    server.create_bucket("purge-v", true);
    server.create_bucket("purge-u", false);
    server.create_bucket("purge-misconfigured", true);
    let creds = S3Credentials::new("AKIA_RVISOR_TEST", "secret-key-for-testing-only")
        .with_session_token("sts-session-token");
    server.add_credentials(creds.clone());
    server.set_require_auth(true);

    // (bucket, versioned on the server, versioned in the client config)
    for (bucket, server_versioned, versioned) in [
        ("purge-v", true, true),
        ("purge-u", false, false),
        ("purge-misconfigured", true, false),
    ] {
        let counter = Arc::new(S3RequestCounter::default());
        let store = |prefix: &str, token: &str| {
            let mut cfg = s3_config_for(&server, bucket, versioned);
            cfg.session_token = Some(token.into());
            cfg.prefix = Some(prefix.into());
            S3Store::new(cfg)
                .expect("create S3Store")
                .with_request_counter(counter.clone())
        };
        let run = store("run", "sts-session-token");
        let run_a = store("run/a", "sts-session-token");
        let run_b = store("run/b", "sts-session-token");
        let keep = store("keep", "sts-session-token");

        let ids: Vec<_> = (0u32..2203)
            .map(|i| {
                let target = if i % 2 == 0 { &run_a } else { &run_b };
                target.put_data(&i.to_le_bytes()).expect("put").0
            })
            .collect();
        for &id in &ids[..10] {
            run_a.put(&id, b"overwrite").expect("overwrite");
        }
        keep.put_data(b"keep-1").expect("put keep");
        keep.put_data(b"keep-2").expect("put keep");
        let before = counter.snapshot();
        assert_eq!(before.get(S3Api::PutObject), 2203 + 10 + 2);
        assert_eq!(before.total(), 2215, "only PutObject issued so far");

        // A scoped store cannot reach its sibling: relative keys resolve under its own prefix.
        let b_key = format_key(&ids[11]).unwrap();
        run_a
            .delete_objects(&[(b_key.clone(), None)])
            .expect("delete_objects");
        assert!(
            run_a
                .delete_objects(&[(format!("../b/{b_key}"), None)])
                .is_err()
        );
        assert!(run_b.head(&ids[11]).expect("head").is_some());

        let a_entries = if server_versioned {
            1102 + 10
        } else {
            1102 + 5
        };
        let mark = counter.snapshot();
        assert_eq!(run_a.purge_prefix("").expect("purge run/a"), a_entries);
        let delta = counter.snapshot().since(&mark);
        assert_eq!(delta.get(S3Api::DeleteObjects), 2, "1000 + remainder");
        assert_eq!(
            delta.get(S3Api::ListObjectVersions),
            3,
            "two full pages + final empty page"
        );
        assert_eq!(delta.total(), 5);
        assert_eq!(run_b.list(None).expect("list b").len(), 1101);

        assert_eq!(run.purge_prefix("").expect("purge run"), 1101);
        let ver = run
            .list_versions_paginated("run/", None, |_, _| Ok(()))
            .expect("list versions");
        assert_eq!((ver.objects, ver.delete_markers), (0, 0));
        assert_eq!(keep.list(None).expect("list keep").len(), 2);
        assert_eq!(keep.purge_prefix("").expect("purge keep"), 2);

        let unscoped = store("", "sts-session-token");
        assert!(matches!(
            unscoped.purge_prefix("/"),
            Err(BlobError::InvalidConfig(_))
        ));
        let wrong_token = store("run/a", "stale-token");
        match wrong_token.delete_objects(&[("x".into(), None)]) {
            Err(BlobError::HttpStatus {
                status: 403,
                message,
            }) => {
                assert!(
                    message.ends_with(")") && !message.contains('<'),
                    "{message}"
                );
            }
            other => panic!("expected 403, got {other:?}"),
        }
    }
}

#[test]
fn s3_config_aws_addressing_and_delete_objects_request_shape() {
    struct Capture(std::sync::Mutex<Vec<HttpRequest>>);
    impl HttpTransport for Capture {
        fn send(&self, req: HttpRequest) -> Result<HttpResponse, BlobError> {
            self.0.lock().unwrap().push(req);
            Ok(HttpResponse {
                status: 200,
                reason: "OK".into(),
                headers: vec![("content-length".into(), "0".into())],
                body: Vec::new(),
            })
        }
    }
    let header = |req: &HttpRequest, name: &str| {
        req.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    let id = hash_data(b"aws-shape");
    let key = format_key(&id).unwrap();

    for (bucket, url_host, host, target) in [
        (
            "rvisor-bench",
            "rvisor-bench.s3.eu-west-2.amazonaws.com:443",
            "rvisor-bench.s3.eu-west-2.amazonaws.com",
            format!("/p/{key}"),
        ),
        (
            "rvisor.bench",
            "s3.eu-west-2.amazonaws.com:443",
            "s3.eu-west-2.amazonaws.com",
            format!("/rvisor.bench/p/{key}"),
        ),
    ] {
        let capture = Arc::new(Capture(std::sync::Mutex::new(Vec::new())));
        let mut cfg = S3Config::aws("eu-west-2", bucket, "AKIDEXAMPLE", "secret");
        cfg.session_token = Some("session-token".into());
        cfg.prefix = Some("p".into());
        let store = S3Store::with_transport(cfg, capture.clone()).expect("aws store");
        store.head(&id).expect("head");
        store
            .delete_objects(&[("a&b".into(), Some("v1".into())), ("c".into(), None)])
            .expect("delete_objects");

        let reqs = capture.0.lock().unwrap();
        let head = &reqs[0];
        assert_eq!(head.scheme, "https");
        assert_eq!(head.method, "HEAD");
        assert_eq!(head.url_host, url_host);
        assert_eq!(head.host_header, host);
        assert_eq!(head.target, target);
        assert_eq!(
            header(head, "x-amz-security-token").as_deref(),
            Some("session-token")
        );
        let auth = header(head, "authorization").unwrap();
        assert!(auth.contains("/eu-west-2/s3/aws4_request"));
        assert!(
            auth.contains(
                "SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-security-token"
            )
        );

        let del = &reqs[1];
        assert_eq!(del.method, "POST");
        assert!(del.target.ends_with("?delete="));
        assert!(header(del, "content-md5").is_some());
        let body = String::from_utf8(del.body.clone()).unwrap();
        assert!(body.contains("<Quiet>true</Quiet>"));
        assert!(body.contains("<Object><Key>p/a&amp;b</Key><VersionId>v1</VersionId></Object>"));
        assert!(body.contains("<Object><Key>p/c</Key></Object>"));
        assert_eq!(
            store.request_counter().snapshot().get(S3Api::DeleteObjects),
            1
        );
        assert_eq!(store.request_counter().snapshot().get(S3Api::HeadObject), 1);
    }
}

#[test]
fn s3_purge_and_delete_objects_never_leave_the_store_prefix() {
    let server = MockS3Server::start().expect("start mock s3");
    let outside = [
        "run-10/d/x",
        "run-1x/d/x",
        "run-1.bak/d/x",
        "run-1",
        "run-/d/x",
        "run/d/x",
        "Run-1/d/x",
        "a/run-1/d/x",
        "0/d/x",
        "d/x",
    ];
    let inside = [
        "run-1/d/x",
        "run-1/d/y",
        "run-1/sub/d/z",
        "run-1/../run-10/d/x",
    ];
    let mut cases = 0;
    for versioned in [true, false] {
        for spelling in ["run-1", "run-1/", "/run-1//"] {
            let bucket = format!("scope-{cases}");
            cases += 1;
            server.create_bucket(bucket.as_str(), versioned);
            for key in outside.iter().chain(&inside) {
                server
                    .put_raw_object(&bucket, *key, key.as_bytes().to_vec())
                    .expect("bucket exists");
            }
            let store = |prefix: &str| {
                let mut cfg = s3_config_for(&server, &bucket, versioned);
                cfg.prefix = Some(prefix.into());
                S3Store::new(cfg).expect("create S3Store")
            };
            let bucket_keys = || {
                let mut keys = Vec::new();
                store("")
                    .list_versions_paginated("", None, |page, markers| {
                        assert_eq!(markers, 0);
                        keys.extend(page.iter().map(|(k, _, _)| k.clone()));
                        Ok(())
                    })
                    .expect("list bucket");
                keys.sort();
                keys
            };
            let sorted = |keys: &[&str]| {
                let mut keys: Vec<String> = keys.iter().map(|k| (*k).to_owned()).collect();
                keys.sort();
                keys
            };
            let everything = sorted(&[&outside[..], &inside[..]].concat());
            assert_eq!(bucket_keys(), everything);

            // Anything that could name a key outside the prefix is refused before a request.
            let scoped = store(spelling);
            assert_eq!(scoped.prefix(), "run-1/");
            for bad in [
                "..",
                "../run-10",
                "../run-10/",
                "../run-10/d/x",
                "sub/../../run-10/",
                "/",
                "//",
                "/run-10/",
                "./",
                "d//x",
                "..%2Frun-10/",
                "d\\..\\x",
            ] {
                assert!(scoped.purge_prefix(bad).is_err(), "purge_prefix({bad:?})");
                let batch = [("d/x".to_owned(), None), (bad.to_owned(), None)];
                assert!(
                    scoped.delete_objects(&batch).is_err(),
                    "delete_objects({bad:?})"
                );
            }
            assert!(scoped.delete_objects(&[(String::new(), None)]).is_err());
            assert_eq!(scoped.request_counter().snapshot().total(), 0);

            // A store without a prefix never purges, whatever it is asked for.
            for unscoped in ["", "/", "//"] {
                let unscoped = store(unscoped);
                for prefix in ["", "/", "r", "run-1", "run-1/", "run-1/d/"] {
                    assert!(matches!(
                        unscoped.purge_prefix(prefix),
                        Err(BlobError::InvalidConfig(_))
                    ));
                }
                let traversal = [("run-1/../run-10/d/x".to_owned(), None)];
                assert!(unscoped.delete_objects(&traversal).is_err());
                assert_eq!(unscoped.request_counter().snapshot().total(), 0);
            }
            assert_eq!(bucket_keys(), everything);

            // Relative keys land under the prefix: "0/d/x" is run-1/0/d/x, never run-10/d/x.
            scoped
                .delete_objects(&[("d/x".into(), None), ("0/d/x".into(), None)])
                .expect("delete_objects");
            let mut left = everything.clone();
            left.retain(|k| k != "run-1/d/x");
            assert_eq!(bucket_keys(), left);

            assert_eq!(scoped.purge_prefix("sub/").expect("purge sub/"), 1);
            left.retain(|k| k != "run-1/sub/d/z");
            assert_eq!(bucket_keys(), left);

            assert_eq!(scoped.purge_prefix("").expect("purge run-1/"), 2);
            assert_eq!(bucket_keys(), sorted(&outside));
            for key in outside {
                assert_eq!(server.version_count(&bucket, key), 1, "{key}");
            }
            assert_eq!(scoped.purge_prefix("").expect("purge again"), 0);
        }
    }
}

#[test]
fn s3_purge_prefix_refuses_a_listing_that_strays_outside_the_prefix() {
    struct StrayListing(std::sync::Mutex<Vec<String>>);
    impl HttpTransport for StrayListing {
        fn send(&self, req: HttpRequest) -> Result<HttpResponse, BlobError> {
            self.0.lock().unwrap().push(req.method);
            let version = |key: &str| {
                format!("<Version><Key>{key}</Key><VersionId>null</VersionId></Version>")
            };
            Ok(HttpResponse {
                status: 200,
                reason: "OK".into(),
                headers: Vec::new(),
                body: format!(
                    "<ListVersionsResult>{}{}</ListVersionsResult>",
                    version("run-1/d/x"),
                    version("run-10/d/x")
                )
                .into_bytes(),
            })
        }
    }
    let transport = Arc::new(StrayListing(std::sync::Mutex::new(Vec::new())));
    let mut cfg = S3Config::aws("eu-west-2", "rvisor-bench", "AKIDEXAMPLE", "secret");
    cfg.prefix = Some("run-1".into());
    let store = S3Store::with_transport(cfg, transport.clone()).expect("store");
    assert!(matches!(
        store.purge_prefix(""),
        Err(BlobError::InvalidFormat(_))
    ));
    assert_eq!(*transport.0.lock().unwrap(), ["GET"], "nothing was deleted");
}

#[test]
fn s3_credentials_never_reach_debug_or_error_text() {
    const SECRETS: [&str; 3] = [
        "AKIDLEAKCANARY",
        "SecretKeyLeakCanary",
        "SessionTokenLeakCanary",
    ];
    const BODY_ONLY: [&str; 3] = ["RequestIdCanary", "HostIdCanary", "canary-bucket.s3"];
    let assert_clean = |what: &str, text: String, forbidden: &[&str]| {
        for needle in forbidden {
            assert!(!text.contains(needle), "{what} leaks {needle}: {text}");
        }
    };

    /// Answers every request the way AWS rejects a bad key, and keeps what it was sent.
    struct Reject(std::sync::Mutex<Vec<HttpRequest>>);
    impl HttpTransport for Reject {
        fn send(&self, req: HttpRequest) -> Result<HttpResponse, BlobError> {
            let body = if req.method == "HEAD" {
                String::new()
            } else {
                format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>InvalidAccessKeyId</Code>\
                     <Message>The AWS Access Key Id you provided does not exist in our records.</Message>\
                     <AWSAccessKeyId>{}</AWSAccessKeyId><RequestId>RequestIdCanary</RequestId>\
                     <HostId>HostIdCanary</HostId><Endpoint>canary-bucket.s3.amazonaws.com</Endpoint></Error>",
                    SECRETS[0]
                )
            };
            self.0.lock().unwrap().push(req);
            Ok(HttpResponse {
                status: 403,
                reason: "Forbidden".into(),
                headers: Vec::new(),
                body: body.into_bytes(),
            })
        }
    }

    let transport = Arc::new(Reject(std::sync::Mutex::new(Vec::new())));
    let mut cfg = S3Config::aws("eu-west-2", "rvisor-bench", SECRETS[0], SECRETS[1]);
    cfg.session_token = Some(SECRETS[2].into());
    cfg.prefix = Some("run-1".into());
    cfg.versioned = true;
    assert_clean("S3Config", format!("{cfg:?}"), &SECRETS);
    let store = S3Store::with_transport(cfg, transport.clone()).expect("store");
    assert_clean("S3Store", format!("{store:?}"), &SECRETS);

    let id = hash_data(b"leak-canary");
    let errors: Vec<(&str, BlobError)> = vec![
        ("put", store.put(&id, b"x").unwrap_err()),
        ("get", store.get(&id).unwrap_err()),
        ("get_range", store.get_range(&id, 0, 1).unwrap_err()),
        ("head", store.head(&id).unwrap_err()),
        ("delete", store.delete(&id, Some("v1")).unwrap_err()),
        ("list", store.list(None).unwrap_err()),
        ("list_versions", store.list_versions(None).unwrap_err()),
        (
            "list_objects_v2_paginated",
            store
                .list_objects_v2_paginated("run-1/", None, |_| Ok(()))
                .unwrap_err(),
        ),
        (
            "list_versions_paginated",
            store
                .list_versions_paginated("run-1/", None, |_, _| Ok(()))
                .unwrap_err(),
        ),
        (
            "copy_object",
            store.copy_object("src-bucket", "k", &id).unwrap_err(),
        ),
        (
            "delete_objects",
            store.delete_objects(&[("k".into(), None)]).unwrap_err(),
        ),
        ("purge_prefix", store.purge_prefix("").unwrap_err()),
        ("create_bucket", store.create_bucket().unwrap_err()),
        (
            "put_bucket_versioning",
            store.put_bucket_versioning(true).unwrap_err(),
        ),
        (
            "put_bucket_lifecycle",
            store.put_bucket_lifecycle("<x/>").unwrap_err(),
        ),
        (
            "get_bucket_lifecycle",
            store.get_bucket_lifecycle().unwrap_err(),
        ),
    ];
    let forbidden = [&SECRETS[..], &BODY_ONLY[..]].concat();
    for (what, err) in errors {
        assert!(
            matches!(err, BlobError::HttpStatus { status: 403, .. }),
            "{what}: {err:?}"
        );
        assert_clean(what, format!("{err} {err:?}"), &forbidden);
    }

    let sent = transport.0.lock().unwrap();
    assert!(sent.len() >= 16);
    for req in sent.iter() {
        let raw: String = req
            .headers
            .iter()
            .map(|(k, v)| format!("{k}:{v}\n"))
            .collect();
        assert!(raw.contains(SECRETS[0]) && raw.contains(SECRETS[2]));
        let dbg = format!("{req:?}");
        assert_clean("HttpRequest", dbg.clone(), &SECRETS);
        assert!(dbg.contains("x-amz-date") && dbg.contains("[REDACTED]"));
    }

    let creds = S3Credentials::new(SECRETS[0], SECRETS[1]).with_session_token(SECRETS[2]);
    let request = SigV4Request {
        method: "GET",
        canonical_path: "/k",
        query: &[],
        host: "rvisor-bench.s3.eu-west-2.amazonaws.com",
        extra_headers: &[],
        payload: b"",
        region: "eu-west-2",
        service: "s3",
        credentials: &creds,
        amz_date: "20261129T000000Z",
    };
    assert_clean("SigV4Request", format!("{request:?}"), &SECRETS);
    let signed = sign_request(&request);
    assert!(signed.authorization.contains(SECRETS[0]));
    assert!(signed.canonical_request.contains(SECRETS[2]));
    assert_clean("SignedHeaders", format!("{signed:?}"), &SECRETS);
}
