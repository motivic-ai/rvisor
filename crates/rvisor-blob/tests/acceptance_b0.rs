#![forbid(unsafe_code)]

//! Acceptance tests for Package B0 (`rvisor-blob` v0).

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobStore, BlobTag, ColdBootSpec, ENVELOPE_MAGIC,
    ENVELOPE_VERSION, HashAlgorithm, IndexEnvelope, IndexKind, LocalDirStore, format_key,
    hash_data, hash_index, parse_key,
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

#[test]
fn b0_blob_id_keys_and_class_demarcation() {
    let payload = b"identical bytes hashed under both Data and Index classes";

    let data_id = hash_data(payload);
    let index_id = hash_index(payload);

    assert_eq!(data_id.tag.class(), BlobClass::Data);
    assert!(!data_id.tag.is_index());
    assert_eq!(data_id.tag.algorithm().unwrap(), HashAlgorithm::Sha256Leaf);

    assert_eq!(index_id.tag.class(), BlobClass::Index);
    assert!(index_id.tag.is_index());
    assert_eq!(index_id.tag.algorithm().unwrap(), HashAlgorithm::Sha256Leaf);

    // Same bytes under different classes must have distinct tags and distinct root digests.
    assert_ne!(data_id.tag, index_id.tag);
    assert_ne!(data_id.digest, index_id.digest);
    assert_ne!(data_id, index_id);

    // Deterministic class-prefixed hex keys.
    let data_key = format_key(&data_id).expect("format data key");
    let index_key = format_key(&index_id).expect("format index key");

    assert!(data_key.starts_with("d/"));
    assert_eq!(data_key.len(), 2 + 64);
    assert!(index_key.starts_with("i/"));
    assert_eq!(index_key.len(), 2 + 64);

    // Deterministic across repeated calls.
    assert_eq!(data_key, format_key(&hash_data(payload)).unwrap());
    assert_eq!(index_key, format_key(&hash_index(payload)).unwrap());

    // Round-trip key parsing preserves BlobId exactly.
    assert_eq!(parse_key(&data_key).expect("parse data key"), data_id);
    assert_eq!(parse_key(&index_key).expect("parse index key"), index_id);

    // Invalid keys and tags are cleanly rejected.
    assert!(
        parse_key("x/0000000000000000000000000000000000000000000000000000000000000000").is_err()
    );
    assert!(parse_key("d/short").is_err());
    assert!(parse_key(&data_key.to_uppercase()).is_err());
    assert!(format_key(&BlobId::ZERO).is_err());
}

#[test]
fn b0_local_directory_store_atomic_put_and_get() {
    let tmp = TempDir::new("rvisor-blob-b0-store");
    let store = LocalDirStore::open(&tmp.0).expect("open local dir store");

    let data_bytes = b"hello local blob store data payload".to_vec();
    let (data_id, meta1) = store.put_data(&data_bytes).expect("put data blob");
    assert_eq!(meta1.size, data_bytes.len() as u64);

    let env = IndexEnvelope::new(
        IndexKind::Manifest,
        vec![data_id],
        b"opaque-manifest".to_vec(),
    );
    let (index_id, index_meta) = store.put_index(&env).expect("put index blob");
    assert_eq!(index_id.tag.class(), BlobClass::Index);
    assert_eq!(index_meta.size, env.encode().unwrap().len() as u64);

    // Read both back byte-for-byte.
    assert_eq!(store.get(&data_id).expect("get data"), data_bytes);
    assert_eq!(
        store.get_verified(&data_id).expect("get verified data"),
        data_bytes
    );
    assert_eq!(store.get_index(&index_id).expect("get index"), env);

    // Verify expected directory paths under `<root>/d/` and `<root>/i/`.
    assert!(store.blob_path(&data_id).unwrap().is_file());
    assert!(store.blob_path(&index_id).unwrap().is_file());

    // Repeated puts of identical content are idempotent and return identical bytes.
    let (data_id_2, meta2) = store.put_data(&data_bytes).expect("repeat put data");
    assert_eq!(data_id_2, data_id);
    assert_eq!(meta2.size, meta1.size);
    assert_eq!(store.get(&data_id).expect("get after repeat"), data_bytes);

    // Missing BlobId returns NotFound.
    let missing = hash_data(b"definitely not stored");
    assert!(matches!(store.get(&missing), Err(BlobError::NotFound(id)) if id == missing));
    assert!(store.head(&missing).expect("head missing").is_none());

    // No temp files remain anywhere in `<root>/d` or `<root>/i`.
    for sub in ["d", "i"] {
        let dir = tmp.0.join(sub);
        let entries: Vec<String> = fs::read_dir(&dir)
            .expect("read subdir")
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            entries.len(),
            1,
            "expected exactly 1 blob in {sub}/, got {entries:?}"
        );
        assert!(
            !entries.iter().any(|name| name.starts_with(".tmp-")),
            "found leftover temp file in {sub}/: {entries:?}"
        );
    }
}

#[test]
fn b0_index_envelope_roundtrip_and_reference_extraction() {
    let ref_a = hash_data(b"extent-data-a");
    let ref_b = hash_data(b"extent-data-b");
    let ref_sub_index = hash_index(b"nested-index-bytes");

    let opaque_payload = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x00, 0x11, 0x22, 0x33];

    for kind in [
        IndexKind::Manifest,
        IndexKind::Spec,
        IndexKind::ImageIndex,
        IndexKind::TableImageIndex,
        IndexKind::ExtentTreeNode,
        IndexKind::VolumeTreeNode,
        IndexKind::WorkingSetList,
        IndexKind::BuildIndex,
        IndexKind::VividSnapshot,
    ] {
        let env = IndexEnvelope::new(
            kind,
            vec![ref_a, ref_b, ref_sub_index],
            opaque_payload.clone(),
        );
        let encoded = env.encode().expect("encode envelope");

        // Header-only reference extraction must work without understanding payload.
        let (parsed_kind, parsed_refs) =
            IndexEnvelope::parse_refs(&encoded).expect("parse refs from header alone");
        assert_eq!(parsed_kind, kind);
        assert_eq!(parsed_refs, vec![ref_a, ref_b, ref_sub_index]);

        // Even with completely arbitrary/corrupted payload bytes after the header+refs,
        // `parse_refs` still enumerates every referenced BlobId cleanly.
        let header_and_refs_len = 16 + 3 * BlobId::WIRE_LEN;
        let mut garbage_payload = encoded[..header_and_refs_len].to_vec();
        garbage_payload.extend_from_slice(&[0xFF, 0x00, 0xFE, 0x01]);
        let (k2, r2) =
            IndexEnvelope::parse_refs(&garbage_payload).expect("parse refs with opaque payload");
        assert_eq!(k2, kind);
        assert_eq!(r2, vec![ref_a, ref_b, ref_sub_index]);

        // Full decode roundtrips version, kind, refs, and payload.
        let decoded = IndexEnvelope::decode(&encoded).expect("decode envelope");
        assert_eq!(decoded.version, ENVELOPE_VERSION);
        assert_eq!(decoded, env);
    }
}

#[test]
fn b0_cold_boot_spec_is_index_blob_listing_image_ref() {
    let tmp = TempDir::new("rvisor-blob-b0-spec");
    let store = LocalDirStore::open(&tmp.0).expect("open store");

    let fake_elf = b"\x7fELF\x02\x01\x01\x00spinloop-image-bytes".to_vec();
    let (image_id, _) = store.put_data(&fake_elf).expect("put image data blob");
    assert_eq!(image_id.tag.class(), BlobClass::Data);

    let spec = ColdBootSpec {
        image: image_id,
        argv: vec!["/bin/spinloop".into(), "--graceful".into()],
        env: vec!["PATH=/bin".into(), "RVISOR_GATE=G1".into()],
        tty: false,
        options: Default::default(),
    };

    let (spec_id, _) = store
        .put_cold_boot_spec(&spec)
        .expect("put cold-boot spec index blob");

    // (1) Its BlobId has BlobClass::Index.
    assert_eq!(spec_id.tag.class(), BlobClass::Index);
    assert!(spec_id.tag.is_index());

    // (2) Its envelope reference list explicitly contains the image BlobId, discoverable
    // from the envelope header alone without parsing the spec payload.
    let raw_spec_bytes = store.get(&spec_id).expect("read raw spec blob");
    let (kind, refs) = IndexEnvelope::parse_refs(&raw_spec_bytes).expect("parse spec refs");
    assert_eq!(kind, IndexKind::Spec);
    assert!(
        refs.contains(&image_id),
        "spec envelope refs must explicitly list image BlobId"
    );
    assert_eq!(refs[0], image_id);

    // (3) Decoding the spec recovers the image BlobId, argv, and env.
    let loaded = store
        .get_cold_boot_spec(&spec_id)
        .expect("load cold-boot spec");
    assert_eq!(loaded, spec);
    assert_eq!(store.get(&loaded.image).expect("load image"), fake_elf);
}

#[test]
fn b0_rejects_corrupt_or_truncated_index_envelope() {
    let valid_ref = hash_data(b"valid-ref");
    let valid_env = IndexEnvelope::new(IndexKind::Manifest, vec![valid_ref], b"payload".to_vec());
    let valid_bytes = valid_env.encode().expect("encode valid envelope");

    // 1. Truncated headers (every prefix shorter than header + refs).
    let header_and_refs_len = 16 + BlobId::WIRE_LEN;
    for cut in 0..header_and_refs_len {
        let truncated = &valid_bytes[..cut];
        assert!(
            matches!(
                IndexEnvelope::decode(truncated),
                Err(BlobError::BufferTooShort { .. })
            ),
            "expected BufferTooShort for truncated length {cut}"
        );
        assert!(
            matches!(
                IndexEnvelope::parse_refs(truncated),
                Err(BlobError::BufferTooShort { .. })
            ),
            "expected BufferTooShort in parse_refs for length {cut}"
        );
    }

    // 2. Wrong magic bytes.
    let mut bad_magic = valid_bytes.clone();
    bad_magic[0..4].copy_from_slice(b"NOPE");
    assert!(matches!(
        IndexEnvelope::decode(&bad_magic),
        Err(BlobError::InvalidMagic { expected, actual })
            if expected == ENVELOPE_MAGIC && actual == *b"NOPE"
    ));

    // 3. Unsupported envelope versions (0, 2, u16::MAX).
    for bad_ver in [0u16, ENVELOPE_VERSION + 1, u16::MAX] {
        let mut buf = valid_bytes.clone();
        buf[4..6].copy_from_slice(&bad_ver.to_le_bytes());
        assert!(matches!(
            IndexEnvelope::decode(&buf),
            Err(BlobError::UnsupportedVersion { version, .. }) if version == bad_ver
        ));
    }

    // 4. Invalid kinds (0, 10, u16::MAX).
    for bad_kind in [0u16, 10, u16::MAX] {
        let mut buf = valid_bytes.clone();
        buf[6..8].copy_from_slice(&bad_kind.to_le_bytes());
        assert!(matches!(
            IndexEnvelope::decode(&buf),
            Err(BlobError::InvalidDiscriminant { value, .. }) if value == u64::from(bad_kind)
        ));
    }

    // 5. Non-zero reserved flags.
    let mut bad_flags = valid_bytes.clone();
    bad_flags[12..16].copy_from_slice(&1u32.to_le_bytes());
    assert!(matches!(
        IndexEnvelope::decode(&bad_flags),
        Err(BlobError::NonZeroFlags { flags: 1, .. })
    ));

    // 6. Reference counts larger than remaining bytes (including u32::MAX overflow attempt).
    for huge_refs in [2u32, 1000, u32::MAX] {
        let mut buf = valid_bytes.clone();
        buf[8..12].copy_from_slice(&huge_refs.to_le_bytes());
        let res = IndexEnvelope::decode(&buf);
        assert!(
            matches!(
                res,
                Err(BlobError::BufferTooShort { .. } | BlobError::InvalidFormat(_))
            ),
            "expected clean Err for ref_count={huge_refs}, got {res:?}"
        );
    }

    // 7. Zero BlobId reference in ref table.
    let mut zero_ref = valid_bytes.clone();
    zero_ref[16..16 + BlobId::WIRE_LEN].fill(0);
    assert!(matches!(
        IndexEnvelope::decode(&zero_ref),
        Err(BlobError::InvalidFormat(_))
    ));

    // 8. Invalid BlobTag (bad algorithm / reserved bits) in ref table.
    let mut bad_tag_ref = valid_bytes.clone();
    bad_tag_ref[16] = BlobTag(0x3F).0;
    assert!(matches!(
        IndexEnvelope::decode(&bad_tag_ref),
        Err(BlobError::InvalidBlobTag(_))
    ));
}
