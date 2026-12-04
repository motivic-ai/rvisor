use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobId, ExtentRun, ExtentSource, ExtentTree};

use crate::client::ResolvedRange;
use crate::error::PagerError;

use super::helpers::{
    IntervalSet, ReconnectStop, ResolveFailureKind, apply_piece_to_region, classify_resolve_error,
    enrich_resolve_error, peer_run_error, validate_no_peer_runs,
};
use super::plan::{RamPiece, RamRestoreCounters, RamRestorePlan};
use super::{BlobRangeSource, RamRegion, RamRestoreRetryPolicy};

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
/// Because [`crate::PagerClient`] holds a single `&mut` SPSC [`rvisor_ring::RingEndpoint`], fault fetches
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
