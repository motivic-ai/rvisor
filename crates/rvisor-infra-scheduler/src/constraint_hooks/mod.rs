//! Built-in Netfilter placement policy hooks bridging [`crate::hook_chain::HookChain`],
//! [`crate::bursting::WorkerCapacityLedger`], and `rvisor-infra-ami` (`MachineRegistry`,
//! `VersionRolloutWindow`, `BinaryVersion`) for `#687` & `#794`.
//!
//! All hooks are pure, deterministic, allocation-free on the hot evaluation
//! path, and free of `unsafe` code (`#![forbid(unsafe_code)]`).

mod chain;
mod index;
mod isolation;
mod placement;

pub use chain::{ProductionPlacementConfig, build_production_placement_chain};
pub use index::{WorkerHardwareIndex, WorkerPlacementMeta, perf_score_to_milli};
pub use isolation::{AmiRolloutVersionHook, SensitiveNumaPoolHook};
pub use placement::{GpuAffinityScarcityHook, MachinePerfTierHook, RegionLocalityHook};
