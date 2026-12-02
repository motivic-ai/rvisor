#![forbid(unsafe_code)]

//! Smoke test exercising the multi-host Raft vs NATS harness in `benches/multihost.rs`.

#[allow(dead_code)]
#[path = "../benches/multihost.rs"]
mod multihost;

#[test]
fn multihost_smoke() {
    multihost::run_smoke();
}
