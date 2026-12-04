#![forbid(unsafe_code)]

//! Comprehensive integration tests for M5 Packages C3 & C4 (`rvisor-infra-scheduler`):
//! - The generated built-in filter stages (`page_size`, `va_width`, `draining`,
//!   `shape_class`, `job_tier`, `capacity`, `vivid`) + mixed-tier `OnDemand` non-visibility
//! - Per-shard watermark reservation reconciliation under out-of-order telemetry
//! - Sticky restore affinity cascade (`worker -> VPC -> AZ -> region`, M5 Demo 5) + region pin + seeded tie-breaking
//! - Live atomic `pack` <-> `spread` plugin swap on `SchedulerServer` and under concurrent load
//! - Parallel shadow mode agreement/diff metrics & hostile-shadow isolation
//! - Deterministic batch recording, binary serialization, offline replay, and decision-trace schema
//! - Hostile Wasm plugin containment (infinite loop `OutOfFuel`, OOM `StoreLimits`, filter bypass, capacity over-commit)

#[path = "../../stage_codegen.rs"]
mod stage_codegen;

mod harness;
mod plugin_host;
mod stages_and_affinity;
mod telemetry_and_rejoin;
mod wasm_isolation;
