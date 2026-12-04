//! Manifest packing/unpacking and high-level GPU snapshot/resume/restore orchestration.

use std::fmt;

use rvisor_blob::{BlobError, BlobStore};
use rvisor_warden_gpu::nvidia::NvidiaProxy;
use rvisor_warden_gpu::passthrough::BrokerTransport;
use rvisor_warden_gpu::pinned::{ExtentMemoryOps, PinnedExtentTracker};
use rvisor_warden_gpu::snapshot::{
    CudaCheckpointDriver, CustomStorageSink, GpuSnapshotImage, GpuSnapshotOrchestrator,
    RestoreReport, SandboxProcessControl, SnapshotError as GpuSnapshotError,
};
use rvisor_warden_snapshot::{GpuSnapshotMeta, SnapshotError, SnapshotManifest, SnapshotParts};

use super::codec::{
    encode_gpu_extent_tree_envelope, load_gpu_extent_tree_entries, pack_gpu_config_flags,
};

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
