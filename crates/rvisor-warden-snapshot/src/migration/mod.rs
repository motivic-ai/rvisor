#![forbid(unsafe_code)]

//! M11 Live-Migration Kernel Prep:
//! - L1 transient peer-range migration manifests (`RVMG` wire codec)
//! - Chained-move peer-range residue tracker (`PeerResidueTracker`, `ResiduePullGuard`)
//! - L3 pre-copy background pass controller (`PreCopyPolicy`, `DirtySource`, `PeerRangePusher`, `PreCopySession`)
//! - L1 live-migration handover state machine with intent, monotonic placement epochs,
//!   lease/leader fencing, `CommitReceived` ack, and crash-injection hooks
//!   (`MigrationTransport`, `InMemoryMigrationTransport`, `SourceMigrationDriver`,
//!   `TargetMigrationDriver`, `MigrationCrashPoint`).

use rvisor_kernel_frames::PAGE_SIZE;

mod driver;
mod fence;
mod manifest;
mod precopy;
mod residue;
mod wire;

pub use driver::{
    SourceMigrationCallbacks, SourceMigrationDriver, SourceMigrationOutcome,
    TargetMigrationCallbacks, TargetMigrationDriver, TargetMigrationOutcome,
};
pub use fence::{
    CommitEpochGuard, MigrationError, MigrationFenceAuthority, MigrationLeaseFence, MigrationPhase,
};
pub use manifest::{
    GuestPageRange, PeerRangeDescriptor, TransientMigrationManifest, canonicalize_guest_ranges,
};
pub use precopy::{
    DirtySource, PeerRangePusher, PreCopyPolicy, PreCopyRoundStats, PreCopySession, PreCopyStats,
    PreCopyStopReason,
};
pub use residue::{PeerResidueTracker, ReleasedPeer, ResiduePullGuard};
pub use wire::{
    InMemoryMigrationTransport, MigrationCrashInjector, MigrationCrashPoint, MigrationMessage,
    MigrationTransport,
};

/// Binary magic header for transient migration manifests (`"RVMG"`).
pub const MIGRATION_MANIFEST_MAGIC: [u8; 4] = rvisor_protocol::magic::MIGRATION_MANIFEST_MAGIC;

/// Current wire version for transient migration manifests.
pub const MIGRATION_MANIFEST_VERSION: u16 = 1;

/// Binary magic header for L1 migration control wire messages (`"RVMW"`).
pub const MIGRATION_WIRE_MAGIC: [u8; 4] = rvisor_protocol::magic::MIGRATION_WIRE_MAGIC;

/// Current wire protocol version for L1 migration control messages.
pub const MIGRATION_WIRE_VERSION: u16 = 1;

/// Maximum number of [`PeerRangeDescriptor`] entries permitted in one transient manifest.
pub const MAX_PEER_RANGES: usize = 65_536;

/// Maximum number of pinned [`GuestPageRange`] entries permitted in one transient manifest.
pub const MAX_PINNED_RANGES: usize = 16_384;

/// Maximum encoded byte length of a [`TransientMigrationManifest`] (16 MiB).
pub const MAX_MIGRATION_MANIFEST_BYTES: usize = 16 * 1024 * 1024;

/// Maximum encoded byte length of a single L1 [`MigrationMessage`] frame (16 MiB).
pub const MAX_MIGRATION_FRAME_BYTES: usize = 16 * 1024 * 1024;

pub(super) const MAX_REASON_BYTES: usize = 4096;
pub(super) const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;
