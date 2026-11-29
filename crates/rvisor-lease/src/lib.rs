#![forbid(unsafe_code)]

//! Generalized distributed lease, lock, reentrant lock (`RLock`), read-write lock (`RWLock`),
//! fencing-token, and recall state machine shared across rvisor services (`rvisor-infra-data`,
//! `rvisor-infra-volume`, and `rvisor-warden-data`).
//!
//! # Architecture
//! - [`clock`]: Injectable [`Clock`], [`SystemClock`], and deterministic [`ManualClock`].
//! - [`LeaseEngine`]: Pure deterministic state machine driven solely by explicit `now_ms: u64`
//!   timestamps and [`LeaseCommand`] values (no internal wall clock), ready to plug directly into
//!   a WAL / Raft replicated state machine.
//! - [`codec`]: Versioned, bounded, little-endian binary codec for [`LeaseCommand`] and canonical
//!   [`LeaseEngine`] snapshots preserving fencing history across restarts and Raft snapshot installs.
//! - [`volume`]: [`VolumeLeaseAdapter`] showing how `(volume_id, inode)` and [`JobId`] keys map
//!   cleanly onto [`LeaseEngine`] without duplicating recall/pause/leader-grace logic.

pub mod clock;
pub mod codec;
mod engine;
mod hash;
mod types;
pub mod volume;

pub use clock::{Clock, ManualClock, SystemClock};
pub use codec::{
    CODEC_VERSION, COMMAND_MAGIC, MIN_CODEC_VERSION, SNAPSHOT_MAGIC, decode_command,
    decode_snapshot, encode_command, encode_snapshot, is_supported_codec_version,
};
pub use engine::LeaseEngine;
pub use rvisor_protocol::{JobId, LeaderTerm, WireError};
pub use types::{
    AcquireOutcome, FencingToken, LeaseCheckError, LeaseCheckOk, LeaseCommand, LeaseConfig,
    LeaseError, LeaseEvent, LeaseGrant, LeaseMode, MAX_KEY_LEN, RecallNotice, RecallState,
    ReleaseOutcome, RevokeReason, RevokedLease,
};
pub use volume::{VolumeLeaseAdapter, VolumeResourceKey};
