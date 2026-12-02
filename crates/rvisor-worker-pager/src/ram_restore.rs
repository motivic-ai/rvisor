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

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::ops::Bound;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobId, ExtentRun, ExtentSource, ExtentTree};

use crate::client::{PagerClient, ResolvedRange};
use crate::error::PagerError;

/// Maximum bytes read into a temporary buffer per [`RamRegion::fill`] call when a piece is not
/// host-page-mappable (multiple of both 4 KiB and 16 KiB host pages).
const MAX_FILL_CHUNK_BYTES: usize = 4 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Public traits
// ---------------------------------------------------------------------------

/// Reserved host guest-RAM region into which resident and faulted pieces are placed.
///
/// Both [`Self::map_piece`] and [`Self::fill`] must be safe to call concurrently from any thread
/// (including while vCPUs run) and idempotent per image byte range.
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
}

// ---------------------------------------------------------------------------
// Plan types & counters
// ---------------------------------------------------------------------------

/// A single coalesced piece of a planned guest RAM restore covering `[image_offset, image_offset + len)`.
#[derive(Clone, Debug)]
pub enum RamPiece {
    /// Zero-filled range; the reservation's anonymous zero pages stand.
    Zero { image_offset: u64, len: u64 },
    /// Range already resident in a host cache file.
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

    /// Exclusive end RAM image byte offset of this piece (`image_offset + len`).
    pub const fn end(&self) -> u64 {
        self.image_offset() + self.len()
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
    /// Total bytes fetched by faults that were not present before the fault.
    pub bytes_fetched_by_faults: u64,
    /// Total requests sent to [`BlobRangeSource`] (plan presence queries plus fault resolves).
    pub pager_requests: u64,
    /// Cumulative time spent blocked in [`RamRestoreResolver::on_missing`].
    pub total_blocked: Duration,
}

/// Planned partition of `[0, ram_bytes)` into ordered, coalesced [`RamPiece`]s.
#[derive(Debug)]
pub struct RamRestorePlan {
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
                                builder.push_resident(
                                    img_off,
                                    Arc::new(resolved.file),
                                    hit_start,
                                    res_len,
                                    file_key,
                                );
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
        if tree.total_size() != plan.ram_bytes {
            return Err(PagerError::InvalidRequest(format!(
                "plan ram_bytes ({}) does not match extent tree total_size ({})",
                plan.ram_bytes,
                tree.total_size()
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
        })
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

                        self.counters.pager_requests.fetch_add(1, Ordering::Relaxed);
                        let resolved =
                            source.resolve_range(blob_id, req_blob_start, req_blob_len)?;

                        let span_start = resolved.present_offset;
                        let span_end = resolved
                            .present_offset
                            .checked_add(resolved.present_len)
                            .ok_or_else(|| {
                                PagerError::Protocol(
                                    "resolve_range returned overflowing present span".into(),
                                )
                            })?;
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
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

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
}

impl PlanBuilder {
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
                file_offset: prev_foff,
                len: prev_len,
                ..
            }) = self.pieces.last_mut()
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
    }

    impl MemoryRamRegion {
        fn new(ram_bytes: usize, page_size: u64) -> Self {
            Self {
                page_size,
                inner: Mutex::new((vec![0u8; ram_bytes], Vec::new())),
            }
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
}
