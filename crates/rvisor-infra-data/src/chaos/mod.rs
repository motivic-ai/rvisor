//! Deterministic seeded chaos fault-injection hooks and self-contained chaos runner.
//!
//! Designed so both `rvisor-infra-data`'s own integration suite and `control`'s repo-wide
//! `cargo xtask chaos --seed <N>` harness can drive chaos directly via:
//!
//! ```no_run
//! use rvisor_infra_data::chaos::{ChaosRunConfig, run_seeded_chaos};
//!
//! let report = run_seeded_chaos(ChaosRunConfig::for_seed(42)).expect("chaos run passed");
//! assert_eq!(report.seed, 42);
//! ```

pub mod clock;
pub mod faults;
pub mod log;
pub mod network;
pub mod rng;
pub mod runner;

#[cfg(test)]
mod chaos_test;

pub use clock::SkewedClock;
pub use faults::{
    ChaosFaultConfig, DEFAULT_MAX_FAULT_EVENTS, FaultController, FaultEvent, FaultKind,
    PacketAction,
};
pub use log::FaultInjectingDataLog;
pub use network::ChaosNetworkProxy;
pub use rng::ChaosRng;
pub use runner::{ChaosRunConfig, ChaosRunReport, run_seeded_chaos};
