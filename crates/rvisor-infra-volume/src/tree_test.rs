use rvisor_blob::LocalDirStore;

use super::*;
use crate::proto::{FileKind, ROOT_INODE};

fn temp_dir(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-vol-tree-{label}-"))
        .tempdir()
        .expect("create temp dir")
}

#[test]
fn cow_tree_roundtrip_structural_sharing_and_envelope_gc_walk() {
    let dir = temp_dir("cow");
    let store = LocalDirStore::open(dir.path()).unwrap();

    let (blob_a, _) = store.put_data(&vec![0xAA; 4096]).unwrap();
    let (blob_b, _) = store.put_data(&vec![0xBB; 4096]).unwrap();
    let (blob_c, _) = store.put_data(&vec![0xCC; 4096]).unwrap();

    let mut inodes = BTreeMap::new();
    inodes.insert(
        ROOT_INODE,
        TreeInode {
            attr: InodeAttr {
                symlink_target: None,
                inode: ROOT_INODE,
                parent: ROOT_INODE,
                kind: FileKind::Directory,
                mode: 0o755,
                uid: 0,
                gid: 0,
                size: 0,
                mtime_unix_ms: 100,
                atime_unix_ms: 100,
                nlink: 2,
            },
            entries: BTreeMap::from([("a".into(), 2), ("b".into(), 70)]),
            extents: BTreeMap::new(),
        },
    );
    inodes.insert(
        2,
        TreeInode {
            attr: InodeAttr {
                symlink_target: None,
                inode: 2,
                parent: ROOT_INODE,
                kind: FileKind::Regular,
                mode: 0o644,
                uid: 1000,
                gid: 1000,
                size: 4096,
                mtime_unix_ms: 100,
                atime_unix_ms: 100,
                nlink: 1,
            },
            entries: BTreeMap::new(),
            extents: BTreeMap::from([(
                0,
                Extent {
                    file_offset: 0,
                    len: 4096,
                    backing: ExtentBacking::Blob(BlobSlice {
                        blob_id: blob_a,
                        offset: 0,
                        len: 4096,
                    }),
                    version: 1,
                },
            )]),
        },
    );
    inodes.insert(
        70,
        TreeInode {
            attr: InodeAttr {
                symlink_target: None,
                inode: 70,
                parent: ROOT_INODE,
                kind: FileKind::Regular,
                mode: 0o644,
                uid: 1000,
                gid: 1000,
                size: 4096,
                mtime_unix_ms: 100,
                atime_unix_ms: 100,
                nlink: 1,
            },
            entries: BTreeMap::new(),
            extents: BTreeMap::from([(
                0,
                Extent {
                    file_offset: 0,
                    len: 4096,
                    backing: ExtentBacking::Blob(BlobSlice {
                        blob_id: blob_b,
                        offset: 0,
                        len: 4096,
                    }),
                    version: 1,
                },
            )]),
        },
    );

    let snap1 = VolumeTreeSnapshot {
        volume_id: 7,
        next_inode: 71,
        log_index: 5,
        inodes: inodes.clone(),
    };
    let (root1, mut cow) = snap1.store(&store).unwrap();
    let shard0_before = cow.shard_blobs[&0];
    let shard1_before = cow.shard_blobs[&1];

    // Mutate only inode 70 (shard 1) and flush dirty shard 1; shard 0 must be reused CoW!
    inodes.get_mut(&70).unwrap().extents.insert(
        0,
        Extent {
            file_offset: 0,
            len: 4096,
            backing: ExtentBacking::Blob(BlobSlice {
                blob_id: blob_c,
                offset: 0,
                len: 4096,
            }),
            version: 2,
        },
    );
    let dirty = BTreeSet::from([shard_for_inode(70)]);
    let root2 = cow.flush_dirty(&store, 7, 71, 6, &inodes, &dirty).unwrap();
    assert_ne!(root1, root2);
    assert_eq!(cow.shard_blobs[&0], shard0_before);
    assert_ne!(cow.shard_blobs[&1], shard1_before);

    // Full roundtrip load of both root1 and root2.
    let (loaded1, _) = VolumeTreeSnapshot::load(&store, root1).unwrap();
    assert_eq!(loaded1, snap1);
    let (loaded2, _) = VolumeTreeSnapshot::load(&store, root2).unwrap();
    assert_eq!(loaded2.inodes, inodes);
    assert_eq!(loaded2.log_index, 6);

    // Header-only GC walk from root2 finds blob_a and blob_c (and root2 + shards), NOT blob_b.
    let reachable_v2 = walk_reachable_blobs(&store, &[root2], &[]).unwrap();
    assert!(reachable_v2.contains(&root2));
    assert!(reachable_v2.contains(&blob_a));
    assert!(reachable_v2.contains(&blob_c));
    assert!(!reachable_v2.contains(&blob_b));

    // Header-only GC walk retaining both root1 and root2 preserves blob_b too!
    let reachable_both = walk_reachable_blobs(&store, &[root1, root2], &[]).unwrap();
    assert!(reachable_both.contains(&blob_a));
    assert!(reachable_both.contains(&blob_b));
    assert!(reachable_both.contains(&blob_c));
}
