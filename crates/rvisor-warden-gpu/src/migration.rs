//! M11 L8 GPU live migration: checkpoint, move, and restore with UUID remapping.
//!
//! Coordinates GPU sandbox live migration across source and target workers:
//!
//! - **Pre-prepare eligibility**: refuses non-checkpointable GPU workloads
//!   (UVM, MIG, graphics/video contexts, IMEX, shareable exports, multicast,
//!   non-savable FDs) and fenced sandboxes **before** any CUDA lock or
//!   checkpoint call.
//! - **Target compatibility planning**: enforces M11 Decision 6 (a GPU sandbox
//!   never moves to a target without GPU support) and M10 Decision 9 (exact
//!   card model, PCI vendor/device ID, driver version, slice profile, GPU
//!   count, unique GPU UUIDs, and optional [`GpuClass`] exact match).
//! - **Driver-pinned guest page ranges**: exports sorted, coalesced,
//!   page-aligned guest ranges from [`PinnedExtentTracker`] for M11 L3
//!   pre-copy residue accounting.
//! - **Versioned wire codec (`"RVGM"`, v1)**: deterministic, bounded,
//!   anti-tamper binary encoding for [`GpuMigrationPayload`].
//! - **Source & target state machines**: [`GpuMigrationSource`] and
//!   [`GpuMigrationTarget`] enforce single-owner cutover, clean pre-commit
//!   abort/resume on source, non-blocking lease-loss fencing (M11 Hazard
//!   S:D8.4), and post-commit [`GpuSlotKey`] release for [`crate::scrub::GpuScrubManager`].

use std::collections::BTreeSet;
use std::fmt;

use rvisor_protocol::GpuClass;

use crate::nvidia::{AssignedGpu, NvidiaProxy};
use crate::object_tree::NonCheckpointableReason;
use crate::passthrough::BrokerTransport;
use crate::pinned::{ExtentMemoryOps, PinnedExtentTracker};
use crate::scrub::GpuSlotKey;
use crate::snapshot::{
    CudaCheckpointDriver, CustomStorageSink, DeviceRemapping, GpuHardwareSpec, GpuSnapshotImage,
    GpuSnapshotOrchestrator, RestoreReport, SandboxProcessControl, SnapshotError,
};

/// Standard 4 KiB page granularity for driver-pinned migration ranges.
pub const MIGRATION_PAGE_SIZE: u64 = 4096;

/// Maximum number of canonical pinned guest ranges permitted in a migration payload.
pub const MAX_PINNED_MIGRATION_RANGES: usize = 65_536;

/// Magic header for serialized [`GpuMigrationPayload`] wire frames.
pub const GPU_MIGRATION_MAGIC: [u8; 4] = *b"RVGM";

/// Current binary format version for [`GpuMigrationPayload`].
pub const GPU_MIGRATION_VERSION: u16 = 1;

/// Maximum allowed byte length of a serialized [`GpuMigrationPayload`].
pub const MAX_GPU_MIGRATION_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

/// Number of bytes per encoded [`PinnedMigrationRange`] record on the wire.
const PINNED_RANGE_WIRE_LEN: usize = 24;

/// Fixed header byte length before the pinned range table:
/// `magic(4) + version(2) + reserved_flags(2) + move_id(8) + placement_epoch(8)
/// + source_worker_id(8) + source_vram_mib(4) + pinned_count(4)`.
const MIGRATION_HEADER_WIRE_LEN: usize = 4 + 2 + 2 + 8 + 8 + 8 + 4 + 4;

// ---------------------------------------------------------------------------
// Phases & Errors
// ---------------------------------------------------------------------------

/// Lifecycle phase of the source-side GPU migration state machine.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum GpuMigrationPhase {
    /// Initial state before eligibility and target planning.
    Idle,
    /// Eligibility and target compatibility verified; ready to freeze and checkpoint.
    Prepared,
    /// Source GPU state is frozen and checkpointed; awaiting commit or abort.
    FrozenCheckpointed,
    /// Target cutover committed; source GPU slots released for scrubbing.
    Committed,
    /// Migration aborted cleanly (source resumed if it had been checkpointed).
    Aborted,
    /// Lease-deadline fence fired; source must never resume or commit.
    Fenced,
}

/// Lifecycle phase of the target-side GPU migration state machine.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum GpuTargetPhase {
    /// Initial state awaiting a migration payload.
    Idle,
    /// Payload decoded, move identity matched, and target hardware verified.
    Verified,
    /// Target GPU state restored and activated.
    Restored,
    /// Target migration aborted before activation.
    Aborted,
}

/// Errors returned by GPU live migration planning, codec, and state machines.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GpuMigrationError {
    /// Source GPU state is not migratable (refused before any lock/checkpoint call).
    NotMigratable(Vec<NonCheckpointableReason>),
    /// Target platform does not support GPU sandboxes (M11 Decision 6).
    TargetPlatformUnsupported,
    /// Source and target GPU hardware, driver, count, UUID uniqueness, or class disagree.
    HardwareMismatch { reason: String },
    /// Invalid source state machine transition.
    InvalidTransition {
        from: GpuMigrationPhase,
        to: GpuMigrationPhase,
    },
    /// Invalid target state machine transition.
    InvalidTargetTransition {
        from: GpuTargetPhase,
        to: GpuTargetPhase,
    },
    /// `move_id` was zero.
    InvalidMoveId,
    /// `source_worker_id` was zero.
    InvalidSourceWorkerId,
    /// Payload `move_id` or `placement_epoch` did not match the target's expectation.
    MoveIdentityMismatch {
        expected_move_id: u64,
        actual_move_id: u64,
        expected_epoch: u64,
        actual_epoch: u64,
    },
    /// Driver-pinned migration range failed alignment, bounds, ordering, or cap validation.
    PinnedRangeInvalid(String),
    /// Lease-deadline fence fired; migration cannot continue or resume source.
    Fenced,
    /// Underlying GPU snapshot or restore operation failed.
    Snapshot(String),
    /// Malformed, truncated, oversized, or tampered `"RVGM"` wire payload.
    Codec(String),
}

impl fmt::Display for GpuMigrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotMigratable(reasons) => write!(
                f,
                "GPU sandbox is not migratable ({} blocker(s))",
                reasons.len()
            ),
            Self::TargetPlatformUnsupported => {
                write!(f, "target platform does not support GPU sandboxes")
            }
            Self::HardwareMismatch { reason } => {
                write!(f, "GPU migration hardware mismatch: {reason}")
            }
            Self::InvalidTransition { from, to } => {
                write!(f, "invalid source migration transition: {from:?} -> {to:?}")
            }
            Self::InvalidTargetTransition { from, to } => {
                write!(f, "invalid target migration transition: {from:?} -> {to:?}")
            }
            Self::InvalidMoveId => write!(f, "migration move_id must be non-zero"),
            Self::InvalidSourceWorkerId => {
                write!(f, "migration source_worker_id must be non-zero")
            }
            Self::MoveIdentityMismatch {
                expected_move_id,
                actual_move_id,
                expected_epoch,
                actual_epoch,
            } => write!(
                f,
                "migration identity mismatch: expected move_id={expected_move_id} epoch={expected_epoch}, got move_id={actual_move_id} epoch={actual_epoch}"
            ),
            Self::PinnedRangeInvalid(msg) => write!(f, "invalid pinned migration range: {msg}"),
            Self::Fenced => write!(f, "GPU migration fenced by lease loss"),
            Self::Snapshot(msg) => write!(f, "GPU snapshot/restore error: {msg}"),
            Self::Codec(msg) => write!(f, "GPU migration payload codec error: {msg}"),
        }
    }
}

impl std::error::Error for GpuMigrationError {}

impl From<SnapshotError> for GpuMigrationError {
    fn from(err: SnapshotError) -> Self {
        match err {
            SnapshotError::Fenced => Self::Fenced,
            SnapshotError::NotCheckpointable(reasons) => Self::NotMigratable(reasons),
            SnapshotError::HardwareMismatch { reason } => Self::HardwareMismatch { reason },
            other => Self::Snapshot(other.to_string()),
        }
    }
}

// ---------------------------------------------------------------------------
// Eligibility & Target Compatibility Planner
// ---------------------------------------------------------------------------

/// Target worker GPU capabilities validated before preparing or restoring a move.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuTargetCapabilities {
    /// Whether the target platform supports GPU sandboxes at all (M11 Decision 6).
    pub target_supports_gpu: bool,
    /// Target GPUs allocated for the incoming sandbox, ordered by virtual GPU index `0..N`.
    pub target_gpus: Vec<AssignedGpu>,
    /// Optional exact-match control-plane [`GpuClass`] check.
    pub target_gpu_class: Option<GpuClass>,
}

/// Derive the control-plane [`GpuClass`] for an [`AssignedGpu`].
pub fn gpu_class_for_assigned(gpu: &AssignedGpu) -> GpuClass {
    let vram_bytes = gpu
        .mig_slice
        .as_ref()
        .map_or(gpu.total_vram_bytes, |m| m.memory_bytes);
    let memory_mib = u32::try_from(vram_bytes / (1024 * 1024)).unwrap_or(u32::MAX);
    GpuClass {
        pci_vendor_id: gpu.pci_vendor_id,
        pci_device_id: gpu.pci_device_id,
        memory_mib,
        driver_version: gpu.driver_version.clone(),
        mig_profile: gpu
            .mig_slice
            .as_ref()
            .map(|m| m.slice_profile.clone())
            .unwrap_or_default(),
    }
}

/// Pre-prepare eligibility check run **before** any CUDA lock or checkpoint call.
///
/// Refuses migration if:
/// - a lease-deadline fence is active on the proxy's in-flight ioctl tracker,
/// - the RM object tree, MIG assignment, or open FDs contain any non-checkpointable state,
/// - or the sandbox has no assigned GPUs.
pub fn check_migration_eligibility<B: BrokerTransport>(
    proxy: &NvidiaProxy<B>,
) -> Result<(), GpuMigrationError> {
    if proxy.passthrough().in_flight_tracker().is_lease_fenced() {
        return Err(GpuMigrationError::Fenced);
    }
    proxy
        .check_checkpointable()
        .map_err(GpuMigrationError::NotMigratable)?;
    if proxy.assigned_gpus().is_empty() {
        return Err(GpuMigrationError::HardwareMismatch {
            reason: "sandbox has no assigned GPUs".into(),
        });
    }
    Ok(())
}

/// Extract and validate homogeneous non-zero VRAM (in MiB) across assigned source GPUs.
fn source_vram_mib_for_assigned(assigned: &[AssignedGpu]) -> Result<u32, GpuMigrationError> {
    let Some(first_gpu) = assigned.first() else {
        return Err(GpuMigrationError::HardwareMismatch {
            reason: "sandbox has no assigned GPUs".into(),
        });
    };
    let first_mib = gpu_class_for_assigned(first_gpu).memory_mib;
    if first_mib == 0 {
        return Err(GpuMigrationError::HardwareMismatch {
            reason: "source GPU VRAM must be non-zero".into(),
        });
    }
    for (idx, gpu) in assigned.iter().enumerate().skip(1) {
        let mib = gpu_class_for_assigned(gpu).memory_mib;
        if mib != first_mib {
            return Err(GpuMigrationError::HardwareMismatch {
                reason: format!(
                    "heterogeneous source GPU VRAM: GPU 0 has {first_mib} MiB, GPU {idx} has {mib} MiB"
                ),
            });
        }
    }
    Ok(first_mib)
}

/// Validate target GPU compatibility and compute `old_uuid -> new_uuid` remapping.
///
/// Enforces:
/// - M11 Decision 6: `target.target_supports_gpu` must be `true`.
/// - Unique source GPU UUIDs and unique target visible/physical GPU UUIDs so two
///   virtual GPUs never alias onto the same physical target GPU.
/// - M10 Decision 9 via [`DeviceRemapping::compute`]: exact card model, PCI
///   vendor/device ID, driver version, slice profile, and GPU count.
/// - Per-GPU target VRAM (`memory_mib`) consistency against `source_vram_mib`
///   and optional `target.target_gpu_class`.
/// - Optional exact [`GpuClass`] match when `target.target_gpu_class` is `Some`.
pub fn plan_gpu_migration_target(
    source: &GpuHardwareSpec,
    source_vram_mib: Option<u32>,
    target: &GpuTargetCapabilities,
) -> Result<DeviceRemapping, GpuMigrationError> {
    if !target.target_supports_gpu {
        return Err(GpuMigrationError::TargetPlatformUnsupported);
    }
    if source.gpu_uuids.is_empty() {
        return Err(GpuMigrationError::HardwareMismatch {
            reason: "source hardware spec has no assigned GPUs".into(),
        });
    }
    if source_vram_mib == Some(0) {
        return Err(GpuMigrationError::HardwareMismatch {
            reason: "source GPU VRAM must be non-zero".into(),
        });
    }

    let mut seen_source_uuids = BTreeSet::new();
    for (idx, &uuid) in source.gpu_uuids.iter().enumerate() {
        if !seen_source_uuids.insert(uuid) {
            return Err(GpuMigrationError::HardwareMismatch {
                reason: format!("duplicate source GPU UUID at index {idx}: {uuid}"),
            });
        }
    }

    let mut seen_target_visible = BTreeSet::new();
    let mut seen_target_host = BTreeSet::new();
    let mut first_target_mib: Option<u32> = None;
    for (idx, gpu) in target.target_gpus.iter().enumerate() {
        let visible = gpu.visible_uuid();
        if !seen_target_visible.insert(visible) {
            return Err(GpuMigrationError::HardwareMismatch {
                reason: format!("duplicate target visible GPU UUID at index {idx}: {visible}"),
            });
        }
        if gpu.mig_slice.is_none() && !seen_target_host.insert(gpu.host_uuid) {
            return Err(GpuMigrationError::HardwareMismatch {
                reason: format!(
                    "duplicate target physical host GPU UUID at index {idx}: {}",
                    gpu.host_uuid
                ),
            });
        }

        let target_mib = gpu_class_for_assigned(gpu).memory_mib;
        if target_mib == 0 {
            return Err(GpuMigrationError::HardwareMismatch {
                reason: format!("target GPU {idx} has zero VRAM"),
            });
        }
        match first_target_mib {
            None => first_target_mib = Some(target_mib),
            Some(first_mib) if first_mib != target_mib => {
                return Err(GpuMigrationError::HardwareMismatch {
                    reason: format!(
                        "heterogeneous target GPU VRAM: GPU 0 has {first_mib} MiB, GPU {idx} has {target_mib} MiB"
                    ),
                });
            }
            Some(_) => {}
        }
        if let Some(src_mib) = source_vram_mib
            && target_mib != src_mib
        {
            return Err(GpuMigrationError::HardwareMismatch {
                reason: format!(
                    "target GPU {idx} memory_mib mismatch: source {src_mib} MiB, target {target_mib} MiB"
                ),
            });
        }
        if let Some(class) = &target.target_gpu_class
            && target_mib != class.memory_mib
        {
            return Err(GpuMigrationError::HardwareMismatch {
                reason: format!(
                    "target GPU {idx} memory_mib disagrees with target GpuClass: gpu {target_mib} MiB, class {} MiB",
                    class.memory_mib
                ),
            });
        }
    }

    let remapping = DeviceRemapping::compute(source, &target.target_gpus)?;

    if let Some(class) = &target.target_gpu_class {
        if class.pci_vendor_id != source.pci_vendor_id
            || class.pci_device_id != source.pci_device_id
        {
            return Err(GpuMigrationError::HardwareMismatch {
                reason: format!(
                    "target GpuClass PCI ID mismatch: source {:04x}:{:04x}, class {:04x}:{:04x}",
                    source.pci_vendor_id,
                    source.pci_device_id,
                    class.pci_vendor_id,
                    class.pci_device_id
                ),
            });
        }
        if class.driver_version != source.driver_version {
            return Err(GpuMigrationError::HardwareMismatch {
                reason: format!(
                    "target GpuClass driver version mismatch: source `{}`, class `{}`",
                    source.driver_version, class.driver_version
                ),
            });
        }
        let source_mig_profile = source.slice_profile.as_deref().unwrap_or("");
        if class.mig_profile != source_mig_profile {
            return Err(GpuMigrationError::HardwareMismatch {
                reason: format!(
                    "target GpuClass MIG profile mismatch: source `{source_mig_profile}`, class `{}`",
                    class.mig_profile
                ),
            });
        }
        if let Some(mib) = source_vram_mib
            && class.memory_mib != mib
        {
            return Err(GpuMigrationError::HardwareMismatch {
                reason: format!(
                    "target GpuClass memory_mib mismatch: source {mib} MiB, class {} MiB",
                    class.memory_mib
                ),
            });
        }
    }

    Ok(remapping)
}

// ---------------------------------------------------------------------------
// Driver-Pinned Guest Page Ranges (M11 L3 Pre-Copy Residue)
// ---------------------------------------------------------------------------

/// A validated, 4 KiB page-aligned driver-pinned guest virtual address range.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct PinnedMigrationRange {
    space_id: u64,
    guest_start: u64,
    len_bytes: u64,
}

impl PinnedMigrationRange {
    /// Construct and validate a page-aligned, non-empty, non-overflowing pinned range.
    pub fn new(space_id: u64, guest_start: u64, len_bytes: u64) -> Result<Self, GpuMigrationError> {
        if len_bytes == 0 {
            return Err(GpuMigrationError::PinnedRangeInvalid(
                "pinned range length must be non-zero".into(),
            ));
        }
        if !guest_start.is_multiple_of(MIGRATION_PAGE_SIZE) {
            return Err(GpuMigrationError::PinnedRangeInvalid(format!(
                "pinned range start 0x{guest_start:x} is not {MIGRATION_PAGE_SIZE}-byte aligned"
            )));
        }
        if !len_bytes.is_multiple_of(MIGRATION_PAGE_SIZE) {
            return Err(GpuMigrationError::PinnedRangeInvalid(format!(
                "pinned range length 0x{len_bytes:x} is not {MIGRATION_PAGE_SIZE}-byte aligned"
            )));
        }
        if guest_start.checked_add(len_bytes).is_none() {
            return Err(GpuMigrationError::PinnedRangeInvalid(format!(
                "pinned range [0x{guest_start:x}, +0x{len_bytes:x}) overflows u64"
            )));
        }
        Ok(Self {
            space_id,
            guest_start,
            len_bytes,
        })
    }

    /// Guest address space identifier owning this pinned range.
    pub const fn space_id(&self) -> u64 {
        self.space_id
    }

    /// Inclusive start guest virtual address (4 KiB page-aligned).
    pub const fn guest_start(&self) -> u64 {
        self.guest_start
    }

    /// Length of the pinned range in bytes (non-zero, 4 KiB page-aligned).
    pub const fn len_bytes(&self) -> u64 {
        self.len_bytes
    }

    /// Exclusive end guest virtual address (`guest_start + len_bytes`).
    pub const fn end_exclusive(&self) -> u64 {
        self.guest_start + self.len_bytes
    }
}

/// Sort and coalesce adjacent or overlapping [`PinnedMigrationRange`]s within
/// each address space into canonical non-overlapping ranges.
pub fn coalesce_pinned_migration_ranges(
    ranges: &[PinnedMigrationRange],
) -> Result<Vec<PinnedMigrationRange>, GpuMigrationError> {
    let mut validated = Vec::with_capacity(ranges.len());
    for &r in ranges {
        validated.push(PinnedMigrationRange::new(
            r.space_id,
            r.guest_start,
            r.len_bytes,
        )?);
    }

    validated.sort();

    let mut coalesced: Vec<PinnedMigrationRange> = Vec::with_capacity(validated.len());
    for range in validated {
        if let Some(last) = coalesced.last_mut()
            && last.space_id == range.space_id
            && range.guest_start <= last.end_exclusive()
        {
            let new_end = last.end_exclusive().max(range.end_exclusive());
            last.len_bytes = new_end - last.guest_start;
            continue;
        }
        if coalesced.len() >= MAX_PINNED_MIGRATION_RANGES {
            return Err(GpuMigrationError::PinnedRangeInvalid(format!(
                "pinned migration range count exceeds maximum of {MAX_PINNED_MIGRATION_RANGES}"
            )));
        }
        coalesced.push(range);
    }

    Ok(coalesced)
}

/// Export all driver-pinned guest extents as canonical sorted, non-overlapping,
/// coalesced [`PinnedMigrationRange`] records for M11 L3 pre-copy residue tracking.
pub fn export_pinned_migration_ranges(
    pinned: &PinnedExtentTracker,
) -> Result<Vec<PinnedMigrationRange>, GpuMigrationError> {
    let mut ranges = Vec::new();
    for ext in pinned.iter() {
        ranges.push(PinnedMigrationRange::new(
            ext.address_space.0,
            ext.guest_range.start,
            ext.guest_range.len,
        )?);
    }
    coalesce_pinned_migration_ranges(&ranges)
}

/// Checked sum of `len_bytes` across a slice of [`PinnedMigrationRange`]s.
pub fn total_pinned_migration_bytes(
    ranges: &[PinnedMigrationRange],
) -> Result<u64, GpuMigrationError> {
    ranges.iter().try_fold(0u64, |acc, r| {
        acc.checked_add(r.len_bytes).ok_or_else(|| {
            GpuMigrationError::PinnedRangeInvalid(
                "total pinned migration bytes overflow u64".into(),
            )
        })
    })
}

fn validate_canonical_pinned_ranges(
    ranges: &[PinnedMigrationRange],
) -> Result<(), GpuMigrationError> {
    if ranges.len() > MAX_PINNED_MIGRATION_RANGES {
        return Err(GpuMigrationError::PinnedRangeInvalid(format!(
            "pinned migration range count {} exceeds maximum of {MAX_PINNED_MIGRATION_RANGES}",
            ranges.len()
        )));
    }
    let mut prev: Option<PinnedMigrationRange> = None;
    for &r in ranges {
        let validated = PinnedMigrationRange::new(r.space_id, r.guest_start, r.len_bytes)?;
        if let Some(p) = prev {
            if validated.space_id < p.space_id {
                return Err(GpuMigrationError::PinnedRangeInvalid(format!(
                    "pinned ranges not sorted by space_id: {} after {}",
                    validated.space_id, p.space_id
                )));
            }
            if validated.space_id == p.space_id && validated.guest_start <= p.end_exclusive() {
                return Err(GpuMigrationError::PinnedRangeInvalid(format!(
                    "pinned ranges unsorted, overlapping, or uncoalesced in space {}: [0x{:x}, 0x{:x}) after [0x{:x}, 0x{:x})",
                    validated.space_id,
                    validated.guest_start,
                    validated.end_exclusive(),
                    p.guest_start,
                    p.end_exclusive()
                )));
            }
        }
        prev = Some(validated);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Versioned Wire Codec ("RVGM", v1)
// ---------------------------------------------------------------------------

/// Versioned wire payload transmitted from source worker to target worker.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuMigrationPayload {
    pub move_id: u64,
    pub placement_epoch: u64,
    pub source_worker_id: u64,
    /// Per-GPU VRAM capacity of the source GPU(s), in MiB (must be non-zero).
    pub source_vram_mib: u32,
    pub pinned_ranges: Vec<PinnedMigrationRange>,
    pub snapshot_image: GpuSnapshotImage,
}

impl GpuMigrationPayload {
    /// Encode the payload into a deterministic `"RVGM"` v1 binary frame.
    pub fn encode(&self) -> Result<Vec<u8>, GpuMigrationError> {
        if self.move_id == 0 {
            return Err(GpuMigrationError::InvalidMoveId);
        }
        if self.source_worker_id == 0 {
            return Err(GpuMigrationError::InvalidSourceWorkerId);
        }
        if self.source_vram_mib == 0 {
            return Err(GpuMigrationError::Codec(
                "migration source_vram_mib must be non-zero".into(),
            ));
        }
        validate_canonical_pinned_ranges(&self.pinned_ranges)?;

        let snapshot_bytes = self.snapshot_image.to_bytes();
        let snapshot_len_u32 = u32::try_from(snapshot_bytes.len()).map_err(|_| {
            GpuMigrationError::Codec(format!(
                "snapshot image length {} exceeds u32::MAX",
                snapshot_bytes.len()
            ))
        })?;
        let pinned_count_u32 = u32::try_from(self.pinned_ranges.len()).map_err(|_| {
            GpuMigrationError::PinnedRangeInvalid(format!(
                "pinned range count {} exceeds u32::MAX",
                self.pinned_ranges.len()
            ))
        })?;

        let total_len = MIGRATION_HEADER_WIRE_LEN
            .checked_add(
                self.pinned_ranges
                    .len()
                    .checked_mul(PINNED_RANGE_WIRE_LEN)
                    .ok_or_else(|| {
                        GpuMigrationError::Codec("pinned range table length overflow".into())
                    })?,
            )
            .and_then(|n| n.checked_add(4))
            .and_then(|n| n.checked_add(snapshot_bytes.len()))
            .ok_or_else(|| GpuMigrationError::Codec("migration payload length overflow".into()))?;

        if total_len > MAX_GPU_MIGRATION_PAYLOAD_BYTES {
            return Err(GpuMigrationError::Codec(format!(
                "migration payload length {total_len} exceeds maximum of {MAX_GPU_MIGRATION_PAYLOAD_BYTES}"
            )));
        }

        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(&GPU_MIGRATION_MAGIC);
        out.extend_from_slice(&GPU_MIGRATION_VERSION.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // reserved_flags = 0
        out.extend_from_slice(&self.move_id.to_le_bytes());
        out.extend_from_slice(&self.placement_epoch.to_le_bytes());
        out.extend_from_slice(&self.source_worker_id.to_le_bytes());
        out.extend_from_slice(&self.source_vram_mib.to_le_bytes());
        out.extend_from_slice(&pinned_count_u32.to_le_bytes());
        for r in &self.pinned_ranges {
            out.extend_from_slice(&r.space_id.to_le_bytes());
            out.extend_from_slice(&r.guest_start.to_le_bytes());
            out.extend_from_slice(&r.len_bytes.to_le_bytes());
        }
        out.extend_from_slice(&snapshot_len_u32.to_le_bytes());
        out.extend_from_slice(&snapshot_bytes);
        Ok(out)
    }

    /// Decode and strictly validate a `"RVGM"` v1 binary frame.
    pub fn decode(bytes: &[u8]) -> Result<Self, GpuMigrationError> {
        if bytes.len() > MAX_GPU_MIGRATION_PAYLOAD_BYTES {
            return Err(GpuMigrationError::Codec(format!(
                "migration payload length {} exceeds maximum of {MAX_GPU_MIGRATION_PAYLOAD_BYTES}",
                bytes.len()
            )));
        }

        let mut r = WireReader { buf: bytes, pos: 0 };
        let magic = r.read_fixed::<4>()?;
        if magic != GPU_MIGRATION_MAGIC {
            return Err(GpuMigrationError::Codec(
                "invalid GPU migration payload magic".into(),
            ));
        }
        let version = r.read_u16()?;
        if version != GPU_MIGRATION_VERSION {
            return Err(GpuMigrationError::Codec(format!(
                "unsupported GPU migration payload version {version}"
            )));
        }
        let reserved_flags = r.read_u16()?;
        if reserved_flags != 0 {
            return Err(GpuMigrationError::Codec(format!(
                "non-zero reserved flags 0x{reserved_flags:04x} in GPU migration payload"
            )));
        }
        let move_id = r.read_u64()?;
        if move_id == 0 {
            return Err(GpuMigrationError::InvalidMoveId);
        }
        let placement_epoch = r.read_u64()?;
        let source_worker_id = r.read_u64()?;
        if source_worker_id == 0 {
            return Err(GpuMigrationError::InvalidSourceWorkerId);
        }
        let source_vram_mib = r.read_u32()?;
        if source_vram_mib == 0 {
            return Err(GpuMigrationError::Codec(
                "migration source_vram_mib must be non-zero".into(),
            ));
        }

        let pinned_count = r.read_u32()? as usize;
        if pinned_count > MAX_PINNED_MIGRATION_RANGES {
            return Err(GpuMigrationError::PinnedRangeInvalid(format!(
                "pinned range count {pinned_count} exceeds maximum of {MAX_PINNED_MIGRATION_RANGES}"
            )));
        }
        let pinned_bytes_needed = pinned_count
            .checked_mul(PINNED_RANGE_WIRE_LEN)
            .ok_or_else(|| GpuMigrationError::Codec("pinned range table size overflow".into()))?;
        if pinned_bytes_needed > r.remaining() {
            return Err(GpuMigrationError::Codec(
                "truncated pinned range table in GPU migration payload".into(),
            ));
        }

        let mut pinned_ranges = Vec::with_capacity(pinned_count);
        let mut prev: Option<PinnedMigrationRange> = None;
        for _ in 0..pinned_count {
            let space_id = r.read_u64()?;
            let guest_start = r.read_u64()?;
            let len_bytes = r.read_u64()?;
            let range = PinnedMigrationRange::new(space_id, guest_start, len_bytes)?;
            if let Some(p) = prev {
                if range.space_id < p.space_id {
                    return Err(GpuMigrationError::PinnedRangeInvalid(format!(
                        "pinned ranges not sorted by space_id: {} after {}",
                        range.space_id, p.space_id
                    )));
                }
                if range.space_id == p.space_id && range.guest_start <= p.end_exclusive() {
                    return Err(GpuMigrationError::PinnedRangeInvalid(format!(
                        "pinned ranges unsorted, overlapping, or uncoalesced in space {}: [0x{:x}, 0x{:x}) after [0x{:x}, 0x{:x})",
                        range.space_id,
                        range.guest_start,
                        range.end_exclusive(),
                        p.guest_start,
                        p.end_exclusive()
                    )));
                }
            }
            prev = Some(range);
            pinned_ranges.push(range);
        }

        let snapshot_len = r.read_u32()? as usize;
        if snapshot_len > r.remaining() {
            return Err(GpuMigrationError::Codec(format!(
                "truncated or oversized snapshot payload: declared {snapshot_len} bytes, {} remaining",
                r.remaining()
            )));
        }
        let snapshot_slice = r.read_slice(snapshot_len)?;
        if r.remaining() != 0 {
            return Err(GpuMigrationError::Codec(format!(
                "trailing {} byte(s) in GPU migration payload",
                r.remaining()
            )));
        }

        let snapshot_image = GpuSnapshotImage::from_bytes(snapshot_slice)
            .map_err(|e| GpuMigrationError::Codec(e.to_string()))?;

        Ok(Self {
            move_id,
            placement_epoch,
            source_worker_id,
            source_vram_mib,
            pinned_ranges,
            snapshot_image,
        })
    }
}

struct WireReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> WireReader<'a> {
    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn read_slice(&mut self, len: usize) -> Result<&'a [u8], GpuMigrationError> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|&e| e <= self.buf.len())
            .ok_or_else(|| {
                GpuMigrationError::Codec("unexpected EOF in GPU migration payload".into())
            })?;
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_fixed<const N: usize>(&mut self) -> Result<[u8; N], GpuMigrationError> {
        let slice = self.read_slice(N)?;
        let mut out = [0u8; N];
        out.copy_from_slice(slice);
        Ok(out)
    }

    fn read_u16(&mut self) -> Result<u16, GpuMigrationError> {
        Ok(u16::from_le_bytes(self.read_fixed::<2>()?))
    }

    fn read_u32(&mut self) -> Result<u32, GpuMigrationError> {
        Ok(u32::from_le_bytes(self.read_fixed::<4>()?))
    }

    fn read_u64(&mut self) -> Result<u64, GpuMigrationError> {
        Ok(u64::from_le_bytes(self.read_fixed::<8>()?))
    }
}

// ---------------------------------------------------------------------------
// Reports & State Machines
// ---------------------------------------------------------------------------

/// Plan returned by [`GpuMigrationSource::prepare`] before freezing the source.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuMigrationPlan {
    pub move_id: u64,
    pub placement_epoch: u64,
    pub hardware: GpuHardwareSpec,
    pub remapping: DeviceRemapping,
    pub initial_pinned_ranges: Vec<PinnedMigrationRange>,
    pub tracked_vram_bytes: u64,
}

/// Summary returned by [`GpuMigrationSource::commit_and_release_source`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuMigrationCommitReport {
    pub move_id: u64,
    pub placement_epoch: u64,
    /// Source physical GPU / MIG slot keys to hand to [`crate::scrub::GpuScrubManager`].
    pub released_slots: Vec<GpuSlotKey>,
}

/// Summary returned by [`GpuMigrationTarget::restore_and_activate`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuMigrationRestoreReport {
    pub move_id: u64,
    pub placement_epoch: u64,
    pub source_worker_id: u64,
    pub pinned_ranges: Vec<PinnedMigrationRange>,
    pub restore_report: RestoreReport,
}

/// Source-side GPU live migration state machine.
pub struct GpuMigrationSource {
    move_id: u64,
    placement_epoch: u64,
    source_worker_id: u64,
    orchestrator: GpuSnapshotOrchestrator,
    phase: GpuMigrationPhase,
    frozen_image: Option<GpuSnapshotImage>,
}

impl GpuMigrationSource {
    /// Create a new source-side migration state machine in [`GpuMigrationPhase::Idle`].
    pub fn new(
        move_id: u64,
        placement_epoch: u64,
        source_worker_id: u64,
        orchestrator: GpuSnapshotOrchestrator,
    ) -> Result<Self, GpuMigrationError> {
        if move_id == 0 {
            return Err(GpuMigrationError::InvalidMoveId);
        }
        if source_worker_id == 0 {
            return Err(GpuMigrationError::InvalidSourceWorkerId);
        }
        Ok(Self {
            move_id,
            placement_epoch,
            source_worker_id,
            orchestrator,
            phase: GpuMigrationPhase::Idle,
            frozen_image: None,
        })
    }

    /// Current lifecycle phase of the source migration.
    pub const fn phase(&self) -> GpuMigrationPhase {
        self.phase
    }

    /// Unique identifier for this migration attempt.
    pub const fn move_id(&self) -> u64 {
        self.move_id
    }

    /// Control-plane placement epoch for this migration.
    pub const fn placement_epoch(&self) -> u64 {
        self.placement_epoch
    }

    /// Source worker identifier.
    pub const fn source_worker_id(&self) -> u64 {
        self.source_worker_id
    }

    /// Step 1: Verify migration eligibility and target compatibility without
    /// acquiring any CUDA locks or pausing the sandbox.
    pub fn prepare<B: BrokerTransport>(
        &mut self,
        proxy: &NvidiaProxy<B>,
        pinned: &PinnedExtentTracker,
        target: &GpuTargetCapabilities,
    ) -> Result<GpuMigrationPlan, GpuMigrationError> {
        if self.phase == GpuMigrationPhase::Fenced {
            return Err(GpuMigrationError::Fenced);
        }
        if self.phase != GpuMigrationPhase::Idle {
            return Err(GpuMigrationError::InvalidTransition {
                from: self.phase,
                to: GpuMigrationPhase::Prepared,
            });
        }

        check_migration_eligibility(proxy)?;
        let hardware = GpuHardwareSpec::from_assigned(proxy.assigned_gpus())?;
        let source_vram_mib = source_vram_mib_for_assigned(proxy.assigned_gpus())?;
        let remapping = plan_gpu_migration_target(&hardware, Some(source_vram_mib), target)?;
        let initial_pinned_ranges = export_pinned_migration_ranges(pinned)?;
        let tracked_vram_bytes = proxy.tracked_gpu_bytes();

        self.phase = GpuMigrationPhase::Prepared;
        Ok(GpuMigrationPlan {
            move_id: self.move_id,
            placement_epoch: self.placement_epoch,
            hardware,
            remapping,
            initial_pinned_ranges,
            tracked_vram_bytes,
        })
    }

    /// Step 2: Freeze and checkpoint the source sandbox, producing a wire-ready
    /// [`GpuMigrationPayload`].
    pub fn checkpoint_and_freeze<'s, B: BrokerTransport>(
        &mut self,
        proxy: &NvidiaProxy<B>,
        pinned: &PinnedExtentTracker,
        backing: &dyn ExtentMemoryOps,
        process_ctrl: &mut dyn SandboxProcessControl,
        driver: &mut dyn CudaCheckpointDriver,
        custom_sink: Option<&mut (dyn CustomStorageSink + 's)>,
    ) -> Result<GpuMigrationPayload, GpuMigrationError> {
        self.checkpoint_and_freeze_with_exporter(
            proxy,
            pinned,
            backing,
            process_ctrl,
            driver,
            custom_sink,
            true,
            export_pinned_migration_ranges,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn checkpoint_and_freeze_with_exporter<'s, B, F>(
        &mut self,
        proxy: &NvidiaProxy<B>,
        pinned: &PinnedExtentTracker,
        backing: &dyn ExtentMemoryOps,
        process_ctrl: &mut dyn SandboxProcessControl,
        driver: &mut dyn CudaCheckpointDriver,
        mut custom_sink: Option<&mut (dyn CustomStorageSink + 's)>,
        pre_validate_pinned: bool,
        export_pinned: F,
    ) -> Result<GpuMigrationPayload, GpuMigrationError>
    where
        B: BrokerTransport,
        F: FnOnce(&PinnedExtentTracker) -> Result<Vec<PinnedMigrationRange>, GpuMigrationError>,
    {
        if self.phase == GpuMigrationPhase::Fenced {
            return Err(GpuMigrationError::Fenced);
        }
        if self.phase != GpuMigrationPhase::Prepared {
            return Err(GpuMigrationError::InvalidTransition {
                from: self.phase,
                to: GpuMigrationPhase::FrozenCheckpointed,
            });
        }
        if proxy.passthrough().in_flight_tracker().is_lease_fenced() {
            self.phase = GpuMigrationPhase::Fenced;
            self.frozen_image = None;
            return Err(GpuMigrationError::Fenced);
        }

        let source_vram_mib = source_vram_mib_for_assigned(proxy.assigned_gpus())?;
        if pre_validate_pinned {
            // Pre-validate pinned ranges before acquiring any CUDA lock or pausing the sandbox.
            let _ = export_pinned_migration_ranges(pinned)?;
        }

        let image = match self.orchestrator.take_snapshot(
            proxy,
            pinned,
            backing,
            process_ctrl,
            driver,
            custom_sink.as_deref_mut(),
        ) {
            Ok(img) => img,
            Err(SnapshotError::Fenced) => {
                self.phase = GpuMigrationPhase::Fenced;
                self.frozen_image = None;
                return Err(GpuMigrationError::Fenced);
            }
            Err(err) => return Err(GpuMigrationError::from(err)),
        };

        let pinned_ranges = match export_pinned(pinned) {
            Ok(ranges) => ranges,
            Err(export_err) => {
                // Roll back the frozen sandbox immediately so `Prepared` is never
                // left frozen with an armed gate or leaked headroom.
                match self.orchestrator.resume_source(
                    &image,
                    proxy,
                    process_ctrl,
                    driver,
                    custom_sink.as_deref(),
                ) {
                    Ok(_) => return Err(export_err),
                    Err(SnapshotError::Fenced) => {
                        self.phase = GpuMigrationPhase::Fenced;
                        self.frozen_image = None;
                        return Err(GpuMigrationError::Fenced);
                    }
                    Err(_) => {
                        self.frozen_image = Some(image);
                        self.phase = GpuMigrationPhase::FrozenCheckpointed;
                        return Err(export_err);
                    }
                }
            }
        };

        self.frozen_image = Some(image.clone());
        self.phase = GpuMigrationPhase::FrozenCheckpointed;

        Ok(GpuMigrationPayload {
            move_id: self.move_id,
            placement_epoch: self.placement_epoch,
            source_worker_id: self.source_worker_id,
            source_vram_mib,
            pinned_ranges,
            snapshot_image: image,
        })
    }

    /// Abort a migration before commit and resume the source sandbox if it was
    /// already frozen/checkpointed.
    ///
    /// Refuses with [`GpuMigrationError::Fenced`] if a lease fence fired, and
    /// refuses with [`GpuMigrationError::InvalidTransition`] if already committed
    /// (preventing split-brain execution). If resuming a frozen source fails, the
    /// world stays stopped and the proxy gate stays closed; the caller retries, or
    /// fences the proxy gate, which wakes any guest call waiting on it, and then
    /// terminates the sandbox.
    pub fn abort_and_resume_source<'s, B: BrokerTransport>(
        &mut self,
        proxy: &NvidiaProxy<B>,
        process_ctrl: &mut dyn SandboxProcessControl,
        driver: &mut dyn CudaCheckpointDriver,
        custom_sink: Option<&(dyn CustomStorageSink + 's)>,
    ) -> Result<Option<RestoreReport>, GpuMigrationError> {
        match self.phase {
            GpuMigrationPhase::Fenced => Err(GpuMigrationError::Fenced),
            GpuMigrationPhase::Committed | GpuMigrationPhase::Aborted => {
                Err(GpuMigrationError::InvalidTransition {
                    from: self.phase,
                    to: GpuMigrationPhase::Aborted,
                })
            }
            GpuMigrationPhase::Idle | GpuMigrationPhase::Prepared => {
                if proxy.passthrough().in_flight_tracker().is_lease_fenced() {
                    self.phase = GpuMigrationPhase::Fenced;
                    self.frozen_image = None;
                    return Err(GpuMigrationError::Fenced);
                }
                self.phase = GpuMigrationPhase::Aborted;
                Ok(None)
            }
            GpuMigrationPhase::FrozenCheckpointed => {
                if proxy.passthrough().in_flight_tracker().is_lease_fenced() {
                    self.phase = GpuMigrationPhase::Fenced;
                    self.frozen_image = None;
                    return Err(GpuMigrationError::Fenced);
                }
                let Some(image) = self.frozen_image.take() else {
                    self.phase = GpuMigrationPhase::Aborted;
                    return Err(GpuMigrationError::Snapshot(
                        "missing cached snapshot image during source abort/resume".into(),
                    ));
                };
                match self.orchestrator.resume_source(
                    &image,
                    proxy,
                    process_ctrl,
                    driver,
                    custom_sink,
                ) {
                    Ok(report) => {
                        self.phase = GpuMigrationPhase::Aborted;
                        Ok(Some(report))
                    }
                    Err(SnapshotError::Fenced) => {
                        self.phase = GpuMigrationPhase::Fenced;
                        Err(GpuMigrationError::Fenced)
                    }
                    Err(err) => {
                        self.phase = GpuMigrationPhase::Aborted;
                        Err(GpuMigrationError::from(err))
                    }
                }
            }
        }
    }

    /// Immediately fence the source sandbox on lease loss (M11 Hazard S:D8.4).
    ///
    /// Waits for nothing, triggers the non-blocking lease fence on the proxy
    /// gate and in-flight ioctl tracker, drops any cached snapshot image, and
    /// transitions to [`GpuMigrationPhase::Fenced`] unless already committed.
    pub fn fence_on_lease_loss<B: BrokerTransport>(&mut self, proxy: &NvidiaProxy<B>) {
        proxy.trigger_lease_fence();
        if self.phase != GpuMigrationPhase::Committed {
            self.phase = GpuMigrationPhase::Fenced;
            self.frozen_image = None;
        }
    }

    /// Step 3: Commit cutover after the target has activated and return the
    /// source [`GpuSlotKey`]s to hand to [`crate::scrub::GpuScrubManager`].
    pub fn commit_and_release_source<B: BrokerTransport>(
        &mut self,
        proxy: &NvidiaProxy<B>,
    ) -> Result<GpuMigrationCommitReport, GpuMigrationError> {
        if self.phase == GpuMigrationPhase::Fenced {
            return Err(GpuMigrationError::Fenced);
        }
        if self.phase != GpuMigrationPhase::FrozenCheckpointed {
            return Err(GpuMigrationError::InvalidTransition {
                from: self.phase,
                to: GpuMigrationPhase::Committed,
            });
        }
        if proxy.passthrough().in_flight_tracker().is_lease_fenced() {
            self.phase = GpuMigrationPhase::Fenced;
            self.frozen_image = None;
            return Err(GpuMigrationError::Fenced);
        }

        self.phase = GpuMigrationPhase::Committed;
        self.frozen_image = None;

        let released_slots = proxy
            .assigned_gpus()
            .iter()
            .map(|g| match &g.mig_slice {
                Some(mig) => GpuSlotKey::mig_slice(g.host_minor, g.host_uuid, mig.gi_id, mig.ci_id),
                None => GpuSlotKey::whole_gpu(g.host_minor, g.host_uuid),
            })
            .collect();

        Ok(GpuMigrationCommitReport {
            move_id: self.move_id,
            placement_epoch: self.placement_epoch,
            released_slots,
        })
    }
}

/// Target-side GPU live migration state machine.
pub struct GpuMigrationTarget {
    expected_move_id: u64,
    expected_placement_epoch: u64,
    orchestrator: GpuSnapshotOrchestrator,
    phase: GpuTargetPhase,
    verified_payload: Option<GpuMigrationPayload>,
    verified_remapping: Option<DeviceRemapping>,
    verified_target: Option<GpuTargetCapabilities>,
}

impl GpuMigrationTarget {
    /// Create a new target-side migration state machine in [`GpuTargetPhase::Idle`].
    pub fn new(
        expected_move_id: u64,
        expected_placement_epoch: u64,
        orchestrator: GpuSnapshotOrchestrator,
    ) -> Result<Self, GpuMigrationError> {
        if expected_move_id == 0 {
            return Err(GpuMigrationError::InvalidMoveId);
        }
        Ok(Self {
            expected_move_id,
            expected_placement_epoch,
            orchestrator,
            phase: GpuTargetPhase::Idle,
            verified_payload: None,
            verified_remapping: None,
            verified_target: None,
        })
    }

    /// Current lifecycle phase of the target migration.
    pub const fn phase(&self) -> GpuTargetPhase {
        self.phase
    }

    /// Expected migration identifier.
    pub const fn expected_move_id(&self) -> u64 {
        self.expected_move_id
    }

    /// Expected control-plane placement epoch.
    pub const fn expected_placement_epoch(&self) -> u64 {
        self.expected_placement_epoch
    }

    /// Step 1: Decode the `"RVGM"` wire payload, verify move identity & epoch,
    /// and validate target hardware compatibility.
    pub fn verify_payload(
        &mut self,
        payload_bytes: &[u8],
        target: &GpuTargetCapabilities,
    ) -> Result<DeviceRemapping, GpuMigrationError> {
        if self.phase != GpuTargetPhase::Idle {
            return Err(GpuMigrationError::InvalidTargetTransition {
                from: self.phase,
                to: GpuTargetPhase::Verified,
            });
        }

        let payload = GpuMigrationPayload::decode(payload_bytes)?;
        if payload.move_id != self.expected_move_id
            || payload.placement_epoch != self.expected_placement_epoch
        {
            return Err(GpuMigrationError::MoveIdentityMismatch {
                expected_move_id: self.expected_move_id,
                actual_move_id: payload.move_id,
                expected_epoch: self.expected_placement_epoch,
                actual_epoch: payload.placement_epoch,
            });
        }

        let remapping = plan_gpu_migration_target(
            &payload.snapshot_image.hardware,
            Some(payload.source_vram_mib),
            target,
        )?;
        self.verified_payload = Some(payload);
        self.verified_remapping = Some(remapping.clone());
        self.verified_target = Some(target.clone());
        self.phase = GpuTargetPhase::Verified;
        Ok(remapping)
    }

    /// Step 2: Restore CUDA state onto the target GPU(s) with UUID remapping
    /// and activate the sandbox.
    pub fn restore_and_activate<'s, B: BrokerTransport>(
        &mut self,
        target_proxy: &NvidiaProxy<B>,
        target_process_ctrl: &mut dyn SandboxProcessControl,
        target_driver: &mut dyn CudaCheckpointDriver,
        custom_sink: Option<&(dyn CustomStorageSink + 's)>,
    ) -> Result<GpuMigrationRestoreReport, GpuMigrationError> {
        if self.phase != GpuTargetPhase::Verified {
            return Err(GpuMigrationError::InvalidTargetTransition {
                from: self.phase,
                to: GpuTargetPhase::Restored,
            });
        }

        if target_proxy
            .passthrough()
            .in_flight_tracker()
            .is_lease_fenced()
        {
            self.phase = GpuTargetPhase::Aborted;
            self.verified_payload = None;
            self.verified_remapping = None;
            self.verified_target = None;
            return Err(GpuMigrationError::Fenced);
        }

        let Some(payload) = self.verified_payload.take() else {
            self.phase = GpuTargetPhase::Aborted;
            self.verified_remapping = None;
            self.verified_target = None;
            return Err(GpuMigrationError::Snapshot(
                "missing verified payload during target restore".into(),
            ));
        };
        let Some(expected_remapping) = self.verified_remapping.take() else {
            self.phase = GpuTargetPhase::Aborted;
            self.verified_target = None;
            return Err(GpuMigrationError::Snapshot(
                "missing verified device remapping during target restore".into(),
            ));
        };
        let Some(expected_target) = self.verified_target.take() else {
            self.phase = GpuTargetPhase::Aborted;
            return Err(GpuMigrationError::Snapshot(
                "missing verified target capabilities during target restore".into(),
            ));
        };

        let proxy_caps = GpuTargetCapabilities {
            target_supports_gpu: true,
            target_gpus: target_proxy.assigned_gpus().to_vec(),
            target_gpu_class: expected_target.target_gpu_class.clone(),
        };
        let actual_remapping = match plan_gpu_migration_target(
            &payload.snapshot_image.hardware,
            Some(payload.source_vram_mib),
            &proxy_caps,
        ) {
            Ok(remapping) => remapping,
            Err(err) => {
                self.phase = GpuTargetPhase::Aborted;
                return Err(err);
            }
        };
        if target_proxy.assigned_gpus() != expected_target.target_gpus.as_slice()
            || actual_remapping != expected_remapping
        {
            self.phase = GpuTargetPhase::Aborted;
            return Err(GpuMigrationError::HardwareMismatch {
                reason: "target proxy assigned GPUs diverged from verified migration target capabilities".into(),
            });
        }

        match self.orchestrator.restore_from_snapshot(
            &payload.snapshot_image,
            target_proxy,
            target_process_ctrl,
            target_driver,
            custom_sink,
        ) {
            Ok(restore_report) => {
                self.phase = GpuTargetPhase::Restored;
                Ok(GpuMigrationRestoreReport {
                    move_id: payload.move_id,
                    placement_epoch: payload.placement_epoch,
                    source_worker_id: payload.source_worker_id,
                    pinned_ranges: payload.pinned_ranges,
                    restore_report,
                })
            }
            Err(err) => {
                self.phase = GpuTargetPhase::Aborted;
                Err(GpuMigrationError::from(err))
            }
        }
    }

    /// Abort a target-side migration before activation.
    pub fn abort(&mut self) -> Result<(), GpuMigrationError> {
        match self.phase {
            GpuTargetPhase::Idle | GpuTargetPhase::Verified => {
                self.phase = GpuTargetPhase::Aborted;
                self.verified_payload = None;
                self.verified_remapping = None;
                self.verified_target = None;
                Ok(())
            }
            GpuTargetPhase::Restored | GpuTargetPhase::Aborted => {
                Err(GpuMigrationError::InvalidTargetTransition {
                    from: self.phase,
                    to: GpuTargetPhase::Aborted,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nvidia::{GateState, GpuUuid, HostGpuConfig, MockNvidiaBroker};
    use crate::object_tree::{RmClientHandle, RmObjectHandle, RmObjectKind};
    use crate::passthrough::CapabilityMask;
    use crate::pinned::InMemoryExtentBacking;
    use crate::snapshot::{
        DeviceMappingFault, MockCudaCheckpointDriver, MockCudaProcessState,
        MockSandboxProcessControl, SnapshotConfig, TaskInfo,
    };

    const MIB: u64 = 1024 * 1024;

    fn test_gpu(minor: u32, uuid_byte: u8) -> HostGpuConfig {
        HostGpuConfig {
            host_minor: minor,
            host_gpu_id: 0x100 + minor,
            pci_domain: 0,
            pci_bus: 0x40 + minor as u8,
            pci_slot: 0,
            pci_function: 0,
            pci_vendor_id: 0x10DE,
            pci_device_id: 0x2330,
            model_name: "NVIDIA H100 80GB HBM3".into(),
            driver_version: "580.65.06".into(),
            uuid: GpuUuid([uuid_byte; 16]),
            total_vram_bytes: 80 * 1024 * MIB,
            mig_slice: None,
            guest_uuid: None,
            guest_pci: None,
        }
    }

    fn setup_prepared_source() -> (
        GpuMigrationSource,
        NvidiaProxy<MockNvidiaBroker>,
        InMemoryExtentBacking,
        PinnedExtentTracker,
        MockSandboxProcessControl,
        MockCudaCheckpointDriver,
    ) {
        let src_gpu = test_gpu(0, 0x11);
        let src_uuid = src_gpu.uuid;
        let src_proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![src_gpu.clone()]),
            vec![src_gpu],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let ctl = src_proxy.open_ctl(0).unwrap();
        let gpu0 = src_proxy.open_gpu(0, 0).unwrap();
        src_proxy.with_object_tree_mut(|tree| {
            let c = RmClientHandle(0xC100);
            let root = RmObjectHandle(0xC100);
            tree.create_client(c).unwrap();
            let dev = RmObjectHandle(0xC101);
            tree.alloc_object(
                c,
                root,
                dev,
                RmObjectKind::Device {
                    virtual_gpu_index: 0,
                },
            )
            .unwrap();
            tree.alloc_object(c, dev, RmObjectHandle(0xC102), RmObjectKind::ComputeContext)
                .unwrap();
            tree.alloc_object(
                c,
                dev,
                RmObjectHandle(0xC103),
                RmObjectKind::DeviceMemory { bytes: MIB },
            )
            .unwrap();
        });

        let backing = InMemoryExtentBacking::new();
        let pinned = PinnedExtentTracker::new();
        let mut ctrl = MockSandboxProcessControl::new(8 * MIB, 2 * MIB);
        ctrl.add_task(TaskInfo {
            tid: 100,
            tgid: 100,
            is_leader: true,
            open_device_fds: vec![ctl.guest_fd, gpu0.guest_fd],
        });
        let mut driver = MockCudaCheckpointDriver::new(true);
        driver.register_process(100, src_uuid, vec![0x42; MIB as usize], Some(102));

        let dst_gpu = test_gpu(2, 0x88);
        let dst_proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![dst_gpu.clone()]),
            vec![dst_gpu],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let target_caps = GpuTargetCapabilities {
            target_supports_gpu: true,
            target_gpus: dst_proxy.assigned_gpus().to_vec(),
            target_gpu_class: Some(gpu_class_for_assigned(&dst_proxy.assigned_gpus()[0])),
        };

        let mut source = GpuMigrationSource::new(
            901,
            1,
            10,
            GpuSnapshotOrchestrator::new(SnapshotConfig::default()),
        )
        .unwrap();
        source.prepare(&src_proxy, &pinned, &target_caps).unwrap();
        (source, src_proxy, backing, pinned, ctrl, driver)
    }

    #[test]
    fn post_snapshot_export_error_rolls_back_frozen_source_cleanly() {
        let (mut source, proxy, backing, pinned, mut ctrl, mut driver) = setup_prepared_source();

        let err = source
            .checkpoint_and_freeze_with_exporter(
                &proxy,
                &pinned,
                &backing,
                &mut ctrl,
                &mut driver,
                None,
                false,
                |_| {
                    Err(GpuMigrationError::PinnedRangeInvalid(
                        "injected post-snapshot pinned export failure".into(),
                    ))
                },
            )
            .unwrap_err();
        assert!(matches!(err, GpuMigrationError::PinnedRangeInvalid(_)));
        // take_snapshot did lock/checkpoint, then immediate rollback unfroze the sandbox!
        assert_eq!(driver.lock_call_count, 1);
        assert_eq!(source.phase(), GpuMigrationPhase::Prepared);
        assert!(source.frozen_image.is_none());
        assert!(!ctrl.is_world_stopped());
        assert_eq!(proxy.gate().state(), GateState::Open);
        assert_eq!(ctrl.memory_headroom_bytes(), 0);
        assert_eq!(
            driver.process_state(100),
            Some(MockCudaProcessState::Running)
        );
        assert_eq!(
            source
                .abort_and_resume_source(&proxy, &mut ctrl, &mut driver, None)
                .unwrap(),
            None
        );
        assert_eq!(source.phase(), GpuMigrationPhase::Aborted);
    }

    #[test]
    fn post_snapshot_export_error_with_failed_rollback_preserves_frozen_state_for_recovery() {
        let (mut source, proxy, backing, pinned, mut ctrl, mut driver) = setup_prepared_source();
        // Force the automatic rollback's restore_process call to fail once with a restore-thread fault.
        driver.inject_fault_during_restore = Some(DeviceMappingFault {
            tgid: 100,
            tid: 102,
            fault_addr: 0x1000,
        });

        let err = source
            .checkpoint_and_freeze_with_exporter(
                &proxy,
                &pinned,
                &backing,
                &mut ctrl,
                &mut driver,
                None,
                false,
                |_| {
                    Err(GpuMigrationError::PinnedRangeInvalid(
                        "injected post-snapshot pinned export failure".into(),
                    ))
                },
            )
            .unwrap_err();
        assert!(matches!(err, GpuMigrationError::PinnedRangeInvalid(_)));
        // Because automatic rollback failed, state must stay FrozenCheckpointed with
        // cached image, stopped world, and armed gate so caller can retry or terminate.
        assert_eq!(source.phase(), GpuMigrationPhase::FrozenCheckpointed);
        assert!(source.frozen_image.is_some());
        assert!(ctrl.is_world_stopped());
        assert_eq!(proxy.gate().state(), GateState::Armed);

        // Clear fault latch on ctrl and recover via abort_and_resume_source.
        let _ = ctrl.drain_device_mapping_faults();
        let report = source
            .abort_and_resume_source(&proxy, &mut ctrl, &mut driver, None)
            .unwrap()
            .expect("retry abort_and_resume_source should resume the frozen image");
        assert_eq!(report.restored_tgids, vec![100]);
        assert_eq!(source.phase(), GpuMigrationPhase::Aborted);
        assert!(!ctrl.is_world_stopped());
        assert_eq!(proxy.gate().state(), GateState::Open);
        assert_eq!(ctrl.memory_headroom_bytes(), 0);
        assert_eq!(
            driver.process_state(100),
            Some(MockCudaProcessState::Running)
        );
    }
}
