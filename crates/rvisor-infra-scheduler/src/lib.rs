#![forbid(unsafe_code)]

//! Scheduler host, built-in filter stages, and 1-RTT worker join (`rvisor-infra-scheduler` v0).
//!
//! Supports both:
//! - **Embedded colocated log mode** (default when `--log` is omitted): opens a
//!   durable [`rvisor_infra_log::ShardLog`] wrapped in [`rvisor_infra_log::SharedShardLog`]
//!   and multiplexes worker (`"RVSP"`) and log client (`"RVSC"`) connections on `--listen`.
//! - **Standalone log mode** (`--log <host:port>`): connects to an external
//!   `rvisor-infra-log` server over `"RVSC"` while serving workers (`"RVSP"`) on `--listen`.

pub mod filter;
mod log_handle;
mod scheduler;
pub mod wire;

pub use filter::{
    FilterReject, MIN_ARM64_USER_VA_BITS, MIN_X86_64_USER_VA_BITS, PlacementCandidate,
    REQUIRED_PAGE_SIZE_BYTES, check_host_guardrails, filter_candidate, select_worker,
};
pub use scheduler::{
    CancelPlacementOutcome, DEFAULT_FENCE_MARGIN_MS, DEFAULT_LEASE_DURATION_MS,
    DEFAULT_MAX_CONNECTIONS, DEFAULT_TELEMETRY_INTERVAL_MS, LogMode, MAX_LEASE_DURATION_MS,
    MAX_SPAWN_BATCH_ITEMS, SchedulerConfig, SchedulerServer,
};
