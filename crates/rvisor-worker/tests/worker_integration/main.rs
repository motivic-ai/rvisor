#![forbid(unsafe_code)]

//! Black-box integration tests for Package N4 (`rvisor-worker` bundle) using a
//! self-reexecing fake warden helper speaking real `RuntimeControlMessage` frames
//! over Unix domain sockets.

mod fencing_and_outbox;
mod harness;
mod idempotency;
mod journal_dirs;
mod lifecycle;
mod personalities_and_join;
mod restart_reattach;

#[test]
fn fake_warden_helper_mode() {
    harness::fake_warden_helper_mode();
}
