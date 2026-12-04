//! Guest memory extents, range reference counting, extent-level copy, software
//! dirty-page tracking, and non-faulting guest memory primitives (Package R2).
//!
//! # Architecture
//!
//! - **Rule H1 (host boundary):** All backing memory is allocated and released
//!   exclusively via [`rvisor_kernel_core::host()`] (`alloc_backing`,
//!   `map_readonly_private`, `release_region`). Resident slices convert directly
//!   into plain [`rvisor_kernel_core::ExtentRun`] descriptors for `Platform::map`.
//! - **Range-based reference counting:** [`RangeRefCounts`] tracks references at
//!   4 KiB page granularity using an inline single-run + sorted coalesced vector
//!   representation (see `BENCHMARKS.md`), so partially unmapping a shared run
//!   reclaims unreferenced subranges immediately.
//! - **Software dirty tracking:** Every warden write (`write_*`, `store_*`,
//!   successful `cas_*`, `copy_to_guest`, `copy_extent`) marks touched 4 KiB
//!   pages in lock-free per-region atomic dirty bitmaps, drainable via
//!   [`ExtentPool::drain_dirty`] into a [`DirtyPageSet`] mergeable with platform
//!   [`rvisor_kernel_core::DirtyFrames`] and host dirty bitmaps.
//! - **Non-faulting raw-pointer primitives:** All guest memory reads, writes,
//!   atomics, CAS, and bulk copies operate strictly through raw pointers and
//!   atomics without ever forming `&[u8]` or `&mut [u8]` references over guest
//!   memory, returning [`GuestAccessError::WouldFault`] on non-resident or
//!   out-of-bounds accesses.

pub mod dirty;
pub mod error;
pub mod pool;
mod raw_mem;
pub mod refcount;

/// Guest extent and dirty-tracking page granularity in bytes (4 KiB).
pub const PAGE_SIZE: usize = 4096;

/// Log2 of [`PAGE_SIZE`] (`1 << 12 == 4096`).
pub const PAGE_SHIFT: u32 = 12;

/// Transparent hugepage granularity in bytes (2 MiB) used by selective dense-slab opt-in.
pub const HUGEPAGE_BYTES: usize = 2 * 1024 * 1024;

/// Number of 4 KiB guest pages in one 2 MiB hugepage (`512`).
pub const HUGEPAGE_PAGES: u32 = (HUGEPAGE_BYTES / PAGE_SIZE) as u32;

pub use dirty::{DirtyPage, DirtyPageSet};
pub use error::{FrameError, GuestAccessError};
pub use pool::{ExtentId, ExtentPool, ExtentSlice, PoolStats};
pub use refcount::{DecOutcome, FreedRanges, PageRange, RangeRefCounts, RefRun};
