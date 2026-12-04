use std::sync::Arc;

use rvisor_blob::{BlobStore, IndexEnvelope, IndexKind, MemoryStore, hash_data};
use rvisor_protocol::BlobId;

use super::*;

fn dummy_blob(tag: u8) -> BlobId {
    hash_data(&[tag; 64])
}

#[test]
fn cow_btree_splits_reuses_and_coalesces() {
    let store = Arc::new(MemoryStore::new());
    let cfg = ExtentTreeConfig {
        max_leaf_entries: 8,
        max_internal_children: 4,
    };
    let writer = ExtentTreeWriter::new(store.as_ref(), cfg).unwrap();

    let b0 = dummy_blob(1);
    let initial: Vec<ExtentEntry> = (0..64u64)
        .map(|i| {
            ExtentEntry::new(
                address_space_object_id(1),
                i * 4,
                2,
                ExtentBacking::Blob {
                    blob_id: b0,
                    blob_offset: (i as u32) * 8192,
                    len: 8192,
                },
            )
        })
        .collect();
    let (root0, stats0) = writer.build_from_sorted(&initial).unwrap();
    assert!(stats0.tree_height >= 2);

    // Update 1 single page in the middle of entry #20 (page 80..81):
    // splits entry [80..82) into [80..81) new + [81..82) clean!
    let b1 = dummy_blob(2);
    let (root1, stats1) = writer
        .apply_updates(
            Some(root0),
            &[ExtentUpdate::set(
                address_space_object_id(1),
                80,
                1,
                ExtentBacking::Blob {
                    blob_id: b1,
                    blob_offset: 0,
                    len: 4096,
                },
            )],
        )
        .unwrap();
    assert_ne!(root0, root1);
    assert!(
        stats1.subtrees_reused > 0,
        "untouched subtrees must be reused without rewriting"
    );
    assert!(
        stats1.index_nodes_written <= 5,
        "single-page delta on height-3 tree (with leaf+parent split) must only rewrite O(log N) path nodes, wrote {}",
        stats1.index_nodes_written
    );

    let reader = ExtentTreeReader::new(store, root1);
    let e80 = reader
        .lookup_page(address_space_object_id(1), 80)
        .unwrap()
        .unwrap();
    assert_eq!(
        e80.backing,
        ExtentBacking::Blob {
            blob_id: b1,
            blob_offset: 0,
            len: 4096
        }
    );
    let e81 = reader
        .lookup_page(address_space_object_id(1), 81)
        .unwrap()
        .unwrap();
    assert_eq!(
        e81.backing,
        ExtentBacking::Blob {
            blob_id: b0,
            blob_offset: 20 * 8192 + 4096,
            len: 4096
        }
    );

    // Verify envelope-only ref traversal on root1 discovers children.
    let raw_root = reader.store().get(&root1).unwrap();
    let (kind, refs) = IndexEnvelope::parse_refs(&raw_root).unwrap();
    assert_eq!(kind, IndexKind::ExtentTreeNode);
    assert!(!refs.is_empty());
}

#[test]
fn next_entry_at_or_after_and_prev_entry_before_across_multilevel_tree() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let (blob, _) = store.put_data(&vec![0x77u8; 4096]).unwrap();
    let writer = ExtentTreeWriter::new(
        store.as_ref(),
        ExtentTreeConfig {
            max_leaf_entries: 4,
            max_internal_children: 4,
        },
    )
    .unwrap();

    let mut entries = Vec::new();
    for obj in 1..=3u64 {
        let oid = address_space_object_id(obj);
        for i in 0..25u64 {
            let page_start = i * 5 + 2;
            let backing = if i % 3 == 0 {
                ExtentBacking::Zero { len: 8192 }
            } else {
                ExtentBacking::Blob {
                    blob_id: blob,
                    blob_offset: 0,
                    len: 4096,
                }
            };
            let page_count = if i % 3 == 0 { 2 } else { 1 };
            entries.push(ExtentEntry::new(oid, page_start, page_count, backing));
        }
    }
    let (root, stats) = writer.build_from_sorted(&entries).unwrap();
    assert!(
        stats.tree_height >= 3,
        "expected height >= 3 tree, got {}",
        stats.tree_height
    );

    let reader = ExtentTreeReader::new(store, root);
    for obj in 0..=4u64 {
        let oid = address_space_object_id(obj);
        for page in 0..135u64 {
            let expected_next = entries
                .iter()
                .copied()
                .find(|e| e.object_id == oid && e.end_page().unwrap() > page);
            let actual_next = reader.next_entry_at_or_after(oid, page).unwrap();
            assert_eq!(
                actual_next, expected_next,
                "next_entry_at_or_after mismatch at obj={obj}, page={page}"
            );

            let expected_prev = entries
                .iter()
                .rev()
                .copied()
                .find(|e| e.object_id == oid && e.page_start < page);
            let actual_prev = reader.prev_entry_before(oid, page).unwrap();
            assert_eq!(
                actual_prev, expected_prev,
                "prev_entry_before mismatch at obj={obj}, page={page}"
            );
        }
    }
}
