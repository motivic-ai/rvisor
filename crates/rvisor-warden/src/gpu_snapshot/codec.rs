//! Canonical `config_flags` bit-packing and `RVGE` v1 GPU memory extent tree codec.

use std::collections::{HashMap, HashSet};

use rvisor_blob::{BlobId, BlobStore, IndexEnvelope, IndexKind};
use rvisor_warden_gpu::nvidia::GpuUuid;
use rvisor_warden_gpu::snapshot::{CheckpointStorageMode, GpuExtentRef, GpuSnapshotImage};
#[cfg(doc)]
use rvisor_warden_snapshot::GpuSnapshotMeta;
use rvisor_warden_snapshot::SnapshotError;

// ---------------------------------------------------------------------------
// Canonical GpuSnapshotMeta::config_flags layout
// ---------------------------------------------------------------------------

/// `config_flags` bit 0: GPU checkpoint used [`CheckpointStorageMode::CustomStorage`].
pub const GPU_CONFIG_FLAG_CUSTOM_STORAGE: u64 = 1 << 0;
/// `config_flags` bit 1: snapshot carries a non-empty GPU memory extent tree
/// (`gpu_memory_tree_root` is `Some`).
pub const GPU_CONFIG_FLAG_HAS_EXTENT_TREE: u64 = 1 << 1;
/// `config_flags` bit 2: snapshot was captured on a MIG slice profile.
pub const GPU_CONFIG_FLAG_HAS_MIG_SLICE: u64 = 1 << 2;

const GPU_CONFIG_KNOWN_LOW_FLAGS: u64 = GPU_CONFIG_FLAG_CUSTOM_STORAGE
    | GPU_CONFIG_FLAG_HAS_EXTENT_TREE
    | GPU_CONFIG_FLAG_HAS_MIG_SLICE;
/// Reserved bits `3..16` MUST be zero.
const GPU_CONFIG_RESERVED_MASK: u64 = 0xFFFF & !GPU_CONFIG_KNOWN_LOW_FLAGS;

const PCI_VENDOR_SHIFT: u32 = 16;
const PCI_DEVICE_SHIFT: u32 = 32;
pub(super) const GPU_COUNT_SHIFT: u32 = 48;

/// Decoded fields from [`GpuSnapshotMeta::config_flags`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DecodedGpuConfigFlags {
    pub custom_storage: bool,
    pub has_extent_tree: bool,
    pub has_mig_slice: bool,
    pub pci_vendor_id: u16,
    pub pci_device_id: u16,
    pub gpu_count: u16,
}

/// Pack canonical [`GpuSnapshotMeta::config_flags`] from a [`GpuSnapshotImage`].
///
/// Bit layout:
/// - Bit `0`: [`GPU_CONFIG_FLAG_CUSTOM_STORAGE`]
/// - Bit `1`: [`GPU_CONFIG_FLAG_HAS_EXTENT_TREE`]
/// - Bit `2`: [`GPU_CONFIG_FLAG_HAS_MIG_SLICE`]
/// - Bits `3..16`: reserved (0)
/// - Bits `16..32`: `pci_vendor_id` (`u16`)
/// - Bits `32..48`: `pci_device_id` (`u16`)
/// - Bits `48..64`: `gpu_count` (`u16`, non-zero)
pub fn pack_gpu_config_flags(image: &GpuSnapshotImage) -> Result<u64, SnapshotError> {
    let raw_count = image.hardware.gpu_uuids.len();
    if raw_count == 0 {
        return Err(SnapshotError::InvalidManifest(
            "GPU snapshot image has zero assigned GPUs".into(),
        ));
    }
    let gpu_count = u16::try_from(raw_count).map_err(|_| {
        SnapshotError::InvalidManifest(format!(
            "GPU snapshot image gpu_count {raw_count} exceeds u16::MAX"
        ))
    })?;

    let mut flags = 0u64;
    if image.state.storage_mode == CheckpointStorageMode::CustomStorage {
        flags |= GPU_CONFIG_FLAG_CUSTOM_STORAGE;
    }
    if !image.custom_storage_extents.is_empty() {
        flags |= GPU_CONFIG_FLAG_HAS_EXTENT_TREE;
    }
    if image
        .hardware
        .slice_profile
        .as_deref()
        .is_some_and(|s| !s.is_empty())
    {
        flags |= GPU_CONFIG_FLAG_HAS_MIG_SLICE;
    }
    flags |= u64::from(image.hardware.pci_vendor_id) << PCI_VENDOR_SHIFT;
    flags |= u64::from(image.hardware.pci_device_id) << PCI_DEVICE_SHIFT;
    flags |= u64::from(gpu_count) << GPU_COUNT_SHIFT;
    Ok(flags)
}

/// Decode and validate [`GpuSnapshotMeta::config_flags`].
///
/// Rejects any non-zero reserved bit in `3..16` and rejects `gpu_count == 0`.
pub fn decode_gpu_config_flags(flags: u64) -> Result<DecodedGpuConfigFlags, SnapshotError> {
    let reserved = flags & GPU_CONFIG_RESERVED_MASK;
    if reserved != 0 {
        return Err(SnapshotError::InvalidManifest(format!(
            "GPU config_flags has unknown reserved bits set: {reserved:#06x}"
        )));
    }
    let gpu_count = ((flags >> GPU_COUNT_SHIFT) & 0xFFFF) as u16;
    if gpu_count == 0 {
        return Err(SnapshotError::InvalidManifest(
            "GPU config_flags encodes gpu_count == 0".into(),
        ));
    }
    Ok(DecodedGpuConfigFlags {
        custom_storage: (flags & GPU_CONFIG_FLAG_CUSTOM_STORAGE) != 0,
        has_extent_tree: (flags & GPU_CONFIG_FLAG_HAS_EXTENT_TREE) != 0,
        has_mig_slice: (flags & GPU_CONFIG_FLAG_HAS_MIG_SLICE) != 0,
        pci_vendor_id: ((flags >> PCI_VENDOR_SHIFT) & 0xFFFF) as u16,
        pci_device_id: ((flags >> PCI_DEVICE_SHIFT) & 0xFFFF) as u16,
        gpu_count,
    })
}

// ---------------------------------------------------------------------------
// GPU Memory Extent Tree Index (`IndexKind::ExtentTreeNode`, `"RVGE"` v1)
// ---------------------------------------------------------------------------

/// Magic header for GPU memory extent tree index payloads (`"RVGE"`).
pub const GPU_EXTENT_TREE_MAGIC: [u8; 4] = rvisor_protocol::magic::GPU_EXTENT_TREE_MAGIC;
/// Current wire version for GPU memory extent tree index payloads.
pub const GPU_EXTENT_TREE_VERSION: u16 = 1;

/// Fixed header size: magic (4) + version (2) + reserved (2) + entry_count (4).
pub(super) const GPU_EXTENT_TREE_HEADER_LEN: usize = 12;
/// Fixed entry size: blob_id_index (4) + tgid (4) + gpu_uuid (16) + byte_len (8).
const GPU_EXTENT_TREE_ENTRY_LEN: usize = 32;

/// One decoded entry inside an `RVGE` v1 GPU memory extent tree.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct GpuExtentTreeEntry {
    pub blob_id: BlobId,
    pub tgid: u32,
    pub gpu_uuid: GpuUuid,
    pub byte_len: u64,
}

/// Decoded `RVGE` v1 GPU memory extent tree containing both unique envelope
/// `refs` and exact per-extent metadata entries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodedGpuExtentTree {
    pub refs: Vec<BlobId>,
    pub entries: Vec<GpuExtentTreeEntry>,
}

/// Encode a non-empty list of custom-storage [`GpuExtentRef`]s into an
/// [`IndexEnvelope`] of kind [`IndexKind::ExtentTreeNode`].
///
/// Fails closed if any referenced extent blob is missing from `store` or its
/// stored byte length does not match `ext.byte_len`.
pub(super) fn encode_gpu_extent_tree_envelope(
    extents: &[GpuExtentRef],
    store: &dyn BlobStore,
) -> Result<IndexEnvelope, SnapshotError> {
    if extents.is_empty() {
        return Err(SnapshotError::InvalidExtentTree(
            "cannot encode empty GPU extent tree".into(),
        ));
    }
    let entry_count = u32::try_from(extents.len()).map_err(|_| {
        SnapshotError::InvalidExtentTree(format!(
            "GPU extent tree entry count {} exceeds u32::MAX",
            extents.len()
        ))
    })?;

    let body_len = extents
        .len()
        .checked_mul(GPU_EXTENT_TREE_ENTRY_LEN)
        .ok_or_else(|| {
            SnapshotError::InvalidExtentTree("GPU extent tree capacity overflow".into())
        })?;
    let total_cap = GPU_EXTENT_TREE_HEADER_LEN
        .checked_add(body_len)
        .ok_or_else(|| {
            SnapshotError::InvalidExtentTree("GPU extent tree capacity overflow".into())
        })?;

    let mut refs: Vec<BlobId> = Vec::new();
    let mut ref_indices: HashMap<BlobId, u32> = HashMap::new();
    let mut ref_sizes: HashMap<BlobId, u64> = HashMap::new();
    let mut payload = Vec::with_capacity(total_cap);
    payload.extend_from_slice(&GPU_EXTENT_TREE_MAGIC);
    payload.extend_from_slice(&GPU_EXTENT_TREE_VERSION.to_le_bytes());
    payload.extend_from_slice(&0u16.to_le_bytes()); // reserved
    payload.extend_from_slice(&entry_count.to_le_bytes());

    for ext in extents {
        if ext.extent.len != ext.byte_len {
            return Err(SnapshotError::InvalidExtentTree(format!(
                "GPU custom-storage extent {:?} extent.len {} != byte_len {}",
                ext.blob_id, ext.extent.len, ext.byte_len
            )));
        }
        let (ref_idx, blob_size) = match ref_indices.get(&ext.blob_id) {
            Some(&idx) => (idx, ref_sizes[&ext.blob_id]),
            None => {
                // Fail closed if the extent blob is not present in `store`.
                let Some(meta) = store.head(&ext.blob_id)? else {
                    return Err(SnapshotError::InvalidExtentTree(format!(
                        "GPU custom-storage extent blob {:?} is missing from store",
                        ext.blob_id
                    )));
                };
                let idx = u32::try_from(refs.len()).map_err(|_| {
                    SnapshotError::InvalidExtentTree("GPU extent tree refs overflow u32".into())
                })?;
                refs.push(ext.blob_id);
                ref_indices.insert(ext.blob_id, idx);
                ref_sizes.insert(ext.blob_id, meta.size);
                (idx, meta.size)
            }
        };
        if blob_size != ext.byte_len {
            return Err(SnapshotError::InvalidExtentTree(format!(
                "GPU custom-storage extent blob {:?} stored size {blob_size} != byte_len {}",
                ext.blob_id, ext.byte_len
            )));
        }
        payload.extend_from_slice(&ref_idx.to_le_bytes());
        payload.extend_from_slice(&ext.tgid.to_le_bytes());
        payload.extend_from_slice(ext.gpu_uuid.as_bytes());
        payload.extend_from_slice(&ext.byte_len.to_le_bytes());
    }

    Ok(IndexEnvelope::new(IndexKind::ExtentTreeNode, refs, payload))
}

/// Validate and decode a GPU memory extent tree [`IndexEnvelope`], enforcing:
/// - `IndexKind::ExtentTreeNode`, `RVGE` v1 header, zero reserved field, exact length
/// - unique `env.refs` with every ref referenced by at least one entry (no extra GC pins)
/// - full decoding of `(blob_id, tgid, gpu_uuid, byte_len)` for every entry.
pub(super) fn decode_gpu_extent_tree_envelope(
    env: &IndexEnvelope,
) -> Result<DecodedGpuExtentTree, SnapshotError> {
    if env.kind != IndexKind::ExtentTreeNode {
        return Err(SnapshotError::InvalidExtentTree(format!(
            "expected IndexKind::ExtentTreeNode for GPU extent tree, got {:?}",
            env.kind
        )));
    }
    let p = &env.payload;
    if p.len() < GPU_EXTENT_TREE_HEADER_LEN {
        return Err(SnapshotError::InvalidExtentTree(format!(
            "GPU extent tree payload truncated: {} bytes (need at least {GPU_EXTENT_TREE_HEADER_LEN})",
            p.len()
        )));
    }
    if p[0..4] != GPU_EXTENT_TREE_MAGIC {
        return Err(SnapshotError::InvalidExtentTree(
            "invalid GPU extent tree magic (expected RVGE)".into(),
        ));
    }
    let version = u16::from_le_bytes([p[4], p[5]]);
    if version != GPU_EXTENT_TREE_VERSION {
        return Err(SnapshotError::InvalidExtentTree(format!(
            "unsupported GPU extent tree version {version} (expected {GPU_EXTENT_TREE_VERSION})"
        )));
    }
    let reserved = u16::from_le_bytes([p[6], p[7]]);
    if reserved != 0 {
        return Err(SnapshotError::InvalidExtentTree(format!(
            "non-zero reserved field {reserved:#06x} in GPU extent tree header"
        )));
    }
    let entry_count = u32::from_le_bytes([p[8], p[9], p[10], p[11]]) as usize;
    if entry_count == 0 {
        return Err(SnapshotError::InvalidExtentTree(
            "GPU extent tree has zero entries".into(),
        ));
    }

    let expected_body_len = entry_count
        .checked_mul(GPU_EXTENT_TREE_ENTRY_LEN)
        .ok_or_else(|| {
            SnapshotError::InvalidExtentTree("GPU extent tree length overflow".into())
        })?;
    let expected_total_len = GPU_EXTENT_TREE_HEADER_LEN
        .checked_add(expected_body_len)
        .ok_or_else(|| {
            SnapshotError::InvalidExtentTree("GPU extent tree length overflow".into())
        })?;
    if p.len() < expected_total_len {
        return Err(SnapshotError::InvalidExtentTree(format!(
            "GPU extent tree payload truncated: got {} bytes, expected {expected_total_len}",
            p.len()
        )));
    }
    if p.len() > expected_total_len {
        return Err(SnapshotError::InvalidExtentTree(format!(
            "GPU extent tree payload has {} trailing bytes",
            p.len() - expected_total_len
        )));
    }

    // Reject duplicate BlobIds in `env.refs`.
    let mut seen_refs: HashSet<BlobId> = HashSet::with_capacity(env.refs.len());
    for &blob_id in &env.refs {
        if !seen_refs.insert(blob_id) {
            return Err(SnapshotError::InvalidExtentTree(format!(
                "duplicate BlobId {blob_id:?} in GPU extent tree refs"
            )));
        }
    }

    let mut used_refs = vec![false; env.refs.len()];
    let mut entries = Vec::with_capacity(entry_count);
    let mut pos = GPU_EXTENT_TREE_HEADER_LEN;
    for entry_idx in 0..entry_count {
        let ref_idx = u32::from_le_bytes([p[pos], p[pos + 1], p[pos + 2], p[pos + 3]]) as usize;
        if ref_idx >= env.refs.len() {
            return Err(SnapshotError::InvalidExtentTree(format!(
                "GPU extent tree entry {entry_idx} ref_index {ref_idx} out of bounds (refs.len() = {})",
                env.refs.len()
            )));
        }
        used_refs[ref_idx] = true;
        let tgid = u32::from_le_bytes([p[pos + 4], p[pos + 5], p[pos + 6], p[pos + 7]]);
        let mut uuid_bytes = [0u8; 16];
        uuid_bytes.copy_from_slice(&p[pos + 8..pos + 24]);
        let byte_len = u64::from_le_bytes([
            p[pos + 24],
            p[pos + 25],
            p[pos + 26],
            p[pos + 27],
            p[pos + 28],
            p[pos + 29],
            p[pos + 30],
            p[pos + 31],
        ]);
        entries.push(GpuExtentTreeEntry {
            blob_id: env.refs[ref_idx],
            tgid,
            gpu_uuid: GpuUuid::from_bytes(uuid_bytes),
            byte_len,
        });
        pos += GPU_EXTENT_TREE_ENTRY_LEN;
    }

    for (ref_idx, used) in used_refs.iter().enumerate() {
        if !used {
            return Err(SnapshotError::InvalidExtentTree(format!(
                "GPU extent tree ref index {ref_idx} ({:?}) is unreferenced by any entry",
                env.refs[ref_idx]
            )));
        }
    }

    Ok(DecodedGpuExtentTree {
        refs: env.refs.clone(),
        entries,
    })
}

/// Load, verify, and decode a GPU memory extent tree root (`RVGE` v1) from `store`,
/// returning both envelope `refs` and full per-extent entries.
pub fn load_gpu_extent_tree_entries(
    store: &dyn BlobStore,
    root: &BlobId,
) -> Result<DecodedGpuExtentTree, SnapshotError> {
    let env = store.get_index(root)?;
    decode_gpu_extent_tree_envelope(&env)
}

/// Load, verify, and decode a GPU memory extent tree root (`RVGE` v1) from `store`,
/// returning every referenced custom-storage extent [`BlobId`].
pub fn load_gpu_extent_tree(
    store: &dyn BlobStore,
    root: &BlobId,
) -> Result<Vec<BlobId>, SnapshotError> {
    Ok(load_gpu_extent_tree_entries(store, root)?.refs)
}
