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

mod active_cuda;
#[cfg(test)]
mod active_cuda_test;
mod bridge;
mod codec;
mod helper;
mod rollback;
#[cfg(test)]
mod rollback_test;
mod sink;
#[cfg(test)]
mod tests;

#[cfg(doc)]
use rvisor_warden_gpu::snapshot::GpuSnapshotImage;
#[cfg(doc)]
use rvisor_warden_snapshot::GpuSnapshotMeta;

pub use active_cuda::{
    GpuActiveContextProbe, SnapshotValidationError, validate_control_snapshot_request_with_probe,
};
pub use bridge::{
    CapturedGpuSnapshot, GpuSnapshotBridgeError, capture_gpu_snapshot, pack_gpu_snapshot_meta,
    restore_gpu_from_manifest, resume_gpu_snapshot, unpack_gpu_snapshot_meta,
};
pub use codec::{
    DecodedGpuConfigFlags, DecodedGpuExtentTree, GPU_CONFIG_FLAG_CUSTOM_STORAGE,
    GPU_CONFIG_FLAG_HAS_EXTENT_TREE, GPU_CONFIG_FLAG_HAS_MIG_SLICE, GPU_EXTENT_TREE_MAGIC,
    GPU_EXTENT_TREE_VERSION, GpuExtentTreeEntry, decode_gpu_config_flags, load_gpu_extent_tree,
    load_gpu_extent_tree_entries, pack_gpu_config_flags,
};
pub use helper::{
    GPU_CHECKPOINT_EXEC_TIMEOUT_MS, GPU_CHECKPOINT_QUIESCE_TIMEOUT_MS, GPU_RESUME_STALL_TIMEOUT_MS,
    HelperError, build_helper_gpu_snapshot_image, build_resume_argv, classify_helper_result,
    compute_gpu_restore_remapping, sanitize_helper_stdout, validate_control_snapshot_request,
    validate_gpu_manifest_for_restore,
};
pub(crate) use helper::{
    run_gpu_checkpoint_quiesce, run_gpu_checkpoint_resume, run_gpu_checkpoint_resume_watched,
};
pub(crate) use rollback::{DefaultGpuRollbackHook, GpuRollbackHook};
pub use sink::{BlobStoreCustomStorageSink, DEFAULT_HELPER_CONTEXT_OVERHEAD_BYTES};
