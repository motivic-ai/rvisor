use super::*;
use rvisor_blob::{BlobClass, EXTENT_LEAF_SPAN, MemoryStore};

#[test]
fn wholly_zero_ram_stores_only_the_tree() {
    let store = MemoryStore::new();
    let ram = [0; 5 * PAGE];
    let mut sink = FullRamCapture::new(&store, ram.len() as u64, 4096, 4096).unwrap();
    for chunk in ram.chunks(79) {
        sink.write_all(chunk).unwrap();
    }
    let capture = sink.finish().unwrap();
    assert!(store.list(Some(BlobClass::Data)).unwrap().is_empty());
    assert_eq!(capture.stats.zero_bytes, ram.len() as u64);
    assert_eq!(capture.stats.bytes_supplied, ram.len() as u64);
    assert_eq!(capture.tree.read_bytes(&store, 0, ram.len()).unwrap(), ram);
}

#[test]
fn delta_rewrites_only_two_leaves_including_zero_override_and_last_page() {
    let store = MemoryStore::new();
    let mut ram = vec![1; 5 * EXTENT_LEAF_SPAN as usize];
    let size = ram.len();
    let full = |bytes: &[u8]| {
        let mut sink = FullRamCapture::new(&store, size as u64, 4096, 65536).unwrap();
        sink.write_all(bytes).unwrap();
        sink.finish().unwrap().tree
    };
    let base = full(&ram);
    let mut sink = DeltaRamCapture::new(&store, &base, 4096, 65536).unwrap();
    ram[..PAGE].fill(0);
    ram[size - PAGE..].fill(13);
    sink.write_range(0, &ram[..PAGE]).unwrap();
    sink.write_range((size - PAGE) as u64, &ram[size - PAGE..])
        .unwrap();
    let delta = sink.finish().unwrap();
    assert_eq!(delta.stats.bytes_supplied, 8192);
    assert_eq!(delta.stats.zero_bytes, 4096);
    assert_eq!(delta.stats.extent.data_bytes_written, 4096);
    assert_eq!(delta.stats.extent.index_nodes_written, 3);
    assert_eq!(delta.stats.extent.subtrees_reused, 3);
    assert_eq!(
        delta.tree.read_bytes(&store, 0, size).unwrap(),
        full(&ram).read_bytes(&store, 0, size).unwrap()
    );
    assert_eq!(base.read_bytes(&store, 0, PAGE).unwrap(), vec![1; PAGE]);
}

#[test]
fn rejects_short_or_oversized_stream_and_invalid_dirty_ranges() {
    let store = MemoryStore::new();
    let host = 16384;
    let size = 3 * host + 4096;
    let mut short = FullRamCapture::new(&store, size, host, 0).unwrap();
    short.write_all(&[7; 73]).unwrap();
    assert!(short.finish().is_err());
    let mut full = FullRamCapture::new(&store, size, host, 0).unwrap();
    assert!(full.write_all(&vec![0; size as usize + 1]).is_err());
    full.write_all(&vec![0; size as usize]).unwrap();
    let base = full.finish().unwrap().tree;
    let delta = || DeltaRamCapture::new(&store, &base, host, 0).unwrap();
    for (offset, len) in [
        (0, 4096),
        (4096, 16384),
        (0, 16385),
        (size, 4096),
        (u64::MAX, 4096),
    ] {
        assert!(delta().write_range(offset, &vec![1; len]).is_err());
    }
    for next in [0, host] {
        let mut sink = delta();
        sink.write_range(host, &vec![1; 32768]).unwrap();
        assert!(sink.write_range(next, &vec![2; 16384]).is_err());
    }
    let mut sink = delta();
    sink.write_range(3 * host, &[8; 4096]).unwrap();
    assert_eq!(
        sink.finish()
            .unwrap()
            .tree
            .read_bytes(&store, 3 * host, 4096)
            .unwrap(),
        vec![8; 4096]
    );
    for page in [0, 3, 2048] {
        assert!(FullRamCapture::new(&store, size, page, 0).is_err());
        assert!(DeltaRamCapture::new(&store, &base, page, 0).is_err());
    }
}

#[test]
fn empty_dirty_list_reuses_base_without_reading_and_read_errors_abort_capture() {
    let store = MemoryStore::new();
    let (tree, _) = ExtentTree::write_full(&store, &[2; PAGE], 0, &[]).unwrap();
    let same = capture_ram(&store, 4096, 4096, 0, Some((&tree, &[])), |_, _| {
        panic!("unexpected read")
    })
    .unwrap();
    assert_eq!(same.tree, tree);
    assert_eq!(same.stats.bytes_supplied, 0);
    assert_eq!(same.stats.extent.index_nodes_written, 0);
    assert!(
        capture_ram(&store, 8192, 4096, 0, Some((&tree, &[])), |_, _| panic!(
            "unexpected read"
        ))
        .is_err()
    );
    let failed = capture_ram(&store, 4096, 4096, 0, None, |_, _| {
        Err(io::ErrorKind::UnexpectedEof.into())
    });
    assert!(
        matches!(failed, Err(PagerError::Io(err)) if err.kind() == io::ErrorKind::UnexpectedEof)
    );
}
