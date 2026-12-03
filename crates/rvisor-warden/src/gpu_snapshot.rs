#![forbid(unsafe_code)]

//! Warden GPU snapshot/restore bridge connecting
//! [`rvisor_warden_gpu::snapshot::GpuSnapshotOrchestrator`] with
//! [`rvisor_warden_snapshot::GpuSnapshotMeta`] and [`rvisor_blob::BlobStore`]
//! (GPU Roadmap Step 13).
//!
//! Responsibilities:
//! - Canonical bit-packing and decoding for [`GpuSnapshotMeta::config_flags`].
//! - Versioned `RVGE` v1 GPU memory extent tree index (`IndexKind::ExtentTreeNode`)
//!   and [`BlobStoreCustomStorageSink`] so custom-storage GPU checkpoints are
//!   first-class GC-reachable blobs in `rvisor-blob`.
//! - Strict anti-tamper packing and unpacking between [`GpuSnapshotImage`] and
//!   [`GpuSnapshotMeta`].
//! - High-level capture, source resume, and manifest restore orchestration with
//!   **pre-lock refusal** (`NvidiaProxy::check_checkpointable()` BEFORE any CUDA
//!   lock or checkpoint call).

use std::collections::{HashMap, HashSet};
use std::fmt;

use rvisor_blob::{BlobError, BlobId, BlobStore, IndexEnvelope, IndexKind};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::{ExtentRun, RegionId};
use rvisor_protocol::{WardenExec, WardenExecResult};
use rvisor_warden_gpu::driver_layer::CHECKPOINT_HELPER_BIN;
use rvisor_warden_gpu::nvidia::{AssignedGpu, GpuUuid, NvidiaProxy};
use rvisor_warden_gpu::object_tree::RmObjectTreeSnapshot;
use rvisor_warden_gpu::passthrough::BrokerTransport;
use rvisor_warden_gpu::pinned::{ExtentMemoryOps, PinnedExtentTracker};
use rvisor_warden_gpu::sandbox::{InstalledSandboxGpus, SandboxDevices, SandboxGpus};
use rvisor_warden_gpu::snapshot::{
    CheckpointStorageMode, CudaCheckpointDriver, CudaDriverError, CustomStorageSink,
    DeviceRemapping, GpuExtentRef, GpuHardwareSpec, GpuSnapshotImage, GpuSnapshotOrchestrator,
    GpuSnapshotState, RestoreReport, SandboxProcessControl, SnapshotError as GpuSnapshotError,
};
use rvisor_warden_snapshot::{GpuSnapshotMeta, SnapshotError, SnapshotManifest, SnapshotParts};

use crate::error::WardenError;
use crate::exec::{ECANCELED, ExecWatch, GuestExecutor};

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
const GPU_COUNT_SHIFT: u32 = 48;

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
pub const GPU_EXTENT_TREE_MAGIC: [u8; 4] = *b"RVGE";
/// Current wire version for GPU memory extent tree index payloads.
pub const GPU_EXTENT_TREE_VERSION: u16 = 1;

/// Fixed header size: magic (4) + version (2) + reserved (2) + entry_count (4).
const GPU_EXTENT_TREE_HEADER_LEN: usize = 12;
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
fn encode_gpu_extent_tree_envelope(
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
fn decode_gpu_extent_tree_envelope(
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

// ---------------------------------------------------------------------------
// BlobStoreCustomStorageSink
// ---------------------------------------------------------------------------

/// Default reserved GPU VRAM overhead for the CUDA checkpoint helper's primary context (64 MiB).
pub const DEFAULT_HELPER_CONTEXT_OVERHEAD_BYTES: u64 = 64 * 1024 * 1024;

/// [`CustomStorageSink`] backed directly by a [`BlobStore`].
///
/// Streams GPU VRAM checkpoint chunks into `store` as content-addressed
/// [`rvisor_blob::BlobClass::Data`] blobs so [`GpuSnapshotOrchestrator`] in
/// [`CheckpointStorageMode::CustomStorage`] persists extents directly to
/// `rvisor-blob` with zero guest RAM headroom overhead.
pub struct BlobStoreCustomStorageSink<'a> {
    store: &'a dyn BlobStore,
    next_region_id: u64,
    helper_overhead_bytes: u64,
}

impl<'a> BlobStoreCustomStorageSink<'a> {
    /// Create a new sink backed by `store` with [`DEFAULT_HELPER_CONTEXT_OVERHEAD_BYTES`].
    pub fn new(store: &'a dyn BlobStore) -> Self {
        Self::with_helper_overhead(store, DEFAULT_HELPER_CONTEXT_OVERHEAD_BYTES)
    }

    /// Create a new sink backed by `store` with an explicit helper-context VRAM overhead.
    pub fn with_helper_overhead(store: &'a dyn BlobStore, helper_overhead_bytes: u64) -> Self {
        Self {
            store,
            next_region_id: 1,
            helper_overhead_bytes,
        }
    }
}

impl CustomStorageSink for BlobStoreCustomStorageSink<'_> {
    fn write_gpu_extent(
        &mut self,
        tgid: u32,
        gpu_uuid: GpuUuid,
        data: &[u8],
    ) -> Result<GpuExtentRef, GpuSnapshotError> {
        let (blob_id, _meta) = self
            .store
            .put_data(data)
            .map_err(|e| GpuSnapshotError::Driver(CudaDriverError::StorageError(e.to_string())))?;
        let region_id = self.next_region_id;
        self.next_region_id = self.next_region_id.saturating_add(1);
        let byte_len = data.len() as u64;
        Ok(GpuExtentRef {
            blob_id,
            extent: ExtentRun {
                region: RegionId(region_id),
                offset: 0,
                len: byte_len,
            },
            gpu_uuid,
            tgid,
            byte_len,
        })
    }

    fn read_gpu_extent(&self, extent_ref: &GpuExtentRef) -> Result<Vec<u8>, GpuSnapshotError> {
        let bytes = self
            .store
            .get_verified(&extent_ref.blob_id)
            .map_err(|e| GpuSnapshotError::Driver(CudaDriverError::StorageError(e.to_string())))?;
        if bytes.len() as u64 != extent_ref.byte_len {
            return Err(GpuSnapshotError::Driver(CudaDriverError::StorageError(
                format!(
                    "GPU extent blob {:?} length mismatch: expected {} bytes, got {}",
                    extent_ref.blob_id,
                    extent_ref.byte_len,
                    bytes.len()
                ),
            )));
        }
        Ok(bytes)
    }

    fn helper_context_overhead_bytes(&self) -> u64 {
        self.helper_overhead_bytes
    }
}

// ---------------------------------------------------------------------------
// Bridge Error Type
// ---------------------------------------------------------------------------

/// Typed error returned by the warden GPU snapshot/restore bridge.
///
/// Preserves exact [`rvisor_warden_gpu::snapshot::SnapshotError`] variants
/// (such as `NotCheckpointable(reasons)` and `HardwareMismatch`) alongside
/// [`rvisor_warden_snapshot::SnapshotError`] and anti-tamper manifest
/// consistency mismatches.
#[derive(Debug)]
pub enum GpuSnapshotBridgeError {
    /// Error from the GPU snapshot/restore orchestrator or CUDA checkpoint driver.
    Gpu(GpuSnapshotError),
    /// Error from snapshot manifest, extent tree, or blob store operations.
    Snapshot(SnapshotError),
    /// Manifest metadata and stored GPU snapshot state failed anti-tamper or
    /// structural consistency validation.
    ManifestMismatch(String),
    /// Persisting the snapshot into `BlobStore` failed AND the subsequent
    /// `resume_source` rollback also failed, leaving the world stopped with the
    /// proxy gate closed; the caller fences the proxy gate, which wakes any guest
    /// call waiting on it, and then terminates the sandbox.
    RollbackFailed {
        snapshot_err: Box<SnapshotError>,
        resume_err: Box<GpuSnapshotError>,
    },
}

impl fmt::Display for GpuSnapshotBridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Gpu(e) => write!(f, "GPU snapshot error: {e}"),
            Self::Snapshot(e) => write!(f, "snapshot store error: {e}"),
            Self::ManifestMismatch(msg) => write!(f, "GPU manifest mismatch: {msg}"),
            Self::RollbackFailed {
                snapshot_err,
                resume_err,
            } => write!(
                f,
                "GPU snapshot store error ({snapshot_err}) AND source resume rollback failed ({resume_err})"
            ),
        }
    }
}

impl std::error::Error for GpuSnapshotBridgeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Gpu(e) => Some(e),
            Self::Snapshot(e) => Some(e),
            Self::ManifestMismatch(_) => None,
            Self::RollbackFailed { snapshot_err, .. } => Some(snapshot_err.as_ref()),
        }
    }
}

impl From<GpuSnapshotError> for GpuSnapshotBridgeError {
    fn from(err: GpuSnapshotError) -> Self {
        Self::Gpu(err)
    }
}

impl From<SnapshotError> for GpuSnapshotBridgeError {
    fn from(err: SnapshotError) -> Self {
        Self::Snapshot(err)
    }
}

impl From<BlobError> for GpuSnapshotBridgeError {
    fn from(err: BlobError) -> Self {
        Self::Snapshot(SnapshotError::Blob(err))
    }
}

// ---------------------------------------------------------------------------
// Manifest Packing & Anti-Tamper Unpacking
// ---------------------------------------------------------------------------

/// Pack a [`GpuSnapshotImage`] into `store` and produce its [`GpuSnapshotMeta`].
///
/// - Validates `image.hardware.gpu_uuids` is non-empty and fits in `u16`.
/// - Stores serialized `"RVGS"` v1 bytes as a [`rvisor_blob::BlobClass::Data`] blob
///   (`driver_state_blob`).
/// - When `image.custom_storage_extents` is non-empty, verifies every extent
///   blob exists in `store` and commits an `RVGE` v1 `IndexKind::ExtentTreeNode`
///   index blob (`gpu_memory_tree_root`).
pub fn pack_gpu_snapshot_meta(
    image: &GpuSnapshotImage,
    store: &dyn BlobStore,
) -> Result<GpuSnapshotMeta, SnapshotError> {
    let config_flags = pack_gpu_config_flags(image)?;
    let state_bytes = image.to_bytes();
    let (driver_state_blob, _meta) = store.put_data(&state_bytes)?;

    let gpu_memory_tree_root = if !image.custom_storage_extents.is_empty() {
        let env = encode_gpu_extent_tree_envelope(&image.custom_storage_extents, store)?;
        let (root_id, _root_meta) = store.put_index(&env)?;
        Some(root_id)
    } else {
        None
    };

    Ok(GpuSnapshotMeta {
        card_model: image.hardware.model_name.clone(),
        driver_version: image.hardware.driver_version.clone(),
        slice_profile: image.hardware.slice_profile.clone().unwrap_or_default(),
        config_flags,
        driver_state_blob,
        gpu_memory_tree_root,
    })
}

/// Load and decode a [`GpuSnapshotImage`] from [`GpuSnapshotMeta`] in `store`,
/// enforcing strict cross-field anti-tamper consistency between manifest
/// metadata, the `"RVGS"` payload, and the optional `"RVGE"` extent tree.
pub fn unpack_gpu_snapshot_meta(
    meta: &GpuSnapshotMeta,
    store: &dyn BlobStore,
) -> Result<GpuSnapshotImage, GpuSnapshotBridgeError> {
    let bytes = store.get_verified(&meta.driver_state_blob)?;
    let image = GpuSnapshotImage::from_bytes(&bytes)?;

    if image.hardware.model_name != meta.card_model {
        return Err(GpuSnapshotBridgeError::ManifestMismatch(format!(
            "card_model mismatch: manifest `{}` != image `{}`",
            meta.card_model, image.hardware.model_name
        )));
    }
    if image.hardware.driver_version != meta.driver_version {
        return Err(GpuSnapshotBridgeError::ManifestMismatch(format!(
            "driver_version mismatch: manifest `{}` != image `{}`",
            meta.driver_version, image.hardware.driver_version
        )));
    }
    let image_slice = image.hardware.slice_profile.as_deref().unwrap_or("");
    if image_slice != meta.slice_profile.as_str() {
        return Err(GpuSnapshotBridgeError::ManifestMismatch(format!(
            "slice_profile mismatch: manifest `{}` != image `{image_slice}`",
            meta.slice_profile
        )));
    }

    let expected_flags = pack_gpu_config_flags(&image)?;
    if expected_flags != meta.config_flags {
        return Err(GpuSnapshotBridgeError::ManifestMismatch(format!(
            "config_flags mismatch: manifest {:#018x} != image {expected_flags:#018x}",
            meta.config_flags
        )));
    }

    match meta.gpu_memory_tree_root {
        Some(root) => {
            if image.custom_storage_extents.is_empty() {
                return Err(GpuSnapshotBridgeError::ManifestMismatch(
                    "gpu_memory_tree_root is set but image has no custom_storage_extents".into(),
                ));
            }
            let decoded_tree = load_gpu_extent_tree_entries(store, &root)?;
            if decoded_tree.entries.len() != image.custom_storage_extents.len() {
                return Err(GpuSnapshotBridgeError::ManifestMismatch(format!(
                    "GPU extent tree {root:?} entry count {} != image custom_storage_extents count {}",
                    decoded_tree.entries.len(),
                    image.custom_storage_extents.len()
                )));
            }
            for (idx, (entry, ext)) in decoded_tree
                .entries
                .iter()
                .zip(&image.custom_storage_extents)
                .enumerate()
            {
                if entry.blob_id != ext.blob_id
                    || entry.tgid != ext.tgid
                    || entry.gpu_uuid != ext.gpu_uuid
                    || entry.byte_len != ext.byte_len
                {
                    return Err(GpuSnapshotBridgeError::ManifestMismatch(format!(
                        "GPU extent tree {root:?} entry {idx} ({entry:?}) does not match image custom_storage_extents[{idx}] (blob={:?}, tgid={}, uuid={}, byte_len={})",
                        ext.blob_id, ext.tgid, ext.gpu_uuid, ext.byte_len
                    )));
                }
            }
        }
        None => {
            if !image.custom_storage_extents.is_empty() {
                return Err(GpuSnapshotBridgeError::ManifestMismatch(
                    "image carries custom_storage_extents but gpu_memory_tree_root is None".into(),
                ));
            }
        }
    }

    Ok(image)
}

// ---------------------------------------------------------------------------
// High-Level Warden GPU Snapshot / Resume / Restore Orchestration
// ---------------------------------------------------------------------------

/// Result of a successful [`capture_gpu_snapshot`] call.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CapturedGpuSnapshot {
    pub image: GpuSnapshotImage,
    pub meta: GpuSnapshotMeta,
}

/// Capture a live GPU snapshot and pack it into `store`.
///
/// **Pre-Lock Refusal Invariant:** Calls [`NvidiaProxy::check_checkpointable`]
/// BEFORE invoking [`GpuSnapshotOrchestrator::take_snapshot`] so non-checkpointable
/// sandboxes (UVM, MIG, graphics/video, IMEX, shareable export, non-savable FD)
/// are refused immediately with zero CUDA locks and an open proxy gate.
///
/// If persisting blobs into `store` fails after `take_snapshot` succeeded, this
/// function resumes the live source sandbox before returning the error. If that
/// resume also fails, it returns [`GpuSnapshotBridgeError::RollbackFailed`] with
/// the world still stopped and the proxy gate closed.
#[allow(clippy::too_many_arguments)]
pub fn capture_gpu_snapshot<'s, B: BrokerTransport>(
    orchestrator: &GpuSnapshotOrchestrator,
    proxy: &NvidiaProxy<B>,
    pinned: &PinnedExtentTracker,
    backing: &dyn ExtentMemoryOps,
    process_ctrl: &mut dyn SandboxProcessControl,
    driver: &mut dyn CudaCheckpointDriver,
    mut custom_sink: Option<&mut (dyn CustomStorageSink + 's)>,
    store: &dyn BlobStore,
) -> Result<CapturedGpuSnapshot, GpuSnapshotBridgeError> {
    if let Err(reasons) = proxy.check_checkpointable() {
        return Err(GpuSnapshotBridgeError::Gpu(
            GpuSnapshotError::NotCheckpointable(reasons),
        ));
    }

    let image = orchestrator.take_snapshot(
        proxy,
        pinned,
        backing,
        process_ctrl,
        driver,
        custom_sink.as_deref_mut(),
    )?;

    let meta = match pack_gpu_snapshot_meta(&image, store) {
        Ok(meta) => meta,
        Err(snapshot_err) => {
            let sink_ro: Option<&(dyn CustomStorageSink + 's)> = custom_sink
                .as_deref()
                .map(|s| s as &(dyn CustomStorageSink + 's));
            if let Err(resume_err) =
                orchestrator.resume_source(&image, proxy, process_ctrl, driver, sink_ro)
            {
                return Err(GpuSnapshotBridgeError::RollbackFailed {
                    snapshot_err: Box::new(snapshot_err),
                    resume_err: Box::new(resume_err),
                });
            }
            return Err(GpuSnapshotBridgeError::Snapshot(snapshot_err));
        }
    };

    Ok(CapturedGpuSnapshot { image, meta })
}

/// Resume the live source sandbox after [`capture_gpu_snapshot`].
pub fn resume_gpu_snapshot<'s, B: BrokerTransport>(
    orchestrator: &GpuSnapshotOrchestrator,
    image: &GpuSnapshotImage,
    proxy: &NvidiaProxy<B>,
    process_ctrl: &mut dyn SandboxProcessControl,
    driver: &mut dyn CudaCheckpointDriver,
    custom_sink: Option<&(dyn CustomStorageSink + 's)>,
) -> Result<RestoreReport, GpuSnapshotBridgeError> {
    Ok(orchestrator.resume_source(image, proxy, process_ctrl, driver, custom_sink)?)
}

/// Restore or clone GPU state from a committed [`SnapshotManifest`] onto target GPU(s).
///
/// Validates `SnapshotParts::GPU` + `SnapshotParts::MEMORY` + `gpu_meta`, performs
/// strict anti-tamper unpacking via [`unpack_gpu_snapshot_meta`], and delegates to
/// [`GpuSnapshotOrchestrator::restore_from_snapshot`] (enforcing exact hardware,
/// PCI vendor/device ID, driver version, slice profile, and `old_uuid -> new_uuid`
/// remapping).
#[allow(clippy::too_many_arguments)]
pub fn restore_gpu_from_manifest<'s, B: BrokerTransport>(
    orchestrator: &GpuSnapshotOrchestrator,
    manifest: &SnapshotManifest,
    target_proxy: &NvidiaProxy<B>,
    target_process_ctrl: &mut dyn SandboxProcessControl,
    target_driver: &mut dyn CudaCheckpointDriver,
    custom_sink: Option<&(dyn CustomStorageSink + 's)>,
    store: &dyn BlobStore,
) -> Result<(GpuSnapshotImage, RestoreReport), GpuSnapshotBridgeError> {
    if !manifest.parts.contains(SnapshotParts::GPU) {
        return Err(GpuSnapshotBridgeError::ManifestMismatch(
            "snapshot manifest does not include SnapshotParts::GPU".into(),
        ));
    }
    if !manifest.parts.contains(SnapshotParts::MEMORY) {
        return Err(GpuSnapshotBridgeError::ManifestMismatch(
            "snapshot manifest sets SnapshotParts::GPU without SnapshotParts::MEMORY".into(),
        ));
    }
    let Some(meta) = manifest.gpu_meta.as_ref() else {
        return Err(GpuSnapshotBridgeError::ManifestMismatch(
            "snapshot manifest sets SnapshotParts::GPU but gpu_meta is None".into(),
        ));
    };

    let image = unpack_gpu_snapshot_meta(meta, store)?;
    let report = orchestrator.restore_from_snapshot(
        &image,
        target_proxy,
        target_process_ctrl,
        target_driver,
        custom_sink,
    )?;

    Ok((image, report))
}

// ---------------------------------------------------------------------------
// Control-Socket Policy & Live Driver Probe Helpers (Step 13)
// ---------------------------------------------------------------------------

/// Validate a control-socket live snapshot request against GPU attachment and
/// pre-lock checkpointability invariants.
///
/// Enforces:
/// 1. Non-GPU sandboxes refuse `SnapshotParts::GPU`.
/// 2. GPU sandboxes require `SnapshotParts::GPU`.
/// 3. `SnapshotParts::GPU` requires `SnapshotParts::MEMORY` and
///    `SnapshotParts::FILESYSTEM`.
/// 4. GPU sandboxes check `InstalledSandboxGpus::is_checkpointable()` BEFORE any
///    lock or thread spawn and refuse non-checkpointable state (MIG, UVM,
///    graphics/video, DXG, etc.) with `"NotCheckpointable: ..."`.
pub fn validate_control_snapshot_request(
    has_gpus: bool,
    installed_gpus: Option<&InstalledSandboxGpus>,
    parts: rvisor_protocol::SnapshotParts,
) -> Result<(), String> {
    let wants_gpu = parts.contains(rvisor_protocol::SnapshotParts::GPU);
    let wants_mem = parts.contains(rvisor_protocol::SnapshotParts::MEMORY);
    let wants_fs = parts.contains(rvisor_protocol::SnapshotParts::FILESYSTEM);
    if !has_gpus && wants_gpu {
        return Err("GPU snapshot requested on a sandbox without GPUs".into());
    }
    if has_gpus && !wants_gpu {
        return Err("snapshots of sandboxes with GPUs require SnapshotParts::GPU".into());
    }
    if wants_gpu && !wants_mem {
        return Err("GPU snapshot requires SnapshotParts::MEMORY".into());
    }
    if wants_gpu && !wants_fs {
        return Err("GPU snapshot requires SnapshotParts::FILESYSTEM".into());
    }
    if has_gpus {
        let Some(gpus) = installed_gpus else {
            return Err("GPU sandbox state is no longer live (torn down)".into());
        };
        if let Err(reason) = gpus.is_checkpointable() {
            return Err(format!("NotCheckpointable: {reason}"));
        }
    }
    Ok(())
}

/// Lock timeout passed to `rvisor-gpu-checkpoint quiesce --timeout-ms <N>`.
pub const GPU_CHECKPOINT_QUIESCE_TIMEOUT_MS: u64 = 15_000;

/// Fixed deadline for quiesce and for resume after capture, when memory is resident.
/// Allows the helper to unlock and exit after its shorter quiesce lock timeout.
pub const GPU_CHECKPOINT_EXEC_TIMEOUT_MS: u64 = 180_000;

/// Longest a manifest resume may go without bringing a page in from the snapshot.
pub const GPU_RESUME_STALL_TIMEOUT_MS: u64 = 180_000;

const MAX_HELPER_STDOUT_BYTES: usize = 256;

const HELPER_EXIT_USAGE: i32 = 2;
const HELPER_EXIT_LOCK_TIMEOUT: i32 = 3;
const HELPER_EXIT_NOT_SUPPORTED: i32 = 4;

/// Classified error from `rvisor-gpu-checkpoint`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HelperError {
    pub message: String,
    /// `false` only when the helper guarantees nothing was locked or
    /// checkpointed (`ENOENT` or exits 2, 3, 4).
    pub needs_rollback: bool,
}

fn assigned_gpus_from_sandbox_gpus(gpus: &SandboxGpus) -> Result<Vec<AssignedGpu>, WardenError> {
    match &gpus.devices {
        SandboxDevices::Nvidia {
            driver,
            gpus: configs,
            ..
        } => Ok(configs
            .iter()
            .enumerate()
            .map(|(idx, cfg)| AssignedGpu {
                virtual_index: idx as u32,
                virtual_gpu_id: 0x10000 + idx as u32,
                host_minor: cfg.host_minor,
                host_gpu_id: cfg.host_gpu_id,
                pci_domain: cfg.pci_domain,
                pci_bus: cfg.pci_bus,
                pci_slot: cfg.pci_slot,
                pci_function: cfg.pci_function,
                pci_vendor_id: cfg.pci_vendor_id,
                pci_device_id: cfg.pci_device_id,
                model_name: cfg.model_name.clone(),
                driver_version: if cfg.driver_version.is_empty() {
                    driver.clone()
                } else {
                    cfg.driver_version.clone()
                },
                host_uuid: cfg.uuid,
                total_vram_bytes: cfg.total_vram_bytes,
                mig_slice: cfg.mig_slice.clone(),
                guest_uuid: cfg.guest_uuid.unwrap_or(cfg.uuid),
                guest_pci: cfg.guest_pci,
            })
            .collect()),
        SandboxDevices::Dxg { .. } => Err(WardenError::Gpu(
            "WSL2 /dev/dxg sandboxes do not support GPU snapshot/restore".into(),
        )),
    }
}

/// Build the minimal [`GpuSnapshotImage`] recorded in a manifest for a
/// guest-helper-quiesced GPU snapshot (card identity and `GuestRam` storage).
pub fn build_helper_gpu_snapshot_image(
    gpus: &SandboxGpus,
) -> Result<GpuSnapshotImage, WardenError> {
    let assigned = assigned_gpus_from_sandbox_gpus(gpus)?;
    let hardware = GpuHardwareSpec::from_assigned(&assigned)
        .map_err(|err| WardenError::Gpu(err.to_string()))?;
    Ok(GpuSnapshotImage {
        hardware,
        state: GpuSnapshotState {
            headroom_bytes: 0,
            tracked_vram_bytes: 0,
            guest_ram_checkpoint_bytes: 0,
            spilled_bytes: 0,
            spill_window_bytes: None,
            storage_mode: CheckpointStorageMode::GuestRam,
            gate_armed: false,
            parked_tasks: Vec::new(),
            object_tree: RmObjectTreeSnapshot::default(),
        },
        cuda_processes: Vec::new(),
        pinned_extents: Vec::new(),
        custom_storage_extents: Vec::new(),
    })
}

/// Compute the UUID remapping from a validated GPU manifest image onto `target_gpus`.
pub fn compute_gpu_restore_remapping(
    image: &GpuSnapshotImage,
    target_gpus: &SandboxGpus,
) -> Result<DeviceRemapping, WardenError> {
    let target_assigned = assigned_gpus_from_sandbox_gpus(target_gpus)?;
    DeviceRemapping::compute(&image.hardware, &target_assigned).map_err(|err| match err {
        GpuSnapshotError::HardwareMismatch { reason } => WardenError::GpuHardwareMismatch(reason),
        err => WardenError::Gpu(err.to_string()),
    })
}

/// Sanitise the guest-controlled stdout of `rvisor-gpu-checkpoint` to the
/// first non-empty bounded, control-character-free line.
pub fn sanitize_helper_stdout(raw: &[u8]) -> String {
    let mut trimmed = String::new();
    for line in raw.split(|&b| b == b'\n' || b == b'\r') {
        let decoded = String::from_utf8_lossy(line);
        let mut clean = String::with_capacity(decoded.len().min(MAX_HELPER_STDOUT_BYTES));
        for ch in decoded.chars() {
            if ch == '\t' {
                clean.push(' ');
            } else if !ch.is_control() {
                clean.push(ch);
            }
        }
        let t = clean.trim();
        if !t.is_empty() {
            trimmed = t.to_owned();
            break;
        }
    }
    if trimmed.len() <= MAX_HELPER_STDOUT_BYTES {
        return trimmed;
    }
    let suffix = "...";
    let mut end = MAX_HELPER_STDOUT_BYTES.saturating_sub(suffix.len());
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &trimmed[..end])
}

/// Build the argv for `rvisor-gpu-checkpoint resume`, adding `--map old=new`
/// for each GPU whose UUID differs between manifest and target.
pub fn build_resume_argv(remapping: Option<&DeviceRemapping>) -> Vec<String> {
    let mut argv = vec![CHECKPOINT_HELPER_BIN.to_owned(), "resume".to_owned()];
    if let Some(remap) = remapping {
        for (&old_uuid, &new_uuid) in &remap.uuid_map {
            if old_uuid != new_uuid {
                argv.push("--map".to_owned());
                argv.push(format!("{old_uuid}={new_uuid}"));
            }
        }
    }
    argv
}

/// Translate the result of a `rvisor-gpu-checkpoint <step>` exec into a
/// fail-closed error carrying the step name, exit code, sanitised stdout line,
/// and whether a rollback `resume` is required.
pub fn classify_helper_result(step: &str, result: &WardenExecResult) -> Result<(), HelperError> {
    match result {
        WardenExecResult::Exited { exit_code: 0, .. } => Ok(()),
        WardenExecResult::Exited {
            exit_code, stdout, ..
        } => {
            let line = sanitize_helper_stdout(stdout);
            let (reason, needs_rollback) = match *exit_code {
                HELPER_EXIT_USAGE => ("refused: usage error", false),
                HELPER_EXIT_LOCK_TIMEOUT => ("refused: lock timeout", false),
                HELPER_EXIT_NOT_SUPPORTED => ("refused: not checkpointable", false),
                _ => ("failed", true),
            };
            let message = if line.is_empty() {
                format!("GPU {step} {reason} (exit {exit_code})")
            } else {
                format!("GPU {step} {reason} (exit {exit_code}): {line}")
            };
            Err(HelperError {
                message,
                needs_rollback,
            })
        }
        WardenExecResult::Failed { code, message } => {
            if *code == -Errno::ENOENT.raw() {
                Err(HelperError {
                    message: format!(
                        "GPU {step} refused: checkpoint helper `{CHECKPOINT_HELPER_BIN}` missing ({message})"
                    ),
                    needs_rollback: false,
                })
            } else if *code == -ECANCELED.raw() {
                Err(HelperError {
                    message: format!("GPU {step} cancelled ({message})"),
                    needs_rollback: true,
                })
            } else if *code == -Errno::ETIMEDOUT.raw() {
                Err(HelperError {
                    message: format!("GPU {step} failed: checkpoint helper timed out ({message})"),
                    needs_rollback: true,
                })
            } else {
                Err(HelperError {
                    message: format!(
                        "GPU {step} failed: could not execute checkpoint helper (code {code}: {message})"
                    ),
                    needs_rollback: true,
                })
            }
        }
    }
}

pub(crate) fn run_gpu_checkpoint_quiesce(executor: &GuestExecutor) -> Result<(), HelperError> {
    let result = executor.exec(WardenExec {
        argv: vec![
            CHECKPOINT_HELPER_BIN.to_owned(),
            "quiesce".to_owned(),
            "--timeout-ms".to_owned(),
            GPU_CHECKPOINT_QUIESCE_TIMEOUT_MS.to_string(),
        ],
        env: Vec::new(),
        workdir: None,
        timeout_ms: GPU_CHECKPOINT_EXEC_TIMEOUT_MS,
    });
    classify_helper_result("quiesce", &result)
}

pub(crate) fn run_gpu_checkpoint_resume(
    executor: &GuestExecutor,
    remapping: Option<&DeviceRemapping>,
) -> Result<(), String> {
    let result = executor.exec(WardenExec {
        argv: build_resume_argv(remapping),
        env: Vec::new(),
        workdir: None,
        timeout_ms: GPU_CHECKPOINT_EXEC_TIMEOUT_MS,
    });
    classify_helper_result("resume", &result).map_err(|err| err.message)
}

pub(crate) fn run_gpu_checkpoint_resume_watched(
    executor: &GuestExecutor,
    remapping: &DeviceRemapping,
    watch: &ExecWatch<'_>,
    timeout_ms: u64,
) -> Result<(), String> {
    let result = executor.exec_watched(
        WardenExec {
            argv: build_resume_argv(Some(remapping)),
            env: Vec::new(),
            workdir: None,
            timeout_ms,
        },
        watch,
    );
    classify_helper_result("resume", &result).map_err(|err| err.message)
}

/// Validate GPU manifest pairing, anti-tamper metadata/extent-tree integrity,
/// and target hardware/driver compatibility for `StartFromManifest`.
///
/// - Returns `Ok(None)` for a non-GPU sandbox restoring a non-GPU manifest.
/// - Fails closed with [`WardenError::Gpu`] on any GPU/non-GPU mismatch, missing
///   `SnapshotParts::MEMORY`/`GPU`, tampered `GpuSnapshotMeta` or `"RVGE"` extent
///   tree, or DXG target, and with [`WardenError::GpuHardwareMismatch`] when the
///   target's PCI id, driver version, slice profile or GPU count differs.
/// - Returns `Ok(Some((image, remapping)))` when a GPU manifest is valid and
///   compatible with `target_gpus`.
pub fn validate_gpu_manifest_for_restore(
    manifest: &SnapshotManifest,
    target_gpus: Option<&SandboxGpus>,
    store: &dyn BlobStore,
) -> Result<Option<(GpuSnapshotImage, DeviceRemapping)>, WardenError> {
    let manifest_has_gpu =
        manifest.gpu_meta.is_some() || manifest.parts.contains(SnapshotParts::GPU);
    match (target_gpus, manifest.gpu_meta.as_ref()) {
        (None, None) if !manifest_has_gpu => Ok(None),
        (None, _) => Err(WardenError::Gpu(
            "manifest contains GPU snapshot metadata but warden has no GPUs configured".into(),
        )),
        (Some(_), None) => Err(WardenError::Gpu(
            "manifest has no GPU snapshot metadata for a GPU sandbox".into(),
        )),
        (Some(gpus), Some(meta)) => {
            if !manifest.parts.contains(SnapshotParts::GPU) {
                return Err(WardenError::Gpu(
                    "GPU manifest sets gpu_meta without SnapshotParts::GPU".into(),
                ));
            }
            if !manifest.parts.contains(SnapshotParts::MEMORY) {
                return Err(WardenError::Gpu(
                    "GPU manifest sets SnapshotParts::GPU without SnapshotParts::MEMORY".into(),
                ));
            }
            let image = unpack_gpu_snapshot_meta(meta, store)
                .map_err(|err| WardenError::Gpu(err.to_string()))?;
            let remapping = compute_gpu_restore_remapping(&image, gpus)?;
            Ok(Some((image, remapping)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_blob::{MemoryStore, hash_data};

    fn sample_image(
        storage_mode: CheckpointStorageMode,
        slice_profile: Option<&str>,
        gpu_count: usize,
        extents: Vec<GpuExtentRef>,
    ) -> GpuSnapshotImage {
        let gpu_uuids = (0..gpu_count)
            .map(|i| GpuUuid([(i as u8).wrapping_add(1); 16]))
            .collect();
        GpuSnapshotImage {
            hardware: GpuHardwareSpec {
                model_name: "NVIDIA H100 80GB HBM3".into(),
                pci_vendor_id: 0x10DE,
                pci_device_id: 0x2330,
                driver_version: "580.65.06".into(),
                slice_profile: slice_profile.map(str::to_string),
                gpu_uuids,
            },
            state: GpuSnapshotState {
                headroom_bytes: 0,
                tracked_vram_bytes: 4096,
                guest_ram_checkpoint_bytes: 0,
                spilled_bytes: 0,
                spill_window_bytes: None,
                storage_mode,
                gate_armed: true,
                parked_tasks: Vec::new(),
                object_tree: RmObjectTreeSnapshot::default(),
            },
            cuda_processes: Vec::new(),
            pinned_extents: Vec::new(),
            custom_storage_extents: extents,
        }
    }

    #[test]
    fn config_flags_round_trip_and_bit_layout() {
        let blob_id = hash_data(b"extent-chunk");
        let ext = GpuExtentRef {
            blob_id,
            extent: ExtentRun {
                region: RegionId(1),
                offset: 0,
                len: 12,
            },
            gpu_uuid: GpuUuid([0xAA; 16]),
            tgid: 100,
            byte_len: 12,
        };

        let img_custom = sample_image(
            CheckpointStorageMode::CustomStorage,
            Some("1g.10gb"),
            2,
            vec![ext],
        );
        let flags = pack_gpu_config_flags(&img_custom).unwrap();
        assert_ne!(flags & GPU_CONFIG_FLAG_CUSTOM_STORAGE, 0);
        assert_ne!(flags & GPU_CONFIG_FLAG_HAS_EXTENT_TREE, 0);
        assert_ne!(flags & GPU_CONFIG_FLAG_HAS_MIG_SLICE, 0);

        let decoded = decode_gpu_config_flags(flags).unwrap();
        assert_eq!(
            decoded,
            DecodedGpuConfigFlags {
                custom_storage: true,
                has_extent_tree: true,
                has_mig_slice: true,
                pci_vendor_id: 0x10DE,
                pci_device_id: 0x2330,
                gpu_count: 2,
            }
        );

        let img_ram = sample_image(CheckpointStorageMode::GuestRam, None, 1, Vec::new());
        let flags_ram = pack_gpu_config_flags(&img_ram).unwrap();
        let decoded_ram = decode_gpu_config_flags(flags_ram).unwrap();
        assert_eq!(
            decoded_ram,
            DecodedGpuConfigFlags {
                custom_storage: false,
                has_extent_tree: false,
                has_mig_slice: false,
                pci_vendor_id: 0x10DE,
                pci_device_id: 0x2330,
                gpu_count: 1,
            }
        );
    }

    #[test]
    fn config_flags_rejects_zero_gpus_and_reserved_bits() {
        let zero_gpu = sample_image(CheckpointStorageMode::GuestRam, None, 0, Vec::new());
        assert!(matches!(
            pack_gpu_config_flags(&zero_gpu),
            Err(SnapshotError::InvalidManifest(_))
        ));

        // Valid base flags with 1 GPU.
        let valid = pack_gpu_config_flags(&sample_image(
            CheckpointStorageMode::GuestRam,
            None,
            1,
            Vec::new(),
        ))
        .unwrap();

        // Any reserved bit in 3..16 must be rejected.
        for bit in 3..16 {
            let bad = valid | (1u64 << bit);
            assert!(
                matches!(
                    decode_gpu_config_flags(bad),
                    Err(SnapshotError::InvalidManifest(_))
                ),
                "expected reserved bit {bit} to be rejected"
            );
        }

        // Zero gpu_count must be rejected.
        let zero_count = valid & !(0xFFFFu64 << GPU_COUNT_SHIFT);
        assert!(matches!(
            decode_gpu_config_flags(zero_count),
            Err(SnapshotError::InvalidManifest(_))
        ));
    }

    #[test]
    fn extent_tree_codec_round_trip_and_negative_cases() {
        let store = MemoryStore::new();
        let (b1, _) = store.put_data(b"chunk-one").unwrap();
        let (b2, _) = store.put_data(b"chunk-two").unwrap();
        let extents = vec![
            GpuExtentRef {
                blob_id: b1,
                extent: ExtentRun {
                    region: RegionId(1),
                    offset: 0,
                    len: 9,
                },
                gpu_uuid: GpuUuid([0x11; 16]),
                tgid: 100,
                byte_len: 9,
            },
            GpuExtentRef {
                blob_id: b2,
                extent: ExtentRun {
                    region: RegionId(2),
                    offset: 0,
                    len: 9,
                },
                gpu_uuid: GpuUuid([0x11; 16]),
                tgid: 100,
                byte_len: 9,
            },
            // Duplicate blob reference should deduplicate in envelope.refs.
            GpuExtentRef {
                blob_id: b1,
                extent: ExtentRun {
                    region: RegionId(3),
                    offset: 0,
                    len: 9,
                },
                gpu_uuid: GpuUuid([0x11; 16]),
                tgid: 101,
                byte_len: 9,
            },
        ];

        let env = encode_gpu_extent_tree_envelope(&extents, &store).unwrap();
        assert_eq!(env.kind, IndexKind::ExtentTreeNode);
        assert_eq!(env.refs, vec![b1, b2]);
        let (root_id, _) = store.put_index(&env).unwrap();
        let loaded = load_gpu_extent_tree(&store, &root_id).unwrap();
        assert_eq!(loaded, vec![b1, b2]);

        // Missing extent blob in store fails closed before committing.
        let missing_ext = GpuExtentRef {
            blob_id: hash_data(b"never-stored"),
            extent: ExtentRun {
                region: RegionId(9),
                offset: 0,
                len: 12,
            },
            gpu_uuid: GpuUuid([0x22; 16]),
            tgid: 100,
            byte_len: 12,
        };
        assert!(matches!(
            encode_gpu_extent_tree_envelope(&[missing_ext], &store),
            Err(SnapshotError::InvalidExtentTree(_))
        ));

        // Bad IndexKind.
        let wrong_kind =
            IndexEnvelope::new(IndexKind::Manifest, env.refs.clone(), env.payload.clone());
        assert!(matches!(
            decode_gpu_extent_tree_envelope(&wrong_kind),
            Err(SnapshotError::InvalidExtentTree(_))
        ));

        // Bad magic.
        let mut bad_magic = env.clone();
        bad_magic.payload[0] = b'X';
        assert!(matches!(
            decode_gpu_extent_tree_envelope(&bad_magic),
            Err(SnapshotError::InvalidExtentTree(_))
        ));

        // Bad version.
        let mut bad_ver = env.clone();
        bad_ver.payload[4..6].copy_from_slice(&2u16.to_le_bytes());
        assert!(matches!(
            decode_gpu_extent_tree_envelope(&bad_ver),
            Err(SnapshotError::InvalidExtentTree(_))
        ));

        // Non-zero reserved field.
        let mut bad_reserved = env.clone();
        bad_reserved.payload[6..8].copy_from_slice(&1u16.to_le_bytes());
        assert!(matches!(
            decode_gpu_extent_tree_envelope(&bad_reserved),
            Err(SnapshotError::InvalidExtentTree(_))
        ));

        // Truncated header.
        let mut trunc_hdr = env.clone();
        trunc_hdr.payload.truncate(8);
        assert!(matches!(
            decode_gpu_extent_tree_envelope(&trunc_hdr),
            Err(SnapshotError::InvalidExtentTree(_))
        ));

        // Truncated body.
        let mut trunc_body = env.clone();
        trunc_body.payload.pop();
        assert!(matches!(
            decode_gpu_extent_tree_envelope(&trunc_body),
            Err(SnapshotError::InvalidExtentTree(_))
        ));

        // Trailing bytes.
        let mut trailing = env.clone();
        trailing.payload.push(0xFF);
        assert!(matches!(
            decode_gpu_extent_tree_envelope(&trailing),
            Err(SnapshotError::InvalidExtentTree(_))
        ));

        // Out-of-bounds ref_index.
        let mut oob_ref = env.clone();
        oob_ref.payload[GPU_EXTENT_TREE_HEADER_LEN..GPU_EXTENT_TREE_HEADER_LEN + 4]
            .copy_from_slice(&99u32.to_le_bytes());
        assert!(matches!(
            decode_gpu_extent_tree_envelope(&oob_ref),
            Err(SnapshotError::InvalidExtentTree(_))
        ));

        // Unreferenced extra BlobId in env.refs must be rejected (no extra GC pins).
        let (b_extra, _) = store.put_data(b"extra-unreferenced").unwrap();
        let mut extra_ref = env.clone();
        extra_ref.refs.push(b_extra);
        assert!(matches!(
            decode_gpu_extent_tree_envelope(&extra_ref),
            Err(SnapshotError::InvalidExtentTree(_))
        ));

        // Duplicate BlobId in env.refs must be rejected.
        let mut dup_ref = env.clone();
        dup_ref.refs.push(b1);
        assert!(matches!(
            decode_gpu_extent_tree_envelope(&dup_ref),
            Err(SnapshotError::InvalidExtentTree(_))
        ));

        // Pack-time size mismatch against store blob size or extent.len fails closed.
        let mut wrong_size = extents[0];
        wrong_size.byte_len = 5;
        wrong_size.extent.len = 5;
        assert!(matches!(
            encode_gpu_extent_tree_envelope(&[wrong_size], &store),
            Err(SnapshotError::InvalidExtentTree(_))
        ));
        let mut mismatch_extent_len = extents[0];
        mismatch_extent_len.extent.len = 4;
        assert!(matches!(
            encode_gpu_extent_tree_envelope(&[mismatch_extent_len], &store),
            Err(SnapshotError::InvalidExtentTree(_))
        ));
    }

    #[test]
    fn helper_stdout_is_bounded_single_line_and_sanitised() {
        let raw = b"  \x1b[31mrefused:\tmanaged\x00memory\nsecond line ignored\n";
        assert_eq!(sanitize_helper_stdout(raw), "[31mrefused: managedmemory");

        let leading_blank = b"\n  \r\n\tfirst real line\nsecond line\n";
        assert_eq!(sanitize_helper_stdout(leading_blank), "first real line");

        let long = vec![b'a'; 400];
        let out = sanitize_helper_stdout(&long);
        assert!(out.len() <= MAX_HELPER_STDOUT_BYTES);
        assert!(out.ends_with("..."));
    }

    #[test]
    fn classify_helper_result_distinguishes_exit_codes_and_missing_helper() {
        assert!(
            classify_helper_result(
                "quiesce",
                &WardenExecResult::Exited {
                    exit_code: 0,
                    stdout: b"ok pids=1\n".to_vec(),
                    stderr: Vec::new(),
                },
            )
            .is_ok()
        );

        let err1 = classify_helper_result(
            "quiesce",
            &WardenExecResult::Exited {
                exit_code: 1,
                stdout: b"failed: undo failed\n".to_vec(),
                stderr: Vec::new(),
            },
        )
        .unwrap_err();
        assert!(err1.needs_rollback);
        assert!(err1.message.contains("exit 1"), "{}", err1.message);

        let err2 = classify_helper_result(
            "quiesce",
            &WardenExecResult::Exited {
                exit_code: 2,
                stdout: b"usage: bad arg\n".to_vec(),
                stderr: Vec::new(),
            },
        )
        .unwrap_err();
        assert!(!err2.needs_rollback);
        assert!(err2.message.contains("exit 2"), "{}", err2.message);

        let err4 = classify_helper_result(
            "quiesce",
            &WardenExecResult::Exited {
                exit_code: 4,
                stdout: b"not_supported: pid 2 managed memory\n".to_vec(),
                stderr: Vec::new(),
            },
        )
        .unwrap_err();
        assert!(!err4.needs_rollback);
        assert!(err4.message.contains("quiesce"), "{}", err4.message);
        assert!(
            err4.message.contains("not checkpointable"),
            "{}",
            err4.message
        );
        assert!(err4.message.contains("exit 4"), "{}", err4.message);
        assert!(err4.message.contains("managed memory"), "{}", err4.message);

        let err3 = classify_helper_result(
            "quiesce",
            &WardenExecResult::Exited {
                exit_code: 3,
                stdout: b"timeout: lock\n".to_vec(),
                stderr: Vec::new(),
            },
        )
        .unwrap_err();
        assert!(!err3.needs_rollback);
        assert!(err3.message.contains("lock timeout"), "{}", err3.message);
        assert!(err3.message.contains("exit 3"), "{}", err3.message);
        assert!(err3.message.contains("timeout: lock"), "{}", err3.message);

        let err_sig = classify_helper_result(
            "quiesce",
            &WardenExecResult::Exited {
                exit_code: 137,
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
        )
        .unwrap_err();
        assert!(err_sig.needs_rollback);
        assert!(err_sig.message.contains("exit 137"), "{}", err_sig.message);

        let err_missing = classify_helper_result(
            "resume",
            &WardenExecResult::Failed {
                code: -Errno::ENOENT.raw(),
                message: "sandbox exec: No such file or directory".into(),
            },
        )
        .unwrap_err();
        assert!(!err_missing.needs_rollback);
        assert!(
            err_missing.message.contains("resume"),
            "{}",
            err_missing.message
        );
        assert!(
            err_missing.message.contains("missing"),
            "{}",
            err_missing.message
        );
        assert!(
            err_missing.message.contains(CHECKPOINT_HELPER_BIN),
            "{}",
            err_missing.message
        );

        let cancelled = classify_helper_result(
            "resume",
            &WardenExecResult::Failed {
                code: -ECANCELED.raw(),
                message: "test".into(),
            },
        )
        .unwrap_err();
        assert_eq!(cancelled.message, "GPU resume cancelled (test)");
        assert!(cancelled.needs_rollback);

        let err_timeout = classify_helper_result(
            "quiesce",
            &WardenExecResult::Failed {
                code: -Errno::ETIMEDOUT.raw(),
                message: "sandbox exec: Connection timed out".into(),
            },
        )
        .unwrap_err();
        assert!(err_timeout.needs_rollback);
        assert!(
            err_timeout.message.contains("timed out"),
            "{}",
            err_timeout.message
        );

        let err_e2big = classify_helper_result(
            "quiesce",
            &WardenExecResult::Failed {
                code: -Errno::E2BIG.raw(),
                message: "sandbox exec: Argument list too long".into(),
            },
        )
        .unwrap_err();
        assert!(err_e2big.needs_rollback);
    }

    #[test]
    fn build_helper_gpu_snapshot_image_refuses_unknown_pci_id() {
        let mut flags = rvisor_warden_gpu::sandbox::GpuFlags::default();
        flags
            .set("--gpu-broker", "/tmp/unused.sock".into())
            .unwrap();
        flags.set("--nvidia-driver", "580.196.11".into()).unwrap();
        flags
            .set(
                "--nvidia-gpu",
                "minor=0,id=0x100,uuid=GPU-01020304-0506-0708-090a-0b0c0d0e0f10,pci=0000:01:00.0"
                    .into(),
            )
            .unwrap();
        let gpus = flags.resolve().unwrap().unwrap();
        let err = build_helper_gpu_snapshot_image(&gpus)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown"), "unexpected error: {err}");
    }

    #[test]
    fn build_resume_argv_emits_map_only_for_changed_uuids() {
        let u1 = GpuUuid([0x11; 16]);
        let u2 = GpuUuid([0x22; 16]);
        let u3 = GpuUuid([0x33; 16]);
        let mut remap = DeviceRemapping::default();
        remap.uuid_map.insert(u1, u1);
        remap.uuid_map.insert(u2, u3);
        let argv = build_resume_argv(Some(&remap));
        assert_eq!(
            argv,
            vec![
                "rvisor-gpu-checkpoint".to_owned(),
                "resume".to_owned(),
                "--map".to_owned(),
                format!("{u2}={u3}"),
            ]
        );
        assert_eq!(
            build_resume_argv(None),
            vec!["rvisor-gpu-checkpoint".to_owned(), "resume".to_owned()]
        );
    }
}
