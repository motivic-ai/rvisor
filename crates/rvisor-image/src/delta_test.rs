use std::collections::HashSet;

use rvisor_blob::MemoryStore;

use super::*;
use crate::format::{ImageConfig, ROOT_INODE_ID};

fn meta(mode: u32) -> OverlayNodeMeta {
    OverlayNodeMeta {
        mode,
        uid: 0,
        gid: 0,
        mtime_sec: 0,
        mtime_nsec: 0,
    }
}

/// Build a small base image with `/a` (blob_a), `/b` (blob_b), `/dir/c` (blob_c), and `/fifo`.
fn base_image(store: &MemoryStore) -> (ImageReader, BlobId, BlobId, BlobId) {
    let (blob_a, _) = store.put_data(&[b'A'; 4096]).unwrap();
    let (blob_b, _) = store.put_data(&[b'B'; 4096]).unwrap();
    let (blob_c, _) = store.put_data(&[b'C'; 4096]).unwrap();

    let mut pool = Vec::new();
    let mut intern = |s: &[u8]| {
        let off = pool.len() as u32;
        pool.extend_from_slice(s);
        (off, s.len() as u32)
    };
    let (a_off, a_len) = intern(b"a");
    let (b_off, b_len) = intern(b"b");
    let (dir_off, dir_len) = intern(b"dir");
    let (fifo_off, fifo_len) = intern(b"fifo");
    let (c_off, c_len) = intern(b"c");

    let mk_inode = |id: u32, kind, mode, size, nlink, data_start, data_len| ImageInode {
        id: ImageInodeId(id),
        kind,
        mode,
        uid: 0,
        gid: 0,
        size,
        mtime_sec: 0,
        mtime_nsec: 0,
        nlink,
        rdev_major: 0,
        rdev_minor: 0,
        data_start,
        data_len,
    };

    let inodes = vec![
        mk_inode(1, InodeKind::Directory, 0o755, 0, 3, 0, 4), // /
        mk_inode(2, InodeKind::Regular, 0o644, 4096, 1, 0, 1), // /a
        mk_inode(3, InodeKind::Regular, 0o644, 4096, 1, 1, 1), // /b
        mk_inode(4, InodeKind::Directory, 0o755, 0, 2, 4, 1), // /dir
        mk_inode(5, InodeKind::Regular, 0o644, 4096, 1, 2, 1), // /dir/c
        mk_inode(6, InodeKind::Fifo, 0o644, 0, 1, 0, 0),      // /fifo
    ];
    // Root dirents sorted by name: "a", "b", "dir", "fifo".
    let dirents = vec![
        ImageDirent {
            name_offset: a_off,
            name_len: a_len,
            child: ImageInodeId(2),
            kind: InodeKind::Regular,
        },
        ImageDirent {
            name_offset: b_off,
            name_len: b_len,
            child: ImageInodeId(3),
            kind: InodeKind::Regular,
        },
        ImageDirent {
            name_offset: dir_off,
            name_len: dir_len,
            child: ImageInodeId(4),
            kind: InodeKind::Directory,
        },
        ImageDirent {
            name_offset: fifo_off,
            name_len: fifo_len,
            child: ImageInodeId(6),
            kind: InodeKind::Fifo,
        },
        // /dir dirents: "c"
        ImageDirent {
            name_offset: c_off,
            name_len: c_len,
            child: ImageInodeId(5),
            kind: InodeKind::Regular,
        },
    ];
    let extents = vec![
        ImageExtent {
            file_offset: 0,
            ref_index: 0,
            blob_offset: 0,
            len: 4096,
        },
        ImageExtent {
            file_offset: 0,
            ref_index: 1,
            blob_offset: 0,
            len: 4096,
        },
        ImageExtent {
            file_offset: 0,
            ref_index: 2,
            blob_offset: 0,
            len: 4096,
        },
    ];
    let index = ImageIndex {
        config: ImageConfig::default(),
        refs: vec![blob_a, blob_b, blob_c],
        inodes,
        dirents,
        extents,
        string_pool: pool,
        xattrs: BTreeMap::new(),
    };
    let (id, _) = store.put_index(&index.to_envelope().unwrap()).unwrap();
    let reader = ImageReader::load(store, &id).unwrap();
    (reader, blob_a, blob_b, blob_c)
}

#[test]
fn empty_delta_returns_base_unchanged() {
    let store = MemoryStore::new();
    let (base, ..) = base_image(&store);
    let res =
        commit_image_delta(&store, &base, &ImageDelta::new(), &IngestOptions::default()).unwrap();
    assert_eq!(res.image_id, base.image_id());
    assert_eq!(res.data_blobs_written, 0);
    assert_eq!(res.data_bytes_written, 0);
    assert_eq!(res.reused_base_extents, base.index().extents.len());
}

#[test]
fn special_content_rejects_non_special_kinds_without_panicking() {
    let store = MemoryStore::new();
    let (base, ..) = base_image(&store);
    for bad_kind in [InodeKind::Regular, InodeKind::Directory, InodeKind::Symlink] {
        // Linked new node: previously panicked on `Regular` or produced corrupt `Symlink`.
        let mut delta = ImageDelta::new();
        delta.set_inode(
            DeltaNode::New(0),
            DeltaInode {
                meta: meta(0o644),
                content: DeltaContent::Special {
                    kind: bad_kind,
                    major: 1,
                    minor: 3,
                },
            },
        );
        delta.link(DeltaNode::Base(ROOT_INODE_ID), b"bad", DeltaNode::New(0));
        let err = commit_image_delta(&store, &base, &delta, &IngestOptions::default()).unwrap_err();
        assert!(
            matches!(err, ImageError::InvalidFormat(_)),
            "New node with Special({bad_kind:?}) should fail with InvalidFormat, got {err:?}"
        );

        // Base node with matching non-special kind must also be rejected.
        let base_id = match bad_kind {
            InodeKind::Regular => ImageInodeId(2),
            InodeKind::Directory => ImageInodeId(4),
            InodeKind::Symlink => ImageInodeId(2),
            _ => unreachable!(),
        };
        let mut delta = ImageDelta::new();
        delta.set_inode(
            DeltaNode::Base(base_id),
            DeltaInode {
                meta: meta(0o644),
                content: DeltaContent::Special {
                    kind: bad_kind,
                    major: 0,
                    minor: 0,
                },
            },
        );
        let err = commit_image_delta(&store, &base, &delta, &IngestOptions::default()).unwrap_err();
        assert!(
            matches!(err, ImageError::InvalidFormat(_)),
            "Base node with Special({bad_kind:?}) should fail with InvalidFormat, got {err:?}"
        );
    }

    // Valid special kinds succeed.
    let mut delta = ImageDelta::new();
    delta
        .set_inode(
            DeltaNode::New(0),
            DeltaInode {
                meta: meta(0o666),
                content: DeltaContent::Special {
                    kind: InodeKind::CharDevice,
                    major: 1,
                    minor: 3,
                },
            },
        )
        .set_inode(
            DeltaNode::New(1),
            DeltaInode {
                meta: meta(0o660),
                content: DeltaContent::Special {
                    kind: InodeKind::BlockDevice,
                    major: 8,
                    minor: 1,
                },
            },
        )
        .set_inode(
            DeltaNode::New(2),
            DeltaInode {
                meta: meta(0o644),
                content: DeltaContent::Special {
                    kind: InodeKind::Fifo,
                    major: 9,
                    minor: 9,
                },
            },
        )
        .link(DeltaNode::Base(ROOT_INODE_ID), b"chr", DeltaNode::New(0))
        .link(DeltaNode::Base(ROOT_INODE_ID), b"blk", DeltaNode::New(1))
        .link(DeltaNode::Base(ROOT_INODE_ID), b"pipe", DeltaNode::New(2));
    let res = commit_image_delta(&store, &base, &delta, &IngestOptions::default()).unwrap();
    let chr = res
        .reader
        .getattr(res.reader.resolve_path("/chr").unwrap().unwrap())
        .unwrap();
    assert_eq!(
        (chr.kind, chr.rdev_major, chr.rdev_minor),
        (InodeKind::CharDevice, 1, 3)
    );
    let blk = res
        .reader
        .getattr(res.reader.resolve_path("/blk").unwrap().unwrap())
        .unwrap();
    assert_eq!(
        (blk.kind, blk.rdev_major, blk.rdev_minor),
        (InodeKind::BlockDevice, 8, 1)
    );
    let pipe = res
        .reader
        .getattr(res.reader.resolve_path("/pipe").unwrap().unwrap())
        .unwrap();
    assert_eq!(
        (pipe.kind, pipe.rdev_major, pipe.rdev_minor),
        (InodeKind::Fifo, 0, 0)
    );
}

#[test]
fn validation_error_paths() {
    let store = MemoryStore::new();
    let (base, ..) = base_image(&store);
    let opts = IngestOptions::default();

    // Invalid entry names.
    for bad_name in [&b""[..], b".", b"..", b"a/b", b"a\0b"] {
        let mut d = ImageDelta::new();
        d.unlink(DeltaNode::Base(ROOT_INODE_ID), bad_name);
        assert!(matches!(
            commit_image_delta(&store, &base, &d, &opts),
            Err(ImageError::InvalidPath(_))
        ));
    }

    // Missing base inode (0 and out-of-range).
    for bad_id in [ImageInodeId(0), ImageInodeId(99)] {
        let mut d = ImageDelta::new();
        d.unlink(DeltaNode::Base(bad_id), b"x");
        assert!(matches!(
            commit_image_delta(&store, &base, &d, &opts),
            Err(ImageError::InvalidFormat(_))
        ));
    }

    // Undefined new inode referenced in link.
    let mut d = ImageDelta::new();
    d.link(DeltaNode::Base(ROOT_INODE_ID), b"x", DeltaNode::New(7));
    assert!(matches!(
        commit_image_delta(&store, &base, &d, &opts),
        Err(ImageError::InvalidFormat(_))
    ));

    // New inode with DeltaContent::Unchanged.
    let mut d = ImageDelta::new();
    d.set_inode(
        DeltaNode::New(0),
        DeltaInode {
            meta: meta(0o644),
            content: DeltaContent::Unchanged,
        },
    );
    assert!(matches!(
        commit_image_delta(&store, &base, &d, &opts),
        Err(ImageError::InvalidFormat(_))
    ));

    // Changing a base inode's kind.
    let mut d = ImageDelta::new();
    d.set_inode(
        DeltaNode::Base(ImageInodeId(2)),
        DeltaInode {
            meta: meta(0o755),
            content: DeltaContent::Directory,
        },
    );
    assert!(matches!(
        commit_image_delta(&store, &base, &d, &opts),
        Err(ImageError::InvalidFormat(_))
    ));

    // Editing entries of a non-directory.
    let mut d = ImageDelta::new();
    d.unlink(DeltaNode::Base(ImageInodeId(2)), b"x");
    assert!(matches!(
        commit_image_delta(&store, &base, &d, &opts),
        Err(ImageError::InvalidFormat(_))
    ));

    // Double-linked directory and directory cycle (linking root).
    let mut d = ImageDelta::new();
    d.link(
        DeltaNode::Base(ROOT_INODE_ID),
        b"dir_dup",
        DeltaNode::Base(ImageInodeId(4)),
    );
    assert!(matches!(
        commit_image_delta(&store, &base, &d, &opts),
        Err(ImageError::InvalidFormat(_))
    ));
    let mut d = ImageDelta::new();
    d.link(
        DeltaNode::Base(ImageInodeId(4)),
        b"loop",
        DeltaNode::Base(ROOT_INODE_ID),
    );
    assert!(matches!(
        commit_image_delta(&store, &base, &d, &opts),
        Err(ImageError::InvalidFormat(_))
    ));

    // Bad mtime_nsec (> 999_999_999).
    let mut bad_meta = meta(0o644);
    bad_meta.mtime_nsec = 1_000_000_000;
    let mut d = ImageDelta::new();
    d.set_inode(
        DeltaNode::Base(ImageInodeId(2)),
        DeltaInode {
            meta: bad_meta,
            content: DeltaContent::Unchanged,
        },
    );
    assert!(matches!(
        commit_image_delta(&store, &base, &d, &opts),
        Err(ImageError::InvalidFormat(_))
    ));

    // Empty and NUL-containing symlink targets.
    for bad_target in [&b""[..], b"foo\0bar"] {
        let mut d = ImageDelta::new();
        d.set_inode(
            DeltaNode::New(0),
            DeltaInode {
                meta: meta(0o777),
                content: DeltaContent::Symlink(bad_target.to_vec()),
            },
        )
        .link(DeltaNode::Base(ROOT_INODE_ID), b"ln", DeltaNode::New(0));
        assert!(matches!(
            commit_image_delta(&store, &base, &d, &opts),
            Err(ImageError::InvalidPath(_))
        ));
    }
}

#[test]
fn refs_compaction_drops_unreferenced_base_blobs() {
    let store = MemoryStore::new();
    let (base, blob_a, blob_b, blob_c) = base_image(&store);
    assert_eq!(base.refs(), &[blob_a, blob_b, blob_c]);

    // Unlink /b and overwrite /a completely so only blob_c remains from base.
    let mut delta = ImageDelta::new();
    delta.unlink(DeltaNode::Base(ROOT_INODE_ID), b"b");
    delta.set_inode(
        DeltaNode::Base(ImageInodeId(2)),
        DeltaInode {
            meta: meta(0o644),
            content: DeltaContent::File {
                size: 5,
                patches: vec![OverlayExtentPatch::bytes(0, b"hello".to_vec())],
            },
        },
    );

    let res = commit_image_delta(&store, &base, &delta, &IngestOptions::default()).unwrap();
    let refs = res.reader.refs();
    assert!(!refs.contains(&blob_a), "overwritten blob_a should drop");
    assert!(!refs.contains(&blob_b), "unlinked blob_b should drop");
    assert!(refs.contains(&blob_c), "untouched blob_c must remain");
    assert_eq!(refs.len(), 2, "only blob_c and new packed blob");

    let env = store.get_index(&res.image_id).unwrap();
    assert_eq!(env.refs, refs);
    let a_id = res.reader.lookup(ROOT_INODE_ID, b"a").unwrap().unwrap();
    let dir_id = res.reader.lookup(ROOT_INODE_ID, b"dir").unwrap().unwrap();
    let c_id = res.reader.lookup(dir_id, b"c").unwrap().unwrap();
    assert_eq!(res.reader.read_file(&store, a_id).unwrap(), b"hello");
    assert_eq!(
        res.reader.read_file(&store, c_id).unwrap(),
        vec![b'C'; 4096]
    );
}

#[test]
fn refs_deduplicates_when_new_or_patched_extent_matches_base_blob() {
    let store = MemoryStore::new();
    let (base, blob_a, blob_b, blob_c) = base_image(&store);

    // 1) Write a new file whose bytes hash directly to `blob_a` (with small_file_threshold = 0
    //    so it is stored as a standalone blob matching `blob_a`), while `/a` stays untouched.
    // 2) Patch `/b` with an `OverlayPatchData::Extent` referencing `blob_c`, while `/dir/c`
    //    stays untouched.
    let mut delta = ImageDelta::new();
    delta
        .set_inode(
            DeltaNode::New(0),
            DeltaInode {
                meta: meta(0o644),
                content: DeltaContent::File {
                    size: 4096,
                    patches: vec![OverlayExtentPatch::bytes(0, vec![b'A'; 4096])],
                },
            },
        )
        .link(DeltaNode::Base(ROOT_INODE_ID), b"a_copy", DeltaNode::New(0))
        .set_inode(
            DeltaNode::Base(ImageInodeId(3)),
            DeltaInode {
                meta: meta(0o644),
                content: DeltaContent::File {
                    size: 4096,
                    patches: vec![OverlayExtentPatch::extent(ResolvedExtent {
                        file_offset: 0,
                        blob_id: blob_c,
                        blob_offset: 0,
                        len: 4096,
                    })],
                },
            },
        );

    let opts = IngestOptions {
        small_file_threshold: 0,
        ..IngestOptions::default()
    };
    let res = commit_image_delta(&store, &base, &delta, &opts).unwrap();

    let refs = res.reader.refs();
    let unique: HashSet<BlobId> = refs.iter().copied().collect();
    assert_eq!(
        refs.len(),
        unique.len(),
        "ImageIndex.refs must not contain duplicate BlobIds: {refs:?}"
    );
    assert_eq!(refs, &[blob_a, blob_c]);
    assert!(!refs.contains(&blob_b));

    let env = store.get_index(&res.image_id).unwrap();
    assert_eq!(env.refs, refs);
    // Only /a and /dir/c were untouched base extents (from_base == true).
    assert_eq!(res.reused_base_extents, 2);

    let a_copy_ino = res.reader.resolve_path("/a_copy").unwrap().unwrap();
    assert_eq!(
        res.reader.read_file(&store, a_copy_ino).unwrap(),
        vec![b'A'; 4096]
    );
    assert_eq!(
        res.reader.read_file(&store, ImageInodeId(3)).unwrap(),
        vec![b'C'; 4096]
    );
}

#[test]
fn extent_and_zero_patches_splice_cleanly() {
    let store = MemoryStore::new();
    let (base, blob_a, ..) = base_image(&store);
    let (ext_blob, _) = store.put_data(&[b'Z'; 1024]).unwrap();

    // Patch /a: punch a zero hole in [1024, 2048) and splice ext_blob at [2048, 3072).
    let mut delta = ImageDelta::new();
    delta.set_inode(
        DeltaNode::Base(ImageInodeId(2)),
        DeltaInode {
            meta: meta(0o644),
            content: DeltaContent::File {
                size: 4096,
                patches: vec![
                    OverlayExtentPatch::zero(1024, 1024),
                    OverlayExtentPatch::extent(ResolvedExtent {
                        file_offset: 2048,
                        blob_id: ext_blob,
                        blob_offset: 0,
                        len: 1024,
                    }),
                ],
            },
        },
    );

    let res = commit_image_delta(&store, &base, &delta, &IngestOptions::default()).unwrap();
    assert_eq!(res.data_blobs_written, 0);
    assert_eq!(res.data_bytes_written, 0);

    let exts = res.reader.file_extents(ImageInodeId(2)).unwrap();
    assert_eq!(exts.len(), 3);
    assert_eq!(
        (exts[0].file_offset, exts[0].blob_id, exts[0].len),
        (0, blob_a, 1024)
    );
    assert_eq!(
        (exts[1].file_offset, exts[1].blob_id, exts[1].len),
        (2048, ext_blob, 1024)
    );
    assert_eq!(
        (exts[2].file_offset, exts[2].blob_id, exts[2].len),
        (3072, blob_a, 1024)
    );

    let data = res.reader.read_file(&store, ImageInodeId(2)).unwrap();
    let mut expected = vec![b'A'; 4096];
    expected[1024..2048].fill(0);
    expected[2048..3072].fill(b'Z');
    assert_eq!(data, expected);
}

/// Build a base image with xattrs on `/a` (inode 2: cap + user.tag), `/b` (inode 3: cap only),
/// and `/dir/c` (inode 5: cap + user.tag).
fn base_image_with_xattrs(store: &MemoryStore) -> (ImageReader, Vec<u8>) {
    let (base, ..) = base_image(store);
    let cap = vec![0x01, 0x00, 0x00, 0x02, 0x00, 0x20, 0x00, 0x00];
    let mut index = base.index().clone();
    index.xattrs.insert(
        ImageInodeId(2),
        vec![
            ImageXattr::new(XATTR_SECURITY_CAPABILITY, cap.clone()),
            ImageXattr::new(b"user.tag", b"alpha"),
        ],
    );
    index.xattrs.insert(
        ImageInodeId(3),
        vec![ImageXattr::new(XATTR_SECURITY_CAPABILITY, cap.clone())],
    );
    index.xattrs.insert(
        ImageInodeId(5),
        vec![
            ImageXattr::new(XATTR_SECURITY_CAPABILITY, cap.clone()),
            ImageXattr::new(b"user.tag", b"charlie"),
        ],
    );
    let (id, _) = store.put_index(&index.to_envelope().unwrap()).unwrap();
    let reader = ImageReader::load(store, &id).unwrap();
    (reader, cap)
}

#[test]
fn xattrs_preserved_on_untouched_and_mtime_only_files_fast_and_compacted() {
    let store = MemoryStore::new();
    let (base, cap) = base_image_with_xattrs(&store);

    // 1. Fast path (no unlinks): add a new file `/d` and touch only mtime on `/a`.
    let mut fast_delta = ImageDelta::new();
    let mut touched_meta = meta(0o644);
    touched_meta.mtime_sec = 1_700_000_000;
    fast_delta
        .set_inode(
            DeltaNode::Base(ImageInodeId(2)),
            DeltaInode {
                meta: touched_meta,
                content: DeltaContent::Unchanged,
            },
        )
        .set_inode(
            DeltaNode::New(0),
            DeltaInode {
                meta: meta(0o644),
                content: DeltaContent::File {
                    size: 2,
                    patches: vec![OverlayExtentPatch::bytes(0, b"hi".to_vec())],
                },
            },
        )
        .link(DeltaNode::Base(ROOT_INODE_ID), b"d", DeltaNode::New(0));

    let fast = commit_image_delta(&store, &base, &fast_delta, &IngestOptions::default()).unwrap();
    let a_ino = fast.reader.resolve_path("/a").unwrap().unwrap();
    let b_ino = fast.reader.resolve_path("/b").unwrap().unwrap();
    let c_ino = fast.reader.resolve_path("/dir/c").unwrap().unwrap();
    assert_eq!(a_ino, ImageInodeId(2));
    assert_eq!(c_ino, ImageInodeId(5));
    assert_eq!(
        fast.reader
            .get_xattr(a_ino, XATTR_SECURITY_CAPABILITY)
            .unwrap(),
        Some(cap.as_slice())
    );
    assert_eq!(
        fast.reader.get_xattr(a_ino, b"user.tag").unwrap(),
        Some(b"alpha".as_slice())
    );
    assert_eq!(
        fast.reader
            .get_xattr(b_ino, XATTR_SECURITY_CAPABILITY)
            .unwrap(),
        Some(cap.as_slice())
    );
    assert_eq!(
        fast.reader
            .get_xattr(c_ino, XATTR_SECURITY_CAPABILITY)
            .unwrap(),
        Some(cap.as_slice())
    );
    assert_eq!(
        fast.reader.get_xattr(c_ino, b"user.tag").unwrap(),
        Some(b"charlie".as_slice())
    );

    // 2. Compaction path: unlink `/b` (inode 3), forcing `/dir/c` (was inode 5) to remap to 4.
    let mut compact_delta = ImageDelta::new();
    compact_delta.unlink(DeltaNode::Base(ROOT_INODE_ID), b"b");
    let compact =
        commit_image_delta(&store, &base, &compact_delta, &IngestOptions::default()).unwrap();
    assert_eq!(compact.reader.resolve_path("/b").unwrap(), None);
    let c_remapped = compact.reader.resolve_path("/dir/c").unwrap().unwrap();
    assert_ne!(
        c_remapped,
        ImageInodeId(5),
        "compaction must remap /dir/c inode ID"
    );
    assert_eq!(
        compact
            .reader
            .get_xattr(c_remapped, XATTR_SECURITY_CAPABILITY)
            .unwrap(),
        Some(cap.as_slice())
    );
    assert_eq!(
        compact.reader.get_xattr(c_remapped, b"user.tag").unwrap(),
        Some(b"charlie".as_slice())
    );
    let a_compact = compact.reader.resolve_path("/a").unwrap().unwrap();
    assert_eq!(
        compact
            .reader
            .get_xattr(a_compact, XATTR_SECURITY_CAPABILITY)
            .unwrap(),
        Some(cap.as_slice())
    );
    assert_eq!(
        compact.reader.get_xattr(a_compact, b"user.tag").unwrap(),
        Some(b"alpha".as_slice())
    );
    // Only `/a` and `/dir/c` have xattrs; unlinked `/b`'s xattrs were dropped.
    assert_eq!(compact.reader.index().xattrs.len(), 2);
}

#[test]
fn xattrs_strip_security_capability_on_file_write_or_chown_and_keep_user_xattrs() {
    let store = MemoryStore::new();
    let (base, _cap) = base_image_with_xattrs(&store);

    // Fast path:
    // - `/a` (inode 2): content modified via DeltaContent::File -> cap stripped, user.tag kept.
    // - `/b` (inode 3): uid changed -> cap stripped, map entry omitted (was only xattr).
    // - `/dir/c` (inode 5): gid changed -> cap stripped, user.tag kept.
    let mut uid_meta = meta(0o644);
    uid_meta.uid = 1000;
    let mut gid_meta = meta(0o644);
    gid_meta.gid = 1000;

    let mut delta = ImageDelta::new();
    delta
        .set_inode(
            DeltaNode::Base(ImageInodeId(2)),
            DeltaInode {
                meta: meta(0o644),
                content: DeltaContent::File {
                    size: 4,
                    patches: vec![OverlayExtentPatch::bytes(0, b"pwn!".to_vec())],
                },
            },
        )
        .set_inode(
            DeltaNode::Base(ImageInodeId(3)),
            DeltaInode {
                meta: uid_meta,
                content: DeltaContent::Unchanged,
            },
        )
        .set_inode(
            DeltaNode::Base(ImageInodeId(5)),
            DeltaInode {
                meta: gid_meta,
                content: DeltaContent::Unchanged,
            },
        );

    let res = commit_image_delta(&store, &base, &delta, &IngestOptions::default()).unwrap();
    assert_eq!(
        res.reader
            .get_xattr(ImageInodeId(2), XATTR_SECURITY_CAPABILITY)
            .unwrap(),
        None
    );
    assert_eq!(
        res.reader.get_xattr(ImageInodeId(2), b"user.tag").unwrap(),
        Some(b"alpha".as_slice())
    );
    assert!(res.reader.xattrs(ImageInodeId(3)).unwrap().is_empty());
    assert!(!res.reader.index().xattrs.contains_key(&ImageInodeId(3)));
    assert_eq!(
        res.reader
            .get_xattr(ImageInodeId(5), XATTR_SECURITY_CAPABILITY)
            .unwrap(),
        None
    );
    assert_eq!(
        res.reader.get_xattr(ImageInodeId(5), b"user.tag").unwrap(),
        Some(b"charlie".as_slice())
    );

    // Compaction path with the same modifications + unlinking `/fifo` (inode 6) and `/b` (inode 3):
    let mut compact_delta = ImageDelta::new();
    compact_delta
        .unlink(DeltaNode::Base(ROOT_INODE_ID), b"b")
        .set_inode(
            DeltaNode::Base(ImageInodeId(2)),
            DeltaInode {
                meta: meta(0o644),
                content: DeltaContent::File {
                    size: 0,
                    patches: Vec::new(),
                },
            },
        )
        .set_inode(
            DeltaNode::Base(ImageInodeId(5)),
            DeltaInode {
                meta: uid_meta,
                content: DeltaContent::Unchanged,
            },
        );
    let compact =
        commit_image_delta(&store, &base, &compact_delta, &IngestOptions::default()).unwrap();
    let a_ino = compact.reader.resolve_path("/a").unwrap().unwrap();
    let c_ino = compact.reader.resolve_path("/dir/c").unwrap().unwrap();
    assert_eq!(
        compact
            .reader
            .get_xattr(a_ino, XATTR_SECURITY_CAPABILITY)
            .unwrap(),
        None
    );
    assert_eq!(
        compact.reader.get_xattr(a_ino, b"user.tag").unwrap(),
        Some(b"alpha".as_slice())
    );
    assert_eq!(
        compact
            .reader
            .get_xattr(c_ino, XATTR_SECURITY_CAPABILITY)
            .unwrap(),
        None
    );
    assert_eq!(
        compact.reader.get_xattr(c_ino, b"user.tag").unwrap(),
        Some(b"charlie".as_slice())
    );
    assert_eq!(compact.reader.index().xattrs.len(), 2);
}

#[test]
fn xattrs_dropped_when_all_xattr_files_unlinked() {
    let store = MemoryStore::new();
    let (base, ..) = base_image_with_xattrs(&store);

    let mut delta = ImageDelta::new();
    delta
        .unlink(DeltaNode::Base(ROOT_INODE_ID), b"a")
        .unlink(DeltaNode::Base(ROOT_INODE_ID), b"b")
        .unlink(DeltaNode::Base(ImageInodeId(4)), b"c");

    let res = commit_image_delta(&store, &base, &delta, &IngestOptions::default()).unwrap();
    assert!(res.reader.index().xattrs.is_empty());
    assert!(!res.reader.index().has_xattrs());
}
