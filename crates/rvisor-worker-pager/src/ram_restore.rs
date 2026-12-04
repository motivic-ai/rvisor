//! Guest RAM snapshot restore planner and demand-fault resolver for Vivid over `ExtentTree`
//! and `rvisor-worker-pager`.
//!
//! This module contains no KVM or `unsafe` code. Callers supply a [`RamRegion`] (private file
//! mapping + byte fill into a reserved guest-RAM address range) and a [`BlobRangeSource`]
//! (implemented for [`PagerClient`]):
//!
//! 1. [`RamRestorePlan::build`] walks an [`ExtentTree`], validates `ram_bytes == tree.total_size()`,
//!    refuses [`ExtentSource::Peer`] runs, and queries the source WITHOUT fetching to produce a
//!    coalesced list of [`RamPiece`]s (`Zero`, `Resident`, `Missing`) covering `[0, ram_bytes)`.
//! 2. [`RamRestorePlan::apply_resident`] places resident pieces into the region via
//!    [`RamRegion::map_piece`] when `image_offset`, `file_offset`, and `len` are multiples of
//!    [`RamRegion::host_page_size`], falling back to `pread` + [`RamRegion::fill`] otherwise.
//! 3. [`RamRestoreResolver`] handles fault callbacks ([`RamRestoreResolver::on_missing`]) and
//!    ordered prefault replay ([`RamRestoreResolver::resolve_in_order`]), bringing in the full
//!    fetch-unit span returned by the pager clipped to the owning [`ExtentRun`], deduplicating
//!    concurrent faults to the same unit, and tracking [`RamRestoreCounters`] and bounded
//!    first-touch order.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, TryLockError};
use std::io;
use std::ops::Bound;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobError, BlobId, ExtentRun, ExtentSource, ExtentTree, hex_encode};
use rvisor_ring::RingError;

use crate::client::{PagerClient, ResolvedRange};
use crate::error::{ErrorCode, PagerError};

/// Maximum bytes read into a temporary buffer per [`RamRegion::fill`] call when a piece is not
/// host-page-mappable (multiple of both 4 KiB and 16 KiB host pages).
const MAX_FILL_CHUNK_BYTES: usize = 4 * 1024 * 1024;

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

// ---------------------------------------------------------------------------
// Plan types & counters
// ---------------------------------------------------------------------------

/// A single coalesced piece of a planned guest RAM restore covering `[image_offset, image_offset + len)`.
#[derive(Clone, Debug)]
pub enum RamPiece {
    /// Zero-filled range; the reservation's anonymous zero pages stand.
    Zero { image_offset: u64, len: u64 },
    /// Range already resident in a host cache file. Pieces of one cache file share `file`.
    Resident {
        image_offset: u64,
        file: Arc<File>,
        file_offset: u64,
        len: u64,
    },
    /// Range backed by non-resident blob fetch unit(s) to be resolved on demand.
    Missing { image_offset: u64, len: u64 },
}

impl RamPiece {
    /// Starting RAM image byte offset of this piece.
    pub const fn image_offset(&self) -> u64 {
        match self {
            Self::Zero { image_offset, .. }
            | Self::Resident { image_offset, .. }
            | Self::Missing { image_offset, .. } => *image_offset,
        }
    }

    /// Byte length of this piece.
    pub const fn len(&self) -> u64 {
        match self {
            Self::Zero { len, .. } | Self::Resident { len, .. } | Self::Missing { len, .. } => *len,
        }
    }

    /// Returns `true` if this piece has zero length.
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Exclusive end RAM image byte offset of this piece (`image_offset.saturating_add(len)`).
    pub const fn end(&self) -> u64 {
        self.image_offset().saturating_add(self.len())
    }
}

/// Bytes mapped vs bytes filled when applying resident pieces to a [`RamRegion`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ApplyStats {
    pub bytes_mapped: u64,
    pub bytes_filled: u64,
}

/// Point-in-time counters for a guest RAM restore plan and fault resolver.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct RamRestoreCounters {
    /// Number of coalesced resident pieces found at plan time.
    pub resident_pieces_at_plan: u64,
    /// Total bytes resident at plan time.
    pub resident_bytes_at_plan: u64,
    /// Total bytes placed into the region via [`RamRegion::map_piece`].
    pub bytes_mapped: u64,
    /// Total bytes placed into the region via [`RamRegion::fill`].
    pub bytes_filled: u64,
    /// Number of missing-range faults resolved by [`RamRestoreResolver::on_missing`].
    pub faults_resolved: u64,
    /// Guest-image bytes newly added to the in-place set by demand faults.
    ///
    /// Because [`crate::PagerResponse::Resolved`] does not distinguish an upstream store fetch
    /// from a local pager cache hit, this counter includes bytes satisfied from the pager's local
    /// cache (for example, a unit warmed by a sibling restore or a second run sharing an
    /// already-fetched unit).
    pub bytes_fetched_by_faults: u64,
    /// Total requests sent to [`BlobRangeSource`] (plan presence queries plus fault resolves).
    pub pager_requests: u64,
    /// Number of retry attempts performed during [`RamRestoreResolver::on_missing`] after
    /// transient pager transport or backing-store fetch errors.
    pub retries: u64,
    /// Cumulative time spent blocked in [`RamRestoreResolver::on_missing`].
    pub total_blocked: Duration,
}

/// Planned partition of `[0, ram_bytes)` into ordered, coalesced [`RamPiece`]s.
#[derive(Debug)]
pub struct RamRestorePlan {
    tree_root: BlobId,
    ram_bytes: u64,
    pieces: Vec<RamPiece>,
    resident_pieces: u64,
    resident_bytes: u64,
    missing_bytes: u64,
    zero_bytes: u64,
    pager_requests: u64,
    next_apply_idx: usize,
    applied_bytes_mapped: u64,
    applied_bytes_filled: u64,
}

impl RamRestorePlan {
    /// Build a restore plan for `tree` covering `ram_bytes` by asking `source` ONLY the
    /// non-fetching presence question ([`BlobRangeSource::query_present`]).
    ///
    /// Fails if `ram_bytes != tree.total_size()` or if `tree` contains any [`ExtentSource::Peer`]
    /// run (not supported for a Vivid restore yet).
    ///
    /// # Pinning and budget accounting
    ///
    /// When backed by [`PagerClient`], each cached blob with at least one present fetch unit in
    /// the queried range is pinned and charged against the job and tenant cache budgets (using
    /// full blob size under the default [`crate::CacheAccountingMode::FullBlob`] mode). If
    /// `build` fails partway through (for example with [`PagerError::QuotaExceeded`] under tight
    /// `max_job_bytes` or `max_tenant_bytes`), blobs hit earlier in the walk remain pinned in
    /// [`PagerClient::held_pins`] and charged until the client unpins them or the job's last
    /// registered session closes (releasing pins) and the sandbox is unregistered (releasing
    /// job charges).
    pub fn build<S: BlobRangeSource + ?Sized>(
        tree: &ExtentTree,
        ram_bytes: u64,
        source: &mut S,
    ) -> Result<Self, PagerError> {
        if ram_bytes != tree.total_size() {
            return Err(PagerError::InvalidRequest(format!(
                "ram_bytes ({ram_bytes}) does not match extent tree total_size ({})",
                tree.total_size()
            )));
        }

        let runs = tree.all_runs();
        validate_no_peer_runs(&runs)?;

        let mut builder = PlanBuilder::default();
        let mut pager_requests: u64 = 0;
        let mut cursor: u64 = 0;

        for run in runs {
            if run.guest_offset > cursor {
                builder.push_zero(cursor, run.guest_offset - cursor);
            }
            match run.source {
                ExtentSource::Zero => {
                    builder.push_zero(run.guest_offset, run.len);
                }
                ExtentSource::Peer {
                    worker_id,
                    job_id,
                    placement_epoch,
                    ..
                } => {
                    return Err(peer_run_error(
                        run.guest_offset,
                        run.len,
                        worker_id,
                        job_id,
                        placement_epoch.0,
                    ));
                }
                ExtentSource::Blob {
                    blob_id,
                    blob_offset,
                } => {
                    let run_blob_start = u64::from(blob_offset);
                    let run_blob_end = run_blob_start.checked_add(run.len).ok_or_else(|| {
                        PagerError::InvalidRequest("extent blob_offset + len overflow".into())
                    })?;
                    let mut cur_blob = run_blob_start;
                    while cur_blob < run_blob_end {
                        let remaining = run_blob_end - cur_blob;
                        pager_requests = pager_requests.saturating_add(1);
                        match source.query_present(blob_id, cur_blob, remaining)? {
                            None => {
                                let img_off = run.guest_offset + (cur_blob - run_blob_start);
                                builder.push_missing(img_off, remaining);
                                cur_blob = run_blob_end;
                            }
                            Some(resolved) => {
                                let span_start = resolved.present_offset;
                                let span_end = resolved
                                    .present_offset
                                    .checked_add(resolved.present_len)
                                    .ok_or_else(|| {
                                        PagerError::Protocol(
                                            "query_present returned overflowing present span"
                                                .into(),
                                        )
                                    })?;
                                if span_end > resolved.total_len {
                                    return Err(PagerError::Protocol(format!(
                                        "query_present returned span [{span_start}..{span_end}) past blob total_len ({})",
                                        resolved.total_len
                                    )));
                                }
                                let hit_start = span_start.max(cur_blob);
                                let hit_end = span_end.min(run_blob_end);
                                if hit_end <= hit_start {
                                    return Err(PagerError::Protocol(format!(
                                        "query_present returned non-overlapping span [{span_start}..{span_end}) for [{cur_blob}..{run_blob_end})"
                                    )));
                                }
                                if hit_start > cur_blob {
                                    let img_off = run.guest_offset + (cur_blob - run_blob_start);
                                    builder.push_missing(img_off, hit_start - cur_blob);
                                }
                                let res_len = hit_end - hit_start;
                                let img_off = run.guest_offset + (hit_start - run_blob_start);
                                let file_key =
                                    file_identity(&resolved.file).map(|id| (blob_id, id));
                                let file = builder.shared_file(resolved.file, file_key);
                                builder.push_resident(img_off, file, hit_start, res_len, file_key);
                                cur_blob = hit_end;
                            }
                        }
                    }
                }
            }
            cursor = run.end();
        }

        if cursor < ram_bytes {
            builder.push_zero(cursor, ram_bytes - cursor);
        }

        let mut resident_pieces = 0u64;
        let mut resident_bytes = 0u64;
        let mut missing_bytes = 0u64;
        let mut zero_bytes = 0u64;
        for piece in &builder.pieces {
            match piece {
                RamPiece::Zero { len, .. } => zero_bytes = zero_bytes.saturating_add(*len),
                RamPiece::Resident { len, .. } => {
                    resident_pieces = resident_pieces.saturating_add(1);
                    resident_bytes = resident_bytes.saturating_add(*len);
                }
                RamPiece::Missing { len, .. } => missing_bytes = missing_bytes.saturating_add(*len),
            }
        }

        Ok(Self {
            tree_root: tree.root_blob(),
            ram_bytes,
            pieces: builder.pieces,
            resident_pieces,
            resident_bytes,
            missing_bytes,
            zero_bytes,
            pager_requests,
            next_apply_idx: 0,
            applied_bytes_mapped: 0,
            applied_bytes_filled: 0,
        })
    }

    /// Total guest RAM image size in bytes covered by this plan.
    pub const fn ram_bytes(&self) -> u64 {
        self.ram_bytes
    }

    /// Ordered, coalesced pieces partitioning `[0, ram_bytes)`.
    pub fn pieces(&self) -> &[RamPiece] {
        &self.pieces
    }

    /// Ordered `(image_offset, len)` ranges of every [`RamPiece::Missing`] piece in this plan.
    pub fn missing_ranges(&self) -> Vec<(u64, u64)> {
        self.pieces
            .iter()
            .filter_map(|p| match *p {
                RamPiece::Missing { image_offset, len } => Some((image_offset, len)),
                _ => None,
            })
            .collect()
    }

    /// Number of coalesced [`RamPiece::Resident`] pieces in this plan.
    pub const fn resident_pieces(&self) -> u64 {
        self.resident_pieces
    }

    /// Total bytes across all [`RamPiece::Resident`] pieces in this plan.
    pub const fn resident_bytes(&self) -> u64 {
        self.resident_bytes
    }

    /// Total bytes across all [`RamPiece::Missing`] pieces in this plan.
    pub const fn missing_bytes(&self) -> u64 {
        self.missing_bytes
    }

    /// Total bytes across all [`RamPiece::Zero`] pieces in this plan.
    pub const fn zero_bytes(&self) -> u64 {
        self.zero_bytes
    }

    /// Number of non-fetching presence queries issued while constructing this plan.
    pub const fn pager_requests(&self) -> u64 {
        self.pager_requests
    }

    /// Plan-time and apply-time counters snapshot.
    pub fn counters(&self) -> RamRestoreCounters {
        RamRestoreCounters {
            resident_pieces_at_plan: self.resident_pieces,
            resident_bytes_at_plan: self.resident_bytes,
            bytes_mapped: self.applied_bytes_mapped,
            bytes_filled: self.applied_bytes_filled,
            faults_resolved: 0,
            bytes_fetched_by_faults: 0,
            pager_requests: self.pager_requests,
            retries: 0,
            total_blocked: Duration::ZERO,
        }
    }

    /// Apply every unapplied [`RamPiece::Resident`] piece in this plan to `region` without
    /// fetching anything.
    ///
    /// Uses [`RamRegion::map_piece`] whenever `image_offset`, `file_offset`, and `len` are
    /// multiples of `region.host_page_size()`, and falls back to reading bytes from the descriptor
    /// and calling [`RamRegion::fill`] otherwise.
    ///
    /// Each resident piece is applied at most once per plan. If an earlier call failed partway
    /// through, retrying resumes from the failed piece without re-applying earlier pieces; a
    /// subsequent call after all resident pieces have been applied is a no-op returning zero
    /// stats so it cannot overwrite bytes modified after restore began.
    pub fn apply_resident<R: RamRegion + ?Sized>(
        &mut self,
        region: &R,
    ) -> Result<ApplyStats, PagerError> {
        if region.host_page_size() == 0 {
            return Err(PagerError::InvalidConfig(
                "RamRegion::host_page_size must be non-zero".into(),
            ));
        }

        let mut total = ApplyStats::default();
        while self.next_apply_idx < self.pieces.len() {
            if let RamPiece::Resident {
                image_offset,
                file,
                file_offset,
                len,
            } = &self.pieces[self.next_apply_idx]
            {
                let stats = apply_piece_to_region(region, *image_offset, file, *file_offset, *len)?;
                total.bytes_mapped = total.bytes_mapped.saturating_add(stats.bytes_mapped);
                total.bytes_filled = total.bytes_filled.saturating_add(stats.bytes_filled);
                self.applied_bytes_mapped =
                    self.applied_bytes_mapped.saturating_add(stats.bytes_mapped);
                self.applied_bytes_filled =
                    self.applied_bytes_filled.saturating_add(stats.bytes_filled);
            }
            self.next_apply_idx += 1;
        }
        Ok(total)
    }
}

/// What [`fetch_image_ranges`] asked of its source.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct FetchedImageRanges {
    /// Calls to [`BlobRangeSource::resolve_range`]: one for each blob run a range touches.
    pub requests: u64,
    /// Bytes of the given ranges that lie in blob runs, counted once for each range that names
    /// them; saturating.
    pub blob_bytes: u64,
}

/// Fetch what backs `ranges` of `tree`'s image, each `(image_offset, len)`, and return when it is
/// in the cache, so that a [`RamRestorePlan`] built next on the same source finds it resident.
///
/// A range in a zero run or a hole needs nothing; an empty list, or an empty range within the
/// image, does nothing. The source rounds each request out to its fetch units.
///
/// With a [`PagerClient`] every blob touched is pinned and charged to the job, as in
/// [`RamRestorePlan::build`], and budget eviction skips a pinned blob. Build the plan on the same
/// client and session: an unpin, the job's last registered session closing, a pager restart or a
/// cache file the pager replaces in between can leave a fetched range missing in the plan.
///
/// An error stops the walk where it comes: no retry, no later request, and earlier resolves are
/// left as they are. A plan built after an error can fail the same way; a quota error can recur
/// when the plan charges the blob.
pub fn fetch_image_ranges<S: BlobRangeSource + ?Sized>(
    tree: &ExtentTree,
    ranges: &[(u64, u64)],
    source: &mut S,
) -> Result<FetchedImageRanges, PagerError> {
    let mut fetched = FetchedImageRanges::default();
    if ranges.is_empty() {
        return Ok(fetched);
    }
    let total = tree.total_size();
    let runs = tree.all_runs();
    for &(offset, len) in ranges {
        let end = offset
            .checked_add(len)
            .filter(|end| *end <= total)
            .ok_or(PagerError::OutOfBounds { offset, len, total })?;
        if len == 0 {
            continue;
        }
        let first = runs.partition_point(|run| run.end() <= offset);
        for run in runs[first..]
            .iter()
            .take_while(|run| run.guest_offset < end)
        {
            let start = offset.max(run.guest_offset);
            let piece_len = end.min(run.end()) - start;
            match run.source {
                ExtentSource::Zero => {}
                ExtentSource::Peer {
                    worker_id,
                    job_id,
                    placement_epoch,
                    ..
                } => {
                    return Err(peer_run_error(
                        run.guest_offset,
                        run.len,
                        worker_id,
                        job_id,
                        placement_epoch.0,
                    ));
                }
                ExtentSource::Blob {
                    blob_id,
                    blob_offset,
                } => {
                    let blob_start = u64::from(blob_offset) + (start - run.guest_offset);
                    let resolved = source.resolve_range(blob_id, blob_start, piece_len)?;
                    check_covers(&resolved, blob_start, blob_start + piece_len)?;
                    fetched.requests += 1;
                    fetched.blob_bytes = fetched.blob_bytes.saturating_add(piece_len);
                }
            }
        }
    }
    Ok(fetched)
}

// ---------------------------------------------------------------------------
// Resolver
// ---------------------------------------------------------------------------

struct ResolverState {
    /// Image byte intervals already in place (zeros + applied resident pieces + faulted units).
    in_place: IntervalSet,
    /// Bounded first-touch order of `(image_offset, len)` for faults that fetched > 0 bytes.
    first_touch: Vec<(u64, u64)>,
}

struct AtomicCounters {
    resident_pieces_at_plan: u64,
    resident_bytes_at_plan: u64,
    bytes_mapped: AtomicU64,
    bytes_filled: AtomicU64,
    faults_resolved: AtomicU64,
    bytes_fetched_by_faults: AtomicU64,
    pager_requests: AtomicU64,
    retries: AtomicU64,
    total_blocked_ns: AtomicU64,
}

impl AtomicCounters {
    fn from_plan(plan: &RamRestorePlan) -> Self {
        Self {
            resident_pieces_at_plan: plan.resident_pieces,
            resident_bytes_at_plan: plan.resident_bytes,
            bytes_mapped: AtomicU64::new(plan.applied_bytes_mapped),
            bytes_filled: AtomicU64::new(plan.applied_bytes_filled),
            faults_resolved: AtomicU64::new(0),
            bytes_fetched_by_faults: AtomicU64::new(0),
            pager_requests: AtomicU64::new(plan.pager_requests),
            retries: AtomicU64::new(0),
            total_blocked_ns: AtomicU64::new(0),
        }
    }

    fn snapshot(&self) -> RamRestoreCounters {
        RamRestoreCounters {
            resident_pieces_at_plan: self.resident_pieces_at_plan,
            resident_bytes_at_plan: self.resident_bytes_at_plan,
            bytes_mapped: self.bytes_mapped.load(Ordering::Relaxed),
            bytes_filled: self.bytes_filled.load(Ordering::Relaxed),
            faults_resolved: self.faults_resolved.load(Ordering::Relaxed),
            bytes_fetched_by_faults: self.bytes_fetched_by_faults.load(Ordering::Relaxed),
            pager_requests: self.pager_requests.load(Ordering::Relaxed),
            retries: self.retries.load(Ordering::Relaxed),
            total_blocked: Duration::from_nanos(self.total_blocked_ns.load(Ordering::Relaxed)),
        }
    }
}

struct BlockedTimer<'a> {
    start: Instant,
    target_ns: &'a AtomicU64,
}

impl Drop for BlockedTimer<'_> {
    fn drop(&mut self) {
        let elapsed = u64::try_from(self.start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.target_ns.fetch_add(elapsed, Ordering::Relaxed);
    }
}

/// Demand-fault resolver and ordered prefault player for a guest RAM [`ExtentTree`].
///
/// Safe to share across threads (e.g. inside `Arc<RamRestoreResolver<S, R>>`).
///
/// # Concurrency model
///
/// Because [`PagerClient`] holds a single `&mut` SPSC [`rvisor_ring::RingEndpoint`], fault fetches
/// and their region application are serialized behind an internal `Mutex<S>`. Fast-path calls for
/// zero or already-in-place ranges, [`Self::counters`], and [`Self::first_touch_order`] never
/// acquire the source mutex. Two concurrent faults hitting the same missing fetch unit fetch it
/// once: the second thread re-checks the in-place interval set after acquiring the mutex and
/// returns immediately once the first thread has finished placing the unit.
pub struct RamRestoreResolver<S, R> {
    tree: ExtentTree,
    /// Full coalesced non-zero runs from `tree.all_runs()`, sorted by `guest_offset`.
    runs: Vec<ExtentRun>,
    source: Mutex<S>,
    region: R,
    state: Mutex<ResolverState>,
    counters: AtomicCounters,
    max_first_touch: usize,
    retry_policy: RamRestoreRetryPolicy,
}

impl<S, R> RamRestoreResolver<S, R>
where
    S: BlobRangeSource,
    R: RamRegion,
{
    /// Construct a resolver from an existing [`RamRestorePlan`] whose resident pieces have been
    /// applied to `region` (typically via [`RamRestorePlan::apply_resident`]).
    ///
    /// Seeds in-place tracking with all `Zero` and `Resident` pieces from `plan`, seeds counters
    /// from `plan`, and caps the recorded first-touch list at `max_first_touch` entries.
    pub fn from_plan(
        tree: ExtentTree,
        plan: &RamRestorePlan,
        source: S,
        region: R,
        max_first_touch: usize,
    ) -> Result<Self, PagerError> {
        if tree.root_blob() != plan.tree_root {
            return Err(PagerError::InvalidRequest(format!(
                "plan was built for extent tree root {:?} but got {:?}",
                plan.tree_root,
                tree.root_blob()
            )));
        }
        if tree.total_size() != plan.ram_bytes {
            return Err(PagerError::InvalidRequest(format!(
                "plan ram_bytes ({}) does not match extent tree total_size ({})",
                plan.ram_bytes,
                tree.total_size()
            )));
        }
        let applied_resident_bytes = plan
            .applied_bytes_mapped
            .saturating_add(plan.applied_bytes_filled);
        if plan.resident_bytes > 0 && applied_resident_bytes < plan.resident_bytes {
            return Err(PagerError::InvalidRequest(format!(
                "plan has {} resident bytes with only {} applied; call RamRestorePlan::apply_resident first",
                plan.resident_bytes, applied_resident_bytes
            )));
        }
        if region.host_page_size() == 0 {
            return Err(PagerError::InvalidConfig(
                "RamRegion::host_page_size must be non-zero".into(),
            ));
        }

        let runs = tree.all_runs();
        validate_no_peer_runs(&runs)?;

        let mut in_place = IntervalSet::default();
        for piece in &plan.pieces {
            match *piece {
                RamPiece::Zero { image_offset, len }
                | RamPiece::Resident {
                    image_offset, len, ..
                } if len > 0 => {
                    in_place.insert_range(image_offset, image_offset + len);
                }
                _ => {}
            }
        }

        let counters = AtomicCounters::from_plan(plan);
        Ok(Self {
            tree,
            runs,
            source: Mutex::new(source),
            region,
            state: Mutex::new(ResolverState {
                in_place,
                first_touch: Vec::with_capacity(max_first_touch.min(1024)),
            }),
            counters,
            max_first_touch,
            retry_policy: RamRestoreRetryPolicy::default(),
        })
    }

    /// Override the [`RamRestoreRetryPolicy`] used by [`Self::on_missing`] for transient pager
    /// transport and backing-store fetch errors.
    pub fn with_retry_policy(mut self, policy: RamRestoreRetryPolicy) -> Self {
        self.retry_policy = policy;
        self
    }

    /// Return the active [`RamRestoreRetryPolicy`].
    pub const fn retry_policy(&self) -> RamRestoreRetryPolicy {
        self.retry_policy
    }

    /// Convenience helper that builds a [`RamRestorePlan`], applies all resident pieces to a
    /// fresh `region`, and returns `(plan, resolver)`.
    ///
    /// Because the returned `plan` has already had its resident pieces applied, calling
    /// [`RamRestorePlan::apply_resident`] on it again is a no-op and will not overwrite bytes
    /// written or faulted into `region` afterward. Callers must still pass a fresh (unpopulated)
    /// `region` to each `prepare` call.
    pub fn prepare(
        tree: ExtentTree,
        ram_bytes: u64,
        mut source: S,
        region: R,
        max_first_touch: usize,
    ) -> Result<(RamRestorePlan, Self), PagerError> {
        let mut plan = RamRestorePlan::build(&tree, ram_bytes, &mut source)?;
        let _ = plan.apply_resident(&region)?;
        let resolver = Self::from_plan(tree, &plan, source, region, max_first_touch)?;
        Ok((plan, resolver))
    }

    /// Fault callback invoked when a guest or monitor accesses a missing RAM range
    /// `[image_offset, image_offset + len)`.
    ///
    /// - Returns `Err(PagerError::OutOfBounds { .. })` if `[image_offset, image_offset + len)`
    ///   extends outside `[0, tree.total_size())` (never panics).
    /// - Returns `Ok(())` immediately without a pager request if the range is zero or already in
    ///   place.
    /// - Otherwise fetches the covering fetch-unit span(s) from the source, clips each span to
    ///   the full [`ExtentRun`] it belongs to, applies it to the region (`map_piece` or `fill`),
    ///   and returns once the entire requested range is in place.
    pub fn on_missing(&self, image_offset: u64, len: u64) -> Result<(), PagerError> {
        let _timer = BlockedTimer {
            start: Instant::now(),
            target_ns: &self.counters.total_blocked_ns,
        };

        let total = self.tree.total_size();
        let end = image_offset
            .checked_add(len)
            .ok_or(PagerError::OutOfBounds {
                offset: image_offset,
                len,
                total,
            })?;
        if end > total {
            return Err(PagerError::OutOfBounds {
                offset: image_offset,
                len,
                total,
            });
        }
        if len == 0 {
            return Ok(());
        }

        // Fast path: already in place (or zero) without touching the source mutex.
        {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.in_place.contains_range(image_offset, end) {
                return Ok(());
            }
        }

        // Slow path: serialize source IPC + placement so concurrent faults to the same fetch unit
        // fetch once and both return only after the unit is in place.
        let mut source = self.source.lock().unwrap_or_else(|e| e.into_inner());

        let missing = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.in_place.missing_subranges(image_offset, end)
        };
        if missing.is_empty() {
            // Another thread placed the range while we waited on `self.source`.
            self.counters
                .faults_resolved
                .fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }

        let mut fetched_bytes_this_call: u64 = 0;

        for (miss_start, miss_end) in missing {
            let mut cur = miss_start;
            while cur < miss_end {
                // Check if an earlier iteration in this call already brought in `cur` (e.g. a
                // wide fetch unit covering multiple missing subranges).
                {
                    let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(next_uncovered) = guard.in_place.advance_if_covered(cur, miss_end) {
                        cur = next_uncovered;
                        continue;
                    }
                }

                let Some(run) = self.find_run_at(cur) else {
                    // Zero gap between runs: mark covered up to next run or `miss_end`.
                    let gap_end = self.next_run_start_after(cur).min(miss_end);
                    let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.in_place.insert_range(cur, gap_end);
                    cur = gap_end;
                    continue;
                };

                match run.source {
                    ExtentSource::Zero => {
                        let z_end = run.end().min(miss_end);
                        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.in_place.insert_range(cur, z_end);
                        cur = z_end;
                    }
                    ExtentSource::Peer {
                        worker_id,
                        job_id,
                        placement_epoch,
                        ..
                    } => {
                        return Err(peer_run_error(
                            run.guest_offset,
                            run.len,
                            worker_id,
                            job_id,
                            placement_epoch.0,
                        ));
                    }
                    ExtentSource::Blob {
                        blob_id,
                        blob_offset,
                    } => {
                        let run_blob_start = u64::from(blob_offset);
                        let run_blob_end =
                            run_blob_start.checked_add(run.len).ok_or_else(|| {
                                PagerError::InvalidRequest(
                                    "extent blob_offset + len overflow".into(),
                                )
                            })?;

                        let req_img_start = cur;
                        let req_img_end = miss_end.min(run.end());
                        let req_blob_start = run_blob_start + (req_img_start - run.guest_offset);
                        let req_blob_len = req_img_end - req_img_start;
                        let req_blob_end = req_blob_start + req_blob_len;

                        let resolved = self.resolve_range_with_retry(
                            &mut source,
                            blob_id,
                            req_blob_start,
                            req_blob_len,
                            req_img_start,
                        )?;

                        let span_start = resolved.present_offset;
                        let span_end = resolved
                            .present_offset
                            .checked_add(resolved.present_len)
                            .ok_or_else(|| {
                                PagerError::Protocol(
                                    "resolve_range returned overflowing present span".into(),
                                )
                            })?;
                        if span_end > resolved.total_len {
                            return Err(PagerError::Protocol(format!(
                                "resolve_range returned span [{span_start}..{span_end}) past blob total_len ({})",
                                resolved.total_len
                            )));
                        }
                        if span_start > req_blob_start || span_end < req_blob_end {
                            return Err(PagerError::Protocol(format!(
                                "resolve_range returned span [{span_start}..{span_end}) that does not cover requested [{req_blob_start}..{req_blob_end})"
                            )));
                        }

                        // Clip the returned fetch-unit span to the full ExtentRun so one fault
                        // brings in its neighbours within the unit without crossing run bounds,
                        // and apply only the subranges not already in `in_place` so we never
                        // overwrite pages that were placed earlier (and may have been modified by
                        // the guest).
                        let clipped_blob_start = span_start.max(run_blob_start);
                        let clipped_blob_end = span_end.min(run_blob_end);
                        let clipped_len = clipped_blob_end - clipped_blob_start;
                        let clipped_img_start =
                            run.guest_offset + (clipped_blob_start - run_blob_start);
                        let clipped_img_end = clipped_img_start + clipped_len;

                        let to_apply = {
                            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                            guard
                                .in_place
                                .missing_subranges(clipped_img_start, clipped_img_end)
                        };

                        for (sub_img_start, sub_img_end) in to_apply {
                            let sub_len = sub_img_end - sub_img_start;
                            let sub_blob_start =
                                clipped_blob_start + (sub_img_start - clipped_img_start);
                            let applied = apply_piece_to_region(
                                &self.region,
                                sub_img_start,
                                &resolved.file,
                                sub_blob_start,
                                sub_len,
                            )?;

                            let newly_covered = {
                                let mut guard =
                                    self.state.lock().unwrap_or_else(|e| e.into_inner());
                                guard.in_place.insert_range(sub_img_start, sub_img_end)
                            };

                            self.counters
                                .bytes_mapped
                                .fetch_add(applied.bytes_mapped, Ordering::Relaxed);
                            self.counters
                                .bytes_filled
                                .fetch_add(applied.bytes_filled, Ordering::Relaxed);
                            self.counters
                                .bytes_fetched_by_faults
                                .fetch_add(newly_covered, Ordering::Relaxed);
                            fetched_bytes_this_call =
                                fetched_bytes_this_call.saturating_add(newly_covered);
                        }

                        cur = clipped_img_end.max(req_img_end);
                    }
                }
            }
        }

        if fetched_bytes_this_call > 0 {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.first_touch.len() < self.max_first_touch {
                guard.first_touch.push((image_offset, len));
            }
        }
        self.counters
            .faults_resolved
            .fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Resolve a list of `(image_offset, len)` ranges in order (e.g. replaying a recorded
    /// first-touch order before or alongside the first vCPU).
    pub fn resolve_in_order(&self, ranges: &[(u64, u64)]) -> Result<(), PagerError> {
        for &(offset, len) in ranges {
            self.on_missing(offset, len)?;
        }
        Ok(())
    }

    /// Read a point-in-time snapshot of all restore counters (lock-free, readable at any time).
    pub fn counters(&self) -> RamRestoreCounters {
        self.counters.snapshot()
    }

    /// Return the recorded `(image_offset, len)` first-touch order for faults that fetched data,
    /// capped at the constructor's `max_first_touch` bound.
    pub fn first_touch_order(&self) -> Vec<(u64, u64)> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .first_touch
            .clone()
    }

    /// Borrow the underlying [`RamRegion`].
    pub fn region(&self) -> &R {
        &self.region
    }

    /// Borrow the underlying [`ExtentTree`].
    pub fn tree(&self) -> &ExtentTree {
        &self.tree
    }

    /// Consume the resolver and return its `(tree, source, region)`.
    pub fn into_parts(self) -> (ExtentTree, S, R) {
        let source = self.source.into_inner().unwrap_or_else(|e| e.into_inner());
        (self.tree, source, self.region)
    }

    fn find_run_at(&self, image_offset: u64) -> Option<ExtentRun> {
        let idx = self.runs.partition_point(|r| r.end() <= image_offset);
        let run = *self.runs.get(idx)?;
        if run.guest_offset <= image_offset && image_offset < run.end() {
            Some(run)
        } else {
            None
        }
    }

    fn next_run_start_after(&self, image_offset: u64) -> u64 {
        let idx = self
            .runs
            .partition_point(|r| r.guest_offset <= image_offset);
        self.runs
            .get(idx)
            .map_or(self.tree.total_size(), |r| r.guest_offset)
    }

    /// Call `source.resolve_range` with bounded retry on transient pager transport and upstream
    /// fetch errors.
    ///
    /// Caller MUST hold `self.source` and MUST NOT hold `self.state`.
    fn resolve_range_with_retry(
        &self,
        source: &mut S,
        blob_id: BlobId,
        blob_offset: u64,
        len: u64,
        image_offset: u64,
    ) -> Result<ResolvedRange, PagerError> {
        let policy = self.retry_policy;
        let max_fetch_delay = policy.max_retry_delay.max(policy.retry_delay);
        let mut fetch_delay = policy.retry_delay;
        let started = Instant::now();
        let mut local_retries: u64 = 0;

        loop {
            self.counters.pager_requests.fetch_add(1, Ordering::Relaxed);
            match source.resolve_range(blob_id, blob_offset, len) {
                Ok(resolved) => return Ok(resolved),
                Err(err) => match classify_resolve_error(&err) {
                    ResolveFailureKind::Permanent => return Err(err),
                    ResolveFailureKind::RetryableFetch => {
                        let elapsed = started.elapsed();
                        if elapsed >= policy.max_elapsed {
                            return Err(enrich_resolve_error(
                                blob_id,
                                blob_offset,
                                len,
                                image_offset,
                                local_retries,
                                elapsed,
                                err,
                            ));
                        }
                        let sleep_for = fetch_delay.min(policy.max_elapsed.saturating_sub(elapsed));
                        if !sleep_for.is_zero() {
                            thread::sleep(sleep_for);
                        }
                        fetch_delay = fetch_delay.saturating_mul(2).min(max_fetch_delay);
                        local_retries = local_retries.saturating_add(1);
                        self.counters.retries.fetch_add(1, Ordering::Relaxed);
                    }
                    ResolveFailureKind::Transport => {
                        let elapsed = started.elapsed();
                        if elapsed >= policy.max_elapsed {
                            return Err(enrich_resolve_error(
                                blob_id,
                                blob_offset,
                                len,
                                image_offset,
                                local_retries,
                                elapsed,
                                err,
                            ));
                        }
                        // Pace repeated transport failures after an initial reconnect attempt so a
                        // peer that accepts and immediately closes connections does not busy-spin.
                        if local_retries > 0 {
                            let sleep_for = policy
                                .retry_delay
                                .min(policy.max_elapsed.saturating_sub(elapsed));
                            if !sleep_for.is_zero() {
                                thread::sleep(sleep_for);
                            }
                        }
                        match self.reconnect_with_retry(source, started, policy, &mut local_retries)
                        {
                            Ok(()) => {
                                local_retries = local_retries.saturating_add(1);
                                self.counters.retries.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(ReconnectStop::Unsupported) => {
                                return Err(enrich_resolve_error(
                                    blob_id,
                                    blob_offset,
                                    len,
                                    image_offset,
                                    local_retries,
                                    started.elapsed(),
                                    err,
                                ));
                            }
                            Err(ReconnectStop::Permanent(reconn_err)) => return Err(reconn_err),
                            Err(ReconnectStop::TimedOut(reconn_err)) => {
                                return Err(enrich_resolve_error(
                                    blob_id,
                                    blob_offset,
                                    len,
                                    image_offset,
                                    local_retries,
                                    started.elapsed(),
                                    reconn_err,
                                ));
                            }
                        }
                    }
                },
            }
        }
    }

    fn reconnect_with_retry(
        &self,
        source: &mut S,
        started: Instant,
        policy: RamRestoreRetryPolicy,
        local_retries: &mut u64,
    ) -> Result<(), ReconnectStop> {
        loop {
            match source.reconnect() {
                Ok(()) => return Ok(()),
                Err(PagerError::InvalidConfig(_)) => return Err(ReconnectStop::Unsupported),
                Err(err) => match classify_resolve_error(&err) {
                    ResolveFailureKind::Permanent => return Err(ReconnectStop::Permanent(err)),
                    ResolveFailureKind::Transport | ResolveFailureKind::RetryableFetch => {
                        let elapsed = started.elapsed();
                        if elapsed >= policy.max_elapsed {
                            return Err(ReconnectStop::TimedOut(err));
                        }
                        let sleep_for = policy
                            .retry_delay
                            .min(policy.max_elapsed.saturating_sub(elapsed));
                        if !sleep_for.is_zero() {
                            thread::sleep(sleep_for);
                        }
                        *local_retries = local_retries.saturating_add(1);
                        self.counters.retries.fetch_add(1, Ordering::Relaxed);
                    }
                },
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum ResolveFailureKind {
    Transport,
    RetryableFetch,
    Permanent,
}

enum ReconnectStop {
    Unsupported,
    Permanent(PagerError),
    TimedOut(PagerError),
}

fn classify_resolve_error(err: &PagerError) -> ResolveFailureKind {
    match err {
        PagerError::Closed
        | PagerError::Io(_)
        | PagerError::Ring(RingError::Closed | RingError::TimedOut | RingError::Io(_)) => {
            ResolveFailureKind::Transport
        }
        PagerError::Remote {
            code: ErrorCode::Io | ErrorCode::Internal,
            ..
        }
        | PagerError::Blob(BlobError::Io(_)) => ResolveFailureKind::RetryableFetch,
        PagerError::Blob(BlobError::HttpStatus { status, .. })
            if *status == 408 || *status == 429 || *status >= 500 =>
        {
            ResolveFailureKind::RetryableFetch
        }
        // `QuotaExceeded` must remain permanent: `PagerCache` returns the same wire error code for
        // `max_job_bytes` / `max_tenant_bytes` budget refusals as for its per-job failed-resolve
        // rate limiter (`FailureLimiter`), and a budget refusal will never clear on retry. Staying
        // below the rate limiter is handled by backing off failed-fetch retries up to
        // `max_retry_delay`.
        PagerError::NotFound(_)
        | PagerError::OutOfBounds { .. }
        | PagerError::InvalidRequest(_)
        | PagerError::InvalidConfig(_)
        | PagerError::QuotaExceeded(_)
        | PagerError::Unauthorized(_)
        | PagerError::UnsupportedVersion { .. }
        | PagerError::Protocol(_)
        | PagerError::VerificationFailed(_)
        | PagerError::ExternalContentChanged(_)
        | PagerError::Remote { .. }
        | PagerError::Ring(_)
        | PagerError::Blob(_) => ResolveFailureKind::Permanent,
    }
}

fn format_blob_id(blob_id: &BlobId) -> String {
    format!(
        "{}/{}",
        blob_id.tag.class().key_prefix(),
        hex_encode(&blob_id.digest)
    )
}

fn enrich_resolve_error(
    blob_id: BlobId,
    blob_offset: u64,
    len: u64,
    image_offset: u64,
    retries: u64,
    elapsed: Duration,
    last_err: PagerError,
) -> PagerError {
    let blob_end = blob_offset.saturating_add(len);
    let img_end = image_offset.saturating_add(len);
    let blob_str = format_blob_id(&blob_id);
    let elapsed_ms = elapsed.as_millis();
    let msg = format!(
        "failed to resolve blob {blob_str} range [{blob_offset}..{blob_end}) (image [{image_offset}..{img_end}), len {len}) after {retries} retries over {elapsed_ms}ms: {last_err}"
    );
    match last_err {
        PagerError::Remote { code, .. } => PagerError::Remote { code, message: msg },
        PagerError::Io(ref io_err) => PagerError::Io(io::Error::new(io_err.kind(), msg)),
        _ => PagerError::Io(io::Error::other(msg)),
    }
}

fn check_covers(resolved: &ResolvedRange, start: u64, end: u64) -> Result<(), PagerError> {
    match resolved.present_offset.checked_add(resolved.present_len) {
        Some(present_end)
            if resolved.present_offset <= start
                && end <= present_end
                && present_end <= resolved.total_len =>
        {
            Ok(())
        }
        _ => Err(PagerError::Protocol(format!(
            "resolve_range returned a span of {} bytes at {} in a blob of {} for requested [{start}..{end})",
            resolved.present_len, resolved.present_offset, resolved.total_len
        ))),
    }
}

fn validate_no_peer_runs(runs: &[ExtentRun]) -> Result<(), PagerError> {
    for run in runs {
        if let ExtentSource::Peer {
            worker_id,
            job_id,
            placement_epoch,
            ..
        } = run.source
        {
            return Err(peer_run_error(
                run.guest_offset,
                run.len,
                worker_id,
                job_id,
                placement_epoch.0,
            ));
        }
    }
    Ok(())
}

fn peer_run_error(
    image_offset: u64,
    len: u64,
    worker_id: u64,
    job_id: rvisor_protocol::JobId,
    placement_epoch: u64,
) -> PagerError {
    PagerError::InvalidRequest(format!(
        "ExtentSource::Peer run at image offset {image_offset:#x} (len {len}, worker={worker_id}, job={job_id:?}, epoch={placement_epoch}) is not supported for Vivid RAM restore"
    ))
}

fn is_mappable(image_offset: u64, file_offset: u64, len: u64, host_page_size: u64) -> bool {
    host_page_size > 0
        && len > 0
        && image_offset.is_multiple_of(host_page_size)
        && file_offset.is_multiple_of(host_page_size)
        && len.is_multiple_of(host_page_size)
}

fn apply_piece_to_region<R: RamRegion + ?Sized>(
    region: &R,
    image_offset: u64,
    file: &File,
    file_offset: u64,
    len: u64,
) -> Result<ApplyStats, PagerError> {
    let page_size = region.host_page_size();
    if page_size == 0 {
        return Err(PagerError::InvalidConfig(
            "RamRegion::host_page_size must be non-zero".into(),
        ));
    }
    if len == 0 {
        return Ok(ApplyStats::default());
    }
    if is_mappable(image_offset, file_offset, len, page_size) {
        region.map_piece(image_offset, file.as_fd(), file_offset, len)?;
        return Ok(ApplyStats {
            bytes_mapped: len,
            bytes_filled: 0,
        });
    }

    let mut remaining = len;
    let mut cur_img = image_offset;
    let mut cur_file = file_offset;
    let mut buf = Vec::new();
    while remaining > 0 {
        let chunk_len = usize::try_from(remaining.min(MAX_FILL_CHUNK_BYTES as u64))
            .unwrap_or(MAX_FILL_CHUNK_BYTES);
        buf.resize(chunk_len, 0);
        file.read_exact_at(&mut buf, cur_file)?;
        region.fill(cur_img, &buf)?;
        remaining -= chunk_len as u64;
        cur_img += chunk_len as u64;
        cur_file += chunk_len as u64;
    }

    Ok(ApplyStats {
        bytes_mapped: 0,
        bytes_filled: len,
    })
}

fn file_identity(file: &File) -> Option<(u64, u64)> {
    file.metadata().ok().map(|m| (m.dev(), m.ino()))
}

#[derive(Default)]
struct PlanBuilder {
    pieces: Vec<RamPiece>,
    last_resident_key: Option<(BlobId, (u64, u64))>,
    files: HashMap<(BlobId, (u64, u64)), Arc<File>>,
}

impl PlanBuilder {
    /// One descriptor per cache file: a later answer for the same file is closed here, after the
    /// kept descriptor has taken the shared lock that answer may hold.
    fn shared_file(&mut self, file: File, key: Option<(BlobId, (u64, u64))>) -> Arc<File> {
        let Some(key) = key else {
            return Arc::new(file);
        };
        match self.files.entry(key) {
            Entry::Occupied(kept) => {
                let lock = kept.get().try_lock_shared();
                kept_or_later(kept.get(), file, lock)
            }
            Entry::Vacant(slot) => Arc::clone(slot.insert(Arc::new(file))),
        }
    }

    fn push_zero(&mut self, image_offset: u64, len: u64) {
        if len == 0 {
            return;
        }
        if let Some(RamPiece::Zero {
            image_offset: prev_off,
            len: prev_len,
        }) = self.pieces.last_mut()
            && *prev_off + *prev_len == image_offset
        {
            *prev_len += len;
            return;
        }
        self.pieces.push(RamPiece::Zero { image_offset, len });
        self.last_resident_key = None;
    }

    fn push_missing(&mut self, image_offset: u64, len: u64) {
        if len == 0 {
            return;
        }
        if let Some(RamPiece::Missing {
            image_offset: prev_off,
            len: prev_len,
        }) = self.pieces.last_mut()
            && *prev_off + *prev_len == image_offset
        {
            *prev_len += len;
            return;
        }
        self.pieces.push(RamPiece::Missing { image_offset, len });
        self.last_resident_key = None;
    }

    fn push_resident(
        &mut self,
        image_offset: u64,
        file: Arc<File>,
        file_offset: u64,
        len: u64,
        file_key: Option<(BlobId, (u64, u64))>,
    ) {
        if len == 0 {
            return;
        }
        if file_key.is_some()
            && self.last_resident_key == file_key
            && let Some(RamPiece::Resident {
                image_offset: prev_off,
                file: prev_file,
                file_offset: prev_foff,
                len: prev_len,
            }) = self.pieces.last_mut()
            && Arc::ptr_eq(prev_file, &file)
            && *prev_off + *prev_len == image_offset
            && *prev_foff + *prev_len == file_offset
        {
            *prev_len += len;
            return;
        }
        self.pieces.push(RamPiece::Resident {
            image_offset,
            file,
            file_offset,
            len,
        });
        self.last_resident_key = file_key;
    }
}

/// `kept` serves the piece unless it could not be locked for a reason other than an exclusive
/// holder; then `later` stays open for the piece with whatever lock it has. An exclusive holder
/// means `later` has no shared lock to lose.
fn kept_or_later(kept: &Arc<File>, later: File, lock: Result<(), TryLockError>) -> Arc<File> {
    match lock {
        Ok(()) | Err(TryLockError::WouldBlock) => Arc::clone(kept),
        Err(TryLockError::Error(_)) => Arc::new(later),
    }
}

/// Disjoint, non-adjacent half-open interval set `[start, end)` stored in a `BTreeMap`.
#[derive(Default)]
struct IntervalSet {
    intervals: BTreeMap<u64, u64>,
}

impl IntervalSet {
    fn contains_range(&self, start: u64, end: u64) -> bool {
        if start >= end {
            return true;
        }
        self.intervals
            .range(..=start)
            .next_back()
            .is_some_and(|(&s, &e)| s <= start && e >= end)
    }

    /// If `pos` lies inside a covered interval, return `Some(interval_end.min(limit))`; otherwise
    /// `None`.
    fn advance_if_covered(&self, pos: u64, limit: u64) -> Option<u64> {
        let (&s, &e) = self.intervals.range(..=pos).next_back()?;
        if s <= pos && e > pos {
            Some(e.min(limit))
        } else {
            None
        }
    }

    /// Insert `[start, end)` into the set, merging touching/overlapping intervals, and return
    /// the exact number of newly covered bytes that were not previously in the set.
    fn insert_range(&mut self, start: u64, end: u64) -> u64 {
        if start >= end {
            return 0;
        }

        let mut new_start = start;
        let mut new_end = end;
        let mut already_covered = 0u64;
        let mut to_remove = Vec::new();

        if let Some((&s, &e)) = self.intervals.range(..=start).next_back()
            && e >= start
        {
            to_remove.push(s);
            new_start = new_start.min(s);
            new_end = new_end.max(e);
            already_covered = already_covered.saturating_add(e.min(end).saturating_sub(start));
        }

        for (&s, &e) in self
            .intervals
            .range((Bound::Excluded(start), Bound::Included(end)))
        {
            to_remove.push(s);
            new_end = new_end.max(e);
            already_covered = already_covered.saturating_add(e.min(end).saturating_sub(s));
        }

        for k in to_remove {
            self.intervals.remove(&k);
        }
        self.intervals.insert(new_start, new_end);

        (end - start).saturating_sub(already_covered)
    }

    /// Return all uncovered subranges of `[start, end)` in ascending order.
    fn missing_subranges(&self, start: u64, end: u64) -> Vec<(u64, u64)> {
        if start >= end {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut cur = start;
        if let Some((&_s, &e)) = self.intervals.range(..=start).next_back()
            && e > cur
        {
            cur = e.min(end);
        }
        for (&s, &e) in self.intervals.range(cur..end) {
            if s > cur {
                out.push((cur, s.min(end)));
            }
            if e > cur {
                cur = e.min(end);
            }
            if cur >= end {
                break;
            }
        }
        if cur < end {
            out.push((cur, end));
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Unit tests (in-memory region + in-memory source)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::fs::{self, OpenOptions};
    use std::path::PathBuf;
    use std::sync::Barrier;
    use std::thread;

    use rvisor_blob::{
        BlobStore, DEFAULT_FETCH_UNIT, EXTENT_PAGE_SIZE, ExtentTreeNode, MemoryStore,
    };
    use rvisor_protocol::{JobId, PlacementEpoch};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rvisor-ram-restore-unit-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Clone, Debug, Eq, PartialEq)]
    enum RegionOp {
        MapPiece {
            image_offset: u64,
            file_offset: u64,
            len: u64,
        },
        Fill {
            image_offset: u64,
            len: u64,
        },
    }

    struct MemoryRamRegion {
        page_size: u64,
        inner: Mutex<(Vec<u8>, Vec<RegionOp>)>,
        fail_next: Mutex<Option<usize>>,
    }

    impl MemoryRamRegion {
        fn new(ram_bytes: usize, page_size: u64) -> Self {
            Self {
                page_size,
                inner: Mutex::new((vec![0u8; ram_bytes], Vec::new())),
                fail_next: Mutex::new(None),
            }
        }

        /// Inject a single `io::Error` after `skip` successful `map_piece`/`fill` calls.
        fn fail_after(&self, skip: usize) {
            *self.fail_next.lock().unwrap() = Some(skip);
        }

        fn check_injected_error(&self) -> io::Result<()> {
            let mut guard = self.fail_next.lock().unwrap();
            if let Some(remaining) = *guard {
                if remaining == 0 {
                    *guard = None;
                    return Err(io::Error::other("injected region failure"));
                }
                *guard = Some(remaining - 1);
            }
            Ok(())
        }

        fn image(&self) -> Vec<u8> {
            self.inner.lock().unwrap().0.clone()
        }

        fn ops(&self) -> Vec<RegionOp> {
            self.inner.lock().unwrap().1.clone()
        }

        fn write_guest_bytes(&self, offset: usize, bytes: &[u8]) {
            let mut guard = self.inner.lock().unwrap();
            guard.0[offset..offset + bytes.len()].copy_from_slice(bytes);
        }
    }

    impl RamRegion for MemoryRamRegion {
        fn map_piece(
            &self,
            image_offset: u64,
            file: BorrowedFd<'_>,
            file_offset: u64,
            len: u64,
        ) -> io::Result<()> {
            self.check_injected_error()?;
            assert!(
                image_offset.is_multiple_of(self.page_size)
                    && file_offset.is_multiple_of(self.page_size)
                    && len.is_multiple_of(self.page_size),
                "map_piece called with unaligned args: img={image_offset} file={file_offset} len={len} page={}",
                self.page_size
            );
            let dup = File::from(file.try_clone_to_owned()?);
            let mut buf = vec![0u8; len as usize];
            dup.read_exact_at(&mut buf, file_offset)?;

            let mut guard = self.inner.lock().unwrap();
            let start = image_offset as usize;
            let end = start + buf.len();
            if end > guard.0.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "map_piece out of region bounds",
                ));
            }
            guard.0[start..end].copy_from_slice(&buf);
            guard.1.push(RegionOp::MapPiece {
                image_offset,
                file_offset,
                len,
            });
            Ok(())
        }

        fn fill(&self, image_offset: u64, bytes: &[u8]) -> io::Result<()> {
            self.check_injected_error()?;
            let mut guard = self.inner.lock().unwrap();
            let start = image_offset as usize;
            let end = start + bytes.len();
            if end > guard.0.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "fill out of region bounds",
                ));
            }
            guard.0[start..end].copy_from_slice(bytes);
            guard.1.push(RegionOp::Fill {
                image_offset,
                len: bytes.len() as u64,
            });
            Ok(())
        }

        fn host_page_size(&self) -> u64 {
            self.page_size
        }
    }

    struct MemoryBlobEntry {
        path: PathBuf,
        total_len: u64,
        present_units: HashSet<u32>,
    }

    struct InMemorySource {
        dir: TempDir,
        store: Arc<MemoryStore>,
        unit_bytes: u64,
        blobs: HashMap<BlobId, MemoryBlobEntry>,
        query_calls: Arc<AtomicU64>,
        resolve_calls: Arc<AtomicU64>,
        fetches_per_unit: Arc<Mutex<HashMap<(BlobId, u32), u64>>>,
        resolve_delay: Duration,
        coalesce_resolve_span: bool,
    }

    impl InMemorySource {
        fn new(label: &str, store: Arc<MemoryStore>, unit_bytes: u64) -> Self {
            Self {
                dir: TempDir::new(label),
                store,
                unit_bytes,
                blobs: HashMap::new(),
                query_calls: Arc::new(AtomicU64::new(0)),
                resolve_calls: Arc::new(AtomicU64::new(0)),
                fetches_per_unit: Arc::new(Mutex::new(HashMap::new())),
                resolve_delay: Duration::ZERO,
                coalesce_resolve_span: false,
            }
        }

        fn with_resolve_delay(mut self, delay: Duration) -> Self {
            self.resolve_delay = delay;
            self
        }

        fn with_coalesced_resolve_span(mut self) -> Self {
            self.coalesce_resolve_span = true;
            self
        }

        fn ensure_entry(&mut self, blob_id: BlobId) -> &mut MemoryBlobEntry {
            if !self.blobs.contains_key(&blob_id) {
                let data = self.store.get(&blob_id).expect("blob in store");
                let path = self.dir.0.join(format!("blob-{}", self.blobs.len()));
                let f = OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .read(true)
                    .write(true)
                    .open(&path)
                    .expect("create sparse file");
                f.set_len(data.len() as u64).expect("set_len");
                self.blobs.insert(
                    blob_id,
                    MemoryBlobEntry {
                        path,
                        total_len: data.len() as u64,
                        present_units: HashSet::new(),
                    },
                );
            }
            self.blobs.get_mut(&blob_id).unwrap()
        }

        fn warm_unit(&mut self, blob_id: BlobId, unit_idx: u32) {
            let data = self.store.get(&blob_id).expect("blob in store");
            let unit_bytes = self.unit_bytes;
            let entry = self.ensure_entry(blob_id);
            let start = u64::from(unit_idx) * unit_bytes;
            let end = (start + unit_bytes).min(entry.total_len);
            if start < end {
                let f = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&entry.path)
                    .expect("open cache file");
                f.write_all_at(&data[start as usize..end as usize], start)
                    .expect("write unit");
                entry.present_units.insert(unit_idx);
            }
        }

        fn warm_all(&mut self, tree: &ExtentTree) {
            for run in tree.all_runs() {
                if let ExtentSource::Blob {
                    blob_id,
                    blob_offset,
                } = run.source
                {
                    let start_u = (u64::from(blob_offset) / self.unit_bytes) as u32;
                    let end_u = ((u64::from(blob_offset) + run.len - 1) / self.unit_bytes) as u32;
                    for u in start_u..=end_u {
                        self.warm_unit(blob_id, u);
                    }
                }
            }
        }

        fn total_unit_fetches(&self) -> u64 {
            self.fetches_per_unit.lock().unwrap().values().sum()
        }
    }

    impl BlobRangeSource for InMemorySource {
        fn query_present(
            &mut self,
            blob_id: BlobId,
            offset: u64,
            len: u64,
        ) -> Result<Option<ResolvedRange>, PagerError> {
            self.query_calls.fetch_add(1, Ordering::Relaxed);
            let Some(entry) = self.blobs.get(&blob_id) else {
                return Ok(None);
            };
            let end = offset.checked_add(len).ok_or(PagerError::OutOfBounds {
                offset,
                len,
                total: entry.total_len,
            })?;
            if end > entry.total_len {
                return Err(PagerError::OutOfBounds {
                    offset,
                    len,
                    total: entry.total_len,
                });
            }
            if len == 0 {
                return Ok(None);
            }
            let first = (offset / self.unit_bytes) as u32;
            let last = ((end - 1) / self.unit_bytes) as u32;
            let Some(start_u) = (first..=last).find(|u| entry.present_units.contains(u)) else {
                return Ok(None);
            };
            let mut end_u = start_u;
            while end_u < last && entry.present_units.contains(&(end_u + 1)) {
                end_u += 1;
            }
            let present_offset = u64::from(start_u) * self.unit_bytes;
            let present_end = ((u64::from(end_u) + 1) * self.unit_bytes).min(entry.total_len);
            let file = File::open(&entry.path)?;
            Ok(Some(ResolvedRange {
                file,
                present_offset,
                present_len: present_end - present_offset,
                total_len: entry.total_len,
            }))
        }

        fn resolve_range(
            &mut self,
            blob_id: BlobId,
            offset: u64,
            len: u64,
        ) -> Result<ResolvedRange, PagerError> {
            self.resolve_calls.fetch_add(1, Ordering::Relaxed);
            if !self.resolve_delay.is_zero() {
                thread::sleep(self.resolve_delay);
            }
            let data = self.store.get(&blob_id)?;
            let total_len = data.len() as u64;
            let end = offset.checked_add(len).ok_or(PagerError::OutOfBounds {
                offset,
                len,
                total: total_len,
            })?;
            if end > total_len {
                return Err(PagerError::OutOfBounds {
                    offset,
                    len,
                    total: total_len,
                });
            }
            let first = (offset / self.unit_bytes) as u32;
            let last = if len == 0 {
                first
            } else {
                ((end - 1) / self.unit_bytes) as u32
            };
            let _ = self.ensure_entry(blob_id);
            for u in first..=last {
                let already = self.blobs[&blob_id].present_units.contains(&u);
                if !already {
                    self.warm_unit(blob_id, u);
                    *self
                        .fetches_per_unit
                        .lock()
                        .unwrap()
                        .entry((blob_id, u))
                        .or_insert(0) += 1;
                }
            }
            let mut span_first = first;
            let mut span_last = last;
            if self.coalesce_resolve_span {
                let present = &self.blobs[&blob_id].present_units;
                while span_first > 0 && present.contains(&(span_first - 1)) {
                    span_first -= 1;
                }
                while present.contains(&(span_last + 1)) {
                    span_last += 1;
                }
            }
            let present_offset = u64::from(span_first) * self.unit_bytes;
            let present_end = ((u64::from(span_last) + 1) * self.unit_bytes).min(total_len);
            let file = File::open(&self.blobs[&blob_id].path)?;
            Ok(ResolvedRange {
                file,
                present_offset,
                present_len: present_end - present_offset,
                total_len,
            })
        }
    }

    fn pattern_bytes(len: usize, seed: u8) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let mut s = 0x9E37_79B9_7F4A_7C15u64 ^ (u64::from(seed) << 40);
        for (i, b) in out.iter_mut().enumerate() {
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407 ^ (i as u64));
            let v = (s >> 56) as u8;
            *b = if v == 0 { 0xA5 } else { v };
        }
        out
    }

    /// Build a sample RAM image with leading zero run, a small data run, a middle zero run,
    /// a multi-unit data run (3 fetch units = 768 KiB), and a trailing zero run.
    fn build_sample_ram_image(unit: usize) -> Vec<u8> {
        let mut ram = vec![0u8; 6 * unit];
        // [0, 1*unit): zero
        // [1*unit, 1*unit + 32 KiB): small data run
        let small = pattern_bytes(32 * 1024, 1);
        ram[unit..unit + 32 * 1024].copy_from_slice(&small);
        // [1*unit + 32 KiB, 2*unit): zero
        // [2*unit, 5*unit): 3-unit data run (768 KiB when unit = 256 KiB)
        let multi = pattern_bytes(3 * unit, 2);
        ram[2 * unit..5 * unit].copy_from_slice(&multi);
        // [5*unit, 6*unit): zero
        ram
    }

    #[test]
    fn interval_set_merge_bridge_and_newly_covered() {
        let mut set = IntervalSet::default();
        assert_eq!(set.missing_subranges(0, 100), vec![(0, 100)]);
        assert_eq!(set.insert_range(10, 20), 10);
        assert_eq!(set.insert_range(30, 40), 10);
        assert_eq!(
            set.missing_subranges(0, 50),
            vec![(0, 10), (20, 30), (40, 50)]
        );
        // Bridge touching both
        assert_eq!(set.insert_range(20, 30), 10);
        assert!(set.contains_range(10, 40));
        assert_eq!(set.intervals.len(), 1);
        // Partial overlap on both sides
        assert_eq!(set.insert_range(5, 45), 10);
        assert_eq!(set.insert_range(15, 25), 0);
        assert_eq!(set.missing_subranges(0, 50), vec![(0, 5), (45, 50)]);
    }

    #[test]
    fn full_resident_plan_has_no_missing_and_skips_zero_runs() {
        let unit = DEFAULT_FETCH_UNIT;
        let ram = build_sample_ram_image(unit);
        let store = Arc::new(MemoryStore::new());
        let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();

        let mut source = InMemorySource::new("full-res", Arc::clone(&store), unit as u64);
        source.warm_all(&tree);

        let mut plan = RamRestorePlan::build(&tree, ram.len() as u64, &mut source).unwrap();
        assert_eq!(plan.missing_bytes(), 0);
        assert!(plan.missing_ranges().is_empty());
        assert_eq!(plan.resident_bytes(), (32 * 1024 + 3 * unit) as u64);
        assert_eq!(plan.zero_bytes(), ram.len() as u64 - plan.resident_bytes());
        // Only the 2 non-zero data runs triggered query_present; zero runs caused 0 requests.
        assert_eq!(source.query_calls.load(Ordering::Relaxed), 2);
        assert_eq!(source.resolve_calls.load(Ordering::Relaxed), 0);
        assert_eq!(source.total_unit_fetches(), 0);

        let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
        let stats = plan.apply_resident(&region).unwrap();
        assert_eq!(stats.bytes_mapped, plan.resident_bytes());
        assert_eq!(stats.bytes_filled, 0);
        assert_eq!(region.image(), ram);

        // Zero runs and resident ranges resolved via on_missing make 0 pager requests.
        let resolver =
            RamRestoreResolver::from_plan(tree, &plan, source, Arc::clone(&region), 64).unwrap();
        resolver.on_missing(0, unit as u64).unwrap();
        resolver
            .on_missing((2 * unit) as u64, EXTENT_PAGE_SIZE)
            .unwrap();
        let c = resolver.counters();
        assert_eq!(c.faults_resolved, 0);
        assert_eq!(c.bytes_fetched_by_faults, 0);
        assert_eq!(c.pager_requests, 2);
        assert!(resolver.first_touch_order().is_empty());
    }

    #[test]
    fn partly_resident_plan_and_demand_faults_unit() {
        let unit = DEFAULT_FETCH_UNIT;
        let ram = build_sample_ram_image(unit);
        let store = Arc::new(MemoryStore::new());
        let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();

        // Warm only unit 1 (middle unit) of the 3-unit run [2*unit, 5*unit).
        let multi_run = tree
            .all_runs()
            .into_iter()
            .find(|r| r.guest_offset == (2 * unit) as u64)
            .unwrap();
        let ExtentSource::Blob {
            blob_id: multi_blob,
            blob_offset: multi_boff,
        } = multi_run.source
        else {
            panic!("expected Blob");
        };
        assert_eq!(multi_boff, 0);

        let mut source = InMemorySource::new("partly", Arc::clone(&store), unit as u64);
        let query_calls = Arc::clone(&source.query_calls);
        let resolve_calls = Arc::clone(&source.resolve_calls);
        let fetches = Arc::clone(&source.fetches_per_unit);
        source.warm_unit(multi_blob, 1);

        let mut plan = RamRestorePlan::build(&tree, ram.len() as u64, &mut source).unwrap();
        assert_eq!(plan.resident_pieces(), 1);
        assert_eq!(plan.resident_bytes(), unit as u64);
        assert_eq!(plan.missing_bytes(), (32 * 1024 + 2 * unit) as u64);
        assert_eq!(
            plan.missing_ranges(),
            vec![
                (unit as u64, 32 * 1024),
                ((2 * unit) as u64, unit as u64),
                ((4 * unit) as u64, unit as u64),
            ]
        );
        assert_eq!(resolve_calls.load(Ordering::Relaxed), 0);
        assert_eq!(fetches.lock().unwrap().values().sum::<u64>(), 0);

        let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
        let applied = plan.apply_resident(&region).unwrap();
        assert_eq!(applied.bytes_mapped, unit as u64);
        assert_eq!(applied.bytes_filled, 0);
        assert_eq!(resolve_calls.load(Ordering::Relaxed), 0);
        assert_eq!(
            &region.image()[3 * unit..4 * unit],
            &ram[3 * unit..4 * unit]
        );

        let plan_queries = query_calls.load(Ordering::Relaxed);
        let resolver =
            RamRestoreResolver::from_plan(tree, &plan, source, Arc::clone(&region), 2).unwrap();

        // Fault one 4 KiB page inside missing unit 0 of the 3-unit run: brings in entire unit.
        resolver
            .on_missing((2 * unit + 8192) as u64, EXTENT_PAGE_SIZE)
            .unwrap();
        assert_eq!(resolve_calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            &region.image()[2 * unit..3 * unit],
            &ram[2 * unit..3 * unit]
        );
        // Unit 2 of the 3-unit run must still be untouched (zeros).
        assert!(region.image()[4 * unit..5 * unit].iter().all(|&b| b == 0));

        // Second fault in the same unit makes NO request.
        resolver
            .on_missing((2 * unit + 128 * 1024) as u64, EXTENT_PAGE_SIZE)
            .unwrap();
        assert_eq!(resolve_calls.load(Ordering::Relaxed), 1);

        // Fault remaining missing pieces via resolve_in_order.
        resolver
            .resolve_in_order(&[
                ((unit + 4096) as u64, EXTENT_PAGE_SIZE),
                ((4 * unit) as u64, EXTENT_PAGE_SIZE),
            ])
            .unwrap();

        assert_eq!(region.image(), ram);
        let c = resolver.counters();
        assert_eq!(c.resident_pieces_at_plan, 1);
        assert_eq!(c.resident_bytes_at_plan, unit as u64);
        assert_eq!(c.bytes_fetched_by_faults, plan.missing_bytes());
        assert_eq!(c.bytes_mapped, plan.resident_bytes() + plan.missing_bytes());
        assert_eq!(c.bytes_filled, 0);
        assert_eq!(c.faults_resolved, 3);
        assert_eq!(c.pager_requests, plan_queries + 3);
        // First-touch list was capped at max_first_touch = 2!
        assert_eq!(
            resolver.first_touch_order(),
            vec![
                ((2 * unit + 8192) as u64, EXTENT_PAGE_SIZE),
                ((unit + 4096) as u64, EXTENT_PAGE_SIZE),
            ]
        );
    }

    #[test]
    fn concurrent_faults_same_unit_fetch_once_and_all_see_data() {
        let unit = 64 * 1024; // 64 KiB fetch unit for fast multi-unit test
        let ram = pattern_bytes(8 * unit, 9);
        let store = Arc::new(MemoryStore::new());
        let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();

        let source = InMemorySource::new("conc", Arc::clone(&store), unit as u64)
            .with_resolve_delay(Duration::from_millis(5));
        let fetches = Arc::clone(&source.fetches_per_unit);
        let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));

        let (plan, resolver) =
            RamRestoreResolver::prepare(tree, ram.len() as u64, source, Arc::clone(&region), 64)
                .unwrap();
        assert_eq!(plan.missing_bytes(), ram.len() as u64);
        let resolver = Arc::new(resolver);

        let threads = 8usize;
        let barrier = Arc::new(Barrier::new(threads));
        let deadline = Instant::now() + Duration::from_secs(10);

        let handles: Vec<_> = (0..threads)
            .map(|tid| {
                let res = Arc::clone(&resolver);
                let reg = Arc::clone(&region);
                let bar = Arc::clone(&barrier);
                let expected = ram.clone();
                thread::spawn(move || {
                    bar.wait();
                    // First, all 8 threads collide on unit 0 at different offsets simultaneously.
                    let off0 = ((tid * 4096) % unit) as u64;
                    res.on_missing(off0, 4096).unwrap();
                    assert!(Instant::now() < deadline, "wait exceeded bound");
                    assert_eq!(
                        &reg.image()[off0 as usize..off0 as usize + 4096],
                        &expected[off0 as usize..off0 as usize + 4096]
                    );

                    // Then fault deterministic pseudo-random pages across all 8 units.
                    let mut state = (tid as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    for step in 0..32u64 {
                        state = state
                            .wrapping_mul(6364136223846793005)
                            .wrapping_add(1442695040888963407 ^ step);
                        let page_idx = (state as usize) % (expected.len() / 4096);
                        let off = (page_idx * 4096) as u64;
                        res.on_missing(off, 4096).unwrap();
                        assert!(Instant::now() < deadline, "wait exceeded bound");
                        assert_eq!(
                            &reg.image()[off as usize..off as usize + 4096],
                            &expected[off as usize..off as usize + 4096]
                        );
                    }
                    // Cover every unit cleanly so the whole image is populated.
                    for u in 0..8usize {
                        res.on_missing((u * unit) as u64, 4096).unwrap();
                    }
                })
            })
            .collect();

        for h in handles {
            h.join().expect("worker thread panicked");
        }

        assert_eq!(region.image(), ram);
        let fetch_map = fetches.lock().unwrap();
        assert_eq!(fetch_map.len(), 8);
        for (&(_blob, u), &count) in fetch_map.iter() {
            assert_eq!(count, 1, "unit {u} was fetched {count} times instead of 1");
        }
        let c = resolver.counters();
        assert_eq!(c.bytes_fetched_by_faults, ram.len() as u64);
        assert!(c.total_blocked > Duration::ZERO);
    }

    #[test]
    fn sixteen_kib_host_page_routes_unaligned_to_fill_and_aligned_to_map() {
        let page16k = 16 * 1024u64;
        let unit = 64 * 1024usize;
        let mut ram = vec![0u8; 3 * unit];
        // Aligned 32 KiB run at 0..32 KiB (image_offset=0, file_offset=0, len=32 KiB -> map_piece).
        ram[0..32 * 1024].copy_from_slice(&pattern_bytes(32 * 1024, 3));
        // Unaligned 4 KiB run at 64 KiB + 4 KiB (image_offset not 16 KiB-aligned, len=4 KiB -> fill).
        ram[unit + 4096..unit + 8192].copy_from_slice(&pattern_bytes(4096, 4));
        // Aligned offset 2*unit, unaligned len 20 KiB -> fill (faulted on demand).
        ram[2 * unit..2 * unit + 20 * 1024].copy_from_slice(&pattern_bytes(20 * 1024, 5));

        let store = Arc::new(MemoryStore::new());
        let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();

        // Warm the first two runs, leave the third missing.
        let mut source = InMemorySource::new("16k", Arc::clone(&store), unit as u64);
        for run in tree.all_runs() {
            if run.guest_offset < (2 * unit) as u64
                && let ExtentSource::Blob { blob_id, .. } = run.source
            {
                source.warm_unit(blob_id, 0);
            }
        }

        let region = Arc::new(MemoryRamRegion::new(ram.len(), page16k));
        let (plan, resolver) =
            RamRestoreResolver::prepare(tree, ram.len() as u64, source, Arc::clone(&region), 16)
                .unwrap();
        assert_eq!(plan.resident_bytes(), (32 * 1024 + 4096) as u64);
        assert_eq!(plan.missing_bytes(), (20 * 1024) as u64);

        // Trigger demand fault for the third run (20 KiB -> must go through fill).
        resolver.on_missing((2 * unit) as u64, 4096).unwrap();

        assert_eq!(region.image(), ram);
        let ops = region.ops();
        assert!(ops.contains(&RegionOp::MapPiece {
            image_offset: 0,
            file_offset: 0,
            len: 32 * 1024,
        }));
        assert!(ops.contains(&RegionOp::Fill {
            image_offset: (unit + 4096) as u64,
            len: 4096,
        }));
        assert!(ops.contains(&RegionOp::Fill {
            image_offset: (2 * unit) as u64,
            len: 20 * 1024,
        }));

        let c = resolver.counters();
        assert_eq!(c.bytes_mapped, 32 * 1024);
        assert_eq!(c.bytes_filled, 4096 + 20 * 1024);
    }

    #[test]
    fn refuses_peer_run_size_mismatch_and_out_of_bounds_fault() {
        let store = Arc::new(MemoryStore::new());
        let ram = pattern_bytes(16 * 1024, 7);
        let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 64 * 1024, &[]).unwrap();

        let mut source = InMemorySource::new("errors", Arc::clone(&store), 64 * 1024);

        // Wrong ram_bytes is refused.
        let err = RamRestorePlan::build(&tree, ram.len() as u64 + 4096, &mut source).unwrap_err();
        assert!(matches!(err, PagerError::InvalidRequest(_)));

        // Out-of-bounds fault is an error, never a panic.
        let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
        let (_plan, resolver) =
            RamRestoreResolver::prepare(tree, ram.len() as u64, source, region, 8).unwrap();
        assert!(matches!(
            resolver.on_missing(ram.len() as u64, 4096),
            Err(PagerError::OutOfBounds { .. })
        ));
        assert!(matches!(
            resolver.on_missing(ram.len() as u64 - 4096, 8192),
            Err(PagerError::OutOfBounds { .. })
        ));
        assert!(matches!(
            resolver.on_missing(u64::MAX, 4096),
            Err(PagerError::OutOfBounds { .. })
        ));

        // Tree containing an ExtentSource::Peer run is refused with a clear error.
        let peer_leaf = ExtentTreeNode::Leaf {
            bucket_index: 0,
            runs: vec![ExtentRun {
                guest_offset: 0,
                len: 4096,
                source: ExtentSource::Peer {
                    worker_id: 3,
                    job_id: JobId::new(1, 5),
                    placement_epoch: PlacementEpoch(2),
                    src_offset: 0,
                },
            }],
        };
        let (peer_root, _) = store.put_index(&peer_leaf.to_envelope().unwrap()).unwrap();
        let peer_tree = ExtentTree::load(store.as_ref(), peer_root, 4096).unwrap();
        let mut source2 = InMemorySource::new("peer-err", Arc::clone(&store), 64 * 1024);
        let err = RamRestorePlan::build(&peer_tree, 4096, &mut source2).unwrap_err();
        assert!(
            matches!(err, PagerError::InvalidRequest(ref msg) if msg.contains("Peer")),
            "expected clear Peer error, got {err:?}"
        );
        let err = fetch_image_ranges(&peer_tree, &[(0, 4096)], &mut source2).unwrap_err();
        assert!(
            matches!(err, PagerError::InvalidRequest(ref msg) if msg.contains("Peer")),
            "expected clear Peer error, got {err:?}"
        );
    }

    #[test]
    fn on_missing_preserves_already_in_place_bytes_when_resolve_span_overlaps() {
        let unit = DEFAULT_FETCH_UNIT; // 256 KiB
        let ram = pattern_bytes(2 * unit, 19);
        let store = Arc::new(MemoryStore::new());
        let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();

        let ExtentSource::Blob { blob_id, .. } = tree.all_runs()[0].source else {
            panic!("expected Blob run");
        };

        // Warm unit 0 ([0, 256 KiB)) at plan time; leave unit 1 ([256 KiB, 512 KiB)) missing.
        // Enable coalesced resolve spans so resolve_range for unit 1 returns [0, 512 KiB).
        let mut source = InMemorySource::new("overlap-preserve", Arc::clone(&store), unit as u64)
            .with_coalesced_resolve_span();
        source.warm_unit(blob_id, 0);

        let mut plan = RamRestorePlan::build(&tree, ram.len() as u64, &mut source).unwrap();
        assert_eq!(plan.resident_bytes(), unit as u64);
        assert_eq!(plan.missing_bytes(), unit as u64);

        let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
        let applied = plan.apply_resident(&region).unwrap();
        assert_eq!(applied.bytes_mapped, unit as u64);
        assert_eq!(applied.bytes_filled, 0);

        let resolver =
            RamRestoreResolver::from_plan(tree, &plan, source, Arc::clone(&region), 16).unwrap();

        // Simulate guest vCPU mutating pages in the already-in-place prefix [0, 256 KiB).
        let guest_dirty = vec![0xEEu8; 8192];
        region.write_guest_bytes(4096, &guest_dirty);
        let ops_before_fault = region.ops().len();
        let counters_before = resolver.counters();

        // Fault on [256 KiB, 260 KiB); resolve_range returns the coalesced [0, 512 KiB) span.
        resolver.on_missing(unit as u64, EXTENT_PAGE_SIZE).unwrap();

        let img = region.image();
        // Modified guest bytes in [0, 256 KiB) MUST survive untouched.
        assert_eq!(
            &img[4096..4096 + guest_dirty.len()],
            &guest_dirty[..],
            "already-in-place guest-modified bytes were overwritten by on_missing"
        );
        // Unmodified bytes in [0, 256 KiB) remain snapshot bytes.
        assert_eq!(&img[0..4096], &ram[0..4096]);
        // Faulted half [256 KiB, 512 KiB) now holds snapshot bytes.
        assert_eq!(&img[unit..2 * unit], &ram[unit..2 * unit]);

        // Only the uncovered subrange [256 KiB, 512 KiB) was applied during the fault.
        assert_eq!(
            &region.ops()[ops_before_fault..],
            &[RegionOp::MapPiece {
                image_offset: unit as u64,
                file_offset: unit as u64,
                len: unit as u64,
            }]
        );

        let counters_after = resolver.counters();
        let delta_mapped = counters_after.bytes_mapped - counters_before.bytes_mapped;
        let delta_filled = counters_after.bytes_filled - counters_before.bytes_filled;
        let delta_fetched =
            counters_after.bytes_fetched_by_faults - counters_before.bytes_fetched_by_faults;
        assert_eq!(delta_fetched, unit as u64);
        assert_eq!(delta_mapped + delta_filled, delta_fetched);
        assert_eq!(
            counters_after.bytes_mapped + counters_after.bytes_filled,
            ram.len() as u64
        );
    }

    #[test]
    fn on_missing_splits_around_interior_in_place_island() {
        let unit = 64 * 1024usize;
        let ram = pattern_bytes(3 * unit, 21);
        let store = Arc::new(MemoryStore::new());
        let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();
        let ExtentSource::Blob { blob_id, .. } = tree.all_runs()[0].source else {
            panic!("expected Blob run");
        };

        // Warm unit 1 (middle) at plan time; unit 0 and unit 2 are missing.
        // Wrap a source that returns the full [0, 3*unit) span when unit 0 is faulted
        // (simulating a source that brings in unit 0 and unit 2 together with unit 1).
        struct WideSpanSource {
            inner: InMemorySource,
            blob_id: BlobId,
        }
        impl BlobRangeSource for WideSpanSource {
            fn query_present(
                &mut self,
                blob_id: BlobId,
                offset: u64,
                len: u64,
            ) -> Result<Option<ResolvedRange>, PagerError> {
                self.inner.query_present(blob_id, offset, len)
            }
            fn resolve_range(
                &mut self,
                blob_id: BlobId,
                offset: u64,
                len: u64,
            ) -> Result<ResolvedRange, PagerError> {
                if blob_id == self.blob_id {
                    // Warm unit 2 as well so coalesced span covers [0, 3*unit).
                    self.inner.warm_unit(blob_id, 2);
                }
                self.inner.resolve_range(blob_id, offset, len)
            }
        }

        let mut base = InMemorySource::new("interior-island", Arc::clone(&store), unit as u64)
            .with_coalesced_resolve_span();
        base.warm_unit(blob_id, 1);
        let source = WideSpanSource {
            inner: base,
            blob_id,
        };

        let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
        let (plan, resolver) =
            RamRestoreResolver::prepare(tree, ram.len() as u64, source, Arc::clone(&region), 16)
                .unwrap();
        assert_eq!(plan.resident_bytes(), unit as u64);

        // Guest modifies the already-in-place middle unit.
        let dirty_mid = vec![0xDDu8; unit];
        region.write_guest_bytes(unit, &dirty_mid);
        let ops_before = region.ops().len();
        let c_before = resolver.counters();

        resolver.on_missing(0, EXTENT_PAGE_SIZE).unwrap();

        let img = region.image();
        assert_eq!(&img[0..unit], &ram[0..unit]);
        assert_eq!(&img[unit..2 * unit], &dirty_mid[..]);
        assert_eq!(&img[2 * unit..3 * unit], &ram[2 * unit..3 * unit]);
        assert_eq!(
            &region.ops()[ops_before..],
            &[
                RegionOp::MapPiece {
                    image_offset: 0,
                    file_offset: 0,
                    len: unit as u64,
                },
                RegionOp::MapPiece {
                    image_offset: (2 * unit) as u64,
                    file_offset: (2 * unit) as u64,
                    len: unit as u64,
                },
            ]
        );
        let c_after = resolver.counters();
        let delta_applied = (c_after.bytes_mapped - c_before.bytes_mapped)
            + (c_after.bytes_filled - c_before.bytes_filled);
        let delta_fetched = c_after.bytes_fetched_by_faults - c_before.bytes_fetched_by_faults;
        assert_eq!(delta_fetched, (2 * unit) as u64);
        assert_eq!(delta_applied, delta_fetched);
    }

    #[test]
    fn apply_resident_second_call_and_after_prepare_does_not_overwrite() {
        let unit = 64 * 1024usize;
        let ram = pattern_bytes(2 * unit, 23);
        let store = Arc::new(MemoryStore::new());
        let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();
        let ExtentSource::Blob { blob_id, .. } = tree.all_runs()[0].source else {
            panic!("expected Blob run");
        };

        // 1. Explicit build -> apply_resident -> guest write + fault -> second apply_resident.
        let mut source = InMemorySource::new("reapply-1", Arc::clone(&store), unit as u64);
        source.warm_unit(blob_id, 0);
        let mut plan = RamRestorePlan::build(&tree, ram.len() as u64, &mut source).unwrap();
        let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
        let first = plan.apply_resident(&region).unwrap();
        assert_eq!(first.bytes_mapped, unit as u64);
        assert_eq!(first.bytes_filled, 0);

        let resolver =
            RamRestoreResolver::from_plan(tree.clone(), &plan, source, Arc::clone(&region), 8)
                .unwrap();
        let dirty = vec![0xCCu8; 4096];
        region.write_guest_bytes(0, &dirty);
        resolver.on_missing(unit as u64, 4096).unwrap();

        let ops_before = region.ops().len();
        let second = plan.apply_resident(&region).unwrap();
        assert_eq!(second, ApplyStats::default());
        assert_eq!(region.ops().len(), ops_before);
        assert_eq!(&region.image()[0..4096], &dirty[..]);
        assert_eq!(plan.counters().bytes_mapped, unit as u64);
        assert_eq!(plan.counters().bytes_filled, 0);

        // 2. prepare -> guest write + fault -> apply_resident on returned plan.
        let mut source2 = InMemorySource::new("reapply-2", Arc::clone(&store), unit as u64);
        source2.warm_unit(blob_id, 0);
        let region2 = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
        let (mut plan2, resolver2) =
            RamRestoreResolver::prepare(tree, ram.len() as u64, source2, Arc::clone(&region2), 8)
                .unwrap();
        region2.write_guest_bytes(4096, &dirty);
        resolver2.on_missing(unit as u64, 4096).unwrap();

        let ops_before2 = region2.ops().len();
        let again = plan2.apply_resident(&region2).unwrap();
        assert_eq!(again, ApplyStats::default());
        assert_eq!(region2.ops().len(), ops_before2);
        assert_eq!(&region2.image()[4096..8192], &dirty[..]);
        assert_eq!(plan2.counters().bytes_mapped, unit as u64);
    }

    #[test]
    fn shared_blob_nonzero_blob_offsets_and_unit_clipping_in_build_and_on_missing() {
        let unit = 64 * 1024usize;
        let ram_len = 8 * unit; // 512 KiB
        let mut ram = vec![0u8; ram_len];

        // Seven non-zero runs separated by zero gaps, packed into ONE shared 192 KiB blob (3 units):
        //   Run A: guest [0..16K)     -> blob [0..16K)     (unit 0 head)
        //   Run B: guest [64K..84K)   -> blob [16K..36K)   (strictly interior to unit 0)
        //   Run C: guest [192K..256K) -> blob [36K..100K)  (straddles unit 0 and unit 1)
        //   Run D: guest [320K..348K) -> blob [100K..128K) (unit 1 tail)
        //   Run E: guest [384K..404K) -> blob [128K..148K) (unit 2 head)
        //   Run F: guest [448K..476K) -> blob [148K..176K) (strictly interior to unit 2)
        //   Run G: guest [480K..496K) -> blob [176K..192K) (unit 2 tail)
        let layouts: [(usize, usize, u8); 7] = [
            (0, 16 * 1024, 31),
            (64 * 1024, 20 * 1024, 32),
            (192 * 1024, 64 * 1024, 33),
            (320 * 1024, 28 * 1024, 34),
            (384 * 1024, 20 * 1024, 35),
            (448 * 1024, 28 * 1024, 36),
            (480 * 1024, 16 * 1024, 37),
        ];
        for &(off, len, seed) in &layouts {
            ram[off..off + len].copy_from_slice(&pattern_bytes(len, seed));
        }
        let hot_ranges: Vec<(u64, u64)> = layouts
            .iter()
            .map(|&(off, len, _)| (off as u64, len as u64))
            .collect();

        let store = Arc::new(MemoryStore::new());
        let (tree, _) =
            ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &hot_ranges).unwrap();

        // Confirm all 7 runs were packed into one shared blob with the expected non-zero offsets.
        let runs = tree.all_runs();
        assert_eq!(runs.len(), 7);
        let shared_blob = match runs[0].source {
            ExtentSource::Blob { blob_id, .. } => blob_id,
            other => panic!("expected Blob run, got {other:?}"),
        };
        let expected_blob_offsets = [
            0u32,
            16 * 1024,
            36 * 1024,
            100 * 1024,
            128 * 1024,
            148 * 1024,
            176 * 1024,
        ];
        for (run, &exp_boff) in runs.iter().zip(&expected_blob_offsets) {
            assert_eq!(
                run.source,
                ExtentSource::Blob {
                    blob_id: shared_blob,
                    blob_offset: exp_boff,
                }
            );
        }

        // --- Subcase 1: Warm ONLY unit 0 ([0..64K)) at plan time ---
        let mut source1 = InMemorySource::new("shared-u0", Arc::clone(&store), unit as u64);
        source1.warm_unit(shared_blob, 0);
        let mut plan1 = RamRestorePlan::build(&tree, ram_len as u64, &mut source1).unwrap();

        // Resident pieces must be clipped strictly to Run A, Run B, and Run C's [0..28K) prefix.
        let resident_summary: Vec<(u64, u64, u64)> = plan1
            .pieces()
            .iter()
            .filter_map(|p| match *p {
                RamPiece::Resident {
                    image_offset,
                    file_offset,
                    len,
                    ..
                } => Some((image_offset, file_offset, len)),
                _ => None,
            })
            .collect();
        assert_eq!(
            resident_summary,
            vec![
                (0, 0, 16 * 1024),
                (64 * 1024, 16 * 1024, 20 * 1024),
                (192 * 1024, 36 * 1024, 28 * 1024),
            ]
        );
        assert_eq!(
            plan1.missing_ranges(),
            vec![
                (220 * 1024, 36 * 1024),
                (320 * 1024, 28 * 1024),
                (384 * 1024, 20 * 1024),
                (448 * 1024, 28 * 1024),
                (480 * 1024, 16 * 1024),
            ]
        );

        let region1 = Arc::new(MemoryRamRegion::new(ram_len, EXTENT_PAGE_SIZE));
        plan1.apply_resident(&region1).unwrap();
        let img1 = region1.image();
        assert_eq!(&img1[0..16 * 1024], &ram[0..16 * 1024]);
        assert!(img1[16 * 1024..64 * 1024].iter().all(|&b| b == 0));
        assert_eq!(&img1[64 * 1024..84 * 1024], &ram[64 * 1024..84 * 1024]);
        assert!(img1[84 * 1024..192 * 1024].iter().all(|&b| b == 0));
        assert_eq!(&img1[192 * 1024..220 * 1024], &ram[192 * 1024..220 * 1024]);
        assert!(img1[220 * 1024..ram_len].iter().all(|&b| b == 0));

        let resolver1 =
            RamRestoreResolver::from_plan(tree.clone(), &plan1, source1, Arc::clone(&region1), 16)
                .unwrap();

        // Fault one 4 KiB page inside Run F (blob [148K..176K), interior to unit 2 [128K..192K)):
        // unit 2 extends before Run F (into Run E) and after Run F (into Run G), so on_missing
        // must place ONLY Run F at [448K..476K) and leave Run E and Run G untouched (zeros).
        resolver1
            .on_missing(448 * 1024 + 8192, EXTENT_PAGE_SIZE)
            .unwrap();
        let img1 = region1.image();
        assert_eq!(&img1[448 * 1024..476 * 1024], &ram[448 * 1024..476 * 1024]);
        assert!(img1[384 * 1024..448 * 1024].iter().all(|&b| b == 0));
        assert!(img1[476 * 1024..ram_len].iter().all(|&b| b == 0));

        // Fault inside Run C's cold tail ([220K..256K), blob [64K..100K) inside unit 1 [64K..128K)):
        // clipped_blob_start (64K) > run_blob_start (36K) and unit 1 extends into Run D.
        resolver1
            .on_missing(220 * 1024 + 4096, EXTENT_PAGE_SIZE)
            .unwrap();
        let img1 = region1.image();
        assert_eq!(&img1[192 * 1024..256 * 1024], &ram[192 * 1024..256 * 1024]);
        assert!(img1[320 * 1024..348 * 1024].iter().all(|&b| b == 0));

        // Fault the remaining runs (D, E, G) and verify the entire image matches byte-for-byte.
        resolver1
            .resolve_in_order(&[
                (320 * 1024, EXTENT_PAGE_SIZE),
                (384 * 1024, EXTENT_PAGE_SIZE),
                (480 * 1024, EXTENT_PAGE_SIZE),
            ])
            .unwrap();
        assert_eq!(region1.image(), ram);

        // --- Subcase 2: Warm ONLY unit 1 ([64K..128K)) at plan time ---
        // On Run C (blob [36K..100K)), query_present returns [64K..128K): hit_start (64K) >
        // cur_blob (36K) and hit_start - run_blob_start == 28K, exercising the missing-prefix
        // + offset-shifted resident-suffix path in RamRestorePlan::build.
        let mut source2 = InMemorySource::new("shared-u1", Arc::clone(&store), unit as u64);
        source2.warm_unit(shared_blob, 1);
        let region2 = Arc::new(MemoryRamRegion::new(ram_len, EXTENT_PAGE_SIZE));
        let (plan2, resolver2) =
            RamRestoreResolver::prepare(tree, ram_len as u64, source2, Arc::clone(&region2), 16)
                .unwrap();

        let resident2: Vec<(u64, u64, u64)> = plan2
            .pieces()
            .iter()
            .filter_map(|p| match *p {
                RamPiece::Resident {
                    image_offset,
                    file_offset,
                    len,
                    ..
                } => Some((image_offset, file_offset, len)),
                _ => None,
            })
            .collect();
        assert_eq!(
            resident2,
            vec![
                (220 * 1024, 64 * 1024, 36 * 1024),
                (320 * 1024, 100 * 1024, 28 * 1024),
            ]
        );
        let img2 = region2.image();
        assert_eq!(&img2[220 * 1024..256 * 1024], &ram[220 * 1024..256 * 1024]);
        assert_eq!(&img2[320 * 1024..348 * 1024], &ram[320 * 1024..348 * 1024]);
        assert!(img2[0..220 * 1024].iter().all(|&b| b == 0));

        // Fault all remaining missing pieces and confirm full equality.
        for (off, len) in plan2.missing_ranges() {
            resolver2.on_missing(off, len).unwrap();
        }
        assert_eq!(region2.image(), ram);
    }

    #[test]
    fn deduplicated_runs_same_blob_and_offset_not_coalesced_and_resolve_independently() {
        let unit = 64 * 1024usize;
        let store = Arc::new(MemoryStore::new());
        // Single 64 KiB blob with distinct slices in [0..16K), [16K..48K), [48K..64K).
        let mut blob_bytes = vec![0u8; unit];
        blob_bytes[0..16 * 1024].copy_from_slice(&pattern_bytes(16 * 1024, 41));
        let shared_slice = pattern_bytes(32 * 1024, 42);
        blob_bytes[16 * 1024..48 * 1024].copy_from_slice(&shared_slice);
        blob_bytes[48 * 1024..64 * 1024].copy_from_slice(&pattern_bytes(16 * 1024, 43));
        let (blob_id, _) = store.put_data(&blob_bytes).unwrap();

        // Two adjacent guest runs [0..32K) and [32K..64K) plus a third at [96K..128K), all
        // pointing to the exact same (blob_id, blob_offset = 16 KiB).
        let ram_len = 128 * 1024usize;
        let leaf = ExtentTreeNode::Leaf {
            bucket_index: 0,
            runs: vec![
                ExtentRun {
                    guest_offset: 0,
                    len: 32 * 1024,
                    source: ExtentSource::Blob {
                        blob_id,
                        blob_offset: 16 * 1024,
                    },
                },
                ExtentRun {
                    guest_offset: 32 * 1024,
                    len: 32 * 1024,
                    source: ExtentSource::Blob {
                        blob_id,
                        blob_offset: 16 * 1024,
                    },
                },
                ExtentRun {
                    guest_offset: 96 * 1024,
                    len: 32 * 1024,
                    source: ExtentSource::Blob {
                        blob_id,
                        blob_offset: 16 * 1024,
                    },
                },
            ],
        };
        let (root, _) = store.put_index(&leaf.to_envelope().unwrap()).unwrap();
        let tree = ExtentTree::load(store.as_ref(), root, ram_len as u64).unwrap();

        let mut expected = vec![0u8; ram_len];
        expected[0..32 * 1024].copy_from_slice(&shared_slice);
        expected[32 * 1024..64 * 1024].copy_from_slice(&shared_slice);
        expected[96 * 1024..128 * 1024].copy_from_slice(&shared_slice);

        // Warm path: PlanBuilder::push_resident MUST NOT coalesce the two adjacent runs!
        let mut warm_source = InMemorySource::new("dedup-warm", Arc::clone(&store), unit as u64);
        warm_source.warm_unit(blob_id, 0);
        let mut warm_plan = RamRestorePlan::build(&tree, ram_len as u64, &mut warm_source).unwrap();
        let res_pieces: Vec<(u64, u64, u64)> = warm_plan
            .pieces()
            .iter()
            .filter_map(|p| match *p {
                RamPiece::Resident {
                    image_offset,
                    file_offset,
                    len,
                    ..
                } => Some((image_offset, file_offset, len)),
                _ => None,
            })
            .collect();
        assert_eq!(
            res_pieces,
            vec![
                (0, 16 * 1024, 32 * 1024),
                (32 * 1024, 16 * 1024, 32 * 1024),
                (96 * 1024, 16 * 1024, 32 * 1024),
            ]
        );
        assert_eq!(warm_plan.resident_pieces(), 3);
        let warm_region = Arc::new(MemoryRamRegion::new(ram_len, EXTENT_PAGE_SIZE));
        warm_plan.apply_resident(&warm_region).unwrap();
        assert_eq!(warm_region.image(), expected);

        // Cold path: faulting run 1 places only [0..32K), leaving runs 2 and 3 untouched until
        // faulted individually.
        let cold_source = InMemorySource::new("dedup-cold", Arc::clone(&store), unit as u64);
        let cold_region = Arc::new(MemoryRamRegion::new(ram_len, EXTENT_PAGE_SIZE));
        let (_plan, resolver) = RamRestoreResolver::prepare(
            tree,
            ram_len as u64,
            cold_source,
            Arc::clone(&cold_region),
            8,
        )
        .unwrap();

        resolver.on_missing(4096, EXTENT_PAGE_SIZE).unwrap();
        let img = cold_region.image();
        assert_eq!(&img[0..32 * 1024], &shared_slice[..]);
        assert!(img[32 * 1024..ram_len].iter().all(|&b| b == 0));

        resolver
            .on_missing(32 * 1024 + 4096, EXTENT_PAGE_SIZE)
            .unwrap();
        let img = cold_region.image();
        assert_eq!(&img[32 * 1024..64 * 1024], &shared_slice[..]);
        assert!(img[64 * 1024..ram_len].iter().all(|&b| b == 0));

        resolver
            .on_missing(96 * 1024 + 8192, EXTENT_PAGE_SIZE)
            .unwrap();
        assert_eq!(cold_region.image(), expected);
    }

    /// Answers each query with the next scripted file, with or without the shared lock.
    struct ScriptedSource(std::vec::IntoIter<(PathBuf, bool)>);

    impl BlobRangeSource for ScriptedSource {
        fn query_present(
            &mut self,
            _: BlobId,
            _: u64,
            _: u64,
        ) -> Result<Option<ResolvedRange>, PagerError> {
            let (path, lock) = self.0.next().expect("scripted answer");
            let file = File::open(path)?;
            if lock {
                file.try_lock_shared().expect("shared lock");
            }
            Ok(Some(ResolvedRange {
                file,
                present_offset: 0,
                present_len: EXTENT_PAGE_SIZE,
                total_len: EXTENT_PAGE_SIZE,
            }))
        }

        fn resolve_range(
            &mut self,
            _: BlobId,
            _: u64,
            _: u64,
        ) -> Result<ResolvedRange, PagerError> {
            unreachable!()
        }
    }

    #[test]
    fn pieces_of_one_cache_file_share_a_locked_descriptor_and_a_replacement_gets_its_own() {
        let dir = TempDir::new("shared-fd");
        let page = EXTENT_PAGE_SIZE as usize;
        let cache_file = |name: &str, seed| {
            let path = dir.0.join(name);
            fs::write(&path, pattern_bytes(page, seed)).unwrap();
            path
        };
        let first = cache_file("first", 1);
        let other = cache_file("other", 2);
        let replacement = cache_file("replacement", 3);

        let store = MemoryStore::new();
        let (blob, _) = store.put_data(&pattern_bytes(page, 1)).unwrap();
        let (other_blob, _) = store.put_data(&pattern_bytes(page, 2)).unwrap();
        let runs = [blob, other_blob, blob, blob]
            .into_iter()
            .enumerate()
            .map(|(i, blob_id)| ExtentRun {
                guest_offset: (i * page) as u64,
                len: page as u64,
                source: ExtentSource::Blob {
                    blob_id,
                    blob_offset: 0,
                },
            })
            .collect();
        let leaf = ExtentTreeNode::Leaf {
            bucket_index: 0,
            runs,
        };
        let (root, _) = store.put_index(&leaf.to_envelope().unwrap()).unwrap();
        let ram_len = 4 * page;
        let tree = ExtentTree::load(&store, root, ram_len as u64).unwrap();

        // `blob` is answered from `first` without the lock, from `first` again with it, and then
        // from the file that replaced it.
        let mut source = ScriptedSource(
            vec![
                (first.clone(), false),
                (other, true),
                (first.clone(), true),
                (replacement, true),
            ]
            .into_iter(),
        );
        let mut plan = RamRestorePlan::build(&tree, ram_len as u64, &mut source).unwrap();
        let files: Vec<&Arc<File>> = plan
            .pieces()
            .iter()
            .map(|piece| match piece {
                RamPiece::Resident { file, .. } => file,
                _ => panic!("expected a resident piece"),
            })
            .collect();
        assert_eq!(files.len(), 4);
        assert!(Arc::ptr_eq(files[0], files[2]));
        assert!(!Arc::ptr_eq(files[0], files[1]));
        assert!(!Arc::ptr_eq(files[0], files[3]));
        assert!(matches!(
            File::open(&first).unwrap().try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));

        let region = Arc::new(MemoryRamRegion::new(ram_len, EXTENT_PAGE_SIZE));
        plan.apply_resident(&region).unwrap();
        let expected = [1, 2, 1, 3].map(|seed| pattern_bytes(page, seed)).concat();
        assert_eq!(region.image(), expected);
    }

    #[test]
    fn a_later_answer_stays_open_when_the_kept_descriptor_cannot_be_locked() {
        let dir = TempDir::new("kept-or-later");
        let path = dir.0.join("cache-file");
        fs::write(&path, b"x").unwrap();
        let kept = Arc::new(File::open(&path).unwrap());
        let later = || File::open(&path).unwrap();
        let failed = TryLockError::Error(io::Error::from(io::ErrorKind::OutOfMemory));

        assert!(Arc::ptr_eq(&kept_or_later(&kept, later(), Ok(())), &kept));
        let blocked = kept_or_later(&kept, later(), Err(TryLockError::WouldBlock));
        assert!(Arc::ptr_eq(&blocked, &kept));
        assert!(!Arc::ptr_eq(
            &kept_or_later(&kept, later(), Err(failed)),
            &kept
        ));
    }

    #[test]
    fn contiguous_pieces_coalesce_only_on_one_descriptor() {
        let dir = TempDir::new("no-coalesce");
        let path = dir.0.join("cache-file");
        let page = EXTENT_PAGE_SIZE;
        fs::write(&path, pattern_bytes(3 * page as usize, 5)).unwrap();
        let (blob, _) = MemoryStore::new().put_data(b"x").unwrap();
        let unlocked = Arc::new(File::open(&path).unwrap());
        let key = file_identity(&unlocked).map(|id| (blob, id));
        let locked = Arc::new(File::open(&path).unwrap());
        locked.try_lock_shared().unwrap();

        let mut builder = PlanBuilder::default();
        builder.push_resident(0, Arc::clone(&unlocked), 0, page, key);
        builder.push_resident(page, Arc::clone(&unlocked), page, page, key);
        assert_eq!(builder.pieces.len(), 1);
        // The same file through the descriptor that holds the lock: its piece must keep it.
        builder.push_resident(2 * page, locked, 2 * page, page, key);
        assert_eq!(builder.pieces.len(), 2);
        assert!(matches!(
            File::open(&path).unwrap().try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
    }

    #[test]
    fn single_on_missing_spans_multiple_units_multiple_runs_and_zero_gap() {
        let unit = 64 * 1024usize;
        let store = Arc::new(MemoryStore::new());

        // Blob 1: 128 KiB (2 fetch units) -> Run 1 at guest [0..128K)
        let b1_data = pattern_bytes(2 * unit, 51);
        let (b1, _) = store.put_data(&b1_data).unwrap();
        // Blob 2: 64 KiB -> Run 2 at guest [128K..160K) (immediately adjacent to Run 1!), blob_offset = 16K
        let b2_data = pattern_bytes(unit, 52);
        let (b2, _) = store.put_data(&b2_data).unwrap();
        // Zero gap: guest [160K..224K) (64 KiB)
        // Blob 3: 64 KiB -> Run 3 at guest [224K..288K), blob_offset = 0
        let b3_data = pattern_bytes(unit, 53);
        let (b3, _) = store.put_data(&b3_data).unwrap();
        // Trailing zero: guest [288K..320K)

        let ram_len = 320 * 1024usize;
        let leaf = ExtentTreeNode::Leaf {
            bucket_index: 0,
            runs: vec![
                ExtentRun {
                    guest_offset: 0,
                    len: (2 * unit) as u64,
                    source: ExtentSource::Blob {
                        blob_id: b1,
                        blob_offset: 0,
                    },
                },
                ExtentRun {
                    guest_offset: (2 * unit) as u64,
                    len: 32 * 1024,
                    source: ExtentSource::Blob {
                        blob_id: b2,
                        blob_offset: 16 * 1024,
                    },
                },
                ExtentRun {
                    guest_offset: 224 * 1024,
                    len: unit as u64,
                    source: ExtentSource::Blob {
                        blob_id: b3,
                        blob_offset: 0,
                    },
                },
            ],
        };
        let (root, _) = store.put_index(&leaf.to_envelope().unwrap()).unwrap();
        let tree = ExtentTree::load(store.as_ref(), root, ram_len as u64).unwrap();

        let mut expected = vec![0u8; ram_len];
        expected[0..2 * unit].copy_from_slice(&b1_data);
        expected[2 * unit..2 * unit + 32 * 1024].copy_from_slice(&b2_data[16 * 1024..48 * 1024]);
        expected[224 * 1024..288 * 1024].copy_from_slice(&b3_data);

        let source = InMemorySource::new("multi-span", Arc::clone(&store), unit as u64);
        let region = Arc::new(MemoryRamRegion::new(ram_len, EXTENT_PAGE_SIZE));
        let (_plan, resolver) =
            RamRestoreResolver::prepare(tree, ram_len as u64, source, Arc::clone(&region), 8)
                .unwrap();

        // One single on_missing spanning unit 0 + unit 1 of Run 1, adjacent Run 2, the zero gap,
        // and into Run 3.
        resolver.on_missing(4096, 260 * 1024).unwrap();

        assert_eq!(region.image(), expected);
        let c = resolver.counters();
        assert_eq!(c.faults_resolved, 1);
        assert_eq!(resolver.first_touch_order(), vec![(4096, 260 * 1024)]);
        let expected_data_bytes = (2 * unit + 32 * 1024 + unit) as u64;
        assert_eq!(c.bytes_fetched_by_faults, expected_data_bytes);
        assert_eq!(c.bytes_mapped + c.bytes_filled, expected_data_bytes);
    }

    #[test]
    fn mid_fault_source_and_region_errors_then_clean_retry() {
        let unit = 64 * 1024usize;
        let ram = pattern_bytes(2 * unit, 61);
        let store = Arc::new(MemoryStore::new());
        let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();

        // --- Subcase A: Source fails mid-fault (on 2nd resolve_range call) ---
        struct FailOnceOnCallSource {
            inner: InMemorySource,
            fail_on_resolve_call: Option<u64>,
            calls: u64,
        }
        impl BlobRangeSource for FailOnceOnCallSource {
            fn query_present(
                &mut self,
                blob_id: BlobId,
                offset: u64,
                len: u64,
            ) -> Result<Option<ResolvedRange>, PagerError> {
                self.inner.query_present(blob_id, offset, len)
            }
            fn resolve_range(
                &mut self,
                blob_id: BlobId,
                offset: u64,
                len: u64,
            ) -> Result<ResolvedRange, PagerError> {
                self.calls += 1;
                if self.fail_on_resolve_call == Some(self.calls) {
                    self.fail_on_resolve_call = None;
                    return Err(PagerError::Io(io::Error::other("injected source failure")));
                }
                // Return at most one fetch unit per resolve_range so a 2-unit fault makes 2 calls.
                let capped = len.min(self.inner.unit_bytes - (offset % self.inner.unit_bytes));
                self.inner.resolve_range(blob_id, offset, capped)
            }
        }

        // Wait: on_missing requests [req_blob_start..req_blob_end) for the whole run (2 units),
        // so use two distinct 1-unit runs so on_missing makes two separate resolve_range calls!
        let b1_data = pattern_bytes(unit, 62);
        let b2_data = pattern_bytes(unit, 63);
        let (b1, _) = store.put_data(&b1_data).unwrap();
        let (b2, _) = store.put_data(&b2_data).unwrap();
        let two_run_leaf = ExtentTreeNode::Leaf {
            bucket_index: 0,
            runs: vec![
                ExtentRun {
                    guest_offset: 0,
                    len: unit as u64,
                    source: ExtentSource::Blob {
                        blob_id: b1,
                        blob_offset: 0,
                    },
                },
                ExtentRun {
                    guest_offset: unit as u64,
                    len: unit as u64,
                    source: ExtentSource::Blob {
                        blob_id: b2,
                        blob_offset: 0,
                    },
                },
            ],
        };
        let (two_root, _) = store
            .put_index(&two_run_leaf.to_envelope().unwrap())
            .unwrap();
        let two_tree = ExtentTree::load(store.as_ref(), two_root, (2 * unit) as u64).unwrap();

        let src_a = FailOnceOnCallSource {
            inner: InMemorySource::new("mid-src-err", Arc::clone(&store), unit as u64),
            fail_on_resolve_call: Some(2),
            calls: 0,
        };
        let reg_a = Arc::new(MemoryRamRegion::new(2 * unit, EXTENT_PAGE_SIZE));
        let (_plan_a, res_a) = RamRestoreResolver::prepare(
            two_tree.clone(),
            (2 * unit) as u64,
            src_a,
            Arc::clone(&reg_a),
            8,
        )
        .unwrap();

        let err = res_a.on_missing(0, (2 * unit) as u64).unwrap_err();
        assert!(matches!(err, PagerError::Io(_)));
        // Run 1 succeeded and is in place; run 2 is still zeros; fault did not finish.
        assert_eq!(&reg_a.image()[0..unit], &b1_data[..]);
        assert!(reg_a.image()[unit..2 * unit].iter().all(|&b| b == 0));
        let ca = res_a.counters();
        assert_eq!(ca.faults_resolved, 0);
        assert_eq!(ca.bytes_fetched_by_faults, unit as u64);
        assert_eq!(ca.bytes_mapped, unit as u64);
        assert!(res_a.first_touch_order().is_empty());

        // Modify a page in run 1 to verify clean retry does NOT re-apply or overwrite run 1.
        let guest_mod = vec![0xABu8; 4096];
        reg_a.write_guest_bytes(0, &guest_mod);
        let ops_before_retry = reg_a.ops().len();
        res_a.on_missing(0, (2 * unit) as u64).unwrap();
        assert_eq!(&reg_a.image()[0..4096], &guest_mod[..]);
        assert_eq!(&reg_a.image()[unit..2 * unit], &b2_data[..]);
        assert_eq!(reg_a.ops().len(), ops_before_retry + 1);
        let ca2 = res_a.counters();
        assert_eq!(ca2.faults_resolved, 1);
        assert_eq!(ca2.bytes_fetched_by_faults, (2 * unit) as u64);
        assert_eq!(ca2.bytes_mapped, (2 * unit) as u64);

        // --- Subcase B: Region fails mid-fault (on 2nd map_piece call) ---
        let src_b = InMemorySource::new("mid-reg-err", Arc::clone(&store), unit as u64);
        let reg_b = Arc::new(MemoryRamRegion::new(2 * unit, EXTENT_PAGE_SIZE));
        let (_plan_b, res_b) =
            RamRestoreResolver::prepare(two_tree, (2 * unit) as u64, src_b, Arc::clone(&reg_b), 8)
                .unwrap();
        reg_b.fail_after(1); // Run 1 succeeds, run 2 fails in map_piece.

        let err = res_b.on_missing(0, (2 * unit) as u64).unwrap_err();
        assert!(matches!(err, PagerError::Io(_)));
        assert_eq!(&reg_b.image()[0..unit], &b1_data[..]);
        assert!(reg_b.image()[unit..2 * unit].iter().all(|&b| b == 0));
        let cb = res_b.counters();
        assert_eq!(cb.faults_resolved, 0);
        assert_eq!(cb.bytes_fetched_by_faults, unit as u64);
        assert_eq!(cb.bytes_mapped, unit as u64);

        // Clean retry must apply ONLY run 2 (proving run 2 was NOT inserted into in_place on Err).
        let ops_before_retry_b = reg_b.ops().len();
        res_b.on_missing(0, (2 * unit) as u64).unwrap();
        assert_eq!(&reg_b.image()[0..unit], &b1_data[..]);
        assert_eq!(&reg_b.image()[unit..2 * unit], &b2_data[..]);
        assert_eq!(reg_b.ops().len(), ops_before_retry_b + 1);
        let cb2 = res_b.counters();
        assert_eq!(cb2.faults_resolved, 1);
        assert_eq!(cb2.bytes_fetched_by_faults, (2 * unit) as u64);
        assert_eq!(cb2.bytes_mapped, (2 * unit) as u64);

        // --- Subcase C: Region fails on the very first unit, then retry succeeds ---
        let src_c = InMemorySource::new("first-reg-err", Arc::clone(&store), unit as u64);
        let reg_c = Arc::new(MemoryRamRegion::new(2 * unit, EXTENT_PAGE_SIZE));
        let (_plan_c, res_c) =
            RamRestoreResolver::prepare(tree, (2 * unit) as u64, src_c, Arc::clone(&reg_c), 8)
                .unwrap();
        reg_c.fail_after(0);
        assert!(matches!(res_c.on_missing(0, 4096), Err(PagerError::Io(_))));
        assert_eq!(res_c.counters().retries, 0);
        assert!(reg_c.image().iter().all(|&b| b == 0));
        res_c.on_missing(0, 4096).unwrap();
        assert_eq!(&reg_c.image()[0..unit], &ram[0..unit]);

        // --- Subcase D: Region `fill` fails (unaligned on 16 KiB host page): NOT retried ---
        let fill_ram = pattern_bytes(12 * 1024, 65);
        let (fill_tree, _) =
            ExtentTree::write_full(store.as_ref(), &fill_ram, 64 * 1024, &[]).unwrap();
        let src_d = InMemorySource::new("fill-reg-err", Arc::clone(&store), unit as u64);
        let resolve_calls_d = Arc::clone(&src_d.resolve_calls);
        let reg_d = Arc::new(MemoryRamRegion::new(fill_ram.len(), 16 * 1024));
        let (_plan_d, res_d) = RamRestoreResolver::prepare(
            fill_tree,
            fill_ram.len() as u64,
            src_d,
            Arc::clone(&reg_d),
            8,
        )
        .unwrap();
        reg_d.fail_after(0);
        assert!(matches!(res_d.on_missing(0, 4096), Err(PagerError::Io(_))));
        assert_eq!(res_d.counters().retries, 0);
        assert_eq!(resolve_calls_d.load(Ordering::Relaxed), 1);
        assert!(reg_d.image().iter().all(|&b| b == 0));
        res_d.on_missing(0, 4096).unwrap();
        assert_eq!(reg_d.image(), fill_ram);
    }

    #[test]
    fn rejects_non_covering_and_zero_length_spans_in_build_and_on_missing() {
        let dir = TempDir::new("bad-spans");
        let blob_path = dir.0.join("blob.bin");
        let blob_data = pattern_bytes(64 * 1024, 71);
        fs::write(&blob_path, &blob_data).unwrap();

        let store = Arc::new(MemoryStore::new());
        let (blob_id, _) = store.put_data(&blob_data).unwrap();
        // Single 16 KiB run at blob_offset = 16 KiB (blob range [16K..32K)).
        let leaf = ExtentTreeNode::Leaf {
            bucket_index: 0,
            runs: vec![ExtentRun {
                guest_offset: 0,
                len: 16 * 1024,
                source: ExtentSource::Blob {
                    blob_id,
                    blob_offset: 16 * 1024,
                },
            }],
        };
        let (root, _) = store.put_index(&leaf.to_envelope().unwrap()).unwrap();
        let tree = ExtentTree::load(store.as_ref(), root, 16 * 1024).unwrap();

        struct FixedSpanSource {
            path: PathBuf,
            total_len: u64,
            query_span: Option<(u64, u64)>,
            resolve_span: (u64, u64),
        }
        impl BlobRangeSource for FixedSpanSource {
            fn query_present(
                &mut self,
                _blob_id: BlobId,
                _offset: u64,
                _len: u64,
            ) -> Result<Option<ResolvedRange>, PagerError> {
                match self.query_span {
                    None => Ok(None),
                    Some((present_offset, present_len)) => Ok(Some(ResolvedRange {
                        file: File::open(&self.path)?,
                        present_offset,
                        present_len,
                        total_len: self.total_len,
                    })),
                }
            }
            fn resolve_range(
                &mut self,
                _blob_id: BlobId,
                _offset: u64,
                _len: u64,
            ) -> Result<ResolvedRange, PagerError> {
                let (present_offset, present_len) = self.resolve_span;
                Ok(ResolvedRange {
                    file: File::open(&self.path)?,
                    present_offset,
                    present_len,
                    total_len: self.total_len,
                })
            }
        }

        // build() rejects zero-length, non-overlapping (before/after), and overflowing spans.
        for bad_query in [
            (16 * 1024, 0),     // zero-length
            (0, 16 * 1024),     // strictly before [16K..32K)
            (32 * 1024, 4096),  // strictly after [16K..32K)
            (u64::MAX - 8, 16), // overflowing end
        ] {
            let mut src = FixedSpanSource {
                path: blob_path.clone(),
                total_len: blob_data.len() as u64,
                query_span: Some(bad_query),
                resolve_span: (0, 0),
            };
            let err = RamRestorePlan::build(&tree, 16 * 1024, &mut src).unwrap_err();
            assert!(
                matches!(err, PagerError::Protocol(_)),
                "build should reject query span {bad_query:?}, got {err:?}"
            );
        }

        // on_missing() rejects zero-length, non-covering (starts after / ends before), and
        // overflowing spans for a fault on [4K..12K) (blob range [20K..28K)).
        for bad_resolve in [
            (20 * 1024, 0),         // zero-length
            (24 * 1024, 8192),      // starts after req_blob_start (20K)
            (16 * 1024, 8192),      // ends at 24K < req_blob_end (28K)
            (0, 16 * 1024),         // completely disjoint before
            (32 * 1024, 16 * 1024), // completely disjoint after
            (u64::MAX - 8, 16),     // overflowing end
        ] {
            let src = FixedSpanSource {
                path: blob_path.clone(),
                total_len: blob_data.len() as u64,
                query_span: None,
                resolve_span: bad_resolve,
            };
            let region = Arc::new(MemoryRamRegion::new(16 * 1024, EXTENT_PAGE_SIZE));
            let (_plan, resolver) =
                RamRestoreResolver::prepare(tree.clone(), 16 * 1024, src, region, 8).unwrap();
            let err = resolver.on_missing(4096, 8192).unwrap_err();
            assert!(
                matches!(err, PagerError::Protocol(_)),
                "on_missing should reject resolve span {bad_resolve:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn from_plan_refuses_mismatched_tree_root_and_unapplied_resident_plan() {
        let unit = 64 * 1024usize;
        let store = Arc::new(MemoryStore::new());
        let ram_a = pattern_bytes(unit, 81);
        let ram_b = pattern_bytes(unit, 82);
        let (tree_a, _) =
            ExtentTree::write_full(store.as_ref(), &ram_a, 4 * 1024 * 1024, &[]).unwrap();
        let (tree_b, _) =
            ExtentTree::write_full(store.as_ref(), &ram_b, 4 * 1024 * 1024, &[]).unwrap();
        assert_ne!(tree_a.root_blob(), tree_b.root_blob());
        assert_eq!(tree_a.total_size(), tree_b.total_size());

        // 1. Plan built for tree_a (with resident bytes applied) is refused for tree_b even
        //    though total_size matches.
        let mut src1 = InMemorySource::new("root-mismatch", Arc::clone(&store), unit as u64);
        src1.warm_all(&tree_a);
        let mut plan_a = RamRestorePlan::build(&tree_a, unit as u64, &mut src1).unwrap();
        let region1 = Arc::new(MemoryRamRegion::new(unit, EXTENT_PAGE_SIZE));
        plan_a.apply_resident(&region1).unwrap();
        let err = RamRestoreResolver::from_plan(tree_b, &plan_a, src1, region1, 8)
            .err()
            .expect("expected mismatched root error");
        assert!(matches!(err, PagerError::InvalidRequest(_)));

        // 2. Plan with resident_bytes > 0 whose apply_resident was never called is refused.
        let mut src2 = InMemorySource::new("unapplied", Arc::clone(&store), unit as u64);
        src2.warm_all(&tree_a);
        let plan_unapplied = RamRestorePlan::build(&tree_a, unit as u64, &mut src2).unwrap();
        assert!(plan_unapplied.resident_bytes() > 0);
        let region2 = Arc::new(MemoryRamRegion::new(unit, EXTENT_PAGE_SIZE));
        let err = RamRestoreResolver::from_plan(tree_a.clone(), &plan_unapplied, src2, region2, 8)
            .err()
            .expect("expected unapplied resident plan error");
        assert!(matches!(err, PagerError::InvalidRequest(_)));

        // 3. Plan with resident_bytes == 0 succeeds in from_plan without calling apply_resident.
        let mut src3 = InMemorySource::new("zero-res", Arc::clone(&store), unit as u64);
        let plan_cold = RamRestorePlan::build(&tree_a, unit as u64, &mut src3).unwrap();
        assert_eq!(plan_cold.resident_bytes(), 0);
        let region3 = Arc::new(MemoryRamRegion::new(unit, EXTENT_PAGE_SIZE));
        assert!(RamRestoreResolver::from_plan(tree_a, &plan_cold, src3, region3, 8).is_ok());
    }

    #[test]
    fn ram_piece_end_saturates_and_span_past_total_len_is_rejected() {
        assert_eq!(
            RamPiece::Zero {
                image_offset: u64::MAX - 10,
                len: 100,
            }
            .end(),
            u64::MAX
        );
        assert_eq!(
            RamPiece::Missing {
                image_offset: 4096,
                len: 8192,
            }
            .end(),
            12_288
        );

        let dir = TempDir::new("past-total-len");
        let blob_path = dir.0.join("blob.bin");
        let blob_data = pattern_bytes(32 * 1024, 91);
        fs::write(&blob_path, &blob_data).unwrap();

        let store = Arc::new(MemoryStore::new());
        let (blob_id, _) = store.put_data(&blob_data).unwrap();
        let leaf = ExtentTreeNode::Leaf {
            bucket_index: 0,
            runs: vec![ExtentRun {
                guest_offset: 0,
                len: 16 * 1024,
                source: ExtentSource::Blob {
                    blob_id,
                    blob_offset: 16 * 1024,
                },
            }],
        };
        let (root, _) = store.put_index(&leaf.to_envelope().unwrap()).unwrap();
        let tree = ExtentTree::load(store.as_ref(), root, 16 * 1024).unwrap();

        struct PastEofSource {
            path: PathBuf,
            total_len: u64,
            return_on_query: bool,
        }
        impl BlobRangeSource for PastEofSource {
            fn query_present(
                &mut self,
                _blob_id: BlobId,
                _offset: u64,
                _len: u64,
            ) -> Result<Option<ResolvedRange>, PagerError> {
                if !self.return_on_query {
                    return Ok(None);
                }
                // Overlaps [16K..32K) but extends to 40K > total_len (32K).
                Ok(Some(ResolvedRange {
                    file: File::open(&self.path)?,
                    present_offset: 16 * 1024,
                    present_len: 24 * 1024,
                    total_len: self.total_len,
                }))
            }
            fn resolve_range(
                &mut self,
                _blob_id: BlobId,
                _offset: u64,
                _len: u64,
            ) -> Result<ResolvedRange, PagerError> {
                // Covers requested range inside [16K..32K) but extends to 40K > total_len (32K).
                Ok(ResolvedRange {
                    file: File::open(&self.path)?,
                    present_offset: 16 * 1024,
                    present_len: 24 * 1024,
                    total_len: self.total_len,
                })
            }
        }

        // build() refuses span past total_len.
        let mut src_q = PastEofSource {
            path: blob_path.clone(),
            total_len: blob_data.len() as u64,
            return_on_query: true,
        };
        assert!(matches!(
            RamRestorePlan::build(&tree, 16 * 1024, &mut src_q),
            Err(PagerError::Protocol(_))
        ));

        // on_missing() refuses span past total_len.
        let src_r = PastEofSource {
            path: blob_path,
            total_len: blob_data.len() as u64,
            return_on_query: false,
        };
        let region = Arc::new(MemoryRamRegion::new(16 * 1024, EXTENT_PAGE_SIZE));
        let (_plan, resolver) =
            RamRestoreResolver::prepare(tree, 16 * 1024, src_r, region, 8).unwrap();
        assert!(matches!(
            resolver.on_missing(0, 4096),
            Err(PagerError::Protocol(_))
        ));
    }

    #[test]
    fn retryable_fetch_error_recovers_after_n_failures() {
        let unit = 64 * 1024usize;
        let ram = pattern_bytes(2 * unit, 101);
        let store = Arc::new(MemoryStore::new());
        let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();

        struct FailNTimesSource {
            inner: InMemorySource,
            remaining_failures: usize,
            resolve_attempts: Arc<AtomicU64>,
            reconnect_calls: Arc<AtomicU64>,
            closed_mode: bool,
        }
        impl BlobRangeSource for FailNTimesSource {
            fn query_present(
                &mut self,
                blob_id: BlobId,
                offset: u64,
                len: u64,
            ) -> Result<Option<ResolvedRange>, PagerError> {
                self.inner.query_present(blob_id, offset, len)
            }
            fn resolve_range(
                &mut self,
                blob_id: BlobId,
                offset: u64,
                len: u64,
            ) -> Result<ResolvedRange, PagerError> {
                self.resolve_attempts.fetch_add(1, Ordering::Relaxed);
                if self.remaining_failures > 0 {
                    self.remaining_failures -= 1;
                    if self.closed_mode {
                        return Err(PagerError::Closed);
                    }
                    return Err(PagerError::Remote {
                        code: ErrorCode::Io,
                        message: "transient upstream store 503".into(),
                    });
                }
                self.inner.resolve_range(blob_id, offset, len)
            }
            fn reconnect(&mut self) -> Result<(), PagerError> {
                self.reconnect_calls.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        }

        // Case 1: Retryable fetch error fails N = 3 times then succeeds without reconnecting.
        let attempts = Arc::new(AtomicU64::new(0));
        let reconnects = Arc::new(AtomicU64::new(0));
        let source = FailNTimesSource {
            inner: InMemorySource::new("retry-n", Arc::clone(&store), unit as u64),
            remaining_failures: 3,
            resolve_attempts: Arc::clone(&attempts),
            reconnect_calls: Arc::clone(&reconnects),
            closed_mode: false,
        };
        let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
        let (plan, resolver) = RamRestoreResolver::prepare(
            tree.clone(),
            ram.len() as u64,
            source,
            Arc::clone(&region),
            8,
        )
        .unwrap();
        let resolver = resolver.with_retry_policy(RamRestoreRetryPolicy {
            max_elapsed: Duration::from_secs(2),
            retry_delay: Duration::from_millis(5),
            ..RamRestoreRetryPolicy::default()
        });

        resolver.on_missing(0, EXTENT_PAGE_SIZE).unwrap();
        assert_eq!(&region.image()[0..unit], &ram[0..unit]);
        assert_eq!(attempts.load(Ordering::Relaxed), 4);
        assert_eq!(reconnects.load(Ordering::Relaxed), 0);
        let c = resolver.counters();
        assert_eq!(c.retries, 3);
        assert_eq!(c.pager_requests, plan.pager_requests() + 4);
        assert_eq!(c.faults_resolved, 1);
        assert!(c.total_blocked >= Duration::from_millis(10));

        // Case 2: Transport error fails N = 2 times, reconnects each time, then succeeds.
        let attempts2 = Arc::new(AtomicU64::new(0));
        let reconnects2 = Arc::new(AtomicU64::new(0));
        let source2 = FailNTimesSource {
            inner: InMemorySource::new("retry-transport", Arc::clone(&store), unit as u64),
            remaining_failures: 2,
            resolve_attempts: Arc::clone(&attempts2),
            reconnect_calls: Arc::clone(&reconnects2),
            closed_mode: true,
        };
        let region2 = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
        let (_plan2, resolver2) =
            RamRestoreResolver::prepare(tree, ram.len() as u64, source2, Arc::clone(&region2), 8)
                .unwrap();
        let resolver2 = resolver2.with_retry_policy(RamRestoreRetryPolicy {
            max_elapsed: Duration::from_secs(2),
            retry_delay: Duration::from_millis(5),
            ..RamRestoreRetryPolicy::default()
        });
        resolver2.on_missing(0, EXTENT_PAGE_SIZE).unwrap();
        assert_eq!(&region2.image()[0..unit], &ram[0..unit]);
        assert_eq!(attempts2.load(Ordering::Relaxed), 3);
        assert_eq!(reconnects2.load(Ordering::Relaxed), 2);
        assert_eq!(resolver2.counters().retries, 2);
    }

    #[test]
    fn non_retryable_errors_returned_at_once_without_retry() {
        let unit = 64 * 1024usize;
        let ram = pattern_bytes(unit, 102);
        let store = Arc::new(MemoryStore::new());
        let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();

        struct FixedErrSource {
            err: Option<PagerError>,
            calls: Arc<AtomicU64>,
            reconnects: Arc<AtomicU64>,
        }
        impl BlobRangeSource for FixedErrSource {
            fn query_present(
                &mut self,
                _blob_id: BlobId,
                _offset: u64,
                _len: u64,
            ) -> Result<Option<ResolvedRange>, PagerError> {
                Ok(None)
            }
            fn resolve_range(
                &mut self,
                _blob_id: BlobId,
                _offset: u64,
                _len: u64,
            ) -> Result<ResolvedRange, PagerError> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                Err(self.err.take().expect("must not be called more than once"))
            }
            fn reconnect(&mut self) -> Result<(), PagerError> {
                self.reconnects.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        }

        let cases: Vec<(&str, PagerError)> = vec![
            ("not_found", PagerError::NotFound("missing".into())),
            (
                "oob_local",
                PagerError::OutOfBounds {
                    offset: 0,
                    len: 4096,
                    total: 0,
                },
            ),
            (
                "oob_remote",
                PagerError::Remote {
                    code: ErrorCode::OutOfBounds,
                    message: "past end".into(),
                },
            ),
            (
                "invalid_request",
                PagerError::InvalidRequest("bad tag".into()),
            ),
            (
                "invalid_config",
                PagerError::InvalidConfig("bad cfg".into()),
            ),
            (
                "quota_exceeded",
                PagerError::QuotaExceeded("budget exhausted".into()),
            ),
            ("unauthorized", PagerError::Unauthorized("revoked".into())),
            (
                "unsupported_version_local",
                PagerError::UnsupportedVersion {
                    found: 1,
                    min: 2,
                    max: 2,
                },
            ),
            (
                "unsupported_version_remote",
                PagerError::Remote {
                    code: ErrorCode::UnsupportedVersion,
                    message: "v1".into(),
                },
            ),
            ("protocol", PagerError::Protocol("bad frame".into())),
            (
                "verification_failed",
                PagerError::VerificationFailed("digest mismatch".into()),
            ),
            (
                "external_changed",
                PagerError::ExternalContentChanged("etag changed".into()),
            ),
            (
                "http_400",
                PagerError::Blob(BlobError::HttpStatus {
                    status: 400,
                    message: "bad request".into(),
                }),
            ),
        ];

        for (label, err) in cases {
            let calls = Arc::new(AtomicU64::new(0));
            let reconnects = Arc::new(AtomicU64::new(0));
            let source = FixedErrSource {
                err: Some(err),
                calls: Arc::clone(&calls),
                reconnects: Arc::clone(&reconnects),
            };
            let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
            let (_plan, resolver) = RamRestoreResolver::prepare(
                tree.clone(),
                ram.len() as u64,
                source,
                Arc::clone(&region),
                8,
            )
            .unwrap();
            let resolver = resolver.with_retry_policy(RamRestoreRetryPolicy {
                max_elapsed: Duration::from_secs(5),
                retry_delay: Duration::from_millis(50),
                ..RamRestoreRetryPolicy::default()
            });
            let t0 = Instant::now();
            assert!(
                resolver.on_missing(0, EXTENT_PAGE_SIZE).is_err(),
                "case {label} should fail"
            );
            assert_eq!(
                calls.load(Ordering::Relaxed),
                1,
                "case {label} must not be retried"
            );
            assert_eq!(
                reconnects.load(Ordering::Relaxed),
                0,
                "case {label} must not reconnect"
            );
            assert_eq!(
                resolver.counters().retries,
                0,
                "case {label} retries counter must be 0"
            );
            assert!(
                t0.elapsed() < Duration::from_millis(50),
                "case {label} must return immediately"
            );
            assert!(region.image().iter().all(|&b| b == 0));
        }
    }

    #[test]
    fn unrecovered_error_names_blob_range_and_retries_then_later_fault_succeeds() {
        let unit = 64 * 1024usize;
        let mut ram = vec![0u8; 3 * unit];
        // [0..unit): zero (for fast-path concurrency check while another thread sleeps in retry)
        // [unit..3*unit): 2-unit data run
        ram[unit..3 * unit].copy_from_slice(&pattern_bytes(2 * unit, 103));
        let store = Arc::new(MemoryStore::new());
        let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();
        let ExtentSource::Blob { blob_id, .. } = tree.all_runs()[0].source else {
            panic!("expected Blob run");
        };

        struct ToggleFailSource {
            inner: InMemorySource,
            fail: Arc<std::sync::atomic::AtomicBool>,
            calls: Arc<AtomicU64>,
        }
        impl BlobRangeSource for ToggleFailSource {
            fn query_present(
                &mut self,
                blob_id: BlobId,
                offset: u64,
                len: u64,
            ) -> Result<Option<ResolvedRange>, PagerError> {
                self.inner.query_present(blob_id, offset, len)
            }
            fn resolve_range(
                &mut self,
                blob_id: BlobId,
                offset: u64,
                len: u64,
            ) -> Result<ResolvedRange, PagerError> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                if self.fail.load(Ordering::Acquire) {
                    return Err(PagerError::Remote {
                        code: ErrorCode::Io,
                        message: "persistent upstream outage".into(),
                    });
                }
                self.inner.resolve_range(blob_id, offset, len)
            }
        }

        let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let calls = Arc::new(AtomicU64::new(0));
        let source = ToggleFailSource {
            inner: InMemorySource::new("never-recovers", Arc::clone(&store), unit as u64),
            fail: Arc::clone(&fail),
            calls: Arc::clone(&calls),
        };
        let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
        let (_plan, resolver) =
            RamRestoreResolver::prepare(tree, ram.len() as u64, source, Arc::clone(&region), 8)
                .unwrap();
        let policy = RamRestoreRetryPolicy {
            max_elapsed: Duration::from_millis(80),
            retry_delay: Duration::from_millis(15),
            ..RamRestoreRetryPolicy::default()
        };
        let resolver = Arc::new(resolver.with_retry_policy(policy));
        assert_eq!(resolver.retry_policy(), policy);

        // Spawn a concurrent reader on the zero range while the main thread sleeps in retries:
        // proves `self.state` is not held across retry sleeps.
        let res_bg = Arc::clone(&resolver);
        let calls_bg = Arc::clone(&calls);
        let fast_path_thread = thread::spawn(move || {
            while calls_bg.load(Ordering::Relaxed) == 0 {
                thread::yield_now();
            }
            let t0 = Instant::now();
            res_bg.on_missing(0, EXTENT_PAGE_SIZE).unwrap();
            let _ = res_bg.first_touch_order();
            let _ = res_bg.counters();
            t0.elapsed()
        });

        let t0 = Instant::now();
        let err = resolver
            .on_missing((2 * unit) as u64, EXTENT_PAGE_SIZE)
            .unwrap_err();
        let elapsed = t0.elapsed();
        let fast_elapsed = fast_path_thread.join().expect("fast-path thread");
        assert!(
            fast_elapsed < Duration::from_millis(40),
            "fast-path on_missing/state access blocked during retry sleep ({fast_elapsed:?})"
        );
        assert!(
            elapsed >= Duration::from_millis(75),
            "expected retry bound ~80ms, returned after {elapsed:?}"
        );

        let retries = resolver.counters().retries;
        assert!(retries >= 2, "expected >= 2 retries, got {retries}");
        assert_eq!(calls.load(Ordering::Relaxed), retries + 1);
        assert_eq!(resolver.counters().faults_resolved, 0);
        assert!(region.image().iter().all(|&b| b == 0));

        let msg = err.to_string();
        let expected_blob = format_blob_id(&blob_id);
        let blob_range = format!("[{unit}..{})", unit as u64 + EXTENT_PAGE_SIZE);
        let img_range = format!("[{}..{})", 2 * unit, (2 * unit) as u64 + EXTENT_PAGE_SIZE);
        assert!(
            msg.contains(&expected_blob),
            "error must name blob {expected_blob}: {msg}"
        );
        assert!(
            msg.contains(&blob_range) && msg.contains(&img_range),
            "error must name blob range {blob_range} and image range {img_range}: {msg}"
        );
        assert!(
            msg.contains(&format!("{retries} retries")) && msg.contains("ms"),
            "error must name retry count ({retries}) and duration: {msg}"
        );

        // A later on_missing for the same range starts fresh and succeeds once recovered.
        fail.store(false, Ordering::Release);
        resolver
            .on_missing((2 * unit) as u64, EXTENT_PAGE_SIZE)
            .unwrap();
        assert_eq!(
            &region.image()[2 * unit..3 * unit],
            &ram[2 * unit..3 * unit]
        );
        assert_eq!(resolver.counters().faults_resolved, 1);
        assert_eq!(resolver.counters().retries, retries);

        // Also check transport reconnect exhaustion names blob, range, retries, and elapsed.
        struct AlwaysDownTransport {
            reconnect_attempts: Arc<AtomicU64>,
        }
        impl BlobRangeSource for AlwaysDownTransport {
            fn query_present(
                &mut self,
                _blob_id: BlobId,
                _offset: u64,
                _len: u64,
            ) -> Result<Option<ResolvedRange>, PagerError> {
                Ok(None)
            }
            fn resolve_range(
                &mut self,
                _blob_id: BlobId,
                _offset: u64,
                _len: u64,
            ) -> Result<ResolvedRange, PagerError> {
                Err(PagerError::Closed)
            }
            fn reconnect(&mut self) -> Result<(), PagerError> {
                self.reconnect_attempts.fetch_add(1, Ordering::Relaxed);
                Err(PagerError::Io(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "pager socket refused",
                )))
            }
        }

        let reconn_attempts = Arc::new(AtomicU64::new(0));
        let down_src = AlwaysDownTransport {
            reconnect_attempts: Arc::clone(&reconn_attempts),
        };
        let down_reg = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
        let (_plan2, down_res) = RamRestoreResolver::prepare(
            resolver.tree().clone(),
            ram.len() as u64,
            down_src,
            down_reg,
            8,
        )
        .unwrap();
        let down_res = down_res.with_retry_policy(RamRestoreRetryPolicy {
            max_elapsed: Duration::from_millis(60),
            retry_delay: Duration::from_millis(15),
            ..RamRestoreRetryPolicy::default()
        });
        let err2 = down_res
            .on_missing((2 * unit) as u64, EXTENT_PAGE_SIZE)
            .unwrap_err();
        let msg2 = err2.to_string();
        let down_retries = down_res.counters().retries;
        assert!(
            down_retries >= 2,
            "expected >= 2 reconnect retries, got {down_retries}"
        );
        assert_eq!(reconn_attempts.load(Ordering::Relaxed), down_retries + 1);
        assert!(msg2.contains(&expected_blob), "missing blob: {msg2}");
        assert!(
            msg2.contains(&blob_range) && msg2.contains(&img_range),
            "missing range: {msg2}"
        );
        assert!(
            msg2.contains(&format!("{down_retries} retries")) && msg2.contains("ms"),
            "missing retry details: {msg2}"
        );
    }

    #[test]
    fn fetch_retry_backoff_doubles_to_cap_while_reconnect_stays_fixed() {
        assert_eq!(
            RamRestoreRetryPolicy::default().max_retry_delay,
            Duration::from_secs(1)
        );
        assert_eq!(DEFAULT_RESOLVE_MAX_RETRY_DELAY, Duration::from_secs(1));

        let unit = 64 * 1024usize;
        let ram = pattern_bytes(unit, 104);
        let store = Arc::new(MemoryStore::new());
        let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();

        // Case 1: Retryable fetch failures double from 20ms -> 40ms -> 40ms (capped at 40ms).
        // Six failures sleep 20 + 40*5 = 220ms; uncapped doubling would sleep 1260ms.
        struct RecordingFetchSource {
            inner: InMemorySource,
            remaining_failures: usize,
            timestamps: Arc<Mutex<Vec<Instant>>>,
        }
        impl BlobRangeSource for RecordingFetchSource {
            fn query_present(
                &mut self,
                blob_id: BlobId,
                offset: u64,
                len: u64,
            ) -> Result<Option<ResolvedRange>, PagerError> {
                self.inner.query_present(blob_id, offset, len)
            }
            fn resolve_range(
                &mut self,
                blob_id: BlobId,
                offset: u64,
                len: u64,
            ) -> Result<ResolvedRange, PagerError> {
                self.timestamps.lock().unwrap().push(Instant::now());
                if self.remaining_failures > 0 {
                    self.remaining_failures -= 1;
                    return Err(PagerError::Remote {
                        code: ErrorCode::Io,
                        message: "transient store failure".into(),
                    });
                }
                self.inner.resolve_range(blob_id, offset, len)
            }
        }

        let timestamps = Arc::new(Mutex::new(Vec::new()));
        let src = RecordingFetchSource {
            inner: InMemorySource::new("backoff-cap", Arc::clone(&store), unit as u64),
            remaining_failures: 6,
            timestamps: Arc::clone(&timestamps),
        };
        let region = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
        let (_plan, resolver) = RamRestoreResolver::prepare(
            tree.clone(),
            ram.len() as u64,
            src,
            Arc::clone(&region),
            8,
        )
        .unwrap();
        let resolver = resolver.with_retry_policy(RamRestoreRetryPolicy {
            max_elapsed: Duration::from_secs(5),
            retry_delay: Duration::from_millis(20),
            max_retry_delay: Duration::from_millis(40),
        });

        let t0 = Instant::now();
        resolver.on_missing(0, EXTENT_PAGE_SIZE).unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(region.image(), ram);
        assert_eq!(resolver.counters().retries, 6);

        let ts = timestamps.lock().unwrap();
        assert_eq!(ts.len(), 7);
        let gaps: Vec<Duration> = ts
            .windows(2)
            .map(|w| w[1].saturating_duration_since(w[0]))
            .collect();
        // Gap 0 >= ~20ms; gaps 1..=5 >= ~40ms (doubled and then held at cap).
        assert!(
            gaps[0] >= Duration::from_millis(15),
            "first gap should be >= ~20ms: {gaps:?}"
        );
        for (i, gap) in gaps.iter().enumerate().skip(1) {
            assert!(
                *gap >= Duration::from_millis(32),
                "gap[{i}] should reflect doubled/capped 40ms backoff: {gaps:?}"
            );
        }
        // Uncapped doubling (20+40+80+160+320+640 = 1260ms) would far exceed 800ms.
        assert!(
            elapsed < Duration::from_millis(800),
            "backoff should cap at 40ms (~220ms total), took {elapsed:?} ({gaps:?})"
        );

        // Case 2: Transport reconnect pacing stays fixed at retry_delay (10ms), unaffected by
        // max_retry_delay (1s). Six reconnect failures sleep ~60ms; doubling would take 630ms.
        struct RecordingReconnectSource {
            inner: InMemorySource,
            closed_once: bool,
            remaining_reconnect_failures: usize,
            reconnect_calls: Arc<AtomicU64>,
        }
        impl BlobRangeSource for RecordingReconnectSource {
            fn query_present(
                &mut self,
                blob_id: BlobId,
                offset: u64,
                len: u64,
            ) -> Result<Option<ResolvedRange>, PagerError> {
                self.inner.query_present(blob_id, offset, len)
            }
            fn resolve_range(
                &mut self,
                blob_id: BlobId,
                offset: u64,
                len: u64,
            ) -> Result<ResolvedRange, PagerError> {
                if !self.closed_once {
                    self.closed_once = true;
                    return Err(PagerError::Closed);
                }
                self.inner.resolve_range(blob_id, offset, len)
            }
            fn reconnect(&mut self) -> Result<(), PagerError> {
                self.reconnect_calls.fetch_add(1, Ordering::Relaxed);
                if self.remaining_reconnect_failures > 0 {
                    self.remaining_reconnect_failures -= 1;
                    return Err(PagerError::Io(io::Error::new(
                        io::ErrorKind::ConnectionRefused,
                        "daemon restarting",
                    )));
                }
                Ok(())
            }
        }

        let reconn_calls = Arc::new(AtomicU64::new(0));
        let src2 = RecordingReconnectSource {
            inner: InMemorySource::new("reconn-fixed", Arc::clone(&store), unit as u64),
            closed_once: false,
            remaining_reconnect_failures: 6,
            reconnect_calls: Arc::clone(&reconn_calls),
        };
        let region2 = Arc::new(MemoryRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
        let (_plan2, resolver2) =
            RamRestoreResolver::prepare(tree, ram.len() as u64, src2, Arc::clone(&region2), 8)
                .unwrap();
        let resolver2 = resolver2.with_retry_policy(RamRestoreRetryPolicy {
            max_elapsed: Duration::from_secs(5),
            retry_delay: Duration::from_millis(10),
            max_retry_delay: Duration::from_secs(1),
        });

        let t1 = Instant::now();
        resolver2.on_missing(0, EXTENT_PAGE_SIZE).unwrap();
        let elapsed2 = t1.elapsed();
        assert_eq!(region2.image(), ram);
        assert_eq!(reconn_calls.load(Ordering::Relaxed), 7);
        // 6 failed reconnects + 1 resolve retry after successful reconnect = 7 retries.
        assert_eq!(resolver2.counters().retries, 7);
        assert!(
            elapsed2 >= Duration::from_millis(50) && elapsed2 < Duration::from_millis(450),
            "transport reconnects must stay at fixed 10ms pacing (~60ms), took {elapsed2:?}"
        );
    }

    #[test]
    fn fetched_image_ranges_are_resident_in_the_next_plan() {
        let unit = DEFAULT_FETCH_UNIT;
        let page = EXTENT_PAGE_SIZE;
        let ram = build_sample_ram_image(unit);
        let store = Arc::new(MemoryStore::new());
        let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();
        let mut source = InMemorySource::new("fetch-ranges", Arc::clone(&store), unit as u64);

        assert_eq!(
            fetch_image_ranges(&tree, &[], &mut source).unwrap(),
            FetchedImageRanges::default()
        );

        // A page of the 3-unit run's middle unit, a zero page, an empty range and, out of order,
        // a range from the small run's last page into the zeros after it.
        let small_end = (unit + 32 * 1024) as u64;
        let ranges = [
            ((3 * unit) as u64 + page, page),
            (0, page),
            ((5 * unit) as u64, 0),
            (small_end - page, 2 * page),
        ];
        let fetched = fetch_image_ranges(&tree, &ranges, &mut source).unwrap();
        assert_eq!(
            fetched,
            FetchedImageRanges {
                requests: 2,
                blob_bytes: 2 * page
            }
        );
        assert_eq!(source.total_unit_fetches(), 2);

        let plan = RamRestorePlan::build(&tree, ram.len() as u64, &mut source).unwrap();
        assert_eq!(plan.resident_bytes(), (32 * 1024 + unit) as u64);
        assert_eq!(
            plan.missing_ranges(),
            vec![
                ((2 * unit) as u64, unit as u64),
                ((4 * unit) as u64, unit as u64)
            ]
        );
        assert_eq!(source.total_unit_fetches(), 2);
    }

    /// Records every resolve and answers with the span asked for, or with `reply`
    /// (`present_offset`, `present_len`, `total_len`); the call numbered `fail_at` fails.
    #[derive(Default)]
    struct RecordingSource {
        calls: Vec<(BlobId, u64, u64)>,
        fail_at: Option<usize>,
        reply: Option<(u64, u64, u64)>,
    }

    impl BlobRangeSource for RecordingSource {
        fn query_present(
            &mut self,
            _: BlobId,
            _: u64,
            _: u64,
        ) -> Result<Option<ResolvedRange>, PagerError> {
            unreachable!()
        }

        fn resolve_range(
            &mut self,
            blob_id: BlobId,
            offset: u64,
            len: u64,
        ) -> Result<ResolvedRange, PagerError> {
            self.calls.push((blob_id, offset, len));
            if self.fail_at == Some(self.calls.len()) {
                return Err(PagerError::InvalidRequest("scripted failure".into()));
            }
            let (present_offset, present_len, total_len) =
                self.reply.unwrap_or((offset, len, offset + len));
            Ok(ResolvedRange {
                file: File::open("/dev/null")?,
                present_offset,
                present_len,
                total_len,
            })
        }
    }

    #[test]
    fn fetch_image_ranges_resolves_each_touched_run_at_its_blob_offset_and_stops_at_an_error() {
        const K: u64 = 1024;
        // Three runs packed into one blob, with holes between them:
        //   guest [0..16K) -> blob [0..16K), guest [64K..84K) -> blob [16K..36K),
        //   guest [192K..256K) -> blob [36K..100K); the image is 512K.
        let layouts = [(0, 16 * K), (64 * K, 20 * K), (192 * K, 64 * K)];
        let mut ram = vec![0u8; (512 * K) as usize];
        for (seed, &(off, len)) in layouts.iter().enumerate() {
            ram[off as usize..(off + len) as usize]
                .copy_from_slice(&pattern_bytes(len as usize, 40 + seed as u8));
        }
        let store = Arc::new(MemoryStore::new());
        let (tree, _) =
            ExtentTree::write_full(store.as_ref(), &ram, 4 * 1024 * 1024, &layouts).unwrap();
        let runs = tree.all_runs();
        let ExtentSource::Blob { blob_id: blob, .. } = runs[0].source else {
            panic!("expected Blob run");
        };
        let sources: Vec<_> = runs.iter().map(|run| run.source).collect();
        assert_eq!(
            sources,
            [0u32, 16 * 1024, 36 * 1024].map(|blob_offset| ExtentSource::Blob {
                blob_id: blob,
                blob_offset
            })
        );

        let ranges = [
            (8 * K, 64 * K),   // the end of the first run, a hole, the start of the second
            (68 * K, 4 * K),   // inside the second run, named already
            (70 * K, 0),       // empty, inside a run
            (100 * K, 50 * K), // wholly in a hole
            (80 * K, 176 * K), // the end of the second run, a hole, all of the third
            (508 * K, 4 * K),  // the image's last bytes, a hole
        ];
        let mut source = RecordingSource::default();
        let fetched = fetch_image_ranges(&tree, &ranges, &mut source).unwrap();
        assert_eq!(
            source.calls,
            vec![
                (blob, 8 * K, 8 * K),
                (blob, 16 * K, 8 * K),
                (blob, 20 * K, 4 * K),
                (blob, 32 * K, 4 * K),
                (blob, 36 * K, 64 * K),
            ]
        );
        assert_eq!(
            fetched,
            FetchedImageRanges {
                requests: 5,
                blob_bytes: 88 * K
            }
        );

        let mut failing = RecordingSource {
            fail_at: Some(2),
            ..Default::default()
        };
        let err = fetch_image_ranges(&tree, &ranges, &mut failing).unwrap_err();
        assert!(matches!(err, PagerError::InvalidRequest(ref msg) if msg == "scripted failure"));
        assert_eq!(
            failing.calls,
            vec![(blob, 8 * K, 8 * K), (blob, 16 * K, 8 * K)]
        );
    }

    #[test]
    fn fetch_image_ranges_refuses_a_range_outside_the_image_and_a_reply_that_cannot_cover() {
        let store = Arc::new(MemoryStore::new());
        let ram = pattern_bytes(16 * 1024, 9);
        let total = ram.len() as u64;
        let (tree, _) = ExtentTree::write_full(store.as_ref(), &ram, 64 * 1024, &[]).unwrap();

        let mut source = RecordingSource::default();
        for range in [
            (total, 1),
            (total - 4096, 8192),
            (u64::MAX, 4096),
            (total + 1, 0),
        ] {
            assert!(matches!(
                fetch_image_ranges(&tree, &[range], &mut source),
                Err(PagerError::OutOfBounds { .. })
            ));
        }
        fetch_image_ranges(&tree, &[(total, 0)], &mut source).unwrap();
        assert!(source.calls.is_empty());

        // Each reply is (present_offset, present_len, total_len) to a request for [4096, 8192).
        let replies = [
            ((4096, 4096, total), true),
            ((0, total, total), true),
            ((4096, 2048, total), false),        // ends early
            ((6144, 4096, total), false),        // starts late
            ((4096, 4096, 0), false),            // past the blob's end
            ((4096, u64::MAX, u64::MAX), false), // overflows
        ];
        for (reply, covers) in replies {
            let mut source = RecordingSource {
                reply: Some(reply),
                ..Default::default()
            };
            let result = fetch_image_ranges(&tree, &[(4096, 4096)], &mut source);
            match result {
                Ok(fetched) => assert!(covers && fetched.requests == 1, "{reply:?}"),
                Err(err) => assert!(
                    !covers && matches!(err, PagerError::Protocol(_)),
                    "{reply:?}: {err:?}"
                ),
            }
        }
    }
}
