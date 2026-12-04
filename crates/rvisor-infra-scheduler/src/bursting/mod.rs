//! Sans-I/O two-ledger bursting scheduler core, rich job placement constraints,
//! NUMA-isolated `sensitive` worker pool enforcement, core-owned raw observation
//! ring buffer with exponentially-decaying peak-hold [`UsageEstimator`], and
//! tier-weighted [`WorkerOomCore`] (`#687` Sections 4 & 5).
//!
//! All state transitions and decisions are pure, deterministic, and free of I/O
//! or `unsafe` code so discrete-event simulation (DES) replay is bit-identical.

mod constraints;
mod estimator;
mod ledger;
mod oom;

pub use constraints::{
    BPS_SCALE, ConstraintError, DEFAULT_DISK_MIB, DEFAULT_MAX_OBSERVATIONS,
    JobPlacementConstraints, MIN_RAM_MIB, MIN_VCPUS_MILLIS,
};
pub use estimator::{
    EqPeakHoldEstimator, ObservationRing, TrackedJobUsage, UsageEstimate, UsageEstimator,
    UsageObservation,
};
pub use ledger::{
    FeasibilityReject, WorkerCapacityLedger, WorkerHardwareProfile, WorkerLedgerSnapshot,
};
pub use oom::{
    OomCandidate, OomContext, OomEvictionDecision, OomPolicyConfig, WorkerOomCore,
    is_oom_eviction_allowed,
};
