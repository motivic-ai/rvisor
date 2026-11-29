#![forbid(unsafe_code)]

//! Core kernel traits and shared types for rvisor.
//!
//! This crate sits below `rvisor-kernel-table` and `rvisor-kernel-frames` in
//! the kernel dependency graph so that every kernel crate (`abi` through `sys`)
//! can reach the host exclusively through [`Host`] (Rule H1) and speak the
//! object-safe [`Platform`] contract without creating crate dependency cycles.

pub mod host;
pub mod kind;
pub mod lock_level;
pub mod platform;

pub use host::{Host, HostError, HostInitError, HostRegion, RegionId, host, init_host, try_host};
#[cfg(any(test, feature = "test-host"))]
pub use host::{ScopedHostGuard, enter_scoped_host, with_scoped_host};
pub use kind::ObjectKind;
pub use lock_level::LockLevel;
pub use platform::{
    Access, CacheMode, DeviceRange, DirtyFrames, DirtyRange, Exit, ExtentRun, GuestRange,
    MapSource, Platform, PlatformCaps, PlatformError, Prot, SignalInfo, SpaceId, VcpuConfig,
    VcpuId,
};
