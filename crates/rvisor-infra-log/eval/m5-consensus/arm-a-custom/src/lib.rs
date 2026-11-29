#![forbid(unsafe_code)]

//! Arm A: Lightweight custom batched Multi-Raft consensus library in pure Rust
//! (`#![forbid(unsafe_code)]`, zero external dependencies).
//!
//! Designed to be shared directly by request-log shards (M5 C1), worker
//! membership (M5 C0), and shared volume metadata (M9).

pub mod cluster;
pub mod node;
pub mod transport;
pub mod wire;
