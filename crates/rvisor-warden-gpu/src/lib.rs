#![forbid(unsafe_code)]

//! Safe GPU passthrough framework, RM object dependency tree, pinned-extent
//! tracker, NVIDIA device & MIG virtualization, snapshot/restore orchestrator,
//! and GPU scrub/health-check lifecycle engine.
//!
//! This crate is strictly `#![forbid(unsafe_code)]`. All low-level host OS
//! device descriptors, shared memory arenas, and ioctl syscalls sit behind the
//! [`passthrough::BrokerTransport`] boundary implemented by `rvisor-warden-gpuio`.

pub mod nvidia;
pub mod object_tree;
pub mod passthrough;
pub mod pinned;
pub mod scrub;
pub mod snapshot;
