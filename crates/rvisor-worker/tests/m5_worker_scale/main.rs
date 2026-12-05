#![forbid(unsafe_code)]

//! Comprehensive integration tests for M5 Package C6 (`rvisor-worker` at scale):
//! - Wire v1 (`N-1`) vs v2 (`N`) protocol negotiation
//! - Periodic `TelemetryBatch` with monotonic sorted per-shard `ShardWatermark`s
//! - Monotonic lease renewal forwarding `RuntimeControlMessage::RenewLease` to real
//!   `rvisor-warden-control::WardenControlServer` instances
//! - Self-fencing on lease renewal refusal and on control-plane partition expiry
//! - Spot exposure budget enforcement & `SnapshotRequest`/`SnapshotResponse` fencing
//! - Loopback IMDSv2 server driving rebalance cordon and reclaim immediate telemetry
//! - Pre-started `WardenPool` acquire, async replenishment, and zero-leak cleanup

mod harness;
mod imds_and_pool;
mod lease_renewal;
mod protocol_telemetry;
mod reattach_rejoin;
mod self_fence;
mod snapshots_and_exposure;
mod spec_validation;

#[test]
fn m5_warden_helper_mode() {
    harness::run_m5_warden_helper_mode();
}
