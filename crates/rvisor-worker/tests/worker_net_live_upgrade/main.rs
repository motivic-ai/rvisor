#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! End-to-end integration tests for `rvisor-worker` live self-upgrade (`U5`) wired to
//! `StandbySwitch` (`WorkerNet` / `StandbyWorkerNet` + `WorkerUpgradeCoordinator`).
//!
//! Verifies:
//! 1. Full two-phase worker + switch handover over `AF_UNIX` `SCM_RIGHTS` with an established
//!    IPv6 TCP stream between two live sandboxes: zero dropped bytes, zero TCP resets, lease
//!    renewal on the new worker, and clean egress-block return + ring close on `detach()`.
//! 2. Atomic rollback on `HandoverAck::Rejected`: standby aborts with zero SHM writes, active
//!    rolls back to `Active` without stopping its switch, and the live TCP stream continues
//!    uninterrupted.
//! 3. Fail-closed rejection on mismatched `tunnel_key` during Phase 1 switch prepare: standby
//!    returns `SwitchUpgradeError::AuthFailed`, rejects handover, active rolls back cleanly to
//!    `Active`, and the live TCP stream continues uninterrupted.

mod edge_ingress;
mod handover_commit_and_policy;
mod handover_rollback_and_timeouts;
mod harness;
