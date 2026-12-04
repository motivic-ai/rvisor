use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, TryLockError};
use std::io;
use std::ops::Bound;
use std::os::fd::AsFd;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::sync::Arc;
use std::time::Duration;

use rvisor_blob::{BlobError, BlobId, ExtentRun, ExtentSource, hex_encode};
use rvisor_ring::RingError;

use crate::client::ResolvedRange;
use crate::error::{ErrorCode, PagerError};

use super::RamRegion;
use super::plan::{ApplyStats, RamPiece};

/// Maximum bytes read into a temporary buffer per [`RamRegion::fill`] call when a piece is not
/// host-page-mappable (multiple of both 4 KiB and 16 KiB host pages).
const MAX_FILL_CHUNK_BYTES: usize = 4 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum ResolveFailureKind {
    Transport,
    RetryableFetch,
    Permanent,
}

pub(super) enum ReconnectStop {
    Unsupported,
    Permanent(PagerError),
    TimedOut(PagerError),
}

pub(super) fn classify_resolve_error(err: &PagerError) -> ResolveFailureKind {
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

pub(super) fn format_blob_id(blob_id: &BlobId) -> String {
    format!(
        "{}/{}",
        blob_id.tag.class().key_prefix(),
        hex_encode(&blob_id.digest)
    )
}

pub(super) fn enrich_resolve_error(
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

pub(super) fn check_covers(
    resolved: &ResolvedRange,
    start: u64,
    end: u64,
) -> Result<(), PagerError> {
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

pub(super) fn validate_no_peer_runs(runs: &[ExtentRun]) -> Result<(), PagerError> {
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

pub(super) fn peer_run_error(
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

pub(super) fn apply_piece_to_region<R: RamRegion + ?Sized>(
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

pub(super) fn file_identity(file: &File) -> Option<(u64, u64)> {
    file.metadata().ok().map(|m| (m.dev(), m.ino()))
}

#[derive(Default)]
pub(super) struct PlanBuilder {
    pub(super) pieces: Vec<RamPiece>,
    last_resident_key: Option<(BlobId, (u64, u64))>,
    files: HashMap<(BlobId, (u64, u64)), Arc<File>>,
}

impl PlanBuilder {
    /// One descriptor per cache file: a later answer for the same file is closed here, after the
    /// kept descriptor has taken the shared lock that answer may hold.
    pub(super) fn shared_file(
        &mut self,
        file: File,
        key: Option<(BlobId, (u64, u64))>,
    ) -> Arc<File> {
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

    pub(super) fn push_zero(&mut self, image_offset: u64, len: u64) {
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

    pub(super) fn push_missing(&mut self, image_offset: u64, len: u64) {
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

    pub(super) fn push_resident(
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
pub(super) fn kept_or_later(
    kept: &Arc<File>,
    later: File,
    lock: Result<(), TryLockError>,
) -> Arc<File> {
    match lock {
        Ok(()) | Err(TryLockError::WouldBlock) => Arc::clone(kept),
        Err(TryLockError::Error(_)) => Arc::new(later),
    }
}

/// Disjoint, non-adjacent half-open interval set `[start, end)` stored in a `BTreeMap`.
#[derive(Default)]
pub(super) struct IntervalSet {
    pub(super) intervals: BTreeMap<u64, u64>,
}

impl IntervalSet {
    pub(super) fn contains_range(&self, start: u64, end: u64) -> bool {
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
    pub(super) fn advance_if_covered(&self, pos: u64, limit: u64) -> Option<u64> {
        let (&s, &e) = self.intervals.range(..=pos).next_back()?;
        if s <= pos && e > pos {
            Some(e.min(limit))
        } else {
            None
        }
    }

    /// Insert `[start, end)` into the set, merging touching/overlapping intervals, and return
    /// the exact number of newly covered bytes that were not previously in the set.
    pub(super) fn insert_range(&mut self, start: u64, end: u64) -> u64 {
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
    pub(super) fn missing_subranges(&self, start: u64, end: u64) -> Vec<(u64, u64)> {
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
