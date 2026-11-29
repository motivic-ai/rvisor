#![forbid(unsafe_code)]

//! Arm C: TiKV `raft` (`raft-rs` v0.7.0) sans-I/O `RawNode` driven over real
//! loopback TCP sockets, sharing the exact same `WalFile` and `ShardStateMachine`.

pub mod cluster;
pub mod node;
pub mod transport;
