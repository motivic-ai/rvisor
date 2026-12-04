use super::*;
use crate::ram_capture::FullRamCapture;
use rvisor_blob::MemoryStore;
use std::io::Write;

#[test]
fn load_verifies_state_and_refuses_missing_targets_and_impossible_tree_sizes() {
    let store = MemoryStore::new();
    let mut sink = FullRamCapture::new(&store, 8192, 4096, 0).unwrap();
    sink.write_all(&[1; 8192]).unwrap();
    let ram = sink.finish().unwrap();
    let (disk, _) = ExtentTree::write_full(&store, &[2; 12288], 0, &[]).unwrap();
    let id = write_snapshot(
        &store,
        b"opaque",
        &ram,
        std::slice::from_ref(&disk),
        HostArch::X86_64,
        7,
        None,
    )
    .unwrap();
    let loaded = load_snapshot(&store, &id).unwrap();
    assert_eq!(loaded.state, b"opaque");
    assert_eq!(loaded.ram, ram.tree);
    assert_eq!(loaded.disks, [disk]);
    let edits: [fn(&mut VividSnapshotIndex); 3] = [
        |i: &mut VividSnapshotIndex| i.state_bytes += 1,
        |i| i.ram_bytes -= 4096,
        |i| i.disks[0].bytes -= 4096,
    ];
    for edit in edits {
        let mut wrong = loaded.index.clone();
        edit(&mut wrong);
        let (id, _) = store.put_index(&wrong.to_envelope().unwrap()).unwrap();
        assert!(load_snapshot(&store, &id).is_err());
    }
    for missing in [
        loaded.index.state_blob,
        loaded.index.ram_root,
        loaded.index.disks[0].root,
        id,
    ] {
        let raw = store.get(&missing).unwrap();
        assert!(store.delete(&missing, None).unwrap());
        let result = load_snapshot(&store, &id);
        assert!(matches!(result, Err(BlobError::NotFound(absent)) if absent == missing));
        store.put(&missing, &raw).unwrap();
    }
    let state = loaded.index.state_blob;
    assert!(store.delete(&state, None).unwrap());
    store.put(&state, b"0paque").unwrap();
    assert!(matches!(
        load_snapshot(&store, &id),
        Err(BlobError::BlobIdMismatch { .. })
    ));
}

#[test]
fn diskless_snapshots_preserve_distinct_lengths_of_zero_ram() {
    let store = MemoryStore::new();
    let mut snapshots = Vec::new();
    for len in [4096, 8192] {
        let mut sink = FullRamCapture::new(&store, len, 4096, 0).unwrap();
        sink.write_all(&vec![0; len as usize]).unwrap();
        let ram = sink.finish().unwrap();
        let id = write_snapshot(&store, b"state", &ram, &[], HostArch::Arm64, 1, None).unwrap();
        let loaded = load_snapshot(&store, &id).unwrap();
        assert_eq!(loaded.ram.total_size(), len);
        assert!(loaded.disks.is_empty());
        snapshots.push((id, loaded.ram.root_blob()));
    }
    assert_ne!(snapshots[0].0, snapshots[1].0);
    assert_eq!(snapshots[0].1, snapshots[1].1);
}
