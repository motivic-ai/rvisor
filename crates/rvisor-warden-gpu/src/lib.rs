#![forbid(unsafe_code)]

//! Safe GPU passthrough framework, generated NVIDIA open-kernel-module ABI
//! tables, RM object dependency tree, pinned-extent tracker, NVIDIA device &
//! MIG virtualization, snapshot/restore orchestrator, GPU live migration
//! coordinator, and GPU scrub/health-check lifecycle engine.
//!
//! This crate is strictly `#![forbid(unsafe_code)]`. All low-level host OS
//! device descriptors, shared memory arenas, and ioctl syscalls sit behind the
//! [`passthrough::BrokerTransport`] boundary implemented by `rvisor-warden-gpuio`.
//!
//! `broker_transport` (`GpuioBrokerTransport`) is compiled on `target_os = "linux"`,
//! matching the Linux-only `rvisor-warden-gpuio` runtime. All protocol, ABI, proxy,
//! object-tree, pinned-extent, snapshot, migration, and scrub modules are
//! platform-independent.

pub mod abi;
#[cfg(target_os = "linux")]
pub mod broker_transport;
pub mod chardev;
mod chardev_handover;
pub mod cuda_checkpoint;
pub mod driver_layer;
pub mod dxg;
pub mod inventory;
pub mod mig;
pub mod migration;
pub mod nvidia;
pub mod object_tree;
pub mod passthrough;
pub mod pinned;
pub mod sandbox;
pub mod scrub;
pub mod snapshot;
pub mod topology;
