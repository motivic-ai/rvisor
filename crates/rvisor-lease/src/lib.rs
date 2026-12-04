#![forbid(unsafe_code)]

//! Generalized distributed lease, lock, reentrant lock (`RLock`), read-write lock (`RWLock`),
//! fencing-token, and recall state machine shared across rvisor services (`rvisor-infra-data`
//! and `rvisor-warden-data`).
//!
//! # Architecture
//! - [`clock`]: Injectable [`Clock`], [`SystemClock`], and deterministic [`ManualClock`]
//!   re-exported from [`rvisor_common::clock`].
//! - [`LeaseEngine`]: Pure deterministic state machine driven solely by explicit `now_ms: u64`
//!   timestamps and [`LeaseCommand`] values (no internal wall clock), ready to plug directly into
//!   a WAL / Raft replicated state machine.
//! - [`codec`]: Versioned, bounded, little-endian binary codec for [`LeaseCommand`] and canonical
//!   [`LeaseEngine`] snapshots preserving fencing history across restarts and Raft snapshot installs.

/// Injectable wall-clock abstraction re-exported from [`rvisor_common::clock`].
pub mod clock {
    pub use rvisor_common::clock::{Clock, ManualClock, SystemClock};
}
pub mod codec;
mod engine;
mod hash;
mod types;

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
