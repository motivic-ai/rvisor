#![forbid(unsafe_code)]

//! Benchmark harness, null worker, load generator, and join/drain scoreboards.

pub mod join;

pub use join::{JoinPhase, JoinReport, JoinTarget, PhaseStatus};
