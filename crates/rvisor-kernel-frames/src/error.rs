//! Error types for `rvisor-kernel-frames`.

use core::fmt;
use rvisor_kernel_core::HostError;

/// Errors returned by extent allocation, range reference counting, and metadata operations.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum FrameError {
    /// Underlying [`rvisor_kernel_core::Host`] operation failed.
    Host(HostError),
    /// Requested length or page count is zero, misaligned, or overflows address arithmetic.
    InvalidLength,
    /// Range falls outside the extent's bounds.
    OutOfBounds,
    /// One or more pages in the requested range are not resident (refcount is 0 or extent freed).
    NotResident,
    /// Reference count would overflow `u32::MAX`.
    RefcountOverflow,
    /// Host returned an invalid region descriptor (null base, unaligned base, or undersized).
    InvalidHostRegion,
}

impl From<HostError> for FrameError {
    fn from(err: HostError) -> Self {
        Self::Host(err)
    }
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Host(e) => write!(f, "host backing error: {e}"),
            Self::InvalidLength => write!(f, "invalid or overflowing extent length"),
            Self::OutOfBounds => write!(f, "range out of extent bounds"),
            Self::NotResident => write!(f, "extent or page range is not resident"),
            Self::RefcountOverflow => write!(f, "extent range reference count overflow"),
            Self::InvalidHostRegion => write!(f, "host returned an invalid memory region"),
        }
    }
}

impl std::error::Error for FrameError {}

/// Errors returned by non-faulting guest memory primitives.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum GuestAccessError {
    /// The target extent or one or more pages in the requested byte range are
    /// not resident or out of bounds. The caller must drop locks, fault the
    /// range in, and retry (or return `EFAULT` if unmapped).
    WouldFault,
    /// An aligned atomic operation (`load_u32`, `load_u64`, `store_u32`,
    /// `store_u64`, `cas_u32`, `cas_u64`) was invoked on a misaligned offset.
    Misaligned,
}

impl fmt::Display for GuestAccessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WouldFault => write!(f, "guest memory access would fault (non-resident or OOB)"),
            Self::Misaligned => write!(f, "guest atomic memory access is misaligned"),
        }
    }
}

impl std::error::Error for GuestAccessError {}
