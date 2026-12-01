#![forbid(unsafe_code)]

//! Tests for [`ImageBuildReceipt`] (`RVBR` inside `IndexKind::BuildIndex`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_blob::split::{WARDEN_BUILD_MAGIC, WardenBuildManifest};
use rvisor_blob::{BlobError, BlobId, BlobStore, IndexEnvelope, IndexKind, LocalDirStore};
use rvisor_image::{
    BUILD_INDEX_MAGIC, BuildIndex, IMAGE_BUILD_RECEIPT_MAGIC, IMAGE_BUILD_RECEIPT_PAYLOAD_LEN,
    IMAGE_BUILD_RECEIPT_VERSION, ImageBuildReceipt, ImageConfig, ImageError, IngestOptions,
    ingest_single_binary, is_image_build_receipt,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-image-build-receipt-{label}-{}-{n}",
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

fn sample_image_and_index(store: &LocalDirStore) -> (BlobId, BlobId) {
    let img = ingest_single_binary(
        store,
        "/bin/app",
        b"receipt-test-binary",
        ImageConfig::default(),
        &IngestOptions::default(),
    )
    .expect("ingest image");
    let mut bi = BuildIndex::new();
    bi.add_base_image(img.image_id);
    let bi_id = bi.store(store).expect("store BuildIndex");
    (img.image_id, bi_id)
}

#[test]
fn round_trip_and_refs_order() {
    let tmp = TempDir::new("round-trip");
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open store");
    let (image_id, build_index_id) = sample_image_and_index(&store);

    let receipt = ImageBuildReceipt {
        image: image_id,
        build_index: build_index_id,
        cache_hits: 3,
        cache_misses: 5,
        step_snapshots_written: 7,
    };

    let dyn_store: &dyn BlobStore = &store;
    let receipt_id = receipt.store(dyn_store).expect("store receipt");

    let env = store.get_index(&receipt_id).expect("get_index");
    assert_eq!(env.kind, IndexKind::BuildIndex);
    assert!(ImageBuildReceipt::is_image_build_receipt(&env));
    assert!(is_image_build_receipt(&env));
    assert_eq!(env.refs, vec![image_id, build_index_id]);
    assert_eq!(env.payload.len(), IMAGE_BUILD_RECEIPT_PAYLOAD_LEN);
    assert_eq!(&env.payload[0..4], &IMAGE_BUILD_RECEIPT_MAGIC);

    let raw = store.get(&receipt_id).expect("get raw");
    let (kind, parsed_refs) = IndexEnvelope::parse_refs(&raw).expect("parse_refs");
    assert_eq!(kind, IndexKind::BuildIndex);
    assert_eq!(parsed_refs, vec![image_id, build_index_id]);

    let decoded = ImageBuildReceipt::load(dyn_store, &receipt_id).expect("load receipt");
    assert_eq!(decoded, receipt);
}

#[test]
fn mutual_rejection_between_build_index_and_receipt() {
    let tmp = TempDir::new("mutual-reject");
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open store");
    let (image_id, build_index_id) = sample_image_and_index(&store);

    let receipt = ImageBuildReceipt {
        image: image_id,
        build_index: build_index_id,
        cache_hits: 1,
        cache_misses: 2,
        step_snapshots_written: 3,
    };
    let receipt_env = receipt.to_envelope().expect("encode receipt");

    // BuildIndex must reject an RVBR receipt envelope.
    assert!(BuildIndex::from_envelope(&receipt_env).is_err());

    // Signed WardenBuildManifest decoder in rvisor-blob must reject an RVBR receipt envelope.
    assert!(matches!(
        WardenBuildManifest::decode(&receipt_env.payload),
        Err(BlobError::InvalidMagic {
            expected: WARDEN_BUILD_MAGIC,
            actual: IMAGE_BUILD_RECEIPT_MAGIC,
        })
    ));

    // ImageBuildReceipt must reject a BuildIndex (RVBI) envelope by magic.
    let bi_env = store.get_index(&build_index_id).expect("get BuildIndex");
    assert!(!ImageBuildReceipt::is_image_build_receipt(&bi_env));
    assert!(matches!(
        ImageBuildReceipt::from_envelope(&bi_env),
        Err(ImageError::InvalidMagic {
            expected: IMAGE_BUILD_RECEIPT_MAGIC,
            actual: BUILD_INDEX_MAGIC,
        })
    ));

    // Wrong envelope kind carrying RVBR payload is not a receipt.
    let wrong_kind = IndexEnvelope::new(
        IndexKind::Spec,
        receipt_env.refs.clone(),
        receipt_env.payload.clone(),
    );
    assert!(!ImageBuildReceipt::is_image_build_receipt(&wrong_kind));
    assert!(matches!(
        ImageBuildReceipt::from_envelope(&wrong_kind),
        Err(ImageError::UnexpectedIndexKind(IndexKind::Spec))
    ));
}

#[test]
fn reject_malformed_magic_version_refs_lengths_and_data_class() {
    let tmp = TempDir::new("malformed");
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open store");
    let (image_id, build_index_id) = sample_image_and_index(&store);
    let (data_id, _) = store.put_data(b"not-an-index").expect("put data");

    let valid = ImageBuildReceipt {
        image: image_id,
        build_index: build_index_id,
        cache_hits: 10,
        cache_misses: 20,
        step_snapshots_written: 30,
    };
    let valid_env = valid.to_envelope().expect("valid envelope");

    // Wrong magic.
    let mut bad_magic = valid_env.clone();
    bad_magic.payload[0..4].copy_from_slice(b"NOPE");
    assert!(matches!(
        ImageBuildReceipt::from_envelope(&bad_magic),
        Err(ImageError::InvalidMagic {
            expected: IMAGE_BUILD_RECEIPT_MAGIC,
            actual: [b'N', b'O', b'P', b'E'],
        })
    ));

    // Wrong version (0 and 2), including a longer future v2 payload that must report
    // UnsupportedVersion rather than trailing bytes.
    for bad_v in [0u16, IMAGE_BUILD_RECEIPT_VERSION + 1] {
        let mut bad_ver = valid_env.clone();
        bad_ver.payload[4..6].copy_from_slice(&bad_v.to_le_bytes());
        assert!(matches!(
            ImageBuildReceipt::from_envelope(&bad_ver),
            Err(ImageError::UnsupportedVersion(v)) if v == bad_v
        ));
    }
    let mut longer_v2 = valid_env.clone();
    let future_v = IMAGE_BUILD_RECEIPT_VERSION + 1;
    longer_v2.payload[4..6].copy_from_slice(&future_v.to_le_bytes());
    longer_v2.payload.extend_from_slice(&[0u8; 8]);
    assert!(matches!(
        ImageBuildReceipt::from_envelope(&longer_v2),
        Err(ImageError::UnsupportedVersion(v)) if v == future_v
    ));

    // Zero, one, and three refs.
    for bad_refs in [
        Vec::new(),
        vec![image_id],
        vec![image_id, build_index_id, image_id],
    ] {
        let bad_ref_env =
            IndexEnvelope::new(IndexKind::BuildIndex, bad_refs, valid_env.payload.clone());
        assert!(matches!(
            ImageBuildReceipt::from_envelope(&bad_ref_env),
            Err(ImageError::InvalidFormat(_))
        ));
    }

    // Identical image and build_index rejected by both to_envelope and from_envelope.
    let dup_receipt = ImageBuildReceipt {
        image: image_id,
        build_index: image_id,
        cache_hits: 0,
        cache_misses: 0,
        step_snapshots_written: 0,
    };
    assert!(matches!(
        dup_receipt.to_envelope(),
        Err(ImageError::InvalidFormat(_))
    ));
    let dup_env = IndexEnvelope::new(
        IndexKind::BuildIndex,
        vec![image_id, image_id],
        valid_env.payload.clone(),
    );
    assert!(matches!(
        ImageBuildReceipt::from_envelope(&dup_env),
        Err(ImageError::InvalidFormat(_))
    ));

    // Short payloads.
    for short_len in [0usize, 3, 4, 5, IMAGE_BUILD_RECEIPT_PAYLOAD_LEN - 1] {
        let short_env = IndexEnvelope::new(
            IndexKind::BuildIndex,
            valid_env.refs.clone(),
            valid_env.payload[..short_len].to_vec(),
        );
        assert!(matches!(
            ImageBuildReceipt::from_envelope(&short_env),
            Err(ImageError::BufferTooShort {
                expected: IMAGE_BUILD_RECEIPT_PAYLOAD_LEN,
                actual,
            }) if actual == short_len
        ));
    }

    // Long payload (v1).
    let mut long_payload = valid_env.payload.clone();
    long_payload.push(0);
    let long_env = IndexEnvelope::new(IndexKind::BuildIndex, valid_env.refs.clone(), long_payload);
    assert!(matches!(
        ImageBuildReceipt::from_envelope(&long_env),
        Err(ImageError::InvalidFormat(_))
    ));

    // Data-class ref in slot 0 or slot 1 rejected by both to_envelope and from_envelope.
    for (bad_img, bad_idx) in [(data_id, build_index_id), (image_id, data_id)] {
        let bad_receipt = ImageBuildReceipt {
            image: bad_img,
            build_index: bad_idx,
            cache_hits: 0,
            cache_misses: 0,
            step_snapshots_written: 0,
        };
        assert!(matches!(
            bad_receipt.to_envelope(),
            Err(ImageError::InvalidFormat(_))
        ));

        let bad_env = IndexEnvelope::new(
            IndexKind::BuildIndex,
            vec![bad_img, bad_idx],
            valid_env.payload.clone(),
        );
        assert!(matches!(
            ImageBuildReceipt::from_envelope(&bad_env),
            Err(ImageError::InvalidFormat(_))
        ));
    }

    // Zero BlobId ref in slot 0 or slot 1 rejected by both to_envelope and from_envelope.
    for (bad_img, bad_idx) in [(BlobId::ZERO, build_index_id), (image_id, BlobId::ZERO)] {
        let zero_receipt = ImageBuildReceipt {
            image: bad_img,
            build_index: bad_idx,
            cache_hits: 0,
            cache_misses: 0,
            step_snapshots_written: 0,
        };
        assert!(matches!(
            zero_receipt.to_envelope(),
            Err(ImageError::InvalidFormat(_))
        ));

        let zero_env = IndexEnvelope::new(
            IndexKind::BuildIndex,
            vec![bad_img, bad_idx],
            valid_env.payload.clone(),
        );
        assert!(matches!(
            ImageBuildReceipt::from_envelope(&zero_env),
            Err(ImageError::InvalidFormat(_))
        ));
    }
}

#[test]
fn no_panic_on_every_strict_prefix() {
    let tmp = TempDir::new("prefixes");
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open store");
    let (image_id, build_index_id) = sample_image_and_index(&store);

    let receipt = ImageBuildReceipt {
        image: image_id,
        build_index: build_index_id,
        cache_hits: 42,
        cache_misses: 99,
        step_snapshots_written: 123,
    };
    let env = receipt.to_envelope().expect("to_envelope");
    let encoded = env.encode().expect("encode envelope");

    for len in 0..encoded.len() {
        if let Ok(decoded_env) = IndexEnvelope::decode(&encoded[..len]) {
            assert!(
                ImageBuildReceipt::from_envelope(&decoded_env).is_err(),
                "strict prefix of length {len} must not decode as a valid receipt"
            );
        }
    }

    for len in 0..env.payload.len() {
        let truncated = IndexEnvelope::new(
            IndexKind::BuildIndex,
            env.refs.clone(),
            env.payload[..len].to_vec(),
        );
        assert!(
            ImageBuildReceipt::from_envelope(&truncated).is_err(),
            "strict payload prefix of length {len} must be rejected"
        );
    }
}
