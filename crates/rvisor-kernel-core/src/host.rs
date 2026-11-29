//! Rule H1: process-wide [`Host`] trait and singleton accessors.
//!
//! Kernel crates (`rvisor-kernel-abi` through `rvisor-kernel-sys`) reach host
//! operating system services exclusively through [`Host`]. The implementation
//! (e.g. `LinuxHost` in `rvisor-kernel-platform`, or a mock/portable host in
//! tests) is installed once at process startup via [`init_host`] rather than
//! threaded as a generic type parameter through every kernel signature.

use std::sync::OnceLock;

/// Opaque identifier for a host-managed memory region or backing mapping.
///
/// Plain integer data (never a table handle) so `rvisor-kernel-core` stays
/// below `rvisor-kernel-table`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct RegionId(pub u64);

/// Descriptor of a contiguous host virtual memory region returned by [`Host`].
///
/// `base` is stored as `usize` so this descriptor remains plain `Send + Sync`
/// data in `#![forbid(unsafe_code)]` crates; `rvisor-kernel-table` and
/// `rvisor-kernel-frames` convert it to raw pointers inside their own `unsafe`
/// internals.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct HostRegion {
    pub id: RegionId,
    pub base: usize,
    pub len: usize,
}

/// Errors returned by [`Host`] operations.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum HostError {
    OutOfMemory,
    InvalidArgument,
    NotFound,
    Unsupported,
    Io(i32),
}

impl core::fmt::Display for HostError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::OutOfMemory => write!(f, "host out of memory"),
            Self::InvalidArgument => write!(f, "invalid host argument"),
            Self::NotFound => write!(f, "host resource not found"),
            Self::Unsupported => write!(f, "host operation unsupported"),
            Self::Io(e) => write!(f, "host I/O error (errno {e})"),
        }
    }
}

impl std::error::Error for HostError {}

/// Error returned if [`init_host`] is called more than once in the same process.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct HostInitError;

impl core::fmt::Display for HostInitError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "process-wide rvisor Host has already been initialized")
    }
}

impl std::error::Error for HostInitError {}

/// Host operating-system boundary for all kernel crates (`abi`..`sys`).
pub trait Host: Send + Sync + 'static {
    /// Host operating system page size in bytes.
    fn page_size(&self) -> usize;

    /// Allocate a zero-initialized read/write anonymous region of at least `len` bytes.
    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError>;

    /// Map `len` bytes at `offset` from read-only source `source_id` privately (copy-on-write).
    fn map_readonly_private(
        &self,
        source_id: u64,
        offset: u64,
        len: usize,
    ) -> Result<HostRegion, HostError>;

    /// Release a region previously returned by [`Self::alloc_region`] or
    /// [`Self::map_readonly_private`].
    fn release_region(&self, region: RegionId) -> Result<(), HostError>;

    /// Query which 4 KiB pages starting at `page_offset` (for `page_count` pages)
    /// have been dirtied, writing one bit per page into `bitmap_out` (LSB of
    /// `bitmap_out[i / 64]` is page `page_offset + i`).
    ///
    /// Returns the total count of dirty pages recorded.
    fn dirty_pages(
        &self,
        region: RegionId,
        page_offset: usize,
        page_count: usize,
        bitmap_out: &mut [u64],
    ) -> Result<usize, HostError>;

    /// Monotonic clock reading in nanoseconds.
    fn monotonic_nanos(&self) -> u64;

    /// Wall-clock (`CLOCK_REALTIME`) reading in nanoseconds since the Unix epoch.
    fn realtime_nanos(&self) -> u64;

    /// Write guest console output (used by G1 stdout/stderr console sink).
    fn write_console(&self, bytes: &[u8]);
}

static HOST_INSTANCE: OnceLock<&'static dyn Host> = OnceLock::new();

/// Install the process-wide [`Host`] implementation. May succeed at most once.
pub fn init_host(instance: &'static dyn Host) -> Result<(), HostInitError> {
    HOST_INSTANCE.set(instance).map_err(|_| HostInitError)
}

/// Return the process-wide [`Host`] implementation if initialized.
pub fn try_host() -> Option<&'static dyn Host> {
    HOST_INSTANCE.get().copied()
}

/// Return the process-wide [`Host`] implementation, panicking with a clear
/// message if [`init_host`] has not been called yet.
pub fn host() -> &'static dyn Host {
    HOST_INSTANCE
        .get()
        .copied()
        .expect("rvisor_kernel_core::init_host must be called before using kernel crates")
}
