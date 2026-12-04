#![forbid(unsafe_code)]

//! Comprehensive tests for `rvisor-blob` (Packages B0 + P1a).

use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobStore, BlobTag, Codec, ColdBootSpec, DEFAULT_BLOB_CAP,
    DEFAULT_FETCH_UNIT, DEFAULT_LEAF_SIZE, ExtentPacker, FRAME_FLAG_RAW, FramedBlob, HashAlgorithm,
    IndexEnvelope, IndexKind, LeafManifest, LocalDirStore, MAX_LEAF_SIZE, MIN_LEAF_SIZE,
    ROOT_DOMAIN_PREFIX, decode_framed_all, decode_framed_header, decode_framed_leaf, encode_framed,
    format_key, hash_blob, hash_blob_with_leaf_size, hash_data, hash_index, hex_decode_32,
    hex_encode, parse_key, split_fixed,
};
use sha2::{Digest as _, Sha256};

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

/// Deterministic pseudo-random byte generator (incompressible data for LZ4 tests).
fn pseudo_random_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        // SplitMix64 step
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        out.push((z & 0xFF) as u8);
    }
    out
}

/// Reference implementation of the exact `Sha256Leaf` formula using pure `sha2::Sha256`.
fn reference_sha256_leaf(class: BlobClass, data: &[u8], leaf_size: u32) -> (BlobId, Vec<[u8; 32]>) {
    let leaf_digests: Vec<[u8; 32]> = if data.is_empty() {
        Vec::new()
    } else {
        data.chunks(leaf_size as usize)
            .map(|leaf| Sha256::digest(leaf).into())
            .collect()
    };

    let mut root = Sha256::new();
    root.update(ROOT_DOMAIN_PREFIX);
    root.update([class as u8]);
    root.update(leaf_size.to_le_bytes());
    root.update((data.len() as u64).to_le_bytes());
    for d in &leaf_digests {
        root.update(d);
    }
    let digest: [u8; 32] = root.finalize().into();
    let id = BlobId::new(BlobTag::new(HashAlgorithm::Sha256Leaf, class), digest);
    (id, leaf_digests)
}

#[test]
fn constants_match_settled_defaults() {
    assert_eq!(DEFAULT_LEAF_SIZE, 64 * 1024);
    assert_eq!(MIN_LEAF_SIZE, 4 * 1024);
    assert_eq!(MAX_LEAF_SIZE, 1024 * 1024);
    assert_eq!(DEFAULT_BLOB_CAP, 8 * 1024 * 1024);
    assert_eq!(DEFAULT_FETCH_UNIT, 256 * 1024);
    assert_eq!(DEFAULT_FETCH_UNIT % DEFAULT_LEAF_SIZE as usize, 0);
}

#[test]
fn hex_and_key_validation_edge_cases() {
    let sample = [0x01u8, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF];
    assert_eq!(hex_encode(&sample), "0123456789abcdef");

    let digest = [0xA5u8; 32];
    let hex = hex_encode(&digest);
    assert_eq!(hex.len(), 64);
    assert_eq!(hex_decode_32(&hex).unwrap(), digest);

    // Reject uppercase, wrong length, non-hex, non-ASCII.
    assert!(matches!(
        hex_decode_32(&hex.to_uppercase()),
        Err(BlobError::InvalidHex(_))
    ));
    assert!(matches!(hex_decode_32(""), Err(BlobError::InvalidHex(_))));
    assert!(matches!(
        hex_decode_32(&hex[..63]),
        Err(BlobError::InvalidHex(_))
    ));
    assert!(matches!(
        hex_decode_32(&format!("{hex}0")),
        Err(BlobError::InvalidHex(_))
    ));
    let mut bad_char = hex.clone();
    bad_char.replace_range(10..11, "g");
    assert!(matches!(
        hex_decode_32(&bad_char),
        Err(BlobError::InvalidHex(_))
    ));

    // Reject bad key prefixes and tags.
    assert!(matches!(
        parse_key(&format!("D/{hex}")),
        Err(BlobError::InvalidKey(_))
    ));
    assert!(matches!(
        parse_key(&format!("d/{hex}/extra")),
        Err(BlobError::InvalidHex(_))
    ));
    assert!(matches!(
        parse_key(&format!(" {hex}")),
        Err(BlobError::InvalidKey(_))
    ));

    let bad_tag_id = BlobId::new(BlobTag(0x11), digest);
    assert!(matches!(
        format_key(&bad_tag_id),
        Err(BlobError::InvalidBlobTag(_))
    ));
}

#[test]
fn sha256_leaf_equivalence_empty_single_exact_and_multi_leaf() {
    let leaf_size = MIN_LEAF_SIZE; // 4 KiB
    let ls = leaf_size as usize;

    // Test sizes: 0 (empty), 1, partial single leaf, exact 1 leaf, 2 leaves,
    // exact 17 leaves (crosses AVX-512 16-lane wave boundary), 19 leaves + partial tail.
    let sizes = [
        0,
        1,
        137,
        ls - 1,
        ls,
        ls + 1,
        2 * ls,
        17 * ls,
        19 * ls + 777,
    ];

    for &size in &sizes {
        let data = pseudo_random_bytes(size, size as u64);
        for class in [BlobClass::Data, BlobClass::Index] {
            let (expected_id, expected_leaves) = reference_sha256_leaf(class, &data, leaf_size);
            let (actual_id, manifest) =
                LeafManifest::compute(class, &data, leaf_size).expect("compute manifest");
            assert_eq!(actual_id, expected_id, "root mismatch at size={size}");
            assert_eq!(
                manifest.leaf_digests, expected_leaves,
                "leaf digests mismatch at size={size}"
            );
            assert_eq!(
                hash_blob_with_leaf_size(class, &data, leaf_size).unwrap(),
                expected_id
            );
            manifest.verify_id(&expected_id).expect("verify_id");

            if size > 0 {
                manifest.verify_range(0, &data).expect("verify full range");
            } else {
                manifest.verify_range(0, &[]).expect("verify empty range");
                assert!(matches!(
                    manifest.verify_leaf(0, &[]),
                    Err(BlobError::OutOfBounds { .. })
                ));
            }
        }
    }

    // Also verify default leaf size (64 KiB) across >16 leaves (1.25 MiB) for both classes.
    let big = pseudo_random_bytes(20 * DEFAULT_LEAF_SIZE as usize + 1234, 42);
    let (expected_big_data, _) = reference_sha256_leaf(BlobClass::Data, &big, DEFAULT_LEAF_SIZE);
    let (expected_big_index, _) = reference_sha256_leaf(BlobClass::Index, &big, DEFAULT_LEAF_SIZE);
    assert_eq!(hash_data(&big), expected_big_data);
    assert_eq!(hash_index(&big), expected_big_index);
    assert_eq!(hash_blob(BlobClass::Data, &big), expected_big_data);
    assert_eq!(hash_blob(BlobClass::Index, &big), expected_big_index);

    // Invalid leaf sizes rejected.
    for bad in [0, 1, 2048, 4097, 65535, 12 * 1024, 2 * 1024 * 1024] {
        assert!(matches!(
            hash_blob_with_leaf_size(BlobClass::Data, b"abc", bad),
            Err(BlobError::InvalidLeafSize(v)) if v == bad
        ));
    }
}

#[test]
fn leaf_manifest_roundtrip_and_tamper_detection() {
    let leaf_size = MIN_LEAF_SIZE; // 4096
    let ls = leaf_size as usize;
    let data = pseudo_random_bytes(5 * ls + 123, 99);

    let (id, manifest) = LeafManifest::compute(BlobClass::Data, &data, leaf_size).unwrap();

    // Encode / decode roundtrip.
    let encoded = manifest.encode();
    let decoded = LeafManifest::decode(&encoded).expect("decode manifest");
    assert_eq!(decoded, manifest);
    decoded.verify_id(&id).expect("verify decoded id");

    // Trailing bytes rejected.
    let mut with_trailing = encoded.clone();
    with_trailing.push(0);
    assert!(matches!(
        LeafManifest::decode(&with_trailing),
        Err(BlobError::InvalidFormat(_))
    ));

    // Truncated manifest rejected.
    for cut in [0, 3, 23, 24, encoded.len() - 1] {
        assert!(matches!(
            LeafManifest::decode(&encoded[..cut]),
            Err(BlobError::BufferTooShort { .. })
        ));
    }

    // Wrong magic, unsupported version, bad class/alg, leaf_count mismatch.
    let mut bad = encoded.clone();
    bad[0..4].copy_from_slice(b"XXXX");
    assert!(matches!(
        LeafManifest::decode(&bad),
        Err(BlobError::InvalidMagic { .. })
    ));

    let mut bad_ver = encoded.clone();
    bad_ver[4..6].copy_from_slice(&2u16.to_le_bytes());
    assert!(matches!(
        LeafManifest::decode(&bad_ver),
        Err(BlobError::UnsupportedVersion { version: 2, .. })
    ));

    let mut bad_class = encoded.clone();
    bad_class[6] = 9;
    assert!(matches!(
        LeafManifest::decode(&bad_class),
        Err(BlobError::InvalidDiscriminant { .. })
    ));

    let mut bad_alg = encoded.clone();
    bad_alg[7] = 2;
    assert!(matches!(
        LeafManifest::decode(&bad_alg),
        Err(BlobError::InvalidDiscriminant { .. })
    ));

    let mut bad_count = encoded.clone();
    bad_count[20..24].copy_from_slice(&999u32.to_le_bytes());
    assert!(matches!(
        LeafManifest::decode(&bad_count),
        Err(BlobError::InvalidFormat(_))
    ));

    // ID mismatch detection.
    let other_id = hash_blob_with_leaf_size(BlobClass::Data, b"other", leaf_size).unwrap();
    assert!(matches!(
        manifest.verify_id(&other_id),
        Err(BlobError::BlobIdMismatch { .. })
    ));

    // Single-leaf verification (middle full leaf + final partial leaf).
    manifest.verify_leaf(2, &data[2 * ls..3 * ls]).unwrap();
    manifest.verify_leaf(5, &data[5 * ls..]).unwrap();

    // Tampered single leaf detected.
    let mut bad_leaf = data[2 * ls..3 * ls].to_vec();
    bad_leaf[77] ^= 0x01;
    assert!(matches!(
        manifest.verify_leaf(2, &bad_leaf),
        Err(BlobError::DigestMismatch { .. })
    ));

    // Wrong leaf length detected.
    assert!(matches!(
        manifest.verify_leaf(2, &data[2 * ls..3 * ls - 1]),
        Err(BlobError::LengthMismatch { .. })
    ));
    assert!(matches!(
        manifest.verify_leaf(5, &data[5 * ls..5 * ls + 100]),
        Err(BlobError::LengthMismatch { .. })
    ));

    // Multi-leaf range verification (aligned interior span + tail span).
    manifest
        .verify_range((ls) as u64, &data[ls..4 * ls])
        .expect("aligned 3-leaf span");
    manifest
        .verify_range((3 * ls) as u64, &data[3 * ls..])
        .expect("tail multi-leaf span");

    // Range tampering detected.
    let mut bad_span = data[ls..4 * ls].to_vec();
    bad_span[ls + 10] ^= 0x80;
    assert!(matches!(
        manifest.verify_range(ls as u64, &bad_span),
        Err(BlobError::DigestMismatch { .. })
    ));

    // Unaligned offset, unaligned non-tail end, and out-of-bounds rejected.
    assert!(matches!(
        manifest.verify_range(1, &data[1..ls]),
        Err(BlobError::UnalignedRange { .. })
    ));
    assert!(matches!(
        manifest.verify_range(0, &data[..ls + 5]),
        Err(BlobError::UnalignedRange { .. })
    ));
    assert!(matches!(
        manifest.verify_range((5 * ls) as u64, &data[5 * ls..5 * ls + 50]),
        Err(BlobError::UnalignedRange { .. })
    ));
    assert!(matches!(
        manifest.verify_range((5 * ls) as u64, &vec![0u8; ls]),
        Err(BlobError::OutOfBounds { .. })
    ));
}

#[test]
fn framed_blob_adaptive_lz4_roundtrip_and_tamper_detection() {
    let leaf_size = MIN_LEAF_SIZE; // 4096
    let ls = leaf_size as usize;

    // Build mixed payload:
    // Leaf 0: highly compressible zeros/pattern
    // Leaf 1: incompressible pseudo-random bytes (must fall back to FRAME_FLAG_RAW)
    // Leaf 2: highly compressible repeated ASCII
    // Leaf 3: partial tail (incompressible random 333 bytes)
    let mut raw = Vec::with_capacity(3 * ls + 333);
    raw.extend(std::iter::repeat_n(0x41u8, ls));
    raw.extend(pseudo_random_bytes(ls, 12345));
    raw.extend(
        b"rvisor-compressible-leaf-pattern"
            .iter()
            .copied()
            .cycle()
            .take(ls),
    );
    raw.extend(pseudo_random_bytes(333, 67890));

    let raw_id = hash_blob_with_leaf_size(BlobClass::Data, &raw, leaf_size).unwrap();

    // Codec::None and Codec::Lz4 must produce the EXACT SAME BlobId and LeafManifest.
    let (id_none, manifest_none, framed_none) =
        encode_framed(BlobClass::Data, &raw, leaf_size, Codec::None).unwrap();
    let (id_lz4, manifest_lz4, framed_lz4) =
        encode_framed(BlobClass::Data, &raw, leaf_size, Codec::Lz4).unwrap();

    assert_eq!(id_none, raw_id);
    assert_eq!(id_lz4, raw_id);
    assert_eq!(manifest_none, manifest_lz4);

    // LZ4 version must be significantly smaller than raw version.
    assert!(framed_lz4.len() < framed_none.len());

    // Inspect frame table flags: leaves 0 and 2 compressed, leaf 1 raw fallback with zero bloat.
    let hdr = decode_framed_header(&framed_lz4).expect("decode framed header");
    assert_eq!(hdr.frames.len(), 4);
    assert!(!hdr.frames[0].is_raw());
    assert!(hdr.frames[0].stored_len < hdr.frames[0].raw_len);
    assert!(hdr.frames[1].is_raw());
    assert_eq!(hdr.frames[1].flags, FRAME_FLAG_RAW);
    assert_eq!(hdr.frames[1].stored_len, ls as u32);
    assert!(!hdr.frames[2].is_raw());
    assert!(hdr.frames[2].stored_len < hdr.frames[2].raw_len);
    assert!(hdr.frames[3].raw_len == 333);

    // Header-only prefix decode works without full payload bytes.
    let hdr_prefix = decode_framed_header(&framed_lz4[..hdr.header_len]).expect("header prefix");
    assert_eq!(hdr_prefix, hdr);

    // Per-leaf decode + verification works for every leaf.
    let container = FramedBlob::from_bytes(framed_lz4.clone()).expect("wrap FramedBlob");
    for i in 0..4 {
        let leaf = container.decode_leaf(i).expect("decode leaf");
        let start = i * ls;
        let end = (start + ls).min(raw.len());
        assert_eq!(leaf, &raw[start..end]);
    }

    // Full decode verifies expected_id and all leaves.
    assert_eq!(decode_framed_all(&raw_id, &framed_none).unwrap(), raw);
    assert_eq!(decode_framed_all(&raw_id, &framed_lz4).unwrap(), raw);
    assert_eq!(container.decode_all(&raw_id).unwrap(), raw);

    // Empty (0-byte) framed blob roundtrip.
    let (empty_id, empty_blob) =
        FramedBlob::encode(BlobClass::Data, &[], leaf_size, Codec::Lz4).unwrap();
    assert_eq!(
        empty_id,
        hash_blob_with_leaf_size(BlobClass::Data, &[], leaf_size).unwrap()
    );
    assert!(empty_blob.header().frames.is_empty());
    assert!(empty_blob.decode_all(&empty_id).unwrap().is_empty());

    // Tampered compressed frame (leaf 0) detected.
    let f0 = hdr.frame(0).unwrap();
    let mut bad_f0 =
        framed_lz4[f0.offset as usize..f0.offset as usize + f0.stored_len as usize].to_vec();
    let last_idx = bad_f0.len() - 1;
    bad_f0[last_idx] ^= 0xFF;
    assert!(decode_framed_leaf(&hdr, 0, &bad_f0).is_err());

    let mut bad_all_f0 = framed_lz4.clone();
    bad_all_f0[f0.offset as usize + last_idx] ^= 0xFF;
    assert!(decode_framed_all(&raw_id, &bad_all_f0).is_err());

    // Tampered raw fallback frame (leaf 1) detected.
    let f1 = hdr.frame(1).unwrap();
    let mut bad_all_f1 = framed_lz4.clone();
    bad_all_f1[f1.offset as usize + 42] ^= 0x01;
    assert!(matches!(
        decode_framed_all(&raw_id, &bad_all_f1),
        Err(BlobError::DigestMismatch { .. })
    ));

    // Wrong expected_id rejected.
    let wrong_id = hash_data(b"not this blob");
    assert!(matches!(
        decode_framed_all(&wrong_id, &framed_lz4),
        Err(BlobError::BlobIdMismatch { .. })
    ));

    // Trailing garbage or truncated framed blob rejected.
    let mut with_tail = framed_lz4.clone();
    with_tail.push(0xAA);
    assert!(matches!(
        decode_framed_all(&raw_id, &with_tail),
        Err(BlobError::LengthMismatch { .. })
    ));
    assert!(matches!(
        decode_framed_all(&raw_id, &framed_lz4[..framed_lz4.len() - 1]),
        Err(BlobError::LengthMismatch { .. })
    ));
}

#[test]
fn split_fixed_determinism_and_extent_packer() {
    let tmp1 = TempDir::new("rvisor-blob-split-1");
    let tmp2 = TempDir::new("rvisor-blob-split-2");
    let store1 = LocalDirStore::open(&tmp1.0).unwrap();
    let store2 = LocalDirStore::open(&tmp2.0).unwrap();

    // Invalid cap rejected.
    assert!(matches!(
        split_fixed(&store1, b"abc", 0),
        Err(BlobError::InvalidBlobCap(0))
    ));
    assert!(matches!(
        ExtentPacker::new(&store1, 0),
        Err(BlobError::InvalidBlobCap(0))
    ));

    // Empty input produces no slices.
    assert!(split_fixed(&store1, &[], 4096).unwrap().is_empty());

    // Rule 1: Two independent writers split the same object into identical BlobSlices.
    let cap = 8192;
    let object = pseudo_random_bytes(3 * cap + 511, 777);
    let slices1 = split_fixed(&store1, &object, cap).unwrap();
    let slices2 = split_fixed(&store2, &object, cap).unwrap();
    assert_eq!(slices1, slices2);
    assert_eq!(slices1.len(), 4);
    assert_eq!(slices1[0].len as usize, cap);
    assert_eq!(slices1[3].len as usize, 511);

    let mut rebuilt = Vec::new();
    for s in &slices1 {
        assert_eq!(s.offset, 0);
        assert_eq!(s.blob_id.tag.class(), BlobClass::Data);
        rebuilt.extend(
            store1
                .get_range(&s.blob_id, u64::from(s.offset), s.len as usize)
                .unwrap(),
        );
    }
    assert_eq!(rebuilt, object);

    // Rule 2: ExtentPacker across sub-cap, exact-cap, multi-cap, and empty runs.
    let pack_cap = 1024;
    let runs: Vec<Vec<u8>> = vec![
        pseudo_random_bytes(300, 1),      // run 0: sub-cap -> blob 0 [0..300]
        pseudo_random_bytes(500, 2),      // run 1: sub-cap -> blob 0 [300..800]
        Vec::new(),                       // run 2: empty -> []
        pseudo_random_bytes(400, 3),      // run 3: triggers flush of blob 0 -> blob 1 [0..400]
        pseudo_random_bytes(pack_cap, 4), // run 4: exact cap -> flushes blob 1, gets own full blob 2
        pseudo_random_bytes(2 * pack_cap + 250, 5), // run 5: multi-cap -> 2 full blobs + 250 remainder
        pseudo_random_bytes(600, 6), // run 6: packs right after run 5's 250 remainder -> [250..850]
    ];

    let mut packer = ExtentPacker::new(&store1, pack_cap).unwrap();
    assert_eq!(packer.cap(), pack_cap);
    for (idx, run) in runs.iter().enumerate() {
        assert_eq!(packer.push(run).unwrap(), idx);
    }
    let mapped = packer.finish().unwrap();
    assert_eq!(mapped.len(), runs.len());

    // Sub-cap runs remain single contiguous slices; empty run has 0 slices; multi-cap run has 3.
    assert_eq!(mapped[0].len(), 1);
    assert_eq!(mapped[1].len(), 1);
    assert_eq!(mapped[0][0].blob_id, mapped[1][0].blob_id); // packed together
    assert_eq!(mapped[0][0].offset, 0);
    assert_eq!(mapped[1][0].offset, 300);
    assert!(mapped[2].is_empty());
    assert_eq!(mapped[3].len(), 1);
    assert_eq!(mapped[4].len(), 1);
    assert_eq!(mapped[5].len(), 3);
    assert_eq!(mapped[6].len(), 1);
    // Run 6 packed into the same blob as run 5's tail remainder!
    assert_eq!(mapped[5][2].blob_id, mapped[6][0].blob_id);
    assert_eq!(mapped[6][0].offset, 250);

    // Every stored blob respects `size <= pack_cap` and every run reconstructs byte-for-byte.
    for (orig, slices) in runs.iter().zip(&mapped) {
        let mut out = Vec::new();
        for s in slices {
            let meta = store1.head(&s.blob_id).unwrap().expect("blob exists");
            assert!(meta.size as usize <= pack_cap);
            out.extend(
                store1
                    .get_range(&s.blob_id, u64::from(s.offset), s.len as usize)
                    .unwrap(),
            );
        }
        assert_eq!(&out, orig);
    }
}

#[test]
fn local_dir_store_concurrency_versioning_delete_range_and_sidecar() {
    let tmp = TempDir::new("rvisor-blob-store-p1a");
    let store = Arc::new(LocalDirStore::open(&tmp.0).unwrap());

    // 1. Concurrent multi-threaded atomic puts + readers observe zero torn reads & no .tmp files.
    let shared_payload = Arc::new(pseudo_random_bytes(128 * 1024 + 321, 2026));
    let shared_id = hash_data(&shared_payload);
    store.put(&shared_id, &shared_payload).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();

    // 4 writer threads repeatedly overwriting the same blob + unique blobs.
    for t in 0..4usize {
        let st = Arc::clone(&store);
        let payload = Arc::clone(&shared_payload);
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            bar.wait();
            for iter in 0..30usize {
                st.put(&shared_id, &payload).expect("concurrent put shared");
                let unique = format!("thread-{t}-iter-{iter}").into_bytes();
                let (uid, _) = st.put_data(&unique).expect("concurrent put unique");
                assert_eq!(st.get(&uid).unwrap(), unique);
            }
        }));
    }

    // 4 reader threads continuously reading the shared blob and verifying byte-for-byte integrity.
    for _ in 0..4 {
        let st = Arc::clone(&store);
        let expected = Arc::clone(&shared_payload);
        let bar = Arc::clone(&barrier);
        let stop_flag = Arc::clone(&stop);
        handles.push(thread::spawn(move || {
            bar.wait();
            while !stop_flag.load(Ordering::Relaxed) {
                let got = st.get_verified(&shared_id).expect("atomic reader get");
                assert_eq!(got.len(), expected.len());
                assert_eq!(got, *expected);
            }
        }));
    }

    for h in handles.drain(..4) {
        h.join().expect("writer thread");
    }
    stop.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().expect("reader thread");
    }

    // Confirm zero leftover `.tmp-*` files in d/ and i/.
    for sub in ["d", "i"] {
        for entry in fs::read_dir(tmp.0.join(sub)).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with(".tmp-"), "leaked temp file: {name}");
        }
    }

    // 2. Version refresh on repeated put & conditional delete (`A:F12` GC freshness).
    let (gc_id, meta_v1) = store.put_data(b"gc-freshness-blob").unwrap();
    let v1 = meta_v1.version_id.clone().expect("version_id present");
    assert!(meta_v1.last_written_unix_ms > 0);

    // Rewrite refreshes version_id (new inode via atomic temp-file + rename).
    let (_, meta_v2) = store.put_data(b"gc-freshness-blob").unwrap();
    let v2 = meta_v2.version_id.clone().expect("version_id present");
    assert_ne!(v1, v2, "rewriting blob must refresh version_id");
    assert!(meta_v2.last_written_unix_ms >= meta_v1.last_written_unix_ms);

    // Deleting with stale version v1 MUST fail with VersionMismatch and keep the blob intact.
    assert!(matches!(
        store.delete(&gc_id, Some(&v1)),
        Err(BlobError::VersionMismatch { id, expected, actual })
            if id == gc_id && expected == v1 && actual.as_deref() == Some(v2.as_str())
    ));
    assert!(store.head(&gc_id).unwrap().is_some());

    // Deleting with current version v2 succeeds.
    assert!(store.delete(&gc_id, Some(&v2)).unwrap());
    assert!(store.head(&gc_id).unwrap().is_none());

    // Deleting missing blob returns Ok(false) (both conditional and unconditional).
    assert!(!store.delete(&gc_id, Some(&v2)).unwrap());
    assert!(!store.delete(&gc_id, None).unwrap());

    // 3. `get_range` and `open_file` bounds & correctness.
    let range_data = b"0123456789abcdef".to_vec();
    let (range_id, _) = store.put_data(&range_data).unwrap();
    assert_eq!(store.get_range(&range_id, 4, 6).unwrap(), b"456789");
    assert_eq!(store.get_range(&range_id, 16, 0).unwrap(), b"");
    assert!(matches!(
        store.get_range(&range_id, 15, 2),
        Err(BlobError::OutOfBounds { .. })
    ));
    assert!(matches!(
        store.get_range(&range_id, 17, 0),
        Err(BlobError::OutOfBounds { .. })
    ));
    assert!(matches!(
        store.get_range(&range_id, u64::MAX, 1),
        Err(BlobError::OutOfBounds { .. })
    ));

    let mut f = store.open_file(&range_id).unwrap();
    let mut read_back = Vec::new();
    f.read_to_end(&mut read_back).unwrap();
    assert_eq!(read_back, range_data);

    // `get_range_into` reads through the cached open file; `put` and `delete` drop it.
    assert!(store.ranges_are_local());
    let mut into = [0u8; 6];
    store.get_range_into(&range_id, 10, &mut into).unwrap();
    assert_eq!(&into, b"abcdef");
    assert!(matches!(
        store.get_range_into(&range_id, 11, &mut into),
        Err(BlobError::OutOfBounds { .. })
    ));
    // Huge `len` must return `OutOfBounds` before allocating.
    assert!(matches!(
        store.get_range(&range_id, 0, usize::MAX),
        Err(BlobError::OutOfBounds { .. })
    ));
    assert!(matches!(
        store.get_range(&range_id, 0, 1 << 40),
        Err(BlobError::OutOfBounds { .. })
    ));
    store.put(&range_id, b"ABCDEFGHIJKLMNOPQRST").unwrap();
    store.get_range_into(&range_id, 16, &mut into[..4]).unwrap();
    assert_eq!(&into[..4], b"QRST");
    assert!(store.delete(&range_id, None).unwrap());
    assert!(matches!(
        store.get_range_into(&range_id, 0, &mut into),
        Err(BlobError::NotFound(_))
    ));
    store.put(&range_id, &range_data).unwrap();

    // 4. `list` filtering by class.
    let env = IndexEnvelope::new(IndexKind::BuildIndex, vec![range_id], vec![1, 2, 3]);
    let (idx_id, _) = store.put_index(&env).unwrap();
    let data_list = store.list(Some(BlobClass::Data)).unwrap();
    let idx_list = store.list(Some(BlobClass::Index)).unwrap();
    let all_list = store.list(None).unwrap();
    assert!(
        data_list
            .iter()
            .all(|(id, _)| id.tag.class() == BlobClass::Data)
    );
    assert_eq!(idx_list.len(), 1);
    assert_eq!(idx_list[0].0, idx_id);
    assert_eq!(all_list.len(), data_list.len() + idx_list.len());

    // 5. `put_verified` rejects mismatched content.
    let wrong_id = hash_data(b"expected-content");
    assert!(matches!(
        store.put_verified(&wrong_id, b"actual-different-content", DEFAULT_LEAF_SIZE),
        Err(BlobError::BlobIdMismatch { .. })
    ));

    // 6. Sidecar `put_leaf_manifest` / `get_leaf_manifest` + raw & framed fallback.
    let lm_data = pseudo_random_bytes(100_000, 555);
    let (lm_id, _) = store.put_data(&lm_data).unwrap();
    // Before sidecar exists, `get_leaf_manifest` falls back to computing from raw blob file.
    let fallback_lm = store.get_leaf_manifest(&lm_id).unwrap();
    fallback_lm.verify_id(&lm_id).unwrap();
    assert_eq!(fallback_lm.leaf_size, DEFAULT_LEAF_SIZE);

    // Explicit sidecar with non-default leaf_size (4 KiB) works and is stored under `<root>/lm/`.
    let (custom_id, custom_lm) =
        LeafManifest::compute(BlobClass::Data, &lm_data, MIN_LEAF_SIZE).unwrap();
    store
        .put_verified(&custom_id, &lm_data, MIN_LEAF_SIZE)
        .unwrap();
    store.put_leaf_manifest(&custom_id, &custom_lm).unwrap();
    assert_eq!(store.get_leaf_manifest(&custom_id).unwrap(), custom_lm);
    assert!(tmp.0.join("lm").is_dir());

    // Mismatched manifest refused by `put_leaf_manifest`.
    assert!(matches!(
        store.put_leaf_manifest(&lm_id, &custom_lm),
        Err(BlobError::BlobIdMismatch { .. })
    ));

    // Framed blob fallback in `get_leaf_manifest` when stored without `.lm` sidecar.
    let (framed_id, framed_manifest, framed_bytes) =
        encode_framed(BlobClass::Data, &lm_data, MIN_LEAF_SIZE, Codec::Lz4).unwrap();
    store.put(&framed_id, &framed_bytes).unwrap();
    // Remove sidecar if any (from custom_id which has the same id since raw bytes & leaf_size match!).
    let _ = fs::remove_dir_all(tmp.0.join("lm"));
    let from_framed = store.get_leaf_manifest(&framed_id).unwrap();
    assert_eq!(from_framed, framed_manifest);
}

#[test]
fn cold_boot_spec_malformed_inputs_rejected_cleanly() {
    // Reject zero/invalid image BlobId on encode.
    let bad_spec_zero = ColdBootSpec {
        image: BlobId::ZERO,
        argv: vec![],
        env: vec![],
        tty: false,
        options: Default::default(),
    };
    assert!(bad_spec_zero.encode().is_err());

    let bad_spec_tag = ColdBootSpec {
        image: BlobId::new(BlobTag(0x55), [1u8; 32]),
        argv: vec![],
        env: vec![],
        tty: false,
        options: Default::default(),
    };
    assert!(bad_spec_tag.encode().is_err());

    // Valid spec baseline.
    let img_id = hash_data(b"elf-binary");
    let spec = ColdBootSpec {
        image: img_id,
        argv: vec!["/init".into(), "arg1".into()],
        env: vec!["K=V".into()],
        tty: false,
        options: Default::default(),
    };
    let env = spec.to_envelope().unwrap();
    let encoded = env.encode().unwrap();
    assert_eq!(ColdBootSpec::decode(&encoded).unwrap(), spec);

    // Wrong IndexKind rejected.
    let wrong_kind = IndexEnvelope::new(IndexKind::Manifest, env.refs.clone(), env.payload.clone());
    assert!(matches!(
        ColdBootSpec::from_envelope(&wrong_kind),
        Err(BlobError::InvalidFormat(_))
    ));

    // Wrong payload magic rejected.
    let mut bad_magic = env.clone();
    bad_magic.payload[0..4].copy_from_slice(b"XXXX");
    assert!(matches!(
        ColdBootSpec::from_envelope(&bad_magic),
        Err(BlobError::InvalidMagic { .. })
    ));

    // Unsupported spec_version rejected.
    let mut bad_ver = env.clone();
    bad_ver.payload[4..6].copy_from_slice(&4u16.to_le_bytes());
    assert!(matches!(
        ColdBootSpec::from_envelope(&bad_ver),
        Err(BlobError::UnsupportedVersion { version: 4, .. })
    ));

    // Out-of-bounds image_ref_index rejected.
    let mut bad_ref_idx = env.clone();
    bad_ref_idx.payload[6..10].copy_from_slice(&1u32.to_le_bytes());
    assert!(matches!(
        ColdBootSpec::from_envelope(&bad_ref_idx),
        Err(BlobError::InvalidFormat(_))
    ));

    // Truncated payloads at every byte offset rejected without panicking.
    for cut in 0..env.payload.len() {
        let trunc = IndexEnvelope::new(
            IndexKind::Spec,
            env.refs.clone(),
            env.payload[..cut].to_vec(),
        );
        assert!(
            ColdBootSpec::from_envelope(&trunc).is_err(),
            "expected Err for truncated spec payload len {cut}"
        );
    }

    // Trailing bytes in spec payload rejected.
    let mut trailing = env.clone();
    trailing.payload.push(0x00);
    assert!(matches!(
        ColdBootSpec::from_envelope(&trailing),
        Err(BlobError::InvalidFormat(_))
    ));

    // Invalid UTF-8 in argv rejected.
    let mut bad_utf8 = env.clone();
    // Payload: magic(4) + ver(2) + img_idx(4) + argv_count(4) + argv[0].len(4) + "/init"(5)
    bad_utf8.payload[18] = 0xFF;
    assert!(matches!(
        ColdBootSpec::from_envelope(&bad_utf8),
        Err(BlobError::InvalidFormat(_))
    ));

    // Huge bogus argv count does not OOM.
    let mut huge_count = env.clone();
    huge_count.payload[10..14].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        ColdBootSpec::from_envelope(&huge_count),
        Err(BlobError::BufferTooShort { .. })
    ));
}

#[test]
fn store_detects_on_disk_corruption_wrong_class_and_sidecar_tampering() {
    let tmp = TempDir::new("rvisor-blob-tamper");
    let store = LocalDirStore::open(&tmp.0).unwrap();

    // `get_index` rejects Data-class BlobIds.
    let (data_id, _) = store.put_data(b"not-an-index").unwrap();
    assert!(matches!(
        store.get_index(&data_id),
        Err(BlobError::InvalidBlobClass {
            expected: BlobClass::Index,
            actual: BlobClass::Data
        })
    ));

    // On-disk bit-flip caught by `get_verified`.
    let path = store.blob_path(&data_id).unwrap();
    let mut bytes = fs::read(&path).unwrap();
    bytes[0] ^= 0xFF;
    fs::write(&path, &bytes).unwrap();
    assert!(matches!(
        store.get_verified(&data_id),
        Err(BlobError::BlobIdMismatch { .. })
    ));

    // Tampered `.lm` sidecar caught by `get_leaf_manifest`.
    let raw = pseudo_random_bytes(8192, 11);
    let (lm_id, lm) = LeafManifest::compute(BlobClass::Data, &raw, MIN_LEAF_SIZE).unwrap();
    store.put_verified(&lm_id, &raw, MIN_LEAF_SIZE).unwrap();
    store.put_leaf_manifest(&lm_id, &lm).unwrap();

    let lm_path = tmp
        .0
        .join("lm")
        .join(format!("d-{}.lm", hex_encode(&lm_id.digest)));
    let mut lm_bytes = fs::read(&lm_path).unwrap();
    let last = lm_bytes.len() - 1;
    lm_bytes[last] ^= 0x01;
    fs::write(&lm_path, &lm_bytes).unwrap();
    assert!(matches!(
        store.get_leaf_manifest(&lm_id),
        Err(BlobError::BlobIdMismatch { .. })
    ));
}

#[test]
fn gc_conditional_delete_vs_rewrite_serialization() {
    let tmp = TempDir::new("rvisor-blob-gc-race");
    let store = Arc::new(LocalDirStore::open(&tmp.0).unwrap());

    let payload = b"repeating-snapshot-content".to_vec();
    let (id, _) = store.put_data(&payload).unwrap();

    // Repeatedly observe version v, rewrite concurrently, then attempt conditional delete on v.
    // Because every rewrite creates a fresh inode and delete is serialized against rename on
    // the same stripe lock, a stale version must NEVER delete the freshly rewritten blob.
    let mut mismatch_count = 0usize;
    for _ in 0..50 {
        let meta_old = store.head(&id).unwrap().expect("blob exists");
        let v_old = meta_old.version_id.expect("version_id");

        let barrier = Arc::new(Barrier::new(2));
        let st_w = Arc::clone(&store);
        let p_w = payload.clone();
        let b_w = Arc::clone(&barrier);
        let writer = thread::spawn(move || {
            b_w.wait();
            st_w.put(&id, &p_w).expect("rewrite blob")
        });

        let st_d = Arc::clone(&store);
        let v_d = v_old.clone();
        let b_d = Arc::clone(&barrier);
        let deleter = thread::spawn(move || {
            b_d.wait();
            st_d.delete(&id, Some(&v_d))
        });

        let new_meta = writer.join().unwrap();
        let del_res = deleter.join().unwrap();

        match del_res {
            Ok(true) => {
                // Delete won the stripe lock BEFORE writer's rename, so writer's rename placed
                // the fresh blob immediately after; the blob MUST still exist with new_meta's version!
                let after = store.head(&id).unwrap().expect("blob must survive rewrite");
                assert_eq!(after.version_id, new_meta.version_id);
            }
            Err(BlobError::VersionMismatch { .. }) => {
                // Writer won the stripe lock BEFORE delete, so stale delete was rejected!
                mismatch_count += 1;
                let after = store.head(&id).unwrap().expect("blob must remain intact");
                assert_eq!(after.version_id, new_meta.version_id);
            }
            other => panic!("unexpected delete result: {other:?}"),
        }
    }

    // Regardless of scheduling order across 50 races, the blob survived every single iteration.
    let _ = mismatch_count;
    assert_eq!(store.get_verified(&id).unwrap(), payload);
}

#[test]
fn a_short_framed_header_prefix_names_a_length_that_gets_further() {
    // 256 leaves of 4 KiB: the embedded manifest alone is 8,216 bytes.
    let raw: Vec<u8> = (0..256 * 4096).map(|i| (i / 4096) as u8).collect();
    let (_, _, framed) = encode_framed(BlobClass::Data, &raw, 4096, Codec::Lz4).unwrap();
    let whole = decode_framed_header(&framed).unwrap();
    let manifest_end = 8 + 24 + 256 * 32;
    assert_eq!(whole.header_len, manifest_end + 256 * 20);

    for (cut, rounds) in [
        (0, 4),
        (4, 4),
        (8, 3),
        (20, 3),
        (32, 2),
        (8192, 2),
        (manifest_end, 1),
        (whole.header_len - 1, 1),
        (whole.header_len, 0),
    ] {
        let mut len = cut;
        let mut taken = 0;
        let header = loop {
            match decode_framed_header(&framed[..len]) {
                Ok(header) => break header,
                Err(BlobError::BufferTooShort { expected, actual }) => {
                    assert_eq!(actual, len);
                    assert!(expected > len && expected <= whole.header_len, "cut {cut}");
                    len = expected;
                    taken += 1;
                }
                Err(err) => panic!("cut {cut}: {err:?}"),
            }
        };
        assert_eq!(
            (header.header_len, taken),
            (whole.header_len, rounds),
            "cut {cut}"
        );
    }
}
