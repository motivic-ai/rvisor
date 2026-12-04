//! Structured error types and stable control-protocol error codes for `rvisor-warden`.

use std::fmt;
use std::io;

use rvisor_blob::BlobError;
use rvisor_image::ImageError;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::{HostError, PlatformError};
use rvisor_kernel_mm::MmError;
use rvisor_kernel_sys::{ElfLoadError, RunLoopError};
use rvisor_warden_control::{CgroupError, ControlError};
use rvisor_warden_snapshot::SnapshotError;

/// Stable negative error codes emitted in `WardenControlMessage::Error` by `rvisor-warden`.
///
/// Kept disjoint from `rvisor_warden_control::error_codes` (`-1..=-7`).
pub mod warden_error_codes {
    /// Failed to open the blob store or load/verify a required blob.
    pub const BLOB_LOAD_FAILED: i32 = -10;
    /// Failed to resolve an executable ELF from a `ColdBootSpec` or `RVIM` image index.
    pub const IMAGE_RESOLVE_FAILED: i32 = -11;
    /// No native guest execution platform backend exists for this host OS/architecture.
    pub const UNSUPPORTED_PLATFORM: i32 = -12;
    /// Failed to parse or map the guest static ELF64 binary into the guest address space.
    pub const ELF_LOAD_FAILED: i32 = -13;
    /// Failed to initialize kernel tables, address space, vCPU, or host resources.
    pub const RUNTIME_INIT_FAILED: i32 = -14;
    /// Internal runtime or thread-spawning failure.
    pub const INTERNAL_ERROR: i32 = -15;
    /// Live snapshot capture or restore failure (`rvisor-warden-snapshot`).
    pub const SNAPSHOT_FAILED: i32 = -16;
    /// The GPUs given to a start from a manifest do not match the snapshot's.
    pub const GPU_HARDWARE_MISMATCH: i32 = -17;
}

/// Errors produced by `rvisor-warden` CLI parsing, blob/image resolution, and guest execution.
#[derive(Debug)]
pub enum WardenError {
    /// Invalid CLI arguments.
    Cli(String),
    /// Filesystem or socket I/O error with human-readable context.
    Io {
        context: &'static str,
        source: io::Error,
    },
    /// Control socket server or exit journal error.
    Control(ControlError),
    /// Blob store read, verification, or `ColdBootSpec` decode error.
    Blob(BlobError),
    /// `RVIM` image index decode or traversal error.
    Image(ImageError),
    /// Executable resolution error inside a `ColdBootSpec` or `RVIM` image.
    ImageResolve(String),
    /// Current host OS/architecture has no supported native guest execution backend.
    UnsupportedPlatform {
        os: &'static str,
        arch: &'static str,
        detail: &'static str,
    },
    /// Host OS boundary error (`rvisor-kernel-core::Host`).
    Host(HostError),
    /// Platform backend error (`rvisor-kernel-core::Platform`).
    Platform(PlatformError),
    /// Guest virtual memory manager error (`rvisor-kernel-mm`).
    Mm(MmError),
    /// Sandbox VFS assembly error (`rvisor-kernel-fs`).
    Fs { context: String, errno: Errno },
    /// Static ELF64 loader error (`rvisor-kernel-sys`).
    Elf(ElfLoadError),
    /// Unrecoverable error while driving `run_task_loop`.
    RunLoop(RunLoopError),
    /// Live snapshot capture or restore error (`rvisor-warden-snapshot`).
    Snapshot(SnapshotError),
    /// Attempted to snapshot a sandbox whose guest task has already exited.
    SandboxExited,
    /// Failed to spawn a warden worker thread.
    ThreadSpawn(io::Error),
    /// Unexpected internal error.
    Internal(String),
    /// The sandbox's GPUs could not be set up; the guest was not started.
    Gpu(String),
    /// The GPUs given to a start from a manifest do not match the snapshot's.
    GpuHardwareMismatch(String),
    /// Host nested cgroup v2 discovery or snapshot error.
    Cgroup(CgroupError),
    /// Shared volume mount, relay, or final publish error.
    Volume(String),
}

impl WardenError {
    /// Map this error to a stable negative code for `WardenControlMessage::Error`.
    pub const fn error_code(&self) -> i32 {
        match self {
            Self::Blob(_) => warden_error_codes::BLOB_LOAD_FAILED,
            Self::Image(_) | Self::ImageResolve(_) => warden_error_codes::IMAGE_RESOLVE_FAILED,
            Self::UnsupportedPlatform { .. } => warden_error_codes::UNSUPPORTED_PLATFORM,
            Self::Elf(_) => warden_error_codes::ELF_LOAD_FAILED,
            Self::Host(_)
            | Self::Platform(_)
            | Self::Mm(_)
            | Self::Fs { .. }
            | Self::Gpu(_)
            | Self::Cgroup(_)
            | Self::Volume(_) => warden_error_codes::RUNTIME_INIT_FAILED,
            Self::Snapshot(_)
            | Self::SandboxExited
            | Self::Control(ControlError::IncompatibleBuild { .. }) => {
                warden_error_codes::SNAPSHOT_FAILED
            }
            Self::Cli(_)
            | Self::Io { .. }
            | Self::Control(_)
            | Self::RunLoop(_)
            | Self::ThreadSpawn(_)
            | Self::Internal(_) => warden_error_codes::INTERNAL_ERROR,
            Self::GpuHardwareMismatch(_) => warden_error_codes::GPU_HARDWARE_MISMATCH,
        }
    }
}

impl fmt::Display for WardenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cli(msg) => write!(f, "{msg}"),
            Self::Io { context, source } => write!(f, "{context}: {source}"),
            Self::Control(err) => write!(f, "control error: {err}"),
            Self::Blob(err) => write!(f, "blob error: {err}"),
            Self::Image(err) => write!(f, "image error: {err}"),
            Self::ImageResolve(msg) => write!(f, "image resolution error: {msg}"),
            Self::UnsupportedPlatform { os, arch, detail } => {
                write!(
                    f,
                    "no native guest execution platform backend on {os}/{arch}: {detail}"
                )
            }
            Self::Host(err) => write!(f, "host error: {err:?}"),
            Self::Platform(err) => write!(f, "platform error: {err}"),
            Self::Mm(err) => write!(f, "memory manager error: {err}"),
            Self::Fs { context, errno } => write!(f, "filesystem error: {context}: {errno:?}"),
            Self::Elf(err) => write!(f, "ELF load error: {err}"),
            Self::RunLoop(err) => write!(f, "guest run loop error: {err}"),
            Self::Snapshot(err) => write!(f, "snapshot error: {err}"),
            Self::SandboxExited => write!(f, "sandbox has already exited"),
            Self::ThreadSpawn(err) => write!(f, "failed to spawn thread: {err}"),
            Self::Internal(msg) => write!(f, "internal error: {msg}"),
            Self::Gpu(msg) => write!(f, "GPU setup failed: {msg}"),
            Self::GpuHardwareMismatch(msg) => write!(f, "GPU hardware mismatch: {msg}"),
            Self::Cgroup(err) => write!(f, "host cgroup setup failed: {err}"),
            Self::Volume(msg) => write!(f, "shared volume error: {msg}"),
        }
    }
}

impl std::error::Error for WardenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Control(err) => Some(err),
            Self::Blob(err) => Some(err),
            Self::Image(err) => Some(err),
            Self::Platform(err) => Some(err),
            Self::Mm(err) => Some(err),
            Self::Elf(err) => Some(err),
            Self::RunLoop(err) => Some(err),
            Self::Snapshot(err) => Some(err),
            Self::ThreadSpawn(err) => Some(err),
            Self::Cgroup(err) => Some(err),
            Self::Cli(_)
            | Self::ImageResolve(_)
            | Self::UnsupportedPlatform { .. }
            | Self::Host(_)
            | Self::Fs { .. }
            | Self::SandboxExited
            | Self::Internal(_)
            | Self::Gpu(_)
            | Self::GpuHardwareMismatch(_)
            | Self::Volume(_) => None,
        }
    }
}

impl From<ControlError> for WardenError {
    fn from(err: ControlError) -> Self {
        Self::Control(err)
    }
}

impl From<BlobError> for WardenError {
    fn from(err: BlobError) -> Self {
        Self::Blob(err)
    }
}

impl From<ImageError> for WardenError {
    fn from(err: ImageError) -> Self {
        Self::Image(err)
    }
}

impl From<HostError> for WardenError {
    fn from(err: HostError) -> Self {
        Self::Host(err)
    }
}

impl From<PlatformError> for WardenError {
    fn from(err: PlatformError) -> Self {
        Self::Platform(err)
    }
}

impl From<MmError> for WardenError {
    fn from(err: MmError) -> Self {
        Self::Mm(err)
    }
}

impl From<ElfLoadError> for WardenError {
    fn from(err: ElfLoadError) -> Self {
        Self::Elf(err)
    }
}

impl From<RunLoopError> for WardenError {
    fn from(err: RunLoopError) -> Self {
        Self::RunLoop(err)
    }
}

impl From<SnapshotError> for WardenError {
    fn from(err: SnapshotError) -> Self {
        Self::Snapshot(err)
    }
}

impl From<CgroupError> for WardenError {
    fn from(err: CgroupError) -> Self {
        Self::Cgroup(err)
    }
}
