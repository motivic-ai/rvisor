//! Persist a paused Vivid machine under one content-addressed snapshot id.
//! Restore and clone both load this index. Each caller creates its own writable disk from
//! each returned tree and restores the RAM tree through [`crate::RamRestorePlan`].
//!
//! # Not implemented yet
//!
//! - The monitor's pause, device quiescence and resume sequence.
//! - Snapshot encryption.

use rvisor_blob::vivid_snapshot::{SnapshotDisk, VividSnapshotIndex};
use rvisor_blob::{BlobError, BlobId, BlobStore, ExtentTree};
use rvisor_protocol::HostArch;

use crate::ram_capture::CapturedRam;

#[derive(Debug)]
pub struct LoadedVividSnapshot {
    pub index: VividSnapshotIndex,
    pub state: Vec<u8>,
    pub ram: ExtentTree,
    pub disks: Vec<ExtentTree>,
}

/// Store the opaque state, then publish an index referring to the already stored trees.
pub fn write_snapshot<S: BlobStore + ?Sized>(
    store: &S,
    state: &[u8],
    ram: &CapturedRam,
    disks: &[ExtentTree],
    arch: HostArch,
    created_unix_ms: u64,
    parent_snapshot: Option<BlobId>,
) -> Result<BlobId, BlobError> {
    let (state_blob, _) = store.put_data(state)?;
    let index = VividSnapshotIndex {
        state_blob,
        state_bytes: state.len() as u64,
        ram_root: ram.tree.root_blob(),
        ram_bytes: ram.tree.total_size(),
        host_page_size: ram.host_page_size,
        disks: disks
            .iter()
            .map(|disk| SnapshotDisk {
                root: disk.root_blob(),
                bytes: disk.total_size(),
            })
            .collect(),
        arch,
        created_unix_ms,
        parent_snapshot,
    };
    Ok(store.put_index(&index.to_envelope()?)?.0)
}

/// Verify the index, state and tree nodes. RAM and disk data blobs are read on demand.
/// Extent nodes describe populated ranges. The index supplies each logical length,
/// including trailing zero pages. Loading checks the node height and run bounds. A consumer
/// that sizes a device from a length trusts the index; the monitor's saved configuration
/// is the independent check.
pub fn load_snapshot<S: BlobStore + ?Sized>(
    store: &S,
    id: &BlobId,
) -> Result<LoadedVividSnapshot, BlobError> {
    let index = VividSnapshotIndex::from_envelope(&store.get_index(id)?)?;
    let state = store.get_verified(&index.state_blob)?;
    if state.len() as u64 != index.state_bytes {
        return Err(BlobError::LengthMismatch {
            expected: index.state_bytes,
            actual: state.len() as u64,
        });
    }
    let ram = ExtentTree::load(store, index.ram_root, index.ram_bytes)?;
    let disks = index
        .disks
        .iter()
        .map(|disk| ExtentTree::load(store, disk.root, disk.bytes))
        .collect::<Result<_, _>>()?;
    Ok(LoadedVividSnapshot {
        index,
        state,
        ram,
        disks,
    })
}

#[cfg(test)]
mod tests {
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
}
