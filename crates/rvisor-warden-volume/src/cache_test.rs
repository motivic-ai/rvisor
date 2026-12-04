use super::*;
use crate::proto::FileKind;

fn test_entry(size: u64) -> InodeCacheEntry {
    InodeCacheEntry::new(
        InodeAttr {
            symlink_target: None,
            inode: 42,
            parent: 1,
            kind: FileKind::Regular,
            mode: 0o644,
            uid: 0,
            gid: 0,
            size,
            mtime_unix_ms: 1,
            atime_unix_ms: 1,
            nlink: 1,
        },
        Vec::new(),
    )
}

#[test]
fn dirty_ranges_coalesce_split_and_respect_snapshot_barrier() {
    let mut ranges = Vec::new();
    record_dirty_range(&mut ranges, 0, 128, 1, 0);
    record_dirty_range(&mut ranges, 128, 256, 2, 0);
    assert_eq!(
        ranges,
        vec![DirtyRange {
            start: 0,
            end: 256,
            write_gen: 2,
        }]
    );

    // Snapshot taken at gen=2; post-snapshot write at [256..384) stays separate,
    // and overlapping overwrite [64..192) splits the pre-snapshot range cleanly.
    record_dirty_range(&mut ranges, 256, 384, 3, 2);
    record_dirty_range(&mut ranges, 64, 192, 4, 2);
    assert_eq!(
        ranges,
        vec![
            DirtyRange {
                start: 0,
                end: 64,
                write_gen: 2,
            },
            DirtyRange {
                start: 64,
                end: 192,
                write_gen: 4,
            },
            DirtyRange {
                start: 192,
                end: 256,
                write_gen: 2,
            },
            DirtyRange {
                start: 256,
                end: 384,
                write_gen: 3,
            },
        ]
    );

    // Retaining only post-snapshot ranges (`> 2`) drops pre-snapshot committed bytes.
    ranges.retain(|r| r.write_gen > 2);
    assert_eq!(
        ranges,
        vec![
            DirtyRange {
                start: 64,
                end: 192,
                write_gen: 4,
            },
            DirtyRange {
                start: 256,
                end: 384,
                write_gen: 3,
            },
        ]
    );
}

#[test]
fn rebase_dirty_page_preserves_server_bytes_and_local_subpage_ranges() {
    let mut entry = test_entry(512);
    let initial = vec![b'0'; 512];
    entry.write_dirty_page(0, 256, &vec![b'B'; 256], Some((&initial, 512, 1)), 10);

    // Another sandbox updated [0..256) to 'A' and extended [512..768) to 'C' at version 2.
    let mut server_v2 = vec![b'0'; 768];
    server_v2[0..256].fill(b'A');
    server_v2[512..768].fill(b'C');
    entry.attr.size = 768;

    assert!(entry.rebase_dirty_page(0, 1, &server_v2, server_v2.len(), 2));
    let page = entry.dirty_pages.get(&0).unwrap();
    assert_eq!(page.base_version, 2);
    assert_eq!(page.valid_len, 768);
    assert_eq!(&page.data[0..256], &vec![b'A'; 256][..]);
    assert_eq!(&page.data[256..512], &vec![b'B'; 256][..]);
    assert_eq!(&page.data[512..768], &vec![b'C'; 256][..]);
    assert_eq!(entry.local_size, 768);
}

#[test]
fn rebase_dirty_page_refuses_strict_version_check_pages() {
    let mut entry = test_entry(512);
    entry.write_dirty_page(0, 0, b"clone-local", None, 10);
    entry.dirty_pages.get_mut(&0).unwrap().strict_version_check = true;
    assert!(!entry.rebase_dirty_page(0, 0, b"server-v2", 9, 2));
    assert_eq!(entry.dirty_pages.get(&0).unwrap().base_version, 0);
}

#[test]
fn pre_barrier_ranges_from_distinct_snapshots_never_coalesce() {
    let mut entry = test_entry(0);

    // Write 1: [0..128) at gen=1, then snapshot A captures gen=1 (`last_snapshot_gen = 1`).
    entry.write_dirty_page(0, 0, &[b'1'; 128], None, 10);
    let snap_a = entry.snapshot_dirty_chunk_for_publish(usize::MAX);
    assert_eq!(snap_a.len(), 1);
    assert_eq!(snap_a[0].write_gen, 1);

    // Write 2: [128..256) at gen=2, then snapshot B captures gen=2 (`last_snapshot_gen = 2`).
    entry.write_dirty_page(0, 128, &[b'2'; 128], None, 11);
    let snap_b = entry.snapshot_dirty_chunk_for_publish(usize::MAX);
    assert_eq!(snap_b[0].write_gen, 2);

    // Write 3: [0..64) at gen=3 enters general overlap path with barrier=2.
    // Adjacent pre-barrier ranges {64..128, gen=1} and {128..256, gen=2} MUST NOT coalesce!
    entry.write_dirty_page(0, 0, &[b'3'; 64], None, 12);
    assert_eq!(
        entry.dirty_pages.get(&0).unwrap().dirty_ranges,
        vec![
            DirtyRange {
                start: 0,
                end: 64,
                write_gen: 3,
            },
            DirtyRange {
                start: 64,
                end: 128,
                write_gen: 1,
            },
            DirtyRange {
                start: 128,
                end: 256,
                write_gen: 2,
            },
        ]
    );

    // Snapshot A (gen=1) commits v1 -> mark_published MUST drop {64..128, gen=1} while keeping
    // {0..64, gen=3} and {128..256, gen=2}, so a subsequent rebase onto another sandbox's v2
    // write to [64..128) NEVER clobbers [64..128)!
    entry.mark_published(
        vec![CommittedExtent {
            extent: Extent {
                file_offset: 0,
                len: 128,
                backing: ExtentBacking::Blob(BlobSlice {
                    blob_id: rvisor_protocol::BlobId::new(
                        rvisor_protocol::BlobTag::new(
                            rvisor_protocol::HashAlgorithm::Sha256Leaf,
                            rvisor_protocol::BlobClass::Data,
                        ),
                        [1u8; 32],
                    ),
                    offset: 0,
                    len: 128,
                }),
                version: 1,
            },
            bytes: snap_a[0].bytes.clone(),
            pages: vec![(0, snap_a[0].write_gen)],
        }],
        128,
        10,
    );
    assert_eq!(
        entry.dirty_pages.get(&0).unwrap().dirty_ranges,
        vec![
            DirtyRange {
                start: 0,
                end: 64,
                write_gen: 3,
            },
            DirtyRange {
                start: 128,
                end: 256,
                write_gen: 2,
            },
        ]
    );

    // Remote sandbox updates [64..128) to 'R' at v2; local rebase MUST preserve 'R' in [64..128)!
    let mut server_v2 = vec![b'1'; 128];
    server_v2[64..128].fill(b'R');
    assert!(entry.rebase_dirty_page(0, 1, &server_v2, 128, 2));
    let page = entry.dirty_pages.get(&0).unwrap();
    assert_eq!(&page.data[0..64], &vec![b'3'; 64][..]);
    assert_eq!(&page.data[64..128], &vec![b'R'; 64][..]);
    assert_eq!(&page.data[128..256], &vec![b'2'; 128][..]);
}

#[test]
fn has_unpublished_state_tracks_local_size_without_dirty_pages() {
    let mut entry = test_entry(0);
    assert!(!entry.has_dirty_data());
    assert!(!entry.has_unpublished_state());

    // `truncate_local` updates both `local_size` and `attr.size`; only the explicit
    // `unpublished_size` marker marks a size-only entry as having unpublished state.
    entry.truncate_local(4096);
    assert!(!entry.has_dirty_data());
    assert!(!entry.has_unpublished_state());
    assert_eq!(entry.attr.size, 4096);
    assert_eq!(entry.local_size, 4096);

    entry.unpublished_size = true;
    assert!(entry.has_unpublished_state());

    // Shrinking back to 0 while keeping the explicit marker remains unpublished (so a
    // retry after a failed batch flush overwrites prior non-empty CreateFile state).
    entry.truncate_local(0);
    assert!(entry.has_unpublished_state());
    assert_eq!(entry.attr.size, 0);
    assert_eq!(entry.local_size, 0);

    // Extending again and publishing clears `unpublished_size` when `new_size == local_size`.
    entry.truncate_local(5000);
    assert!(entry.has_unpublished_state());
    entry.mark_published(Vec::new(), 5000, 42);
    assert_eq!(entry.attr.size, 5000);
    assert_eq!(entry.local_size, 5000);
    assert!(!entry.unpublished_size);
    assert!(!entry.has_unpublished_state());
}

#[test]
fn needs_publish_and_drop_unreferenced_unlinked_dirty() {
    let mut entry = test_entry(0);
    entry.open_write_handles = 1;
    entry.write_dirty_page(0, 0, b"hello", None, 10);
    entry.unpublished_size = true;
    assert!(entry.has_unpublished_state());
    assert!(entry.needs_publish());

    // Marking unlinked clears `needs_publish()`, but keeps dirty pages while referenced.
    entry.unlinked = true;
    assert!(!entry.needs_publish());
    assert!(!entry.drop_unreferenced_unlinked_dirty());
    assert!(entry.has_dirty_data());
    assert!(entry.unpublished_size);

    // Once the last handle and mapping are gone, dirty pages and size marker drop cleanly.
    entry.open_write_handles = 0;
    assert!(entry.is_unreferenced());
    assert!(entry.drop_unreferenced_unlinked_dirty());
    assert!(!entry.has_dirty_data());
    assert!(!entry.unpublished_size);
    assert!(!entry.has_unpublished_state());
    assert!(!entry.needs_publish());
    assert!(entry.dirty_mtime_unix_ms.is_none());
    assert_eq!(entry.local_size, entry.attr.size);
}
