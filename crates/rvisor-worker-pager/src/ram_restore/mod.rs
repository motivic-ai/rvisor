//! Guest RAM snapshot restore planner and demand-fault resolver for Vivid over `ExtentTree`
//! and `rvisor-worker-pager`.
//!
//! This module contains no KVM or `unsafe` code. Callers supply a [`RamRegion`] (private file
//! mapping + byte fill into a reserved guest-RAM address range) and a [`BlobRangeSource`]
//! (implemented for [`PagerClient`]):
//!
//! 1. [`RamRestorePlan::build`] walks an [`rvisor_blob::ExtentTree`], validates `ram_bytes == tree.total_size()`,
//!    refuses [`rvisor_blob::ExtentSource::Peer`] runs, and queries the source WITHOUT fetching to produce a
//!    coalesced list of [`RamPiece`]s (`Zero`, `Resident`, `Missing`) covering `[0, ram_bytes)`.
//! 2. [`RamRestorePlan::apply_resident`] places resident pieces into the region via
//!    [`RamRegion::map_piece`] when `image_offset`, `file_offset`, and `len` are multiples of
//!    [`RamRegion::host_page_size`], falling back to `pread` + [`RamRegion::fill`] otherwise.
//! 3. [`RamRestoreResolver`] handles fault callbacks ([`RamRestoreResolver::on_missing`]) and
//!    ordered prefault replay ([`RamRestoreResolver::resolve_in_order`]), bringing in the full
//!    fetch-unit span returned by the pager clipped to the owning [`ExtentRun`], deduplicating
//!    concurrent faults to the same unit, and tracking [`RamRestoreCounters`] and bounded
//!    first-touch order.

use std::io;
use std::os::fd::BorrowedFd;
use std::sync::Arc;
use std::time::Duration;

use rvisor_blob::BlobId;

use crate::client::{PagerClient, ResolvedRange};
use crate::error::PagerError;

mod helpers;
mod plan;
mod resolver;
#[cfg(test)]
mod tests;

pub use plan::{
    ApplyStats, FetchedImageRanges, RamPiece, RamRestoreCounters, RamRestorePlan,
    fetch_image_ranges,
};
pub use resolver::RamRestoreResolver;

/// Default total time bound for retrying a single missing-range fetch or pager reconnect in
/// [`RamRestoreResolver::on_missing`].
///
/// Sized to the same order of magnitude as `rvisor-warden`'s `WardenPagerReconnectConfig`
/// default (~2.8 s across 32 backoff steps up to 100 ms) plus `PagerCache`'s 2 s cache-dir
/// lock wait across a pager restart.
pub const DEFAULT_RESOLVE_RETRY_TIMEOUT: Duration = Duration::from_secs(5);

/// Default initial delay before retrying a failed fetch (and fixed delay between transport
/// reconnect attempts) in [`RamRestoreResolver::on_missing`].
pub const DEFAULT_RESOLVE_RETRY_DELAY: Duration = Duration::from_millis(50);

/// Default maximum delay between consecutive retries of a failed fetch in
/// [`RamRestoreResolver::on_missing`].
///
/// Equals the 1 s refill period of `PagerCache`'s per-job failed-resolve rate limiter
/// (`FailureLimiter`: burst of 8 tokens, refilling at 1 token/s), so doubling from
/// [`DEFAULT_RESOLVE_RETRY_DELAY`] stays below the burst across [`DEFAULT_RESOLVE_RETRY_TIMEOUT`]
/// without tripping [`PagerError::QuotaExceeded`].
pub const DEFAULT_RESOLVE_MAX_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Retry policy for transient pager transport and backing-store fetch errors in
/// [`RamRestoreResolver::on_missing`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RamRestoreRetryPolicy {
    /// Maximum wall-clock duration spent retrying one `resolve_range` call (including pager
    /// reconnect attempts) before returning an error. `Duration::ZERO` disables retries.
    pub max_elapsed: Duration,
    /// Initial delay before retrying a failed fetch, and fixed delay between reconnect attempts
    /// after a transport failure.
    pub retry_delay: Duration,
    /// Cap on the exponentially doubling delay (starting from `retry_delay`) between retries of a
    /// failed fetch.
    ///
    /// Defaults to [`DEFAULT_RESOLVE_MAX_RETRY_DELAY`] (1 s), matching the 1 s refill period of
    /// `PagerCache`'s per-job failed-resolve rate limiter (`FailureLimiter`: burst 8, refill
    /// 1 token/s). Capping at the refill period keeps the retries of one fault within the default
    /// `max_elapsed` bound below the burst so a backing-store outage is bounded by `max_elapsed`
    /// rather than tripping [`PagerError::QuotaExceeded`]. Transport reconnect attempts are not
    /// subject to this backoff and remain paced by `retry_delay`.
    pub max_retry_delay: Duration,
}

impl Default for RamRestoreRetryPolicy {
    fn default() -> Self {
        Self {
            max_elapsed: DEFAULT_RESOLVE_RETRY_TIMEOUT,
            retry_delay: DEFAULT_RESOLVE_RETRY_DELAY,
            max_retry_delay: DEFAULT_RESOLVE_MAX_RETRY_DELAY,
        }
    }
}

// ---------------------------------------------------------------------------
// Public traits
// ---------------------------------------------------------------------------

/// Reserved host guest-RAM region into which resident and faulted pieces are placed.
///
/// Both [`Self::map_piece`] and [`Self::fill`] must be safe to call concurrently from any thread
/// (including while vCPUs run) and idempotent per image byte range.
///
/// # Zero-page precondition
///
/// Ranges planned as [`RamPiece::Zero`] are never passed to [`Self::map_piece`] or [`Self::fill`].
/// Untouched ranges of the region must already read as zero (for example, from a fresh anonymous
/// zero mapping) and must not require [`RamRestoreResolver::on_missing`] to populate them.
pub trait RamRegion: Send + Sync {
    /// Privately map `[file_offset, file_offset + len)` of `file` into the region at
    /// `image_offset`.
    ///
    /// Callers guarantee `image_offset`, `file_offset`, and `len` are multiples of
    /// [`Self::host_page_size`].
    fn map_piece(
        &self,
        image_offset: u64,
        file: BorrowedFd<'_>,
        file_offset: u64,
        len: u64,
    ) -> io::Result<()>;

    /// Copy `bytes` into the region starting at `image_offset`.
    fn fill(&self, image_offset: u64, bytes: &[u8]) -> io::Result<()>;

    /// Host virtual-memory page size in bytes (for example `4096` or `16384`).
    fn host_page_size(&self) -> u64;
}

impl<T: RamRegion + ?Sized> RamRegion for Arc<T> {
    fn map_piece(
        &self,
        image_offset: u64,
        file: BorrowedFd<'_>,
        file_offset: u64,
        len: u64,
    ) -> io::Result<()> {
        (**self).map_piece(image_offset, file, file_offset, len)
    }

    fn fill(&self, image_offset: u64, bytes: &[u8]) -> io::Result<()> {
        (**self).fill(image_offset, bytes)
    }

    fn host_page_size(&self) -> u64 {
        (**self).host_page_size()
    }
}

impl<T: RamRegion + ?Sized> RamRegion for &T {
    fn map_piece(
        &self,
        image_offset: u64,
        file: BorrowedFd<'_>,
        file_offset: u64,
        len: u64,
    ) -> io::Result<()> {
        (**self).map_piece(image_offset, file, file_offset, len)
    }

    fn fill(&self, image_offset: u64, bytes: &[u8]) -> io::Result<()> {
        (**self).fill(image_offset, bytes)
    }

    fn host_page_size(&self) -> u64 {
        (**self).host_page_size()
    }
}

/// Source of cached blob byte ranges used by [`RamRestorePlan`] and [`RamRestoreResolver`].
///
/// Implemented for [`PagerClient`] and easily mocked without a daemon in unit tests.
pub trait BlobRangeSource: Send {
    /// Query what of `[offset, offset + len)` of `blob_id` is already present in the cache,
    /// without triggering any upstream fetch.
    ///
    /// Returns `Ok(Some(range))` with the first contiguous present span intersecting
    /// `[offset, offset + len)` (plus a read-only descriptor to the cache file), or `Ok(None)`
    /// if no byte in `[offset, offset + len)` is currently present.
    fn query_present(
        &mut self,
        blob_id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<Option<ResolvedRange>, PagerError>;

    /// Resolve `[offset, offset + len)` of `blob_id`, fetching any missing fetch units from
    /// backing storage before returning a read-only descriptor and the contiguous present span
    /// covering the requested range.
    fn resolve_range(
        &mut self,
        blob_id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<ResolvedRange, PagerError>;

    /// Re-establish the transport to the pager and re-declare held pins after a transport
    /// failure (for example, a pager daemon restart).
    ///
    /// The default implementation returns [`PagerError::InvalidConfig`], meaning this source
    /// cannot reconnect.
    fn reconnect(&mut self) -> Result<(), PagerError> {
        Err(PagerError::InvalidConfig(
            "blob range source cannot reconnect".into(),
        ))
    }
}

impl BlobRangeSource for PagerClient {
    fn query_present(
        &mut self,
        blob_id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<Option<ResolvedRange>, PagerError> {
        self.query_blob_presence(blob_id, offset, len)
    }

    fn resolve_range(
        &mut self,
        blob_id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<ResolvedRange, PagerError> {
        self.resolve_blob(blob_id, offset, len)
    }

    fn reconnect(&mut self) -> Result<(), PagerError> {
        self.reconnect_and_redeclare()
    }
}

impl<S: BlobRangeSource + ?Sized> BlobRangeSource for &mut S {
    fn query_present(
        &mut self,
        blob_id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<Option<ResolvedRange>, PagerError> {
        (**self).query_present(blob_id, offset, len)
    }

    fn resolve_range(
        &mut self,
        blob_id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<ResolvedRange, PagerError> {
        (**self).resolve_range(blob_id, offset, len)
    }

    fn reconnect(&mut self) -> Result<(), PagerError> {
        (**self).reconnect()
    }
}
