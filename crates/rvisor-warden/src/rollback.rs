//! In-place `sb.rollback(snap)` orchestration (`#3163`).
//!
//! Pre-validates the target snapshot manifest BEFORE touching the live guest so
//! invalid epochs, missing/corrupt blobs, image-only blobs, volume mismatches,
//! or GPU hardware mismatches fail closed without disrupting the running sandbox.
//! Once validated, the supervisor pauses/tears down the old guest (detaching its
//! switch NIC so L7 tunnels and mesh aliases/IPs survive) and restores the target
//! snapshot under the exact same `job_id`, warden process, and control socket.

use std::cell::Cell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobId, BlobStore, LocalDirStore};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_warden_control::{RollbackRequest, WARDEN_BINARY_VERSION, check_minimum_warden_build};
use rvisor_warden_gpu::snapshot::DeviceRemapping;
use rvisor_warden_snapshot::{
    BackingStatsSnapshot, RestoreOptions, SnapshotError, SnapshotManifest, SnapshotParts,
};

use crate::cgroup::HostCgroupBridge;
use crate::cli::ControlSocketArgs;
use crate::error::WardenError;
use crate::exec::ExecWatch;
use crate::fs_mount::SandboxFsConfig;
use crate::gpu_snapshot::GpuRollbackHook;
use crate::pager_session::WardenPagerBlobStore;
use crate::runtime::RunningSandbox;
use crate::services::{NicSource, PreservedNic};
use crate::snapshot::LiveRestoreInfo;
use crate::volume::connect_volume_pager;

/// Validated target snapshot state ready to replace the live sandbox in place.
pub(crate) struct PreparedRollback {
    pub(crate) store: Arc<dyn BlobStore>,
    pub(crate) manifest_id: BlobId,
    pub(crate) options: RestoreOptions,
    pub(crate) gpu_remapping: Option<DeviceRemapping>,
    pub(crate) volume_pager: Option<Arc<WardenPagerBlobStore>>,
}

/// Validate a [`RollbackRequest`] and load/verify its target [`SnapshotManifest`]
/// BEFORE pausing or tearing down the currently running sandbox.
pub(crate) fn prepare_in_place_rollback(
    args: &ControlSocketArgs,
    job_id: JobId,
    expected_epoch: PlacementEpoch,
    request: RollbackRequest,
    snapshot_build: u32,
) -> Result<PreparedRollback, WardenError> {
    if request.epoch != expected_epoch {
        return Err(WardenError::Snapshot(SnapshotError::InvalidArgument(
            "stale placement epoch".into(),
        )));
    }
    let base_store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&args.blob_dir)?);
    let store = crate::rootfs::layer_export_store(base_store, args.export_blob_dir.as_deref())?;
    let manifest = SnapshotManifest::load(store.as_ref(), &request.manifest)?;
    check_minimum_warden_build(u64::from(manifest.min_build), WARDEN_BINARY_VERSION)?;
    if !manifest.parts.contains(SnapshotParts::MEMORY) {
        return Err(WardenError::Snapshot(SnapshotError::InvalidParts(
            "in-place rollback requires a snapshot with SnapshotParts::MEMORY",
        )));
    }
    crate::volume::check_volume_mounts_match(&manifest.volume_mounts, &args.volumes)
        .map_err(|msg| WardenError::Snapshot(SnapshotError::InvalidArgument(msg)))?;

    let is_same_job = manifest.job_id == job_id;
    if !is_same_job && (!manifest.volume_mounts.is_empty() || !args.volumes.is_empty()) {
        return Err(WardenError::Snapshot(SnapshotError::InvalidArgument(
            "rolling back across different job_ids with mounted shared volumes is not supported"
                .into(),
        )));
    }

    let gpu_remapping = crate::gpu_snapshot::validate_gpu_manifest_for_restore(
        &manifest,
        args.gpus.as_ref(),
        store.as_ref(),
    )?
    .map(|(_, remapping)| remapping);

    let mut options = if is_same_job {
        RestoreOptions::resume(snapshot_build)
    } else {
        // Rolling back to an ancestor/parent snapshot preserves the sandbox's own `job_id`.
        RestoreOptions::clone_sandbox(snapshot_build, job_id, None)
    };
    if gpu_remapping.is_some() {
        options.fetch_unit_pages = 512;
        options.blob_aligned_fetch = false;
    }

    let volume_pager = if !manifest.volume_mounts.is_empty() || !args.buckets.is_empty() {
        let Some(ref socket) = args.pager_socket else {
            return Err(WardenError::Volume(
                "--volume/--bucket requires --pager-socket".into(),
            ));
        };
        Some(connect_volume_pager(job_id, socket)?)
    } else {
        None
    };

    Ok(PreparedRollback {
        store,
        manifest_id: request.manifest,
        options,
        gpu_remapping,
        volume_pager,
    })
}

/// Restore a [`PreparedRollback`] into a fresh [`RunningSandbox`] reusing
/// `preserved_nic` (if attached) and invoking `gpu_hook` when the snapshot
/// includes GPU state.
pub(crate) fn restore_prepared_rollback(
    args: &ControlSocketArgs,
    prepared: PreparedRollback,
    preserved_nic: Option<PreservedNic>,
    epoch: PlacementEpoch,
    gpu_hook: &dyn GpuRollbackHook,
    cancelled: &dyn Fn() -> bool,
) -> Result<(RunningSandbox, LiveRestoreInfo, bool), WardenError> {
    let has_gpu_remap = prepared.gpu_remapping.is_some();
    let fs = SandboxFsConfig {
        nic: preserved_nic.map(NicSource::Preserved),
        data_socket: args.data_socket.clone(),
        data_worker_socket: args.data_worker_socket.clone(),
        data_namespace: args.data_namespace.clone(),
        guest_cgroup_dir: HostCgroupBridge::discover_guest_dir(args.guest_cgroup.as_deref()),
        gpus: args.gpus.clone(),
        volume_mounts: args.volumes.clone(),
        bucket_mounts: args.buckets.clone(),
        volume_pager: prepared.volume_pager,
        volume_placement_epoch: epoch,
        defer_restore_event: has_gpu_remap,
        ..SandboxFsConfig::default()
    };
    let (mut sandbox, info) = RunningSandbox::restore_on_backend_with_fs(
        args.platform,
        &prepared.store,
        &prepared.manifest_id,
        prepared.options,
        fs,
    )?;

    if let Some(ref remapping) = prepared.gpu_remapping {
        let before = sandbox.backing_stats();
        let progress_value = |s: BackingStatsSnapshot| {
            s.page_in_calls
                .wrapping_add(s.pages_faulted)
                .wrapping_add(s.blob_reads)
                .wrapping_add(s.bytes_read)
                .wrapping_add(s.zero_faults)
                .wrapping_add(s.warm_cache_hits)
        };
        let previous = Cell::new(progress_value(before));
        let last_change = Cell::new(Instant::now());
        let longest_gap = Cell::new(Duration::ZERO);
        let progress = || {
            let value = progress_value(sandbox.backing_stats());
            if value != previous.replace(value) {
                let now = Instant::now();
                longest_gap.set(longest_gap.get().max(now - last_change.replace(now)));
            }
            value
        };
        let watch = ExecWatch {
            progress: &progress,
            cancelled,
        };
        if let Err(msg) = gpu_hook.after_rollback_restore(
            &sandbox.executor,
            remapping,
            &watch,
            args.gpu_resume_stall_ms,
        ) {
            let fatal = sandbox.fatal_error();
            let _ = sandbox.send_sigkill();
            drop(sandbox);
            return Err(match fatal {
                Some(f) => WardenError::Gpu(format!("{msg}; kernel fatal_error={f}")),
                None => WardenError::Gpu(msg),
            });
        }
        sandbox.fire_pending_restore_event();
    }

    Ok((sandbox, info, has_gpu_remap))
}

#[cfg(test)]
#[path = "rollback_test.rs"]
mod tests;
