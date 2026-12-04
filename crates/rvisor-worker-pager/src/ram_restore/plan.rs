use std::fs::File;
use std::sync::Arc;
use std::time::Duration;

use rvisor_blob::{BlobId, ExtentSource, ExtentTree};

use crate::error::PagerError;

use super::helpers::{
    PlanBuilder, apply_piece_to_region, check_covers, file_identity, peer_run_error,
    validate_no_peer_runs,
};
use super::{BlobRangeSource, RamRegion};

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
    /// Number of missing-range faults resolved by [`super::RamRestoreResolver::on_missing`].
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
    /// Number of retry attempts performed during [`super::RamRestoreResolver::on_missing`] after
    /// transient pager transport or backing-store fetch errors.
    pub retries: u64,
    /// Cumulative time spent blocked in [`super::RamRestoreResolver::on_missing`].
    pub total_blocked: Duration,
}

/// Planned partition of `[0, ram_bytes)` into ordered, coalesced [`RamPiece`]s.
#[derive(Debug)]
pub struct RamRestorePlan {
    pub(super) tree_root: BlobId,
    pub(super) ram_bytes: u64,
    pub(super) pieces: Vec<RamPiece>,
    pub(super) resident_pieces: u64,
    pub(super) resident_bytes: u64,
    missing_bytes: u64,
    zero_bytes: u64,
    pub(super) pager_requests: u64,
    next_apply_idx: usize,
    pub(super) applied_bytes_mapped: u64,
    pub(super) applied_bytes_filled: u64,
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
    /// When backed by [`crate::PagerClient`], each cached blob with at least one present fetch unit in
    /// the queried range is pinned and charged against the job and tenant cache budgets (using
    /// full blob size under the default [`crate::CacheAccountingMode::FullBlob`] mode). If
    /// `build` fails partway through (for example with [`PagerError::QuotaExceeded`] under tight
    /// `max_job_bytes` or `max_tenant_bytes`), blobs hit earlier in the walk remain pinned in
    /// [`crate::PagerClient::held_pins`] and charged until the client unpins them or the job's last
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
/// With a [`crate::PagerClient`] every blob touched is pinned and charged to the job, as in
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
