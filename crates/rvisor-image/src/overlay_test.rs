use super::*;

#[test]
fn patch_set_splits_buffered_bytes_without_copying_and_clips_on_resize() {
    let base_buf = vec![0xA5u8; 64 * 1024];
    let base_range = base_buf.as_ptr() as usize..(base_buf.as_ptr() as usize + base_buf.len());
    let patch_a = vec![0x11u8; 4096];
    let patch_b = vec![0x22u8; 4096];

    let mut set = PatchSet::new();
    insert_patch(&mut set, PatchEntry::bytes(0, &base_buf));
    insert_patch(&mut set, PatchEntry::bytes(8192, &patch_a));
    insert_patch(&mut set, PatchEntry::bytes(24576, &patch_b));

    // Every remaining slice of `base_buf` must point directly inside `base_buf` (zero copy).
    assert_eq!(set.len(), 5);
    for (&off, entry) in &set {
        let PatchDataRef::Bytes(slice) = entry.data else {
            panic!("expected bytes entry at {off}");
        };
        if off == 8192 {
            assert_eq!(slice.as_ptr(), patch_a.as_ptr());
        } else if off == 24576 {
            assert_eq!(slice.as_ptr(), patch_b.as_ptr());
        } else {
            let ptr = slice.as_ptr() as usize;
            assert!(
                base_range.contains(&ptr) && ptr + slice.len() <= base_range.end,
                "split slice at {off} must borrow directly from base_buf"
            );
        }
    }

    // Truncate inside `patch_b`: trailing base slice must be dropped and `patch_b` clipped.
    resize_patches(&mut set, 64 * 1024, 26000);
    let last = set.last_key_value().unwrap().1;
    assert_eq!(last.file_offset, 24576);
    assert_eq!(last.len(), 26000 - 24576);
    assert!(set.values().all(|e| e.file_offset + e.len() <= 26000));

    // Completely overwrite `[0, 26000)`: no slice of `base_buf` remains in `set`.
    let full_override = vec![0x33u8; 26000];
    insert_patch(&mut set, PatchEntry::bytes(0, &full_override));
    assert_eq!(set.len(), 1);
    let only = set.get(&0).unwrap();
    assert_eq!(only.data, PatchDataRef::Bytes(full_override.as_slice()));

    // Truncate to zero: patch set must become completely empty.
    resize_patches(&mut set, 26000, 0);
    assert!(set.is_empty());
}

#[test]
fn apply_overlay_preserves_base_xattrs_and_strips_caps_on_modify_or_chown() {
    let store = rvisor_blob::MemoryStore::new();
    let (blob, _) = store.put_data(b"base-bin").unwrap();
    let cap = vec![0x01, 0x00, 0x00, 0x02, 0x00, 0x20, 0x00, 0x00];

    let mut pool = Vec::new();
    let mut intern = |s: &[u8]| {
        let off = pool.len() as u32;
        pool.extend_from_slice(s);
        (off, s.len() as u32)
    };
    let (k_off, k_len) = intern(b"keep");
    let (p_off, p_len) = intern(b"patched");
    let (c_off, c_len) = intern(b"chowned");
    let (r_off, r_len) = intern(b"replaced");
    let (w_off, w_len) = intern(b"whited");

    let mk_reg = |id: u32| ImageInode {
        id: ImageInodeId(id),
        kind: InodeKind::Regular,
        mode: 0o755,
        uid: 0,
        gid: 0,
        size: 8,
        mtime_sec: 0,
        mtime_nsec: 0,
        nlink: 1,
        rdev_major: 0,
        rdev_minor: 0,
        data_start: 0,
        data_len: 1,
    };

    let mut base_xattrs = BTreeMap::new();
    for id in 2..=6 {
        base_xattrs.insert(
            ImageInodeId(id),
            vec![
                ImageXattr::new(XATTR_SECURITY_CAPABILITY, cap.clone()),
                ImageXattr::new(b"user.tag", b"base"),
            ],
        );
    }

    let base_index = ImageIndex {
        config: ImageConfig::default(),
        refs: vec![blob],
        inodes: vec![
            ImageInode {
                id: ROOT_INODE_ID,
                kind: InodeKind::Directory,
                mode: 0o755,
                uid: 0,
                gid: 0,
                size: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
                nlink: 2,
                rdev_major: 0,
                rdev_minor: 0,
                data_start: 0,
                data_len: 5,
            },
            mk_reg(2),
            mk_reg(3),
            mk_reg(4),
            mk_reg(5),
            mk_reg(6),
        ],
        // Sorted by name: chowned, keep, patched, replaced, whited.
        dirents: vec![
            ImageDirent {
                name_offset: c_off,
                name_len: c_len,
                child: ImageInodeId(4),
                kind: InodeKind::Regular,
            },
            ImageDirent {
                name_offset: k_off,
                name_len: k_len,
                child: ImageInodeId(2),
                kind: InodeKind::Regular,
            },
            ImageDirent {
                name_offset: p_off,
                name_len: p_len,
                child: ImageInodeId(3),
                kind: InodeKind::Regular,
            },
            ImageDirent {
                name_offset: r_off,
                name_len: r_len,
                child: ImageInodeId(5),
                kind: InodeKind::Regular,
            },
            ImageDirent {
                name_offset: w_off,
                name_len: w_len,
                child: ImageInodeId(6),
                kind: InodeKind::Regular,
            },
        ],
        extents: vec![ImageExtent {
            file_offset: 0,
            ref_index: 0,
            blob_offset: 0,
            len: 8,
        }],
        string_pool: pool,
        xattrs: base_xattrs,
    };
    let (base_id, _) = store.put_index(&base_index.to_envelope().unwrap()).unwrap();
    let base = ImageReader::load(&store, &base_id).unwrap();

    let mut overlay = ImageOverlay::new();
    overlay
        .write_file("/unrelated", b"new-layer-file")
        .unwrap()
        .patch_file_extents("/patched", 8, vec![OverlayExtentPatch::bytes(0, b"XXXX")])
        .unwrap()
        .chown("/chowned", 1000, 1000)
        .unwrap()
        .write_file("/replaced", b"fresh")
        .unwrap()
        .whiteout("/whited")
        .unwrap();

    let res =
        apply_overlay_to_image(&store, Some(&base), &overlay, &IngestOptions::default()).unwrap();

    // Untouched `/keep` retains both `security.capability` and `user.tag`.
    let keep_ino = res.reader.resolve_path("/keep").unwrap().unwrap();
    assert_eq!(
        res.reader
            .get_xattr(keep_ino, XATTR_SECURITY_CAPABILITY)
            .unwrap(),
        Some(cap.as_slice())
    );
    assert_eq!(
        res.reader.get_xattr(keep_ino, b"user.tag").unwrap(),
        Some(b"base".as_slice())
    );

    // Patched `/patched` strips `security.capability` but preserves `user.tag`.
    let patched_ino = res.reader.resolve_path("/patched").unwrap().unwrap();
    assert_eq!(
        res.reader
            .get_xattr(patched_ino, XATTR_SECURITY_CAPABILITY)
            .unwrap(),
        None
    );
    assert_eq!(
        res.reader.get_xattr(patched_ino, b"user.tag").unwrap(),
        Some(b"base".as_slice())
    );

    // Chowned `/chowned` strips `security.capability` but preserves `user.tag`.
    let chowned_ino = res.reader.resolve_path("/chowned").unwrap().unwrap();
    assert_eq!(
        res.reader
            .get_xattr(chowned_ino, XATTR_SECURITY_CAPABILITY)
            .unwrap(),
        None
    );
    assert_eq!(
        res.reader.get_xattr(chowned_ino, b"user.tag").unwrap(),
        Some(b"base".as_slice())
    );

    // Replaced `/replaced` has no xattrs; whited-out `/whited` is gone.
    let replaced_ino = res.reader.resolve_path("/replaced").unwrap().unwrap();
    assert!(res.reader.xattrs(replaced_ino).unwrap().is_empty());
    assert_eq!(res.reader.resolve_path("/whited").unwrap(), None);
}
