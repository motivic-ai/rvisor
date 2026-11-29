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
}
