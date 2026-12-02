#![forbid(unsafe_code)]

//! Tests for `SnapshotParts`, delta-written / full-read `ExtentTree`, `SnapshotManifest`
//! provenance-only parent tracking, and `FamilyArenaStore` prefix deletion & copy-out (Issue #100).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_blob::{
    BlobStore, DEFAULT_BLOB_CAP, EXTENT_PAGE_SIZE, ExtentTree, FamilyArenaStore, FamilyId,
    IndexEnvelope, IndexKind, LocalDirStore, SnapshotKind, SnapshotManifest, SnapshotMode,
    SnapshotParts,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rv-snap-delta-{label}-{}-{n}", std::process::id()));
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

fn fill_pattern(buf: &mut [u8], seed: u64) {
    let mut s = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    for (i, b) in buf.iter_mut().enumerate() {
        if i % 8 == 0 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
        }
        *b = ((s >> ((i & 7) * 8)) & 0xff) as u8;
    }
}

#[test]
fn snapshot_parts_invariants_and_manifest_parent_not_in_gc_refs() {
    // FILESYSTEM alone = image-only snapshot (valid).
    assert!(SnapshotParts::FILESYSTEM.validate().is_ok());
    assert!(SnapshotParts::FILESYSTEM.is_image_only());

    // FILESYSTEM + MEMORY (valid).
    let fs_mem = SnapshotParts::FILESYSTEM.union(SnapshotParts::MEMORY);
    assert!(fs_mem.validate().is_ok());
    assert!(!fs_mem.is_image_only());

    // FILESYSTEM + MEMORY + GPU (valid).
    let fs_mem_gpu = fs_mem.union(SnapshotParts::GPU);
    assert!(fs_mem_gpu.validate().is_ok());

    // Invalid combinations: empty, MEMORY without FILESYSTEM, GPU without MEMORY.
    assert!(SnapshotParts::default().validate().is_err());
    assert!(SnapshotParts::MEMORY.validate().is_err());
    assert!(SnapshotParts::GPU.validate().is_err());
    assert!(
        SnapshotParts::FILESYSTEM
            .union(SnapshotParts::GPU)
            .validate()
            .is_err()
    );
    assert_eq!(SnapshotParts::FS_AND_MEMORY, fs_mem);
    assert_eq!(SnapshotParts::FULL_GPU, fs_mem_gpu);

    // Exhaustive wire <-> blob SnapshotParts conversion agreement over all 256 u8 values
    // (PR #176 / wire v2 contract).
    assert_eq!(
        SnapshotParts::from_wire(rvisor_protocol::SnapshotParts::FILESYSTEM).unwrap(),
        SnapshotParts::FILESYSTEM
    );
    assert_eq!(
        SnapshotParts::from_wire(rvisor_protocol::SnapshotParts::FS_AND_MEMORY).unwrap(),
        SnapshotParts::FS_AND_MEMORY
    );
    assert_eq!(
        SnapshotParts::from_wire(rvisor_protocol::SnapshotParts::FULL_GPU).unwrap(),
        SnapshotParts::FULL_GPU
    );
    assert!(SnapshotParts::from_wire(rvisor_protocol::SnapshotParts::NONE).is_err());

    let mut valid_count = 0usize;
    for raw in 0u8..=u8::MAX {
        let wire = rvisor_protocol::SnapshotParts(raw);
        let wire_ok = wire.validate().is_ok();
        let blob_res = SnapshotParts::try_from(wire);
        assert_eq!(
            blob_res.is_ok(),
            wire_ok,
            "wire vs blob SnapshotParts validity mismatch for {raw:#04x}"
        );
        if let Ok(blob_parts) = blob_res {
            valid_count += 1;
            assert_eq!(blob_parts.0, u32::from(raw));
            let roundtrip: rvisor_protocol::SnapshotParts = blob_parts.try_into().unwrap();
            assert_eq!(roundtrip, wire);
            assert_eq!(blob_parts.to_wire().unwrap(), wire);
        } else {
            assert!(
                rvisor_protocol::SnapshotParts::try_from(SnapshotParts(u32::from(raw))).is_err()
            );
        }
    }
    assert_eq!(
        valid_count, 3,
        "only FILESYSTEM, FS_AND_MEMORY, FULL_GPU are valid"
    );

    // High-order bits above u8 in blob SnapshotParts must be rejected on to_wire().
    for bad in [
        SnapshotParts(1 << 8),
        SnapshotParts(SnapshotParts::FILESYSTEM.0 | (1 << 8)),
        SnapshotParts(SnapshotParts::FS_AND_MEMORY.0 | (1 << 31)),
        SnapshotParts(u32::MAX),
    ] {
        assert!(bad.to_wire().is_err());
        assert!(rvisor_protocol::SnapshotParts::try_from(bad).is_err());
    }

    // Verify SnapshotManifest round-trips and keeps `parent_snapshot` out of `IndexEnvelope.refs`.
    let tmp = TempDir::new("manifest");
    let store = LocalDirStore::open(tmp.path().join("blobs")).unwrap();
    let (fs_root, _) = store
        .put_index(&IndexEnvelope::new(
            IndexKind::ImageIndex,
            vec![],
            b"fs".to_vec(),
        ))
        .unwrap();
    let (base_img, _) = store
        .put_index(&IndexEnvelope::new(
            IndexKind::ImageIndex,
            vec![],
            b"base".to_vec(),
        ))
        .unwrap();
    let (parent_id, _) = store
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![],
            b"old".to_vec(),
        ))
        .unwrap();
    let (mem_tree, _) =
        ExtentTree::write_full(&store, &vec![0u8; 64 * 1024], DEFAULT_BLOB_CAP, &[]).unwrap();

    let manifest = SnapshotManifest {
        parts: fs_mem,
        mode: SnapshotMode::Delta,
        kind: SnapshotKind::Durable,
        family_id: Some(FamilyId::new(42)),
        parent_snapshot: Some(parent_id),
        base_image: Some(base_img),
        fs_root,
        memory_tree_root: Some(mem_tree.root_blob()),
        memory_size: 64 * 1024,
        gpu_tree_root: None,
        gpu_size: 0,
        schema_epoch: 1,
        arch: 1,
        created_unix_ms: 1_700_000_000_000,
    };
    let env = manifest.to_envelope().unwrap();
    assert!(
        !env.refs.contains(&parent_id),
        "parent_snapshot must be provenance-only and NEVER appear in IndexEnvelope.refs"
    );
    assert!(env.refs.contains(&fs_root));
    assert!(env.refs.contains(&base_img));
    assert!(env.refs.contains(&mem_tree.root_blob()));

    let (mid, _) = manifest.store_to(&store).unwrap();
    let decoded = SnapshotManifest::load_from(&store, &mid).unwrap();
    assert_eq!(decoded, manifest);
}

#[test]
fn delta_chain_depth_100_matches_full_snapshot_byte_for_byte_with_false_dirt_suppression() {
    let tmp = TempDir::new("depth100");
    let arena = FamilyArenaStore::open(tmp.path().join("arena")).unwrap();
    let shared = arena.shared_store();

    let total_size = 4 * 1024 * 1024usize; // 4 MiB = 1024 pages = 8 leaf buckets
    let mut truth = vec![0u8; total_size];
    fill_pattern(&mut truth[..2 * 1024 * 1024], 1);

    let (mut tree, full_stats) =
        ExtentTree::write_full(shared.as_ref(), &truth, 1024 * 1024, &[]).unwrap();
    assert_eq!(full_stats.data_bytes_written, 2 * 1024 * 1024);

    let fid = FamilyId::new(7);
    let overlay = arena.overlay_store(fid).unwrap();

    // Stack 100 deltas, each modifying 4 real pages + 2 false-dirt pages (identical to truth).
    let mut total_false_dirt_pages = 0u64;
    for step in 1u64..=100 {
        let mut writes: Vec<(u64, Vec<u8>)> = Vec::new();
        for k in 0..4u64 {
            let page_idx = ((step * 37 + k * 131) % 1024) as usize;
            let off = page_idx * EXTENT_PAGE_SIZE as usize;
            let mut page = vec![0u8; EXTENT_PAGE_SIZE as usize];
            fill_pattern(&mut page, step * 1000 + k);
            writes.push((off as u64, page));
        }
        // Add 2 false-dirt pages whose bytes already match `truth`.
        for k in 0..2u64 {
            let page_idx = ((step * 17 + k * 53) % 512) as usize;
            let off = page_idx * EXTENT_PAGE_SIZE as usize;
            if !writes.iter().any(|(o, _)| *o == off as u64) {
                writes.push((
                    off as u64,
                    truth[off..off + EXTENT_PAGE_SIZE as usize].to_vec(),
                ));
            }
        }
        let borrowed: Vec<(u64, &[u8])> = writes.iter().map(|(o, b)| (*o, b.as_slice())).collect();
        let (next_tree, dstats) = tree
            .write_delta(overlay.as_ref(), &borrowed, Some(&truth), 1024 * 1024)
            .unwrap();
        total_false_dirt_pages += dstats.false_dirt_pages;
        assert!(dstats.data_bytes_written <= 4 * EXTENT_PAGE_SIZE);
        for (o, b) in &writes {
            truth[*o as usize..*o as usize + b.len()].copy_from_slice(b);
        }
        tree = next_tree;
    }

    assert!(
        total_false_dirt_pages >= 150,
        "false-dirt pages should be skipped"
    );

    // Tree depth at delta depth 100 MUST stay identical to a full snapshot of the same size!
    let (fresh_full, _) =
        ExtentTree::write_full(shared.as_ref(), &truth, 1024 * 1024, &[]).unwrap();
    assert_eq!(tree.height(), fresh_full.height());

    // Cold-load delta tree directly from its root BlobId (never touching any parent!) and compare.
    let reloaded = ExtentTree::load(overlay.as_ref(), tree.root_blob(), total_size as u64).unwrap();
    let restored_bytes = reloaded
        .read_bytes(overlay.as_ref(), 0, total_size)
        .unwrap();
    assert_eq!(restored_bytes, truth);

    // Copy-out snapshot from family to standalone full snapshot in `shared`, then delete the
    // entire family arena prefix — the copied-out full snapshot MUST still restore byte-for-byte!
    let (fs_root, _) = shared
        .put_index(&IndexEnvelope::new(
            IndexKind::ImageIndex,
            vec![],
            b"fs".to_vec(),
        ))
        .unwrap();
    let delta_manifest = SnapshotManifest {
        parts: SnapshotParts::FILESYSTEM.union(SnapshotParts::MEMORY),
        mode: SnapshotMode::Delta,
        kind: SnapshotKind::Durable,
        family_id: Some(fid),
        parent_snapshot: None,
        base_image: Some(fs_root),
        fs_root,
        memory_tree_root: Some(tree.root_blob()),
        memory_size: total_size as u64,
        gpu_tree_root: None,
        gpu_size: 0,
        schema_epoch: 1,
        arch: 1,
        created_unix_ms: 1000,
    };
    let (delta_mid, _) = delta_manifest.store_to(overlay.as_ref()).unwrap();

    let copy_out = arena
        .copy_out_to_full(fid, &delta_mid, 1024 * 1024, &[(0, 64 * 1024)])
        .unwrap();
    let purged = arena.delete_family_prefix(fid).unwrap();
    assert!(purged.blobs_removed > 0);
    assert!(!arena.family_dir(fid).exists());

    // Restore from ONLY `shared` (family arena is completely gone!).
    let full_manifest =
        SnapshotManifest::load_from(shared.as_ref(), &copy_out.full_manifest).unwrap();
    assert_eq!(full_manifest.mode, SnapshotMode::Full);
    assert!(full_manifest.family_id.is_none());
    let full_reloaded = ExtentTree::load(
        shared.as_ref(),
        full_manifest.memory_tree_root.unwrap(),
        full_manifest.memory_size,
    )
    .unwrap();
    let full_bytes = full_reloaded
        .read_bytes(shared.as_ref(), 0, total_size)
        .unwrap();
    assert_eq!(full_bytes, truth);
    assert!(
        copy_out.blobs_read_from_family > 0,
        "copy_out_to_full must count family data blobs read during memory rewrite"
    );
}

#[test]
fn issue100_review_hardening_rvet_rvmf_bounds_peer_and_copy_out_fail_closed() {
    let tmp = TempDir::new("hardening");
    let arena = FamilyArenaStore::open(tmp.path().join("arena")).unwrap();
    let shared = arena.shared_store();

    // 1. Unknown SnapshotParts bits must be rejected.
    assert!(SnapshotParts(1 << 5).validate().is_err());
    assert!(
        SnapshotParts(SnapshotParts::FILESYSTEM.0 | (1 << 10))
            .validate()
            .is_err()
    );

    // 2. Unaligned / oversized blob_cap and short base_bytes must fail cleanly without panicking.
    let page_data = vec![0xABu8; 8192];
    assert!(ExtentTree::write_full(shared.as_ref(), &page_data, 5000, &[]).is_err());
    assert!(ExtentTree::write_full(shared.as_ref(), &page_data, 1024, &[]).is_err());
    let (tree, _) = ExtentTree::write_full(shared.as_ref(), &page_data, 4096, &[]).unwrap();
    assert!(
        tree.write_delta(
            shared.as_ref(),
            &[(0, &page_data[..4096])],
            Some(&[0u8; 4096]),
            4096
        )
        .is_err()
    );
    assert!(
        tree.write_delta(shared.as_ref(), &[(0, &page_data[..4096])], None, 5000)
            .is_err()
    );
    assert!(
        tree.write_delta(
            shared.as_ref(),
            &[(u64::MAX - 4095, &page_data)],
            None,
            4096
        )
        .is_err()
    );

    // 3. Zero-length out-of-bounds resolve_range / resolve_range_cold must return OutOfBounds.
    assert!(tree.resolve_range(16384, 0).is_err());
    assert!(
        ExtentTree::resolve_range_cold(shared.as_ref(), tree.root_blob(), 16384, 0, 8192).is_err()
    );
    // Valid cold resolve works and matches warm resolve.
    let (cold_runs, reads) =
        ExtentTree::resolve_range_cold(shared.as_ref(), tree.root_blob(), 0, 8192, 8192).unwrap();
    assert_eq!(cold_runs, tree.resolve_range(0, 8192).unwrap());
    assert!(reads >= 1);

    // 4. Malformed RVET internal nodes (level > EXTENT_MAX_HEIGHT, unsorted slots, non-index child)
    // and malformed leaves (out-of-bucket, unsorted, non-data blob ref) must be rejected cleanly.
    let (dummy_data_id, _) = shared.put_data(b"hello").unwrap();
    let (dummy_idx_id, _) = shared
        .put_index(&IndexEnvelope::new(
            IndexKind::ImageIndex,
            vec![],
            b"idx".to_vec(),
        ))
        .unwrap();

    // High level (> 8) that previously overflowed 64u64.pow(level - 1) to 0 in release mode!
    let mut bad_lvl = Vec::new();
    bad_lvl.extend_from_slice(&rvisor_blob::EXTENT_TREE_MAGIC);
    bad_lvl.extend_from_slice(&rvisor_blob::EXTENT_TREE_VERSION.to_le_bytes());
    bad_lvl.push(2); // internal
    bad_lvl.push(15); // > EXTENT_MAX_HEIGHT (8)
    bad_lvl.extend_from_slice(&0u64.to_le_bytes());
    bad_lvl.extend_from_slice(&1u32.to_le_bytes());
    bad_lvl.extend_from_slice(&0u32.to_le_bytes());
    bad_lvl.extend_from_slice(&[0, 0, 0, 0]);
    bad_lvl.extend_from_slice(&0u32.to_le_bytes());
    let bad_env = IndexEnvelope::new(IndexKind::ExtentTreeNode, vec![dummy_idx_id], bad_lvl);
    assert!(rvisor_blob::ExtentTreeNode::from_envelope(&bad_env).is_err());

    // Unsorted / duplicate slots in internal node.
    let mut bad_slots = Vec::new();
    bad_slots.extend_from_slice(&rvisor_blob::EXTENT_TREE_MAGIC);
    bad_slots.extend_from_slice(&rvisor_blob::EXTENT_TREE_VERSION.to_le_bytes());
    bad_slots.push(2);
    bad_slots.push(1);
    bad_slots.extend_from_slice(&0u64.to_le_bytes());
    bad_slots.extend_from_slice(&2u32.to_le_bytes());
    bad_slots.extend_from_slice(&0u32.to_le_bytes());
    bad_slots.extend_from_slice(&[3, 0, 0, 0]);
    bad_slots.extend_from_slice(&0u32.to_le_bytes());
    bad_slots.extend_from_slice(&[1, 0, 0, 0]);
    bad_slots.extend_from_slice(&0u32.to_le_bytes());
    let bad_slots_env =
        IndexEnvelope::new(IndexKind::ExtentTreeNode, vec![dummy_idx_id], bad_slots);
    assert!(rvisor_blob::ExtentTreeNode::from_envelope(&bad_slots_env).is_err());

    // Non-data ref in leaf Blob run rejected.
    let bad_leaf = rvisor_blob::ExtentTreeNode::Leaf {
        bucket_index: 0,
        runs: vec![rvisor_blob::ExtentRun {
            guest_offset: 0,
            len: 4096,
            source: rvisor_blob::ExtentSource::Blob {
                blob_id: dummy_idx_id,
                blob_offset: 0,
            },
        }],
    };
    let bad_leaf_env = bad_leaf.to_envelope().unwrap();
    assert!(rvisor_blob::ExtentTreeNode::from_envelope(&bad_leaf_env).is_err());

    // Unaligned blob_offset in leaf Blob run rejected; page-aligned blob_offset accepted.
    for unaligned_off in [1u32, 512, 4095, 4097, 8190] {
        let unaligned_leaf = rvisor_blob::ExtentTreeNode::Leaf {
            bucket_index: 0,
            runs: vec![rvisor_blob::ExtentRun {
                guest_offset: 0,
                len: 4096,
                source: rvisor_blob::ExtentSource::Blob {
                    blob_id: dummy_data_id,
                    blob_offset: unaligned_off,
                },
            }],
        };
        let env = unaligned_leaf.to_envelope().unwrap();
        assert!(
            rvisor_blob::ExtentTreeNode::from_envelope(&env).is_err(),
            "blob_offset {unaligned_off} must be rejected at decode"
        );
    }
    for aligned_off in [0u32, 4096, 8192, 256 * 1024] {
        let aligned_leaf = rvisor_blob::ExtentTreeNode::Leaf {
            bucket_index: 0,
            runs: vec![rvisor_blob::ExtentRun {
                guest_offset: 0,
                len: 4096,
                source: rvisor_blob::ExtentSource::Blob {
                    blob_id: dummy_data_id,
                    blob_offset: aligned_off,
                },
            }],
        };
        let env = aligned_leaf.to_envelope().unwrap();
        let decoded = rvisor_blob::ExtentTreeNode::from_envelope(&env).unwrap();
        assert_eq!(decoded, aligned_leaf);
    }

    // Cyclic / level-mismatched internal node chain rejected cleanly without stack overflow or loop.
    let level1_bad = rvisor_blob::ExtentTreeNode::Internal {
        level: 1,
        base_bucket: 0,
        children: vec![(0, dummy_idx_id)],
    };
    let (l1_id, _) = shared
        .put_index(&level1_bad.to_envelope().unwrap())
        .unwrap();
    let level1_parent = rvisor_blob::ExtentTreeNode::Internal {
        level: 1,
        base_bucket: 0,
        children: vec![(0, l1_id)],
    };
    let (l1_parent_id, _) = shared
        .put_index(&level1_parent.to_envelope().unwrap())
        .unwrap();
    assert!(ExtentTree::load(shared.as_ref(), l1_parent_id, 512 * 1024).is_err());
    assert!(
        ExtentTree::resolve_range_cold(shared.as_ref(), l1_parent_id, 0, 4096, 512 * 1024).is_err()
    );

    // 5. ExtentSource::Peer in ExtentTree::read_bytes MUST fail closed (never zero-fill!).
    let peer_leaf = rvisor_blob::ExtentTreeNode::Leaf {
        bucket_index: 0,
        runs: vec![rvisor_blob::ExtentRun {
            guest_offset: 0,
            len: 4096,
            source: rvisor_blob::ExtentSource::Peer {
                worker_id: 7,
                job_id: rvisor_protocol::JobId::new(1, 9),
                placement_epoch: rvisor_protocol::PlacementEpoch(1),
                src_offset: 0,
            },
        }],
    };
    let (peer_root, _) = shared.put_index(&peer_leaf.to_envelope().unwrap()).unwrap();
    let peer_tree = ExtentTree::load(shared.as_ref(), peer_root, 4096).unwrap();
    assert!(peer_tree.read_bytes(shared.as_ref(), 0, 4096).is_err());

    // 6. SnapshotManifest rejects non-zero memory_size without MEMORY and extra unused refs.
    let bad_manifest = SnapshotManifest {
        parts: SnapshotParts::FILESYSTEM,
        mode: SnapshotMode::Full,
        kind: SnapshotKind::Durable,
        family_id: None,
        parent_snapshot: None,
        base_image: None,
        fs_root: dummy_idx_id,
        memory_tree_root: None,
        memory_size: 4096, // invalid when MEMORY not set
        gpu_tree_root: None,
        gpu_size: 0,
        schema_epoch: 1,
        arch: 1,
        created_unix_ms: 1,
    };
    assert!(bad_manifest.validate().is_err());

    // 7. FamilyOverlayStore::list deduplicates and sorts blobs present in both family & shared.
    let fid = FamilyId::new(77);
    let fam_store = arena.family_store(fid).unwrap();
    fam_store.put(&dummy_data_id, b"hello").unwrap();
    let ov = arena.overlay_store(fid).unwrap();
    let listed = ov.list(Some(rvisor_protocol::BlobClass::Data)).unwrap();
    let occurrences = listed.iter().filter(|(id, _)| *id == dummy_data_id).count();
    assert_eq!(occurrences, 1, "FamilyOverlayStore::list must deduplicate");

    // 8. copy_out_to_full fails closed if fs_root is missing from both family and shared!
    let missing_fs = rvisor_blob::hash_index(b"missing-fs-root");
    let broken_manifest = SnapshotManifest {
        parts: SnapshotParts::FILESYSTEM,
        mode: SnapshotMode::Delta,
        kind: SnapshotKind::Durable,
        family_id: Some(fid),
        parent_snapshot: None,
        base_image: None,
        fs_root: missing_fs,
        memory_tree_root: None,
        memory_size: 0,
        gpu_tree_root: None,
        gpu_size: 0,
        schema_epoch: 1,
        arch: 1,
        created_unix_ms: 1,
    };
    let (broken_mid, _) = broken_manifest.store_to(ov.as_ref()).unwrap();
    assert!(
        arena
            .copy_out_to_full(fid, &broken_mid, DEFAULT_BLOB_CAP, &[])
            .is_err(),
        "copy_out_to_full must fail closed on missing fs_root"
    );
}
