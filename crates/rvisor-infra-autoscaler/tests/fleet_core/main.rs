#![forbid(unsafe_code)]

//! Integration tests for #687 Sections 2, 3, and 5:
//! - Explicit lifecycle state machines (`state_machine`)
//! - Generic hyperscaler `CloudDriver`, `SimulatedCloudDriver`, and `BareMetalReservationDriver` (`fleet_cloud`)
//! - Singleton active-passive lease guard, startup reconciliation, twofold demand, quotas-first
//!   launch choice, cordon invariants, and deterministic replay (`fleet_core`).

mod harness;

mod bare_metal_and_replay;
mod scaling_and_draining;
mod state_machines_and_fencing;
