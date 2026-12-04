//! Deterministic Discrete-Event Simulation (DES) backtester for regional fleet autoscaling.
//!
//! Executes the exact compiled sans-I/O [`crate::fleet_core::AutoscalerCore`] over a
//! single-threaded, seed-driven discrete-event loop with zero wall-clock or OS randomness
//! (`SplitMix64`), simulating cloud provisioning latencies, per-AZ/class stockouts with
//! cooldown, spot reclaim storms, region blackouts, job arrivals/queues/completions, and
//! A/B policy comparison.

mod cloud_sim;
mod engine;
mod rng;
mod scenario;
mod scorecard;

pub use engine::DesSimulator;
pub use rng::SplitMix64;
pub use scenario::{
    InstanceClassProfile, LatencyRange, SimCloudProfile, TraceEvent, TraceEventKind,
    WorkloadScenario,
};
pub use scorecard::{DesScorecard, PolicyComparison, compare_policies};
