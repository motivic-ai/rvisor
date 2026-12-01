#![forbid(unsafe_code)]

//! Warden M11 L8 GPU live migration bridge connecting
//! [`rvisor_warden_gpu::migration`] with [`rvisor_warden_snapshot::migration`]
//! and [`crate::gpu_snapshot::BlobStoreCustomStorageSink`] (GPU Roadmap Step 14).
//!
//! Responsibilities:
//! - Lossless, validated conversion between [`PinnedMigrationRange`] and
//!   [`GuestPageRange`] enforcing both `MIGRATION_PAGE_SIZE` and `PAGE_SIZE`
//!   alignment plus the [`MAX_PINNED_RANGES`] manifest cap.
//! - [`GpuPinnedDirtySource`] adapter wrapping any [`DirtySource`] so
//!   [`PreCopySession::finalize_residue`] always includes every GPU/driver-pinned
//!   guest extent in the final stop-the-world residue and
//!   [`TransientMigrationManifest`].
//! - Non-blocking lease-loss fencing helpers ([`enforce_migration_lease_fence`],
//!   [`enforce_authority_lease_fence`]) wiring [`MigrationLeaseFence`] /
//!   [`MigrationFenceAuthority`] directly into [`GpuMigrationSource::fence_on_lease_loss`].
//! - End-to-end source capture ([`capture_gpu_migration_bundle`]) with
//!   automatic post-freeze rollback and `BlobStoreCustomStorageSink` support,
//!   and target anti-tamper verify/restore ([`verify_and_restore_gpu_migration`])
//!   with [`PeerResidueTracker`] registration.

use std::fmt;

use rvisor_blob::{BlobId, BlobStore};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_warden_gpu::migration::{
    GpuMigrationError, GpuMigrationPayload, GpuMigrationPhase, GpuMigrationRestoreReport,
    GpuMigrationSource, GpuMigrationTarget, GpuTargetCapabilities, PinnedMigrationRange,
    export_pinned_migration_ranges,
};
use rvisor_warden_gpu::nvidia::NvidiaProxy;
use rvisor_warden_gpu::passthrough::BrokerTransport;
use rvisor_warden_gpu::pinned::{ExtentMemoryOps, PinnedExtentTracker};
use rvisor_warden_gpu::snapshot::{
    CudaCheckpointDriver, CustomStorageSink, DeviceRemapping, SandboxProcessControl,
};
use rvisor_warden_snapshot::SnapshotError;
use rvisor_warden_snapshot::migration::{
    DirtySource, GuestPageRange, MAX_PINNED_RANGES, MigrationFenceAuthority, MigrationLeaseFence,
    PeerRangeDescriptor, PeerResidueTracker, PreCopySession, TransientMigrationManifest,
    canonicalize_guest_ranges,
};

use crate::gpu_snapshot::BlobStoreCustomStorageSink;

// ---------------------------------------------------------------------------
// Bridge Error Type
// ---------------------------------------------------------------------------

/// Typed error returned by the warden GPU live migration bridge.
#[derive(Debug)]
pub enum GpuMigrationBridgeError {
    /// Error from the GPU migration coordinator, planner, or `"RVGM"` wire codec.
    Gpu(GpuMigrationError),
    /// Error from snapshot manifest, residue tracker, pre-copy, or blob store operations.
    Snapshot(SnapshotError),
    /// `"RVMG"` transient manifest and `"RVGM"` GPU payload failed anti-tamper
    /// cross-consistency validation.
    ManifestMismatch(String),
    /// Migration lease fence expired or was revoked; source GPU proxy has been fenced.
    LeaseFenced,
    /// Post-freeze manifest/encoding failed and automatic `abort_and_resume_source`
    /// rollback also failed, leaving the world stopped with the proxy gate closed;
    /// the caller fences the proxy gate, which wakes any guest call waiting on it,
    /// and then terminates the source sandbox.
    RollbackFailed {
        cause: String,
        resume_err: Box<GpuMigrationError>,
    },
}

impl fmt::Display for GpuMigrationBridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Gpu(err) => write!(f, "GPU live migration error: {err}"),
            Self::Snapshot(err) => write!(f, "migration manifest/residue error: {err}"),
            Self::ManifestMismatch(msg) => {
                write!(f, "GPU migration manifest consistency mismatch: {msg}")
            }
            Self::LeaseFenced => write!(f, "GPU live migration fenced by lease loss"),
            Self::RollbackFailed { cause, resume_err } => write!(
                f,
                "post-freeze migration error ({cause}) AND source resume rollback failed ({resume_err})"
            ),
        }
    }
}

impl std::error::Error for GpuMigrationBridgeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Gpu(err) => Some(err),
            Self::Snapshot(err) => Some(err),
            Self::ManifestMismatch(_) | Self::LeaseFenced => None,
            Self::RollbackFailed { resume_err, .. } => Some(resume_err.as_ref()),
        }
    }
}

impl From<GpuMigrationError> for GpuMigrationBridgeError {
    fn from(err: GpuMigrationError) -> Self {
        match err {
            GpuMigrationError::Fenced => Self::LeaseFenced,
            other => Self::Gpu(other),
        }
    }
}

impl From<SnapshotError> for GpuMigrationBridgeError {
    fn from(err: SnapshotError) -> Self {
        Self::Snapshot(err)
    }
}

// ---------------------------------------------------------------------------
// Pinned Range Conversion & L3 Pre-Copy DirtySource Adapter
// ---------------------------------------------------------------------------

/// Convert a validated GPU [`PinnedMigrationRange`] into a snapshot [`GuestPageRange`].
pub fn pinned_range_to_guest_page_range(
    range: PinnedMigrationRange,
) -> Result<GuestPageRange, SnapshotError> {
    GuestPageRange::new(range.space_id(), range.guest_start(), range.len_bytes())
}

/// Convert a snapshot [`GuestPageRange`] into a validated GPU [`PinnedMigrationRange`].
pub fn guest_page_range_to_pinned_range(
    range: GuestPageRange,
) -> Result<PinnedMigrationRange, GpuMigrationError> {
    PinnedMigrationRange::new(range.space_id, range.guest_start, range.len_bytes)
}

/// Export canonical coalesced driver-pinned ranges from [`PinnedExtentTracker`]
/// as snapshot [`GuestPageRange`]s bounded by [`MAX_PINNED_RANGES`].
pub fn export_pinned_guest_ranges(
    pinned: &PinnedExtentTracker,
) -> Result<Vec<GuestPageRange>, GpuMigrationBridgeError> {
    let gpu_ranges = export_pinned_migration_ranges(pinned)?;
    if gpu_ranges.len() > MAX_PINNED_RANGES {
        return Err(SnapshotError::InvalidManifest(format!(
            "GPU pinned migration range count {} exceeds manifest maximum of {MAX_PINNED_RANGES}",
            gpu_ranges.len()
        ))
        .into());
    }
    let mut out = Vec::with_capacity(gpu_ranges.len());
    for range in gpu_ranges {
        out.push(pinned_range_to_guest_page_range(range)?);
    }
    Ok(out)
}

/// [`DirtySource`] wrapper that merges driver/GPU-pinned extents from
/// [`PinnedExtentTracker`] into [`DirtySource::pinned_ranges`] for M11 L3
/// [`PreCopySession::finalize_residue`].
///
/// Guarantees that DMA/driver-pinned pages are always present in both the final
/// stop-the-world [`PeerRangeDescriptor`] set and
/// [`TransientMigrationManifest::pinned_ranges`], even when CPU dirty tracking
/// reports zero dirty pages.
pub struct GpuPinnedDirtySource<'a, D: DirtySource + ?Sized> {
    inner: &'a mut D,
    gpu_pinned: Vec<GuestPageRange>,
}

impl<'a, D: DirtySource + ?Sized> GpuPinnedDirtySource<'a, D> {
    /// Wrap `inner` and snapshot validated canonical GPU-pinned guest ranges.
    pub fn new(
        inner: &'a mut D,
        pinned: &PinnedExtentTracker,
    ) -> Result<Self, GpuMigrationBridgeError> {
        let gpu_pinned = export_pinned_guest_ranges(pinned)?;
        Ok(Self { inner, gpu_pinned })
    }

    /// Re-export and validate GPU-pinned guest ranges (for example after STW freeze).
    pub fn refresh_gpu_pins(
        &mut self,
        pinned: &PinnedExtentTracker,
    ) -> Result<(), GpuMigrationBridgeError> {
        self.gpu_pinned = export_pinned_guest_ranges(pinned)?;
        Ok(())
    }

    /// Canonical GPU-pinned guest ranges currently cached by this adapter.
    pub fn gpu_pinned_ranges(&self) -> &[GuestPageRange] {
        &self.gpu_pinned
    }
}

impl<D: DirtySource + ?Sized> DirtySource for GpuPinnedDirtySource<'_, D> {
    fn take_dirty_ranges(&mut self) -> Result<Vec<GuestPageRange>, SnapshotError> {
        self.inner.take_dirty_ranges()
    }

    fn pinned_ranges(&self) -> Vec<GuestPageRange> {
        let mut combined = self.inner.pinned_ranges();
        combined.extend(self.gpu_pinned.iter().copied());
        match canonicalize_guest_ranges(combined.iter().copied()) {
            Ok(canonical) => canonical,
            // Preserve invalid inner ranges untouched so `finalize_residue` surfaces the exact error.
            Err(_) => combined,
        }
    }
}

// ---------------------------------------------------------------------------
// Lease Fence Integration (M11 Hazard S:D8.4)
// ---------------------------------------------------------------------------

/// Enforce a [`MigrationLeaseFence`] against a source GPU migration state
/// machine and proxy.
///
/// If the fence is revoked, expired at `now_ns`, or the proxy/source is already
/// lease-fenced, this immediately triggers [`GpuMigrationSource::fence_on_lease_loss`]
/// without blocking and returns [`GpuMigrationBridgeError::LeaseFenced`].
pub fn enforce_migration_lease_fence<B: BrokerTransport>(
    source: &mut GpuMigrationSource,
    proxy: &NvidiaProxy<B>,
    fence: &MigrationLeaseFence,
    now_ns: u64,
) -> Result<(), GpuMigrationBridgeError> {
    if !fence.is_valid_at(now_ns)
        || source.phase() == GpuMigrationPhase::Fenced
        || proxy.passthrough().in_flight_tracker().is_lease_fenced()
    {
        source.fence_on_lease_loss(proxy);
        return Err(GpuMigrationBridgeError::LeaseFenced);
    }
    Ok(())
}

/// Snapshot the current [`MigrationLeaseFence`] from `authority` and enforce it
/// against `source` and `proxy`.
pub fn enforce_authority_lease_fence<B: BrokerTransport>(
    source: &mut GpuMigrationSource,
    proxy: &NvidiaProxy<B>,
    authority: &MigrationFenceAuthority,
    now_ns: u64,
) -> Result<(), GpuMigrationBridgeError> {
    let fence = authority.current_fence();
    enforce_migration_lease_fence(source, proxy, &fence, now_ns)
}

// ---------------------------------------------------------------------------
// Anti-Tamper Manifest <-> GPU Payload Cross-Validation
// ---------------------------------------------------------------------------

fn range_covered_by_canonical(needle: GuestPageRange, haystack: &[GuestPageRange]) -> bool {
    let Ok(needle_end) = needle.end_exclusive() else {
        return false;
    };
    haystack.iter().any(|h| {
        if h.space_id != needle.space_id {
            return false;
        }
        match h.end_exclusive() {
            Ok(h_end) => h.guest_start <= needle.guest_start && needle_end <= h_end,
            Err(_) => false,
        }
    })
}

fn ranges_overlap(a: GuestPageRange, b: GuestPageRange) -> Result<bool, SnapshotError> {
    if a.space_id != b.space_id {
        return Ok(false);
    }
    let a_end = a.end_exclusive()?;
    let b_end = b.end_exclusive()?;
    Ok(a.guest_start < b_end && b.guest_start < a_end)
}

/// Validate strict cross-consistency between a decoded `"RVMG"`
/// [`TransientMigrationManifest`] and a decoded `"RVGM"` [`GpuMigrationPayload`].
///
/// Enforces:
/// - `manifest.validate()` succeeds;
/// - `manifest.job_id`, `manifest.move_id`, and `manifest.placement_epoch` match
///   the expected migration identity and `gpu_payload`;
/// - every peer descriptor minted by this move (`origin_move_id == manifest.move_id`)
///   carries `gpu_payload.source_worker_id` and `manifest.placement_epoch`;
/// - every driver-pinned range in `gpu_payload.pinned_ranges` is covered by BOTH
///   `manifest.pinned_ranges` and `manifest.peer_ranges` (preventing silent stripping
///   or truncation of GPU-pinned pages from the residue manifest).
pub fn validate_gpu_migration_bundle_consistency(
    manifest: &TransientMigrationManifest,
    expected_job_id: JobId,
    expected_move_id: u64,
    expected_epoch: u64,
    gpu_payload: &GpuMigrationPayload,
) -> Result<(), GpuMigrationBridgeError> {
    manifest.validate()?;

    if manifest.job_id != expected_job_id {
        return Err(GpuMigrationBridgeError::ManifestMismatch(format!(
            "manifest job_id {:?} != expected {:?}",
            manifest.job_id, expected_job_id
        )));
    }
    if manifest.move_id != expected_move_id {
        return Err(GpuMigrationBridgeError::ManifestMismatch(format!(
            "manifest move_id {} != expected {}",
            manifest.move_id, expected_move_id
        )));
    }
    if gpu_payload.move_id != expected_move_id {
        return Err(GpuMigrationBridgeError::ManifestMismatch(format!(
            "GPU payload move_id {} != expected {}",
            gpu_payload.move_id, expected_move_id
        )));
    }
    if manifest.placement_epoch.0 != expected_epoch {
        return Err(GpuMigrationBridgeError::ManifestMismatch(format!(
            "manifest placement_epoch {} != expected {}",
            manifest.placement_epoch.0, expected_epoch
        )));
    }
    if gpu_payload.placement_epoch != expected_epoch {
        return Err(GpuMigrationBridgeError::ManifestMismatch(format!(
            "GPU payload placement_epoch {} != expected {}",
            gpu_payload.placement_epoch, expected_epoch
        )));
    }

    for desc in &manifest.peer_ranges {
        if desc.origin_move_id == manifest.move_id {
            if desc.source_worker_id != gpu_payload.source_worker_id {
                return Err(GpuMigrationBridgeError::ManifestMismatch(format!(
                    "manifest peer range source_worker_id {} != GPU payload source_worker_id {}",
                    desc.source_worker_id, gpu_payload.source_worker_id
                )));
            }
            if desc.placement_epoch != manifest.placement_epoch {
                return Err(GpuMigrationBridgeError::ManifestMismatch(format!(
                    "manifest peer range placement_epoch {} != manifest placement_epoch {}",
                    desc.placement_epoch.0, manifest.placement_epoch.0
                )));
            }
        }
    }

    let canonical_manifest_pinned =
        canonicalize_guest_ranges(manifest.pinned_ranges.iter().copied())?;
    let canonical_manifest_peer = canonicalize_guest_ranges(
        manifest
            .peer_ranges
            .iter()
            .map(PeerRangeDescriptor::guest_range),
    )?;

    for &gpu_pin in &gpu_payload.pinned_ranges {
        let range = pinned_range_to_guest_page_range(gpu_pin)?;
        if !range_covered_by_canonical(range, &canonical_manifest_pinned) {
            return Err(GpuMigrationBridgeError::ManifestMismatch(format!(
                "GPU pinned range (space={}, start={:#x}, len={:#x}) missing from manifest pinned_ranges",
                range.space_id, range.guest_start, range.len_bytes
            )));
        }
        if !range_covered_by_canonical(range, &canonical_manifest_peer) {
            return Err(GpuMigrationBridgeError::ManifestMismatch(format!(
                "GPU pinned range (space={}, start={:#x}, len={:#x}) missing from manifest peer_ranges",
                range.space_id, range.guest_start, range.len_bytes
            )));
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Source Freeze + Manifest Capture & Target Verify + Restore Coordinators
// ---------------------------------------------------------------------------

/// Input metadata for [`capture_gpu_migration_bundle`].
#[derive(Clone)]
pub struct WardenGpuCaptureParams<'a> {
    pub job_id: JobId,
    pub base_manifest_id: Option<BlobId>,
    pub move_token: [u8; 32],
    pub source_generation: u64,
    pub fence: MigrationLeaseFence,
    pub now_ns: u64,
    /// Optional [`BlobStore`] backing [`BlobStoreCustomStorageSink`] for
    /// custom-storage GPU checkpoints.
    pub custom_store: Option<&'a dyn BlobStore>,
    /// Helper-context overhead reported by [`BlobStoreCustomStorageSink`].
    pub custom_sink_helper_overhead_bytes: u64,
}

/// Wire-ready bundle emitted by [`capture_gpu_migration_bundle`] on the source warden.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WardenGpuMigrationBundle {
    pub manifest: TransientMigrationManifest,
    pub manifest_bytes: Vec<u8>,
    pub gpu_payload: GpuMigrationPayload,
    pub gpu_payload_bytes: Vec<u8>,
}

/// Freeze and checkpoint the source GPU sandbox, finalize M11 L3 pre-copy residue
/// (merging all GPU driver-pinned ranges), and emit a validated `"RVMG"` + `"RVGM"`
/// migration bundle.
///
/// Guarantees:
/// - Lease fence validity and pinned-range manifest caps are checked **before**
///   acquiring any CUDA lock or pausing the sandbox.
/// - If finalizing residue or encoding the manifest/payload fails **after**
///   `checkpoint_and_freeze` succeeds, this immediately calls
///   [`GpuMigrationSource::abort_and_resume_source`]. If that rollback also
///   fails, this returns [`GpuMigrationBridgeError::RollbackFailed`] with the
///   world still stopped and the proxy gate closed; the caller fences the proxy
///   gate, which wakes any guest call waiting on it, and then terminates the
///   source sandbox.
#[allow(clippy::too_many_arguments)]
pub fn capture_gpu_migration_bundle<B: BrokerTransport, D: DirtySource + ?Sized>(
    source: &mut GpuMigrationSource,
    params: &WardenGpuCaptureParams<'_>,
    precopy: &PreCopySession,
    dirty: &mut D,
    proxy: &NvidiaProxy<B>,
    pinned: &PinnedExtentTracker,
    backing: &dyn ExtentMemoryOps,
    process_ctrl: &mut dyn SandboxProcessControl,
    driver: &mut dyn CudaCheckpointDriver,
) -> Result<WardenGpuMigrationBundle, GpuMigrationBridgeError> {
    enforce_migration_lease_fence(source, proxy, &params.fence, params.now_ns)?;
    // Fail fast before freezing if GPU pinned ranges violate manifest alignment or MAX_PINNED_RANGES.
    let _ = export_pinned_guest_ranges(pinned)?;

    let mut custom_sink = params.custom_store.map(|store| {
        BlobStoreCustomStorageSink::with_helper_overhead(
            store,
            params.custom_sink_helper_overhead_bytes,
        )
    });

    let gpu_payload = {
        let sink_opt: Option<&mut dyn CustomStorageSink> = match custom_sink.as_mut() {
            Some(sink) => Some(sink as &mut dyn CustomStorageSink),
            None => None,
        };
        source.checkpoint_and_freeze(proxy, pinned, backing, process_ctrl, driver, sink_opt)?
    };

    let build_res = (|| -> Result<WardenGpuMigrationBundle, GpuMigrationBridgeError> {
        let mut gpu_dirty = GpuPinnedDirtySource::new(dirty, pinned)?;
        let (peer_ranges, manifest_pinned_ranges) = precopy.finalize_residue(
            &mut gpu_dirty,
            source.source_worker_id(),
            source.move_id(),
            params.move_token,
            PlacementEpoch(source.placement_epoch()),
            params.source_generation,
        )?;

        let manifest = TransientMigrationManifest {
            job_id: params.job_id,
            move_id: source.move_id(),
            placement_epoch: PlacementEpoch(source.placement_epoch()),
            base_manifest_id: params.base_manifest_id,
            peer_ranges,
            pinned_ranges: manifest_pinned_ranges,
        };
        validate_gpu_migration_bundle_consistency(
            &manifest,
            params.job_id,
            source.move_id(),
            source.placement_epoch(),
            &gpu_payload,
        )?;
        let manifest_bytes = manifest.encode()?;
        let gpu_payload_bytes = gpu_payload.encode()?;

        Ok(WardenGpuMigrationBundle {
            manifest,
            manifest_bytes,
            gpu_payload,
            gpu_payload_bytes,
        })
    })();

    match build_res {
        Ok(bundle) => Ok(bundle),
        Err(cause) => {
            let sink_ref: Option<&dyn CustomStorageSink> = match custom_sink.as_ref() {
                Some(sink) => Some(sink as &dyn CustomStorageSink),
                None => None,
            };
            match source.abort_and_resume_source(proxy, process_ctrl, driver, sink_ref) {
                Ok(_) => Err(cause),
                Err(GpuMigrationError::Fenced) => Err(GpuMigrationBridgeError::LeaseFenced),
                Err(resume_err) => Err(GpuMigrationBridgeError::RollbackFailed {
                    cause: cause.to_string(),
                    resume_err: Box::new(resume_err),
                }),
            }
        }
    }
}

/// Input parameters for [`verify_and_restore_gpu_migration`].
pub struct WardenGpuRestoreParams<'a> {
    pub expected_job_id: JobId,
    pub target_caps: &'a GpuTargetCapabilities,
    /// Optional [`BlobStore`] backing [`BlobStoreCustomStorageSink`] when the
    /// incoming GPU migration payload carries `custom_storage_extents`.
    pub custom_store: Option<&'a dyn BlobStore>,
    pub custom_sink_helper_overhead_bytes: u64,
}

/// Result returned by [`verify_and_restore_gpu_migration`] on the target warden.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WardenGpuRestoreOutcome {
    pub manifest: TransientMigrationManifest,
    pub remapping: DeviceRemapping,
    pub gpu_restore_report: GpuMigrationRestoreReport,
}

/// Verify an incoming `"RVMG"` transient migration manifest and `"RVGM"` GPU
/// migration payload, restore & activate the target GPU sandbox with UUID
/// remapping, and register unpulled peer residue ranges in [`PeerResidueTracker`].
///
/// Guarantees:
/// - Rejects any cross-field identity, epoch, worker-ID, or pinned-range tampering
///   between `"RVMG"` and `"RVGM"` **before** touching `target_proxy` or
///   `residue_tracker`.
/// - Rejects missing `custom_store` for custom-storage GPU payloads or overlapping
///   `residue_tracker` ranges **before** activating the GPU.
#[allow(clippy::too_many_arguments)]
pub fn verify_and_restore_gpu_migration<B: BrokerTransport>(
    target: &mut GpuMigrationTarget,
    params: &WardenGpuRestoreParams<'_>,
    manifest_bytes: &[u8],
    gpu_payload_bytes: &[u8],
    residue_tracker: &PeerResidueTracker,
    target_proxy: &NvidiaProxy<B>,
    target_process_ctrl: &mut dyn SandboxProcessControl,
    target_driver: &mut dyn CudaCheckpointDriver,
) -> Result<WardenGpuRestoreOutcome, GpuMigrationBridgeError> {
    let manifest = TransientMigrationManifest::decode(manifest_bytes)?;
    let gpu_payload = GpuMigrationPayload::decode(gpu_payload_bytes)?;

    validate_gpu_migration_bundle_consistency(
        &manifest,
        params.expected_job_id,
        target.expected_move_id(),
        target.expected_placement_epoch(),
        &gpu_payload,
    )?;

    if !gpu_payload.snapshot_image.custom_storage_extents.is_empty()
        && params.custom_store.is_none()
    {
        return Err(GpuMigrationBridgeError::ManifestMismatch(
            "GPU migration payload carries custom_storage_extents but no BlobStore was provided"
                .into(),
        ));
    }

    // Pre-check that incoming manifest peer ranges do not collide with already-tracked residue
    // before committing any GPU state restore.
    let existing = residue_tracker.pending_ranges();
    for incoming in &manifest.peer_ranges {
        let incoming_range = incoming.guest_range();
        for tracked in &existing {
            if ranges_overlap(incoming_range, tracked.guest_range())? {
                return Err(SnapshotError::InvalidManifest(format!(
                    "incoming peer range (space={}, start={:#x}, len={:#x}) overlaps existing residue",
                    incoming_range.space_id, incoming_range.guest_start, incoming_range.len_bytes
                ))
                .into());
            }
        }
    }

    let remapping = target.verify_payload(gpu_payload_bytes, params.target_caps)?;

    let custom_sink = params.custom_store.map(|store| {
        BlobStoreCustomStorageSink::with_helper_overhead(
            store,
            params.custom_sink_helper_overhead_bytes,
        )
    });
    let sink_ref: Option<&dyn CustomStorageSink> = match custom_sink.as_ref() {
        Some(sink) => Some(sink as &dyn CustomStorageSink),
        None => None,
    };

    let gpu_restore_report =
        target.restore_and_activate(target_proxy, target_process_ctrl, target_driver, sink_ref)?;

    residue_tracker.register_ranges(&manifest.peer_ranges)?;

    Ok(WardenGpuRestoreOutcome {
        manifest,
        remapping,
        gpu_restore_report,
    })
}
