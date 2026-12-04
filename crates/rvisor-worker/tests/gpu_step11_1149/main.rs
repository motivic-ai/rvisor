#![forbid(unsafe_code)]

//! Step 11 GPU Worker Wiring integration tests (issue #1149, Items 1 & 2).
//!
//! All tests are self-contained and deterministic (no root, real GPUs, or eBPF
//! required): they use synthetic sysfs roots, mock `DeviceCgroupFactory`,
//! ephemeral `127.0.0.1:0` sockets, unique temporary directories cleaned up on
//! drop, and explicit RAII child/broker teardown guards.

mod broker_e2e;
mod harness;
mod inventory_and_flags;
#[cfg(target_os = "linux")]
mod linux_scrub;
