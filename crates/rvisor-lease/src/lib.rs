#![forbid(unsafe_code)]

//! Generalized distributed lease, lock, reentrant lock (`RLock`), read-write lock (`RWLock`),
//! fencing-token, and recall state machine shared across rvisor services (`rvisor-infra-data`,
//! `rvisor-infra-volume`, and `rvisor-warden-data`).

pub use rvisor_protocol::{LeaderTerm, WireError};

/// Monotonically increasing fencing token issued on each new lease/lock grant.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct FencingToken(pub u64);
