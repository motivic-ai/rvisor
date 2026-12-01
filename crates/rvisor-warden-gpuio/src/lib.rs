//! Per-sandbox GPU device broker (`rvisor-warden-gpuio`).
//!
//! Holds host device descriptors, a fixed-address `memfd`-backed shared parameter arena,
//! latched edge-triggered `epoll` readiness, and a bounded blocking-ioctl worker pool
//! across zero-downtime warden upgrades.
//!
//! ## Design Highlights
//!
//! - **Zero driver ABI knowledge in the broker:** The broker server itself contains no vendor
//!   struct layouts, ioctl allowlists, or driver version tables. It executes only raw, versioned
//!   broker operations on host descriptors and validated offsets inside the shared parameter arena.
//!   (Host-side inventory probing in [`nv_query`] lives in a separate standalone helper module
//!   used by host discovery, never by the broker server.)
//! - **Benchmark-driven hybrid transport (see `BENCHMARKS.md`):**
//!   - Hot-path `Ioctl`: Per-epoch lock-free Vyukov SHM ring (`memfd`) + cross-process
//!     Linux `futex` + fixed-address shared `memfd` parameter arena (zero-copy payload).
//!   - Control plane & FD passing: Fixed-layout versioned binary frames (`N` and `N - 1`)
//!     over `AF_UNIX` `SOCK_STREAM` with `SCM_RIGHTS`.
//! - **Two-phase live warden upgrade & last-detach teardown:**
//!   - `Standby` wardens may inspect state (`GetState`, `Ping`, `ExportFd`), receive no
//!     SHM ioctl ring before commit, and are rejected with [`BrokerError::StandbyRestricted`]
//!     on any mutating call before `CommitActive`.
//!   - `CommitActive` atomically increments the broker epoch, revokes the previous active
//!     warden's SHM ring, demotes the old warden, and grants a fresh SHM ring to the newly
//!     promoted `Active` warden. All open descriptors, arena contents, and latched poll
//!     events survive intact.
//!   - The broker exits cleanly and closes all host descriptors as soon as the last attached
//!     warden (`Active` or `Standby`) detaches or disconnects abruptly.
//!
//! ## Platform Support
//!
//! The broker runtime (`arena`, `client`, `poll`, `ring`, `server`, and the `sys`/`uds`
//! backends) relies on Linux-specific primitives (`memfd_create` with seals, `MAP_FIXED_NOREPLACE`,
//! cross-process `SYS_futex`, `eventfd`, `epoll`, `MSG_CMSG_CLOEXEC`) and is compiled only on
//! `target_os = "linux"`. On other platforms (such as macOS development hosts), the wire
//! [`protocol`], [`error`], [`BrokerConfig`], and [`cli`] modules still compile so workspace
//! checks succeed, while [`run_broker`] returns `ENOSYS` and [`run_broker_cli`] exits with status
//! `1` after CLI parsing.

#[cfg(target_os = "linux")]
pub mod arena;
pub mod checkpoint_caller;
pub mod checkpoint_helper;
pub mod cli;
#[cfg(target_os = "linux")]
pub mod client;
pub mod cuda_checkpoint;
#[cfg(target_os = "linux")]
pub mod devcgroup;
#[cfg(target_os = "linux")]
pub mod device_view;
pub mod error;
pub mod nv_query;
#[cfg(target_os = "linux")]
pub mod poll;
pub mod protocol;
#[cfg(target_os = "linux")]
pub mod ring;
#[cfg(target_os = "linux")]
pub mod server;
#[cfg(target_os = "linux")]
mod sys;
#[cfg(target_os = "linux")]
mod uds;

#[cfg(target_os = "linux")]
pub use arena::{ARENA_SLOT_ALIGN, ArenaLease, MIN_ARENA_SIZE, SharedArena};
pub use cli::{BrokerConfig, CliOptions, USAGE, parse_cli_args, run_broker, run_broker_cli};
#[cfg(target_os = "linux")]
pub use client::BrokerClient;
pub use cuda_checkpoint::{
    CuCheckpointCheckpointArgs, CuCheckpointGpuPair, CuCheckpointLockArgs, CuCheckpointRestoreArgs,
    CuCheckpointState, CuCheckpointUnlockArgs, CudaCheckpointError, LibcudaCheckpoint,
};
#[cfg(target_os = "linux")]
pub use devcgroup::{
    ACCESS_MKNOD, ACCESS_READ, ACCESS_WRITE, DeviceCgroup, DeviceRule, current_cgroup_dir,
};
#[cfg(target_os = "linux")]
pub use device_view::DeviceMemoryView;
pub use error::{BrokerError, BrokerErrorCode, Result};
pub use protocol::{
    AttachReply, AttachRole, BROKER_MAGIC, BrokerFd, BrokerFdInfo, BrokerStateSnapshot,
    CommitReply, DEFAULT_ARENA_BASE, DEFAULT_ARENA_SIZE, DEFAULT_MAX_IOCTL_PARAM_LEN,
    DEFAULT_WORKER_COUNT, FdKind, FrameHeader, IOCTL_FLAG_PATCHED, IoctlPatch, IoctlPatchKind,
    IoctlResult, MAP_TRANSIENT_SCATTER_MIN_VERSION, MAX_CONTROL_PAYLOAD_LEN, MAX_IOCTL_PATCHES,
    MAX_PATCH_OFFSET, MAX_TRANSIENT_SCATTER_RUNS, MIN_SUPPORTED_PROTOCOL_VERSION,
    PATCHES_PROTOCOL_VERSION, POLL_NOTIFIER_MIN_VERSION, PROTOCOL_VERSION, PollLatchResult,
    Request, Response, TransientMapInfo, TransientMappingId, TransientScatterRun, WardenRole,
    is_supported_version, negotiate_version,
};
#[cfg(target_os = "linux")]
pub use ring::{IOCTL_RING_CAPACITY, IoctlJobRequest, IoctlRing};
#[cfg(target_os = "linux")]
pub use server::{
    BrokerServer, BrokerShutdownHandle, FnExecutor, IoctlExecutor, RealIoctlExecutor,
};
