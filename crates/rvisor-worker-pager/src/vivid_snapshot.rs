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
#[path = "vivid_snapshot_test.rs"]
mod tests;
