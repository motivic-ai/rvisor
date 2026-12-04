#![forbid(unsafe_code)]

//! Deterministic integration tests for scheduler reliability issues:
//! - Issue #523: Retry scheduler-written exits when the log transiently refuses them.
//! - Issue #521: Expiring worker exclusions, early capacity-telemetry clearing, and
//!   bounded all-workers-excluded failure timeout.
//! - Issue #520: Restarted scheduler reloads `Placed` jobs from the log; worker rejoin
//!   with a lost journal reconciles stale placements cleanly.
//! - Issue #522: `RefusalReason::Tombstoned` ends placement permanently (`ExitReason::Killed`
//!   when unexpired, `ExitReason::Failed` when expired) without re-placing on another worker.

mod exit_retries;
mod harness;
mod restart_reconciliation;
mod tombstoned_spawn;
mod worker_exclusions;
