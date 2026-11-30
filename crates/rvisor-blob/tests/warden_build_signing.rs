#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicUsize, Ordering};

use ring::rand::SystemRandom;
use ring::signature::Ed25519KeyPair;
use rvisor_blob::split::{
    BlobSlice, ED25519_PUBLIC_KEY_LEN, ED25519_SIGNATURE_LEN, MAX_WARDEN_BUILD_CHUNKS,
    WARDEN_BUILD_MAGIC, WARDEN_BUILD_SIG_DOMAIN, WARDEN_BUILD_VERSION, WardenBuildManifest,
    WardenBuildMetadata, WardenBuildSigner, WardenBuildTrustStore, fetch_and_verify_warden_build,
    package_signed_warden_build, verify_warden_build_manifest,
};
use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, IndexEnvelope, IndexKind, MemoryStore,
    hash_data,
};

fn sample_meta() -> WardenBuildMetadata {
    WardenBuildMetadata {
        build_version: "0.9.0-rc1+git.abcdef12".to_owned(),
        target_arch: "aarch64-unknown-linux-musl".to_owned(),
        min_schema_epoch: 3,
        max_schema_epoch: 7,
    }
}

fn make_deterministic_binary(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i.wrapping_mul(131).wrapping_add(17)) & 0xff) as u8)
        .collect()
}

fn resign_and_store(
    store: &MemoryStore,
    manifest: &mut WardenBuildManifest,
    signer: &WardenBuildSigner,
    kind: IndexKind,
    refs: Vec<BlobId>,
) -> BlobId {
    let unsigned = manifest.encode_unsigned().expect("encode_unsigned");
    manifest.signature = signer.sign_manifest_payload(&unsigned);
    let payload = manifest.encode().expect("encode");
    let env = IndexEnvelope::new(kind, refs, payload);
    let (id, _) = store.put_index(&env).expect("put_index");
    id
}

fn store_with_raw_payload(
    store: &MemoryStore,
    kind: IndexKind,
    refs: Vec<BlobId>,
    payload: Vec<u8>,
) -> BlobId {
    let env = IndexEnvelope::new(kind, refs, payload);
    let (id, _) = store.put_index(&env).expect("put_index");
    id
}

#[test]
fn multi_chunk_round_trip_and_ref_deduplication() {
    let store = MemoryStore::new();
    let signer = WardenBuildSigner::generate("release-key-2026").expect("generate signer");
    let mut trust = WardenBuildTrustStore::new();
    trust
        .add_key(signer.key_id(), signer.public_key())
        .expect("add_key");

    // 10_000 bytes with cap = 4096 -> 3 chunks: 4096, 4096, 1808.
    let binary = make_deterministic_binary(10_000);
    let (build_id, manifest) =
        package_signed_warden_build(&store, &binary, sample_meta(), 4096, &signer)
            .expect("package");

    assert_eq!(build_id.tag.class(), BlobClass::Index);
    assert_eq!(manifest.version, WARDEN_BUILD_VERSION);
    assert_eq!(manifest.binary_len, 10_000);
    assert_eq!(manifest.chunk_cap, 4096);
    assert_eq!(manifest.chunks.len(), 3);
    assert_eq!(manifest.chunks[0].len, 4096);
    assert_eq!(manifest.chunks[1].len, 4096);
    assert_eq!(manifest.chunks[2].len, 1808);
    assert!(manifest.chunks.iter().all(|c| c.offset == 0));

    let verified_manifest =
        verify_warden_build_manifest(&store, &build_id, &trust).expect("verify manifest");
    assert_eq!(verified_manifest, manifest);

    let (fetched_manifest, reassembled) =
        fetch_and_verify_warden_build(&store, &build_id, &trust, 10_000).expect("fetch build");
    assert_eq!(fetched_manifest, manifest);
    assert_eq!(reassembled, binary);

    // Repeating chunks: two identical 4096-byte chunks + distinct 1808-byte tail -> 2 unique refs.
    let repeated_chunk = vec![0xA5u8; 4096];
    let tail_chunk = vec![0x5Au8; 1808];
    let mut repeated_binary = Vec::with_capacity(10_000);
    repeated_binary.extend_from_slice(&repeated_chunk);
    repeated_binary.extend_from_slice(&repeated_chunk);
    repeated_binary.extend_from_slice(&tail_chunk);

    let (dedup_build_id, dedup_manifest) =
        package_signed_warden_build(&store, &repeated_binary, sample_meta(), 4096, &signer)
            .expect("package dedup");
    assert_eq!(dedup_manifest.chunks.len(), 3);
    assert_eq!(
        dedup_manifest.chunks[0].blob_id,
        dedup_manifest.chunks[1].blob_id
    );
    assert_ne!(
        dedup_manifest.chunks[0].blob_id,
        dedup_manifest.chunks[2].blob_id
    );

    let env = store.get_index(&dedup_build_id).expect("get_index");
    assert_eq!(env.kind, IndexKind::BuildIndex);
    assert_eq!(
        env.refs,
        vec![
            dedup_manifest.chunks[0].blob_id,
            dedup_manifest.chunks[2].blob_id,
        ]
    );

    let (_, reassembled_dedup) =
        fetch_and_verify_warden_build(&store, &dedup_build_id, &trust, 10_000)
            .expect("fetch dedup");
    assert_eq!(reassembled_dedup, repeated_binary);
}

#[test]
fn key_rotation_and_revocation() {
    let store = MemoryStore::new();
    let signer_v1 = WardenBuildSigner::generate("key-v1").expect("signer v1");
    let signer_v2 = WardenBuildSigner::generate("key-v2").expect("signer v2");

    let mut trust = WardenBuildTrustStore::new();
    trust
        .add_key(signer_v1.key_id(), signer_v1.public_key())
        .expect("add v1");
    trust
        .add_key(signer_v2.key_id(), signer_v2.public_key())
        .expect("add v2");

    assert_eq!(trust.get_key("key-v1"), Some(&signer_v1.public_key()));
    assert_eq!(trust.get_key("key-v2"), Some(&signer_v2.public_key()));
    assert_eq!(trust.get_key("key-unknown"), None);

    let binary = make_deterministic_binary(6000);
    let (id_v1, _) = package_signed_warden_build(&store, &binary, sample_meta(), 4096, &signer_v1)
        .expect("package v1");
    let (id_v2, _) = package_signed_warden_build(&store, &binary, sample_meta(), 4096, &signer_v2)
        .expect("package v2");

    // Both pass while both keys are trusted.
    verify_warden_build_manifest(&store, &id_v1, &trust).expect("v1 passes");
    verify_warden_build_manifest(&store, &id_v2, &trust).expect("v2 passes");

    // Revoke key-v1 -> v1 rejected, v2 still passes.
    assert!(trust.revoke_key("key-v1"));
    assert!(!trust.revoke_key("key-v1"));
    assert_eq!(trust.get_key("key-v1"), None);

    let err = verify_warden_build_manifest(&store, &id_v1, &trust).unwrap_err();
    assert!(
        matches!(err, BlobError::Unauthorized(_)),
        "expected Unauthorized after revocation, got {err:?}"
    );

    let (_, reassembled_v2) =
        fetch_and_verify_warden_build(&store, &id_v2, &trust, 6000).expect("v2 still passes");
    assert_eq!(reassembled_v2, binary);
}

#[test]
fn signer_from_pkcs8_and_debug_redacts_secret() {
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("generate pkcs8");
    let signer = WardenBuildSigner::from_pkcs8("pkcs8-key", pkcs8.as_ref()).expect("from_pkcs8");
    assert_eq!(signer.key_id(), "pkcs8-key");
    assert_eq!(signer.public_key().len(), ED25519_PUBLIC_KEY_LEN);

    let debug_str = format!("{signer:?}");
    assert!(debug_str.contains("pkcs8-key"));
    assert!(debug_str.contains("<redacted>"));

    // Invalid PKCS#8 bytes are rejected.
    assert!(matches!(
        WardenBuildSigner::from_pkcs8("bad-key", b"not-a-pkcs8-der"),
        Err(BlobError::InvalidConfig(_))
    ));
}

#[test]
fn tamper_detection_signature_and_manifest_fields() {
    let store = MemoryStore::new();
    let signer = WardenBuildSigner::generate("prod-key").expect("signer");
    let mut trust = WardenBuildTrustStore::new();
    trust
        .add_key(signer.key_id(), signer.public_key())
        .expect("add_key");

    let binary = make_deterministic_binary(9000);
    let (build_id, orig_manifest) =
        package_signed_warden_build(&store, &binary, sample_meta(), 4096, &signer)
            .expect("package");
    let orig_env = store.get_index(&build_id).expect("get_index");

    // 1. Flipped signature bit.
    {
        let mut tampered = orig_manifest.clone();
        tampered.signature[0] ^= 0x01;
        let bad_id = store_with_raw_payload(
            &store,
            IndexKind::BuildIndex,
            orig_env.refs.clone(),
            tampered.encode().expect("encode"),
        );
        assert!(matches!(
            verify_warden_build_manifest(&store, &bad_id, &trust),
            Err(BlobError::Unauthorized(_))
        ));
    }

    // 2. Tampered build_version (re-encoded without re-signing).
    {
        let mut tampered = orig_manifest.clone();
        tampered.build_version = "0.9.1-tampered".to_owned();
        let bad_id = store_with_raw_payload(
            &store,
            IndexKind::BuildIndex,
            orig_env.refs.clone(),
            tampered.encode().expect("encode"),
        );
        assert!(matches!(
            verify_warden_build_manifest(&store, &bad_id, &trust),
            Err(BlobError::Unauthorized(_))
        ));
    }

    // 3. Tampered target_arch.
    {
        let mut tampered = orig_manifest.clone();
        tampered.target_arch = "x86_64-unknown-linux-musl".to_owned();
        let bad_id = store_with_raw_payload(
            &store,
            IndexKind::BuildIndex,
            orig_env.refs.clone(),
            tampered.encode().expect("encode"),
        );
        assert!(matches!(
            verify_warden_build_manifest(&store, &bad_id, &trust),
            Err(BlobError::Unauthorized(_))
        ));
    }

    // 4. Tampered min_schema_epoch.
    {
        let mut tampered = orig_manifest.clone();
        tampered.min_schema_epoch = 4;
        let bad_id = store_with_raw_payload(
            &store,
            IndexKind::BuildIndex,
            orig_env.refs.clone(),
            tampered.encode().expect("encode"),
        );
        assert!(matches!(
            verify_warden_build_manifest(&store, &bad_id, &trust),
            Err(BlobError::Unauthorized(_))
        ));
    }

    // 5. Tampered max_schema_epoch.
    {
        let mut tampered = orig_manifest.clone();
        tampered.max_schema_epoch = 8;
        let bad_id = store_with_raw_payload(
            &store,
            IndexKind::BuildIndex,
            orig_env.refs.clone(),
            tampered.encode().expect("encode"),
        );
        assert!(matches!(
            verify_warden_build_manifest(&store, &bad_id, &trust),
            Err(BlobError::Unauthorized(_))
        ));
    }

    // 6. Tampered binary_sha256.
    {
        let mut tampered = orig_manifest.clone();
        tampered.binary_sha256[31] ^= 0xff;
        let bad_id = store_with_raw_payload(
            &store,
            IndexKind::BuildIndex,
            orig_env.refs.clone(),
            tampered.encode().expect("encode"),
        );
        assert!(matches!(
            verify_warden_build_manifest(&store, &bad_id, &trust),
            Err(BlobError::Unauthorized(_))
        ));
    }

    // 7. Tampered signer_key_id (pointing to another trusted key).
    {
        let other_signer = WardenBuildSigner::generate("other-key").expect("other");
        trust
            .add_key(other_signer.key_id(), other_signer.public_key())
            .expect("add other");
        let mut tampered = orig_manifest.clone();
        tampered.signer_key_id = "other-key".to_owned();
        let bad_id = store_with_raw_payload(
            &store,
            IndexKind::BuildIndex,
            orig_env.refs.clone(),
            tampered.encode().expect("encode"),
        );
        assert!(matches!(
            verify_warden_build_manifest(&store, &bad_id, &trust),
            Err(BlobError::Unauthorized(_))
        ));
    }

    // 8. Unknown signer_key_id (even with valid signature from untrusted key).
    {
        let rogue = WardenBuildSigner::generate("rogue-key").expect("rogue");
        let (rogue_id, _) =
            package_signed_warden_build(&store, &binary, sample_meta(), 4096, &rogue)
                .expect("package rogue");
        assert!(matches!(
            verify_warden_build_manifest(&store, &rogue_id, &trust),
            Err(BlobError::Unauthorized(_))
        ));
    }
}

#[test]
fn tamper_detection_store_corruption_envelope_and_wire_errors() {
    let store = MemoryStore::new();
    let signer = WardenBuildSigner::generate("prod-key").expect("signer");
    let mut trust = WardenBuildTrustStore::new();
    trust
        .add_key(signer.key_id(), signer.public_key())
        .expect("add_key");

    let binary = make_deterministic_binary(9000);
    let (build_id, orig_manifest) =
        package_signed_warden_build(&store, &binary, sample_meta(), 4096, &signer)
            .expect("package");
    let orig_env = store.get_index(&build_id).expect("get_index");

    // 1. Wrong IndexKind (Manifest instead of BuildIndex).
    {
        let mut m = orig_manifest.clone();
        let bad_id = resign_and_store(
            &store,
            &mut m,
            &signer,
            IndexKind::Manifest,
            orig_env.refs.clone(),
        );
        assert!(matches!(
            verify_warden_build_manifest(&store, &bad_id, &trust),
            Err(BlobError::InvalidFormat(_))
        ));
    }

    // 2. Missing chunk in IndexEnvelope::refs.
    {
        let mut m = orig_manifest.clone();
        let mut short_refs = orig_env.refs.clone();
        short_refs.pop();
        let bad_id = resign_and_store(&store, &mut m, &signer, IndexKind::BuildIndex, short_refs);
        assert!(matches!(
            verify_warden_build_manifest(&store, &bad_id, &trust),
            Err(BlobError::InvalidFormat(_))
        ));
    }

    // 3. Extra unreferenced blob in IndexEnvelope::refs.
    {
        let mut m = orig_manifest.clone();
        let mut extra_refs = orig_env.refs.clone();
        extra_refs.push(hash_data(b"dangling-extra-blob"));
        let bad_id = resign_and_store(&store, &mut m, &signer, IndexKind::BuildIndex, extra_refs);
        assert!(matches!(
            verify_warden_build_manifest(&store, &bad_id, &trust),
            Err(BlobError::InvalidFormat(_))
        ));
    }

    // 3b. Re-wrapping legitimately signed payload with duplicate IndexEnvelope::refs.
    {
        let mut dup_refs = orig_env.refs.clone();
        dup_refs.push(orig_env.refs[0]);
        let bad_id = store_with_raw_payload(
            &store,
            IndexKind::BuildIndex,
            dup_refs,
            orig_env.payload.clone(),
        );
        assert!(matches!(
            verify_warden_build_manifest(&store, &bad_id, &trust),
            Err(BlobError::InvalidFormat(_))
        ));
    }

    // 3c. Re-wrapping legitimately signed payload with reordered IndexEnvelope::refs.
    {
        let mut reordered_refs = orig_env.refs.clone();
        assert!(reordered_refs.len() >= 2);
        reordered_refs.swap(0, 1);
        let bad_id = store_with_raw_payload(
            &store,
            IndexKind::BuildIndex,
            reordered_refs,
            orig_env.payload.clone(),
        );
        assert!(matches!(
            verify_warden_build_manifest(&store, &bad_id, &trust),
            Err(BlobError::InvalidFormat(_))
        ));
    }

    // 4. Trailing garbage bytes after signature.
    {
        let mut payload = orig_manifest.encode().expect("encode");
        payload.push(0x42);
        let bad_id = store_with_raw_payload(
            &store,
            IndexKind::BuildIndex,
            orig_env.refs.clone(),
            payload,
        );
        assert!(matches!(
            verify_warden_build_manifest(&store, &bad_id, &trust),
            Err(BlobError::InvalidFormat(_))
        ));
    }

    // 5. Passing a Data BlobId as build_index_id.
    {
        let data_id = orig_manifest.chunks[0].blob_id;
        assert!(matches!(
            verify_warden_build_manifest(&store, &data_id, &trust),
            Err(BlobError::InvalidBlobClass {
                expected: BlobClass::Index,
                actual: BlobClass::Data,
            })
        ));
    }

    // 6. max_binary_bytes exceeded (rejected before fetching chunks).
    {
        assert!(matches!(
            fetch_and_verify_warden_build(&store, &build_id, &trust, 8999),
            Err(BlobError::OutOfBounds {
                offset: 0,
                len: 9000,
                total: 8999,
            })
        ));
    }

    // 7. Tampered chunk bytes in MemoryStore (overwriting blob under existing BlobId).
    {
        let corrupt_store = MemoryStore::new();
        let (cid, cmanifest) =
            package_signed_warden_build(&corrupt_store, &binary, sample_meta(), 4096, &signer)
                .expect("package");
        let chunk_id = cmanifest.chunks[1].blob_id;
        let mut chunk_bytes = corrupt_store.get(&chunk_id).expect("get chunk");
        chunk_bytes[0] ^= 0xff;
        corrupt_store
            .put(&chunk_id, &chunk_bytes)
            .expect("overwrite chunk");

        assert!(matches!(
            fetch_and_verify_warden_build(&corrupt_store, &cid, &trust, 9000),
            Err(BlobError::BlobIdMismatch { .. })
        ));
    }

    // 8. Tampered index bytes in MemoryStore (overwriting index under existing BlobId).
    {
        let corrupt_store = MemoryStore::new();
        let (cid, _) =
            package_signed_warden_build(&corrupt_store, &binary, sample_meta(), 4096, &signer)
                .expect("package");
        let mut raw_index = corrupt_store.get(&cid).expect("get index");
        let last = raw_index.len() - 1;
        raw_index[last] ^= 0x01;
        corrupt_store
            .put(&cid, &raw_index)
            .expect("overwrite index");

        assert!(matches!(
            verify_warden_build_manifest(&corrupt_store, &cid, &trust),
            Err(BlobError::BlobIdMismatch { .. })
        ));
    }

    // 9. Signed manifest whose binary_sha256 disagrees with the actual chunks.
    {
        let mut m = orig_manifest.clone();
        m.binary_sha256[0] ^= 0x80;
        let bad_sha_id = resign_and_store(
            &store,
            &mut m,
            &signer,
            IndexKind::BuildIndex,
            orig_env.refs.clone(),
        );
        // Manifest signature is valid, but end-to-end SHA-256 verification catches it.
        verify_warden_build_manifest(&store, &bad_sha_id, &trust).expect("manifest sig ok");
        assert!(matches!(
            fetch_and_verify_warden_build(&store, &bad_sha_id, &trust, 9000),
            Err(BlobError::DigestMismatch { .. })
        ));
    }
}

#[test]
fn validation_rejects_invalid_inputs_and_malformed_manifests() {
    let store = MemoryStore::new();
    let signer = WardenBuildSigner::generate("prod-key").expect("signer");

    // Empty binary rejected.
    assert!(matches!(
        package_signed_warden_build(&store, &[], sample_meta(), 4096, &signer),
        Err(BlobError::InvalidFormat(_))
    ));

    // min_schema_epoch > max_schema_epoch rejected.
    let mut bad_meta = sample_meta();
    bad_meta.min_schema_epoch = 10;
    bad_meta.max_schema_epoch = 5;
    assert!(matches!(
        package_signed_warden_build(&store, b"hello", bad_meta, 4096, &signer),
        Err(BlobError::InvalidFormat(_))
    ));

    // Control characters / empty labels rejected.
    let mut bad_ctrl = sample_meta();
    bad_ctrl.build_version = "1.0\0evil".to_owned();
    assert!(matches!(
        package_signed_warden_build(&store, b"hello", bad_ctrl, 4096, &signer),
        Err(BlobError::InvalidFormat(_))
    ));

    let mut trust = WardenBuildTrustStore::new();
    assert!(matches!(
        trust.add_key("", [0u8; ED25519_PUBLIC_KEY_LEN]),
        Err(BlobError::InvalidFormat(_))
    ));
    assert!(matches!(
        trust.add_key("bad\nkey", [0u8; ED25519_PUBLIC_KEY_LEN]),
        Err(BlobError::InvalidFormat(_))
    ));

    // Non-final short chunk rejected by manifest validation & decode.
    let c0 = hash_data(&vec![1u8; 2048]);
    let c1 = hash_data(&vec![2u8; 2048]);
    let non_final_short = WardenBuildManifest {
        version: WARDEN_BUILD_VERSION,
        build_version: "1.0.0".to_owned(),
        target_arch: "x86_64".to_owned(),
        min_schema_epoch: 1,
        max_schema_epoch: 1,
        binary_len: 4096,
        binary_sha256: [0u8; 32],
        chunk_cap: 4096,
        chunks: vec![
            BlobSlice {
                blob_id: c0,
                offset: 0,
                len: 2048,
            },
            BlobSlice {
                blob_id: c1,
                offset: 0,
                len: 2048,
            },
        ],
        signer_key_id: "prod-key".to_owned(),
        signature: [0u8; ED25519_SIGNATURE_LEN],
    };
    assert!(matches!(
        non_final_short.encode(),
        Err(BlobError::InvalidFormat(_))
    ));

    // Manually build wire bytes for a non-final short chunk manifest and ensure decode rejects it.
    let mut raw = Vec::new();
    raw.extend_from_slice(&WARDEN_BUILD_MAGIC);
    raw.extend_from_slice(&WARDEN_BUILD_VERSION.to_le_bytes());
    raw.extend_from_slice(&(5u16).to_le_bytes());
    raw.extend_from_slice(b"1.0.0");
    raw.extend_from_slice(&(6u16).to_le_bytes());
    raw.extend_from_slice(b"x86_64");
    raw.extend_from_slice(&1u32.to_le_bytes());
    raw.extend_from_slice(&1u32.to_le_bytes());
    raw.extend_from_slice(&4096u64.to_le_bytes());
    raw.extend_from_slice(&[0u8; 32]);
    raw.extend_from_slice(&4096u32.to_le_bytes());
    raw.extend_from_slice(&2u32.to_le_bytes());
    for id in [c0, c1] {
        raw.extend_from_slice(&id.to_bytes());
        raw.extend_from_slice(&0u32.to_le_bytes());
        raw.extend_from_slice(&2048u32.to_le_bytes());
    }
    raw.extend_from_slice(&(8u16).to_le_bytes());
    raw.extend_from_slice(b"prod-key");
    raw.extend_from_slice(&[0u8; ED25519_SIGNATURE_LEN]);

    assert!(matches!(
        WardenBuildManifest::decode(&raw),
        Err(BlobError::InvalidFormat(_))
    ));

    // cap == 0 rejected in package_signed_warden_build.
    assert!(matches!(
        package_signed_warden_build(&store, b"hello", sample_meta(), 0, &signer),
        Err(BlobError::InvalidBlobCap(0))
    ));

    // Invalid key_id rejected on WardenBuildSigner::generate and from_pkcs8.
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("generate pkcs8");
    let oversized_key_id = "k".repeat(65);
    for bad_key_id in ["", "bad\0key", "bad\nkey", oversized_key_id.as_str()] {
        assert!(
            matches!(
                WardenBuildSigner::generate(bad_key_id),
                Err(BlobError::InvalidFormat(_))
            ),
            "expected InvalidFormat for generate({bad_key_id:?})"
        );
        assert!(
            matches!(
                WardenBuildSigner::from_pkcs8(bad_key_id, pkcs8.as_ref()),
                Err(BlobError::InvalidFormat(_))
            ),
            "expected InvalidFormat for from_pkcs8({bad_key_id:?})"
        );
    }
}

struct GuardedDataStore<'a, S: BlobStore> {
    inner: &'a S,
    data_gets: AtomicUsize,
    fail_on_data_get: bool,
}

impl<'a, S: BlobStore> GuardedDataStore<'a, S> {
    fn new(inner: &'a S, fail_on_data_get: bool) -> Self {
        Self {
            inner,
            data_gets: AtomicUsize::new(0),
            fail_on_data_get,
        }
    }

    fn data_gets(&self) -> usize {
        self.data_gets.load(Ordering::SeqCst)
    }
}

impl<S: BlobStore> BlobStore for GuardedDataStore<'_, S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        if id.tag.class() == BlobClass::Data {
            self.data_gets.fetch_add(1, Ordering::SeqCst);
            assert!(
                !self.fail_on_data_get,
                "unexpected data chunk get({id:?}) before manifest/size checks"
            );
        }
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        if id.tag.class() == BlobClass::Data {
            self.data_gets.fetch_add(1, Ordering::SeqCst);
            assert!(
                !self.fail_on_data_get,
                "unexpected data chunk get_range({id:?}) before manifest/size checks"
            );
        }
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

#[test]
fn fetch_fetches_zero_data_chunks_on_invalid_signature_or_oversized_binary() {
    let store = MemoryStore::new();
    let signer = WardenBuildSigner::generate("prod-key").expect("signer");
    let mut trust = WardenBuildTrustStore::new();
    trust
        .add_key(signer.key_id(), signer.public_key())
        .expect("add_key");

    let binary = make_deterministic_binary(9000);
    let (build_id, orig_manifest) =
        package_signed_warden_build(&store, &binary, sample_meta(), 4096, &signer)
            .expect("package");
    let orig_env = store.get_index(&build_id).expect("get_index");

    // 1. Invalid signature -> zero data chunk gets.
    let mut bad_sig_manifest = orig_manifest.clone();
    bad_sig_manifest.signature[0] ^= 0x80;
    let bad_sig_id = store_with_raw_payload(
        &store,
        IndexKind::BuildIndex,
        orig_env.refs.clone(),
        bad_sig_manifest.encode().expect("encode"),
    );

    let guarded_bad_sig = GuardedDataStore::new(&store, true);
    assert!(matches!(
        fetch_and_verify_warden_build(&guarded_bad_sig, &bad_sig_id, &trust, 9000),
        Err(BlobError::Unauthorized(_))
    ));
    assert_eq!(guarded_bad_sig.data_gets(), 0);

    // 2. Untrusted signer -> zero data chunk gets.
    let rogue = WardenBuildSigner::generate("rogue-key").expect("rogue");
    let (rogue_id, _) = package_signed_warden_build(&store, &binary, sample_meta(), 4096, &rogue)
        .expect("package rogue");
    let guarded_rogue = GuardedDataStore::new(&store, true);
    assert!(matches!(
        fetch_and_verify_warden_build(&guarded_rogue, &rogue_id, &trust, 9000),
        Err(BlobError::Unauthorized(_))
    ));
    assert_eq!(guarded_rogue.data_gets(), 0);

    // 3. binary_len > max_binary_bytes -> zero data chunk gets.
    let guarded_oversized = GuardedDataStore::new(&store, true);
    assert!(matches!(
        fetch_and_verify_warden_build(&guarded_oversized, &build_id, &trust, 8999),
        Err(BlobError::OutOfBounds {
            offset: 0,
            len: 9000,
            total: 8999,
        })
    ));
    assert_eq!(guarded_oversized.data_gets(), 0);

    // 4. Sanity check: valid fetch counts all 3 data chunk gets.
    let counting = GuardedDataStore::new(&store, false);
    let (_, reassembled) =
        fetch_and_verify_warden_build(&counting, &build_id, &trust, 9000).expect("valid fetch");
    assert_eq!(reassembled, binary);
    assert_eq!(counting.data_gets(), orig_manifest.chunks.len());
}

#[test]
fn decode_rejects_truncated_and_oversized_inputs() {
    let store = MemoryStore::new();
    let signer = WardenBuildSigner::generate("prod-key").expect("signer");
    let binary = make_deterministic_binary(5000);
    let (_, manifest) = package_signed_warden_build(&store, &binary, sample_meta(), 4096, &signer)
        .expect("package");
    let valid_bytes = manifest.encode().expect("encode");

    // Truncated inputs across magic, header, strings, chunk table, and signature.
    for cut in [
        0usize,
        3,
        5,
        10,
        40,
        valid_bytes.len() - 65,
        valid_bytes.len() - 1,
    ] {
        assert!(
            matches!(
                WardenBuildManifest::decode(&valid_bytes[..cut]),
                Err(BlobError::BufferTooShort { .. })
            ),
            "expected BufferTooShort for truncation at {cut}"
        );
    }

    // Oversized build_version (> 128 bytes).
    {
        let mut raw = Vec::new();
        raw.extend_from_slice(&WARDEN_BUILD_MAGIC);
        raw.extend_from_slice(&WARDEN_BUILD_VERSION.to_le_bytes());
        raw.extend_from_slice(&(129u16).to_le_bytes());
        raw.extend_from_slice(&[b'a'; 129]);
        assert!(matches!(
            WardenBuildManifest::decode(&raw),
            Err(BlobError::InvalidFormat(_))
        ));
    }

    // Oversized target_arch (> 64 bytes).
    {
        let mut raw = Vec::new();
        raw.extend_from_slice(&WARDEN_BUILD_MAGIC);
        raw.extend_from_slice(&WARDEN_BUILD_VERSION.to_le_bytes());
        raw.extend_from_slice(&(5u16).to_le_bytes());
        raw.extend_from_slice(b"1.0.0");
        raw.extend_from_slice(&(65u16).to_le_bytes());
        raw.extend_from_slice(&[b'x'; 65]);
        assert!(matches!(
            WardenBuildManifest::decode(&raw),
            Err(BlobError::InvalidFormat(_))
        ));
    }

    // Oversized chunk_count (> MAX_WARDEN_BUILD_CHUNKS).
    {
        let mut raw = Vec::new();
        raw.extend_from_slice(&WARDEN_BUILD_MAGIC);
        raw.extend_from_slice(&WARDEN_BUILD_VERSION.to_le_bytes());
        raw.extend_from_slice(&(5u16).to_le_bytes());
        raw.extend_from_slice(b"1.0.0");
        raw.extend_from_slice(&(6u16).to_le_bytes());
        raw.extend_from_slice(b"x86_64");
        raw.extend_from_slice(&1u32.to_le_bytes());
        raw.extend_from_slice(&1u32.to_le_bytes());
        raw.extend_from_slice(&4096u64.to_le_bytes());
        raw.extend_from_slice(&[0u8; 32]);
        raw.extend_from_slice(&4096u32.to_le_bytes());
        raw.extend_from_slice(&((MAX_WARDEN_BUILD_CHUNKS as u32) + 1).to_le_bytes());
        assert!(matches!(
            WardenBuildManifest::decode(&raw),
            Err(BlobError::InvalidFormat(_))
        ));
    }

    // Oversized signer_key_id (> 64 bytes).
    {
        let c0 = hash_data(&[1u8; 1024]);
        let mut raw = Vec::new();
        raw.extend_from_slice(&WARDEN_BUILD_MAGIC);
        raw.extend_from_slice(&WARDEN_BUILD_VERSION.to_le_bytes());
        raw.extend_from_slice(&(5u16).to_le_bytes());
        raw.extend_from_slice(b"1.0.0");
        raw.extend_from_slice(&(6u16).to_le_bytes());
        raw.extend_from_slice(b"x86_64");
        raw.extend_from_slice(&1u32.to_le_bytes());
        raw.extend_from_slice(&1u32.to_le_bytes());
        raw.extend_from_slice(&1024u64.to_le_bytes());
        raw.extend_from_slice(&[0u8; 32]);
        raw.extend_from_slice(&4096u32.to_le_bytes());
        raw.extend_from_slice(&1u32.to_le_bytes());
        raw.extend_from_slice(&c0.to_bytes());
        raw.extend_from_slice(&0u32.to_le_bytes());
        raw.extend_from_slice(&1024u32.to_le_bytes());
        raw.extend_from_slice(&(65u16).to_le_bytes());
        raw.extend_from_slice(&[b'k'; 65]);
        raw.extend_from_slice(&[0u8; ED25519_SIGNATURE_LEN]);
        assert!(matches!(
            WardenBuildManifest::decode(&raw),
            Err(BlobError::InvalidFormat(_))
        ));
    }

    // Trailing bytes after signature.
    {
        let mut oversized = valid_bytes;
        oversized.push(0x99);
        assert!(matches!(
            WardenBuildManifest::decode(&oversized),
            Err(BlobError::InvalidFormat(_))
        ));
    }
}

#[test]
fn domain_separation_rejects_raw_unsigned_signature() {
    let store = MemoryStore::new();
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("generate pkcs8");
    let raw_keypair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("raw keypair");
    let signer = WardenBuildSigner::from_pkcs8("domain-key", pkcs8.as_ref()).expect("signer");

    let mut trust = WardenBuildTrustStore::new();
    trust
        .add_key(signer.key_id(), signer.public_key())
        .expect("add_key");

    let binary = make_deterministic_binary(5000);
    let (build_id, mut manifest) =
        package_signed_warden_build(&store, &binary, sample_meta(), 4096, &signer)
            .expect("package");
    let orig_env = store.get_index(&build_id).expect("get_index");

    let unsigned = manifest.encode_unsigned().expect("encode_unsigned");

    // Signing raw unsigned bytes WITHOUT WARDEN_BUILD_SIG_DOMAIN must fail verification.
    let raw_sig: [u8; ED25519_SIGNATURE_LEN] = raw_keypair
        .sign(&unsigned)
        .as_ref()
        .try_into()
        .expect("64-byte sig");
    assert!(matches!(
        trust.verify_signature(signer.key_id(), &unsigned, &raw_sig),
        Err(BlobError::Unauthorized(_))
    ));

    manifest.signature = raw_sig;
    let bad_id = store_with_raw_payload(
        &store,
        IndexKind::BuildIndex,
        orig_env.refs.clone(),
        manifest.encode().expect("encode"),
    );
    assert!(matches!(
        verify_warden_build_manifest(&store, &bad_id, &trust),
        Err(BlobError::Unauthorized(_))
    ));

    // Signing WITH WARDEN_BUILD_SIG_DOMAIN using the same keypair passes verification.
    let mut domain_msg = Vec::with_capacity(WARDEN_BUILD_SIG_DOMAIN.len() + unsigned.len());
    domain_msg.extend_from_slice(WARDEN_BUILD_SIG_DOMAIN);
    domain_msg.extend_from_slice(&unsigned);
    let domain_sig: [u8; ED25519_SIGNATURE_LEN] = raw_keypair
        .sign(&domain_msg)
        .as_ref()
        .try_into()
        .expect("64-byte sig");
    trust
        .verify_signature(signer.key_id(), &unsigned, &domain_sig)
        .expect("domain-separated signature passes");
}
