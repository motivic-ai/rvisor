#![forbid(unsafe_code)]

//! Real 3-node Raft cluster and `"RVMB"` TCP RPC integration tests for M5 Package C0
//! (`rvisor-infra-membership`).
//!
//! Uses ephemeral loopback sockets (`127.0.0.1:0`), unique PID+counter temp dirs
//! cleaned on drop, and RAII cluster teardown so every test is isolated on shared hosts.

mod harness;
mod leases_and_fencing;
mod lifecycle_and_failover;
mod replication_and_regions;
mod rpc_hardening_and_streams;
mod snapshots;
