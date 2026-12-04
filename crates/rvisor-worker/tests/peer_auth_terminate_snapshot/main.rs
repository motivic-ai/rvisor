#![forbid(unsafe_code)]

//! End-to-end tests for Issue #419: peer authentication of direct `TerminateRequest` and
//! `SnapshotRequest` frames on `rvisor-worker`'s `--listen` port.

mod exec_auth;
mod harness;
mod terminate_snapshot_auth;

#[test]
fn peer_auth_mock_warden_helper() {
    harness::run_mock_warden_helper();
}
