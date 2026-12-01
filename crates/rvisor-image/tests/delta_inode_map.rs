#![forbid(unsafe_code)]

//! Tests for [`DeltaInodeMap`] returned by [`commit_delta_with_inode_map`], verifying that
//! returned inode identities match the committed image read back through [`ImageReader`].

use std::collections::BTreeMap;

use rvisor_blob::{BlobStore, MemoryStore};
use rvisor_image::{
    DeltaContent, DeltaInode, DeltaInodeMap, DeltaNode, ImageConfig, ImageDelta, ImageDirent,
    ImageExtent, ImageIndex, ImageInode, ImageInodeId, ImageReader, IngestOptions, InodeKind,
    OverlayExtentPatch, OverlayNodeMeta, ROOT_INODE_ID, commit_delta_with_inode_map,
};

fn meta(mode: u32) -> OverlayNodeMeta {
    OverlayNodeMeta {
        mode,
        uid: 0,
        gid: 0,
        mtime_sec: 0,
        mtime_nsec: 0,
    }
}

fn new_file(bytes: &[u8]) -> DeltaInode {
    DeltaInode {
        meta: meta(0o644),
        content: DeltaContent::File {
            size: bytes.len() as u64,
            patches: vec![OverlayExtentPatch::bytes(0, bytes.to_vec())],
        },
    }
}

fn new_dir() -> DeltaInode {
    DeltaInode {
        meta: meta(0o755),
        content: DeltaContent::Directory,
    }
}

fn new_symlink(target: &[u8]) -> DeltaInode {
    DeltaInode {
        meta: meta(0o777),
        content: DeltaContent::Symlink(target.to_vec()),
    }
}

fn new_special(kind: InodeKind, mode: u32, major: u32, minor: u32) -> DeltaInode {
    DeltaInode {
        meta: meta(mode),
        content: DeltaContent::Special { kind, major, minor },
    }
}

fn mk_inode(
    id: u32,
    kind: InodeKind,
    mode: u32,
    size: u64,
    nlink: u32,
    data_start: u32,
    data_len: u32,
) -> ImageInode {
    ImageInode {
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
    }
}

fn intern(pool: &mut Vec<u8>, s: &[u8]) -> (u32, u32) {
    let off = pool.len() as u32;
    pool.extend_from_slice(s);
    (off, s.len() as u32)
}

fn mk_dirent(pool: &mut Vec<u8>, name: &[u8], child: u32, kind: InodeKind) -> ImageDirent {
    let (name_offset, name_len) = intern(pool, name);
    ImageDirent {
        name_offset,
        name_len,
        child: ImageInodeId(child),
        kind,
    }
}

fn mk_extent(ref_index: u32, len: u32) -> ImageExtent {
    ImageExtent {
        file_offset: 0,
        ref_index,
        blob_offset: 0,
        len,
    }
}

#[derive(Copy, Clone)]
enum ExpectContent<'a> {
    File(&'a [u8]),
    Dir,
    Symlink(&'a [u8]),
    Fifo,
    CharDevice { major: u32, minor: u32 },
    BlockDevice { major: u32, minor: u32 },
}

const STANDARD_BASE_ENTRIES: &[(u32, &str, ExpectContent<'static>)] = &[
    (1, "/", ExpectContent::Dir),
    (2, "/a", ExpectContent::File(b"alpha-base")),
    (3, "/b", ExpectContent::File(b"bravo-base")),
    (4, "/dir", ExpectContent::Dir),
    (5, "/dir/c", ExpectContent::File(b"charlie-base")),
    (6, "/fifo", ExpectContent::Fifo),
];

fn commit_and_reload(
    store: &MemoryStore,
    base: &ImageReader,
    delta: &ImageDelta,
) -> (ImageReader, DeltaInodeMap) {
    let (res, map) =
        commit_delta_with_inode_map(store, base, delta, &IngestOptions::default()).unwrap();
    let reader = ImageReader::load(store, &res.image_id).unwrap();
    (reader, map)
}

fn assert_mapped(
    store: &MemoryStore,
    reader: &ImageReader,
    map: &DeltaInodeMap,
    node: DeltaNode,
    path: &str,
    expected: ExpectContent<'_>,
) -> ImageInodeId {
    let mapped = map
        .lookup(node)
        .unwrap_or_else(|| panic!("expected {node:?} ({path}) to map to Some"));
    let resolved = reader
        .resolve_path(path)
        .unwrap()
        .unwrap_or_else(|| panic!("expected path {path} to exist in committed image"));
    assert_eq!(
        mapped, resolved,
        "DeltaInodeMap::lookup({node:?}) did not match resolve_path({path:?})"
    );
    let ino = reader.getattr(mapped).unwrap();
    match expected {
        ExpectContent::File(bytes) => {
            assert_eq!(ino.kind, InodeKind::Regular, "{path} kind");
            assert_eq!(reader.read_file(store, mapped).unwrap(), bytes, "{path}");
        }
        ExpectContent::Dir => {
            assert_eq!(ino.kind, InodeKind::Directory, "{path} kind");
        }
        ExpectContent::Symlink(target) => {
            assert_eq!(ino.kind, InodeKind::Symlink, "{path} kind");
            assert_eq!(reader.readlink(mapped).unwrap(), target, "{path}");
        }
        ExpectContent::Fifo => {
            assert_eq!(ino.kind, InodeKind::Fifo, "{path} kind");
            assert_eq!((ino.rdev_major, ino.rdev_minor), (0, 0), "{path} rdev");
        }
        ExpectContent::CharDevice { major, minor } => {
            assert_eq!(ino.kind, InodeKind::CharDevice, "{path} kind");
            assert_eq!(
                (ino.rdev_major, ino.rdev_minor),
                (major, minor),
                "{path} rdev"
            );
        }
        ExpectContent::BlockDevice { major, minor } => {
            assert_eq!(ino.kind, InodeKind::BlockDevice, "{path} kind");
            assert_eq!(
                (ino.rdev_major, ino.rdev_minor),
                (major, minor),
                "{path} rdev"
            );
        }
    }
    mapped
}

fn assert_standard_base(
    store: &MemoryStore,
    reader: &ImageReader,
    map: &DeltaInodeMap,
    skip_ids: &[u32],
    preserve_ids: bool,
) {
    for &(id, path, content) in STANDARD_BASE_ENTRIES {
        if skip_ids.contains(&id) {
            continue;
        }
        let mapped = assert_mapped(
            store,
            reader,
            map,
            DeltaNode::Base(ImageInodeId(id)),
            path,
            content,
        );
        if preserve_ids || id == ROOT_INODE_ID.0 {
            assert_eq!(mapped, ImageInodeId(id));
        }
    }
}

/// Base image with:
/// - 1: `/` (dir)
/// - 2: `/a` ("alpha-base")
/// - 3: `/b` ("bravo-base")
/// - 4: `/dir` (dir)
/// - 5: `/dir/c` ("charlie-base")
/// - 6: `/fifo` (fifo)
fn standard_base_image(store: &MemoryStore) -> ImageReader {
    let (blob_a, _) = store.put_data(b"alpha-base").unwrap();
    let (blob_b, _) = store.put_data(b"bravo-base").unwrap();
    let (blob_c, _) = store.put_data(b"charlie-base").unwrap();

    let mut pool = Vec::new();
    let dirents = vec![
        // `/` sorted: a, b, dir, fifo
        mk_dirent(&mut pool, b"a", 2, InodeKind::Regular),
        mk_dirent(&mut pool, b"b", 3, InodeKind::Regular),
        mk_dirent(&mut pool, b"dir", 4, InodeKind::Directory),
        mk_dirent(&mut pool, b"fifo", 6, InodeKind::Fifo),
        // `/dir`: c
        mk_dirent(&mut pool, b"c", 5, InodeKind::Regular),
    ];
    let inodes = vec![
        mk_inode(1, InodeKind::Directory, 0o755, 0, 3, 0, 4),
        mk_inode(2, InodeKind::Regular, 0o644, 10, 1, 0, 1),
        mk_inode(3, InodeKind::Regular, 0o644, 10, 1, 1, 1),
        mk_inode(4, InodeKind::Directory, 0o755, 0, 2, 4, 1),
        mk_inode(5, InodeKind::Regular, 0o644, 12, 1, 2, 1),
        mk_inode(6, InodeKind::Fifo, 0o644, 0, 1, 0, 0),
    ];
    let extents = vec![mk_extent(0, 10), mk_extent(1, 10), mk_extent(2, 12)];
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
    ImageReader::load(store, &id).unwrap()
}

/// Base image with:
/// - 1: `/` (dir)
/// - 2: `/hl1` and `/hl2` (hard-linked regular file, nlink = 2, "shared-payload")
/// - 3: `/tail` ("tail-payload")
fn hardlink_base_image(store: &MemoryStore) -> ImageReader {
    let (blob_hl, _) = store.put_data(b"shared-payload").unwrap();
    let (blob_tail, _) = store.put_data(b"tail-payload").unwrap();

    let mut pool = Vec::new();
    let dirents = vec![
        mk_dirent(&mut pool, b"hl1", 2, InodeKind::Regular),
        mk_dirent(&mut pool, b"hl2", 2, InodeKind::Regular),
        mk_dirent(&mut pool, b"tail", 3, InodeKind::Regular),
    ];
    let inodes = vec![
        mk_inode(1, InodeKind::Directory, 0o755, 0, 2, 0, 3),
        mk_inode(2, InodeKind::Regular, 0o644, 14, 2, 0, 1),
        mk_inode(3, InodeKind::Regular, 0o644, 12, 1, 1, 1),
    ];
    let extents = vec![mk_extent(0, 14), mk_extent(1, 12)];
    let index = ImageIndex {
        config: ImageConfig::default(),
        refs: vec![blob_hl, blob_tail],
        inodes,
        dirents,
        extents,
        string_pool: pool,
        xattrs: BTreeMap::new(),
    };
    let (id, _) = store.put_index(&index.to_envelope().unwrap()).unwrap();
    ImageReader::load(store, &id).unwrap()
}

/// Base image with a nested subtree flanked by surviving siblings:
/// - 1: `/` (dir)
/// - 2: `/keep_a` ("keep-a")
/// - 3: `/tree` (dir)
/// - 4: `/tree/leaf` ("tree-leaf")
/// - 5: `/tree/sub` (dir)
/// - 6: `/tree/sub/deep` ("tree-deep")
/// - 7: `/tree/sub/sym` -> `/keep_a`
/// - 8: `/z_keep` ("z-keep")
fn subtree_base_image(store: &MemoryStore) -> ImageReader {
    let (blob_ka, _) = store.put_data(b"keep-a").unwrap();
    let (blob_leaf, _) = store.put_data(b"tree-leaf").unwrap();
    let (blob_deep, _) = store.put_data(b"tree-deep").unwrap();
    let (blob_zk, _) = store.put_data(b"z-keep").unwrap();

    let mut pool = Vec::new();
    let dirents = vec![
        // `/` sorted: keep_a, tree, z_keep
        mk_dirent(&mut pool, b"keep_a", 2, InodeKind::Regular),
        mk_dirent(&mut pool, b"tree", 3, InodeKind::Directory),
        mk_dirent(&mut pool, b"z_keep", 8, InodeKind::Regular),
        // `/tree` sorted: leaf, sub
        mk_dirent(&mut pool, b"leaf", 4, InodeKind::Regular),
        mk_dirent(&mut pool, b"sub", 5, InodeKind::Directory),
        // `/tree/sub` sorted: deep, sym
        mk_dirent(&mut pool, b"deep", 6, InodeKind::Regular),
        mk_dirent(&mut pool, b"sym", 7, InodeKind::Symlink),
    ];
    let (sym_off, sym_len) = intern(&mut pool, b"/keep_a");
    let inodes = vec![
        mk_inode(1, InodeKind::Directory, 0o755, 0, 3, 0, 3),
        mk_inode(2, InodeKind::Regular, 0o644, 6, 1, 0, 1),
        mk_inode(3, InodeKind::Directory, 0o755, 0, 3, 3, 2),
        mk_inode(4, InodeKind::Regular, 0o644, 9, 1, 1, 1),
        mk_inode(5, InodeKind::Directory, 0o755, 0, 2, 5, 2),
        mk_inode(6, InodeKind::Regular, 0o644, 9, 1, 2, 1),
        mk_inode(
            7,
            InodeKind::Symlink,
            0o777,
            u64::from(sym_len),
            1,
            sym_off,
            sym_len,
        ),
        mk_inode(8, InodeKind::Regular, 0o644, 6, 1, 3, 1),
    ];
    let extents = vec![
        mk_extent(0, 6),
        mk_extent(1, 9),
        mk_extent(2, 9),
        mk_extent(3, 6),
    ];
    let index = ImageIndex {
        config: ImageConfig::default(),
        refs: vec![blob_ka, blob_leaf, blob_deep, blob_zk],
        inodes,
        dirents,
        extents,
        string_pool: pool,
        xattrs: BTreeMap::new(),
    };
    let (id, _) = store.put_index(&index.to_envelope().unwrap()).unwrap();
    ImageReader::load(store, &id).unwrap()
}

#[test]
fn no_unlink_preserves_base_ids_and_maps_new_nodes() {
    let store = MemoryStore::new();
    let base = standard_base_image(&store);

    let mut delta = ImageDelta::new();
    delta
        .set_inode(DeltaNode::New(0), new_file(b"new-file-bytes"))
        .set_inode(DeltaNode::New(1), new_dir())
        .set_inode(DeltaNode::New(2), new_file(b"nested-bytes"))
        .set_inode(DeltaNode::New(3), new_symlink(b"/a"))
        .link(
            DeltaNode::Base(ROOT_INODE_ID),
            b"new_file",
            DeltaNode::New(0),
        )
        .link(
            DeltaNode::Base(ROOT_INODE_ID),
            b"new_dir",
            DeltaNode::New(1),
        )
        .link(DeltaNode::New(1), b"nested", DeltaNode::New(2))
        .link(
            DeltaNode::Base(ROOT_INODE_ID),
            b"new_link",
            DeltaNode::New(3),
        );

    let (reader, map) = commit_and_reload(&store, &base, &delta);
    assert_eq!(reader.inode_count(), 10);
    assert_standard_base(&store, &reader, &map, &[], true);

    for (key, path, content) in [
        (0, "/new_file", ExpectContent::File(b"new-file-bytes")),
        (1, "/new_dir", ExpectContent::Dir),
        (2, "/new_dir/nested", ExpectContent::File(b"nested-bytes")),
        (3, "/new_link", ExpectContent::Symlink(b"/a")),
    ] {
        assert_mapped(&store, &reader, &map, DeltaNode::New(key), path, content);
    }
}

#[test]
fn unlink_with_compaction_renumbers_surviving_base_and_new_nodes() {
    let store = MemoryStore::new();
    let base = standard_base_image(&store);

    let mut delta = ImageDelta::new();
    delta
        .unlink(DeltaNode::Base(ROOT_INODE_ID), b"a")
        .set_inode(DeltaNode::New(0), new_file(b"z-data"))
        .set_inode(DeltaNode::New(1), new_dir())
        .set_inode(DeltaNode::New(2), new_symlink(b"/b"))
        .link(DeltaNode::Base(ROOT_INODE_ID), b"z_file", DeltaNode::New(0))
        .link(DeltaNode::Base(ROOT_INODE_ID), b"z_dir", DeltaNode::New(1))
        .link(DeltaNode::Base(ROOT_INODE_ID), b"z_link", DeltaNode::New(2));

    let (reader, map) = commit_and_reload(&store, &base, &delta);
    assert_eq!(reader.inode_count(), 8);
    assert_eq!(map.lookup(DeltaNode::Base(ImageInodeId(2))), None);
    assert_eq!(reader.resolve_path("/a").unwrap(), None);

    assert_standard_base(&store, &reader, &map, &[2], false);
    for (key, path, content) in [
        (0, "/z_file", ExpectContent::File(b"z-data")),
        (1, "/z_dir", ExpectContent::Dir),
        (2, "/z_link", ExpectContent::Symlink(b"/b")),
    ] {
        assert_mapped(&store, &reader, &map, DeltaNode::New(key), path, content);
    }
}

#[test]
fn defined_but_unlinked_new_node_maps_to_none() {
    let store = MemoryStore::new();
    let base = standard_base_image(&store);

    let mut delta = ImageDelta::new();
    delta
        .set_inode(DeltaNode::New(0), new_file(b"first"))
        .set_inode(DeltaNode::New(1), new_file(b"ephemeral"))
        .set_inode(DeltaNode::New(10), new_file(b"second"))
        .set_inode(DeltaNode::New(20), new_symlink(b"/first"))
        .link(DeltaNode::Base(ROOT_INODE_ID), b"first", DeltaNode::New(0))
        .link(
            DeltaNode::Base(ROOT_INODE_ID),
            b"ephemeral",
            DeltaNode::New(1),
        )
        .unlink(DeltaNode::Base(ROOT_INODE_ID), b"ephemeral")
        .link(
            DeltaNode::Base(ROOT_INODE_ID),
            b"second",
            DeltaNode::New(10),
        )
        .link(DeltaNode::Base(ROOT_INODE_ID), b"sym", DeltaNode::New(20));

    let (reader, map) = commit_and_reload(&store, &base, &delta);
    assert_eq!(reader.inode_count(), 9);
    assert_eq!(map.lookup(DeltaNode::New(1)), None);
    assert_eq!(reader.resolve_path("/ephemeral").unwrap(), None);

    assert_standard_base(&store, &reader, &map, &[], false);
    for (key, path, content) in [
        (0, "/first", ExpectContent::File(b"first")),
        (10, "/second", ExpectContent::File(b"second")),
        (20, "/sym", ExpectContent::Symlink(b"/first")),
    ] {
        assert_mapped(&store, &reader, &map, DeltaNode::New(key), path, content);
    }
}

#[test]
fn hard_links_survive_single_unlink_and_drop_on_final_unlink() {
    let store = MemoryStore::new();
    let base = hardlink_base_image(&store);

    let mut one_unlink = ImageDelta::new();
    one_unlink.unlink(DeltaNode::Base(ROOT_INODE_ID), b"hl1");
    let (reader_one, map_one) = commit_and_reload(&store, &base, &one_unlink);
    assert_eq!(reader_one.resolve_path("/hl1").unwrap(), None);
    let surviving_hl = assert_mapped(
        &store,
        &reader_one,
        &map_one,
        DeltaNode::Base(ImageInodeId(2)),
        "/hl2",
        ExpectContent::File(b"shared-payload"),
    );
    assert_eq!(reader_one.getattr(surviving_hl).unwrap().nlink, 1);
    assert_mapped(
        &store,
        &reader_one,
        &map_one,
        DeltaNode::Base(ImageInodeId(3)),
        "/tail",
        ExpectContent::File(b"tail-payload"),
    );

    let mut both_unlink = ImageDelta::new();
    both_unlink
        .unlink(DeltaNode::Base(ROOT_INODE_ID), b"hl1")
        .unlink(DeltaNode::Base(ROOT_INODE_ID), b"hl2");
    let (reader_both, map_both) = commit_and_reload(&store, &base, &both_unlink);
    assert_eq!(reader_both.inode_count(), 2);
    assert_eq!(map_both.lookup(DeltaNode::Base(ImageInodeId(2))), None);
    assert_eq!(reader_both.resolve_path("/hl1").unwrap(), None);
    assert_eq!(reader_both.resolve_path("/hl2").unwrap(), None);
    let compacted_tail = assert_mapped(
        &store,
        &reader_both,
        &map_both,
        DeltaNode::Base(ImageInodeId(3)),
        "/tail",
        ExpectContent::File(b"tail-payload"),
    );
    assert_ne!(compacted_tail, ImageInodeId(3));
}

#[test]
fn hard_linked_new_node_shares_one_id_with_link_count_two() {
    let store = MemoryStore::new();
    let base = standard_base_image(&store);

    for compact in [false, true] {
        let mut delta = ImageDelta::new();
        delta
            .set_inode(DeltaNode::New(0), new_file(b"shared-new"))
            .link(
                DeltaNode::Base(ROOT_INODE_ID),
                b"new_hl1",
                DeltaNode::New(0),
            )
            .link(
                DeltaNode::Base(ROOT_INODE_ID),
                b"new_hl2",
                DeltaNode::New(0),
            );
        if compact {
            delta.unlink(DeltaNode::Base(ROOT_INODE_ID), b"a");
        }

        let (reader, map) = commit_and_reload(&store, &base, &delta);
        assert_eq!(reader.inode_count(), if compact { 6 } else { 7 });
        if compact {
            assert_eq!(map.lookup(DeltaNode::Base(ImageInodeId(2))), None);
            assert_standard_base(&store, &reader, &map, &[2], false);
        } else {
            assert_standard_base(&store, &reader, &map, &[], true);
        }

        let id1 = assert_mapped(
            &store,
            &reader,
            &map,
            DeltaNode::New(0),
            "/new_hl1",
            ExpectContent::File(b"shared-new"),
        );
        let id2 = assert_mapped(
            &store,
            &reader,
            &map,
            DeltaNode::New(0),
            "/new_hl2",
            ExpectContent::File(b"shared-new"),
        );
        assert_eq!(id1, id2);
        assert_eq!(reader.getattr(id1).unwrap().nlink, 2);
    }
}

#[test]
fn unlinked_directory_drops_entire_subtree_and_keeps_siblings() {
    let store = MemoryStore::new();
    let base = subtree_base_image(&store);

    for explicit_child_unlinks in [false, true] {
        let mut delta = ImageDelta::new();
        if explicit_child_unlinks {
            delta
                .unlink(DeltaNode::Base(ImageInodeId(5)), b"deep")
                .unlink(DeltaNode::Base(ImageInodeId(5)), b"sym")
                .unlink(DeltaNode::Base(ImageInodeId(3)), b"sub")
                .unlink(DeltaNode::Base(ImageInodeId(3)), b"leaf");
        }
        delta.unlink(DeltaNode::Base(ROOT_INODE_ID), b"tree");

        let (reader, map) = commit_and_reload(&store, &base, &delta);
        assert_eq!(reader.inode_count(), 3);

        for dropped_id in 3..=7 {
            assert_eq!(
                map.lookup(DeltaNode::Base(ImageInodeId(dropped_id))),
                None,
                "subtree inode {dropped_id} must map to None (explicit_child_unlinks={explicit_child_unlinks})"
            );
        }
        for dropped_path in [
            "/tree",
            "/tree/leaf",
            "/tree/sub",
            "/tree/sub/deep",
            "/tree/sub/sym",
        ] {
            assert_eq!(reader.resolve_path(dropped_path).unwrap(), None);
        }

        assert_mapped(
            &store,
            &reader,
            &map,
            DeltaNode::Base(ROOT_INODE_ID),
            "/",
            ExpectContent::Dir,
        );
        assert_mapped(
            &store,
            &reader,
            &map,
            DeltaNode::Base(ImageInodeId(2)),
            "/keep_a",
            ExpectContent::File(b"keep-a"),
        );
        let z_keep = assert_mapped(
            &store,
            &reader,
            &map,
            DeltaNode::Base(ImageInodeId(8)),
            "/z_keep",
            ExpectContent::File(b"z-keep"),
        );
        assert_ne!(z_keep, ImageInodeId(8));
    }
}

#[test]
fn out_of_range_and_unallocated_lookups_return_none() {
    let store = MemoryStore::new();
    let base = standard_base_image(&store);
    let past_base = ImageInodeId(base.inode_count() as u32 + 1);

    let empty = ImageDelta::new();

    let mut fast_path = ImageDelta::new();
    fast_path
        .set_inode(DeltaNode::New(0), new_file(b"added"))
        .set_inode(DeltaNode::New(past_base.0), new_file(b"past-base-key"))
        .link(DeltaNode::Base(ROOT_INODE_ID), b"added", DeltaNode::New(0))
        .link(
            DeltaNode::Base(ROOT_INODE_ID),
            b"past_base_key",
            DeltaNode::New(past_base.0),
        );

    let mut compacted = fast_path.clone();
    compacted.unlink(DeltaNode::Base(ROOT_INODE_ID), b"a");

    for (label, delta, has_new) in [
        ("empty", empty, false),
        ("fast_path", fast_path, true),
        ("compacted", compacted, true),
    ] {
        let (reader, map) = commit_and_reload(&store, &base, &delta);

        for missing in [
            DeltaNode::Base(ImageInodeId(0)),
            DeltaNode::Base(past_base),
            DeltaNode::Base(ImageInodeId(u32::MAX)),
            DeltaNode::New(1),
            DeltaNode::New(u32::MAX),
        ] {
            assert_eq!(
                map.lookup(missing),
                None,
                "{label}: {missing:?} must map to None"
            );
        }

        if has_new {
            assert_mapped(
                &store,
                &reader,
                &map,
                DeltaNode::New(0),
                "/added",
                ExpectContent::File(b"added"),
            );
            assert_mapped(
                &store,
                &reader,
                &map,
                DeltaNode::New(past_base.0),
                "/past_base_key",
                ExpectContent::File(b"past-base-key"),
            );
        } else {
            assert_eq!(map.lookup(DeltaNode::New(0)), None);
            assert_eq!(map.lookup(DeltaNode::New(past_base.0)), None);
        }

        assert_mapped(
            &store,
            &reader,
            &map,
            DeltaNode::Base(ImageInodeId(3)),
            "/b",
            ExpectContent::File(b"bravo-base"),
        );
    }
}

#[test]
fn empty_delta_maps_every_base_inode_to_itself_and_returns_base_id() {
    let store = MemoryStore::new();
    let base = standard_base_image(&store);

    let (reader, map) = commit_and_reload(&store, &base, &ImageDelta::new());
    assert_eq!(reader.image_id(), base.image_id());
    assert_eq!(reader.inode_count(), base.inode_count());
    assert_standard_base(&store, &reader, &map, &[], true);
}

#[test]
fn rename_preserves_base_inode_mapping_at_new_path() {
    let store = MemoryStore::new();
    let base = standard_base_image(&store);

    let mut rename_delta = ImageDelta::new();
    rename_delta
        .unlink(DeltaNode::Base(ROOT_INODE_ID), b"a")
        .link(
            DeltaNode::Base(ImageInodeId(4)),
            b"a_moved",
            DeltaNode::Base(ImageInodeId(2)),
        )
        .unlink(DeltaNode::Base(ROOT_INODE_ID), b"dir")
        .link(
            DeltaNode::Base(ROOT_INODE_ID),
            b"dir_moved",
            DeltaNode::Base(ImageInodeId(4)),
        );

    let (reader, map) = commit_and_reload(&store, &base, &rename_delta);
    assert_eq!(reader.resolve_path("/a").unwrap(), None);
    assert_eq!(reader.resolve_path("/dir").unwrap(), None);
    for (id, path, content) in [
        (1, "/", ExpectContent::Dir),
        (2, "/dir_moved/a_moved", ExpectContent::File(b"alpha-base")),
        (3, "/b", ExpectContent::File(b"bravo-base")),
        (4, "/dir_moved", ExpectContent::Dir),
        (5, "/dir_moved/c", ExpectContent::File(b"charlie-base")),
        (6, "/fifo", ExpectContent::Fifo),
    ] {
        let mapped = assert_mapped(
            &store,
            &reader,
            &map,
            DeltaNode::Base(ImageInodeId(id)),
            path,
            content,
        );
        assert_eq!(mapped, ImageInodeId(id));
    }

    let mut replace_delta = ImageDelta::new();
    replace_delta
        .unlink(DeltaNode::Base(ROOT_INODE_ID), b"b")
        .link(
            DeltaNode::Base(ROOT_INODE_ID),
            b"a",
            DeltaNode::Base(ImageInodeId(3)),
        );

    let (reader_rep, map_rep) = commit_and_reload(&store, &base, &replace_delta);
    assert_eq!(reader_rep.inode_count(), 5);
    assert_eq!(map_rep.lookup(DeltaNode::Base(ImageInodeId(2))), None);
    assert_eq!(reader_rep.resolve_path("/b").unwrap(), None);
    assert_mapped(
        &store,
        &reader_rep,
        &map_rep,
        DeltaNode::Base(ImageInodeId(3)),
        "/a",
        ExpectContent::File(b"bravo-base"),
    );
    assert_standard_base(&store, &reader_rep, &map_rep, &[2, 3], false);
}

#[test]
fn replace_base_inode_with_new_node_via_link_only() {
    let store = MemoryStore::new();
    let base = standard_base_image(&store);

    let mut delta = ImageDelta::new();
    delta
        .set_inode(DeltaNode::New(0), new_file(b"alpha-replaced"))
        .link(DeltaNode::Base(ROOT_INODE_ID), b"a", DeltaNode::New(0));

    let (reader, map) = commit_and_reload(&store, &base, &delta);
    assert_eq!(reader.inode_count(), base.inode_count());
    assert_eq!(map.lookup(DeltaNode::Base(ImageInodeId(2))), None);

    assert_mapped(
        &store,
        &reader,
        &map,
        DeltaNode::New(0),
        "/a",
        ExpectContent::File(b"alpha-replaced"),
    );
    assert_standard_base(&store, &reader, &map, &[2], false);
}

#[test]
fn non_contiguous_compaction_gaps_interleaved_base_and_new() {
    let store = MemoryStore::new();
    let base = standard_base_image(&store);

    let mut delta = ImageDelta::new();
    delta
        .unlink(DeltaNode::Base(ROOT_INODE_ID), b"a")
        .unlink(DeltaNode::Base(ROOT_INODE_ID), b"dir")
        .set_inode(DeltaNode::New(0), new_file(b"new-0"))
        .set_inode(DeltaNode::New(1), new_file(b"dropped-1"))
        .set_inode(DeltaNode::New(2), new_file(b"new-2"))
        .set_inode(DeltaNode::New(3), new_file(b"dropped-3"))
        .set_inode(DeltaNode::New(4), new_file(b"new-4"))
        .link(DeltaNode::Base(ROOT_INODE_ID), b"n0", DeltaNode::New(0))
        .link(DeltaNode::Base(ROOT_INODE_ID), b"n2", DeltaNode::New(2))
        .link(DeltaNode::Base(ROOT_INODE_ID), b"n4", DeltaNode::New(4));

    let (reader, map) = commit_and_reload(&store, &base, &delta);
    assert_eq!(reader.inode_count(), 6);

    for dropped in [
        DeltaNode::Base(ImageInodeId(2)),
        DeltaNode::Base(ImageInodeId(4)),
        DeltaNode::Base(ImageInodeId(5)),
        DeltaNode::New(1),
        DeltaNode::New(3),
    ] {
        assert_eq!(map.lookup(dropped), None, "{dropped:?} must map to None");
    }
    for path in ["/a", "/dir", "/dir/c"] {
        assert_eq!(reader.resolve_path(path).unwrap(), None);
    }

    assert_standard_base(&store, &reader, &map, &[2, 4, 5], false);
    for (key, path, bytes) in [
        (0, "/n0", &b"new-0"[..]),
        (2, "/n2", &b"new-2"[..]),
        (4, "/n4", &b"new-4"[..]),
    ] {
        assert_mapped(
            &store,
            &reader,
            &map,
            DeltaNode::New(key),
            path,
            ExpectContent::File(bytes),
        );
    }
}

#[test]
fn modified_base_inodes_resolve_to_compacted_ids_with_updated_state() {
    let store = MemoryStore::new();
    let base = standard_base_image(&store);

    let patched_meta = OverlayNodeMeta {
        mode: 0o640,
        uid: 500,
        gid: 600,
        mtime_sec: 1_700_000_001,
        mtime_nsec: 111_222_333,
    };
    let meta_only = OverlayNodeMeta {
        mode: 0o600,
        uid: 1000,
        gid: 2000,
        mtime_sec: 1_700_000_002,
        mtime_nsec: 444_555_666,
    };

    let mut delta = ImageDelta::new();
    delta
        .unlink(DeltaNode::Base(ROOT_INODE_ID), b"a")
        .set_inode(
            DeltaNode::Base(ImageInodeId(3)),
            DeltaInode {
                meta: patched_meta,
                content: DeltaContent::File {
                    size: 10,
                    patches: vec![OverlayExtentPatch::bytes(0, b"BRAVO".to_vec())],
                },
            },
        )
        .set_inode(
            DeltaNode::Base(ImageInodeId(5)),
            DeltaInode {
                meta: meta_only,
                content: DeltaContent::Unchanged,
            },
        );

    let (reader, map) = commit_and_reload(&store, &base, &delta);
    assert_eq!(reader.inode_count(), 5);
    assert_eq!(map.lookup(DeltaNode::Base(ImageInodeId(2))), None);
    assert_eq!(reader.resolve_path("/a").unwrap(), None);

    let b_id = assert_mapped(
        &store,
        &reader,
        &map,
        DeltaNode::Base(ImageInodeId(3)),
        "/b",
        ExpectContent::File(b"BRAVO-base"),
    );
    assert_eq!(
        OverlayNodeMeta::from_inode(reader.getattr(b_id).unwrap()),
        patched_meta
    );

    let c_id = assert_mapped(
        &store,
        &reader,
        &map,
        DeltaNode::Base(ImageInodeId(5)),
        "/dir/c",
        ExpectContent::File(b"charlie-base"),
    );
    assert_eq!(
        OverlayNodeMeta::from_inode(reader.getattr(c_id).unwrap()),
        meta_only
    );

    assert_standard_base(&store, &reader, &map, &[2, 3, 5], false);
}

#[test]
fn new_node_in_non_root_base_directory_survives_compaction() {
    let store = MemoryStore::new();
    let base = standard_base_image(&store);

    // Replace `/dir`'s only child while also unlinking `/a` so `/dir` itself compacts.
    let mut replace_child = ImageDelta::new();
    replace_child
        .unlink(DeltaNode::Base(ROOT_INODE_ID), b"a")
        .unlink(DeltaNode::Base(ImageInodeId(4)), b"c")
        .set_inode(DeltaNode::New(0), new_file(b"only-child"))
        .link(
            DeltaNode::Base(ImageInodeId(4)),
            b"only_child",
            DeltaNode::New(0),
        );

    let (reader, map) = commit_and_reload(&store, &base, &replace_child);
    assert_eq!(reader.inode_count(), 5);
    assert_eq!(map.lookup(DeltaNode::Base(ImageInodeId(2))), None);
    assert_eq!(map.lookup(DeltaNode::Base(ImageInodeId(5))), None);
    assert_eq!(reader.resolve_path("/a").unwrap(), None);
    assert_eq!(reader.resolve_path("/dir/c").unwrap(), None);
    assert_standard_base(&store, &reader, &map, &[2, 5], false);
    assert_mapped(
        &store,
        &reader,
        &map,
        DeltaNode::New(0),
        "/dir/only_child",
        ExpectContent::File(b"only-child"),
    );

    // Populate an empty base directory while unlinking `/a` so `/dir` shifts during compaction.
    let mut empty_dir_setup = ImageDelta::new();
    empty_dir_setup.unlink(DeltaNode::Base(ImageInodeId(4)), b"c");
    let (empty_dir_base, _) = commit_and_reload(&store, &base, &empty_dir_setup);
    let a_id = empty_dir_base.resolve_path("/a").unwrap().unwrap();
    let b_id = empty_dir_base.resolve_path("/b").unwrap().unwrap();
    let dir_id = empty_dir_base.resolve_path("/dir").unwrap().unwrap();
    let fifo_id = empty_dir_base.resolve_path("/fifo").unwrap().unwrap();
    assert_eq!(empty_dir_base.getattr(dir_id).unwrap().data_len, 0);

    let mut populate = ImageDelta::new();
    populate
        .unlink(DeltaNode::Base(ROOT_INODE_ID), b"a")
        .set_inode(DeltaNode::New(0), new_file(b"populated"))
        .link(DeltaNode::Base(dir_id), b"first", DeltaNode::New(0));

    let (reader_pop, map_pop) = commit_and_reload(&store, &empty_dir_base, &populate);
    assert_eq!(reader_pop.inode_count(), 5);
    assert_eq!(map_pop.lookup(DeltaNode::Base(a_id)), None);
    assert_eq!(reader_pop.resolve_path("/a").unwrap(), None);
    for (node, path, content) in [
        (DeltaNode::Base(ROOT_INODE_ID), "/", ExpectContent::Dir),
        (
            DeltaNode::Base(b_id),
            "/b",
            ExpectContent::File(b"bravo-base"),
        ),
        (DeltaNode::Base(dir_id), "/dir", ExpectContent::Dir),
        (DeltaNode::Base(fifo_id), "/fifo", ExpectContent::Fifo),
        (
            DeltaNode::New(0),
            "/dir/first",
            ExpectContent::File(b"populated"),
        ),
    ] {
        assert_mapped(&store, &reader_pop, &map_pop, node, path, content);
    }
}

#[test]
fn special_nodes_map_with_device_numbers_across_compaction() {
    let store = MemoryStore::new();
    let base = standard_base_image(&store);

    for compact in [false, true] {
        let mut delta = ImageDelta::new();
        delta
            .set_inode(
                DeltaNode::New(0),
                new_special(InodeKind::CharDevice, 0o666, 1, 3),
            )
            .set_inode(
                DeltaNode::New(1),
                new_special(InodeKind::BlockDevice, 0o660, 8, 1),
            )
            .set_inode(DeltaNode::New(2), new_special(InodeKind::Fifo, 0o644, 0, 0))
            .link(DeltaNode::Base(ROOT_INODE_ID), b"null", DeltaNode::New(0))
            .link(DeltaNode::Base(ROOT_INODE_ID), b"sda1", DeltaNode::New(1))
            .link(DeltaNode::Base(ROOT_INODE_ID), b"pipe", DeltaNode::New(2));
        if compact {
            delta
                .unlink(DeltaNode::Base(ROOT_INODE_ID), b"a")
                .unlink(DeltaNode::Base(ROOT_INODE_ID), b"fifo");
        }

        let (reader, map) = commit_and_reload(&store, &base, &delta);
        if compact {
            assert_eq!(reader.inode_count(), 7);
            assert_eq!(map.lookup(DeltaNode::Base(ImageInodeId(2))), None);
            assert_eq!(map.lookup(DeltaNode::Base(ImageInodeId(6))), None);
            assert_eq!(reader.resolve_path("/a").unwrap(), None);
            assert_eq!(reader.resolve_path("/fifo").unwrap(), None);
            assert_standard_base(&store, &reader, &map, &[2, 6], false);
        } else {
            assert_eq!(reader.inode_count(), 9);
            assert_standard_base(&store, &reader, &map, &[], true);
        }

        for (key, path, content) in [
            (0, "/null", ExpectContent::CharDevice { major: 1, minor: 3 }),
            (
                1,
                "/sda1",
                ExpectContent::BlockDevice { major: 8, minor: 1 },
            ),
            (2, "/pipe", ExpectContent::Fifo),
        ] {
            assert_mapped(&store, &reader, &map, DeltaNode::New(key), path, content);
        }
    }
}
