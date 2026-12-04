use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use rvisor_kernel_core::host;
use rvisor_protocol::{PlacementEpoch, WorkerId};

use super::{
    GuestPageRange, PeerRangeDescriptor, TransientMigrationManifest, canonicalize_guest_ranges,
};
use crate::error::SnapshotError;

/// signaling the target pager to issue a peer `release`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct ReleasedPeer {
    /// Origin move identifier under which the peer hold was created.
    pub move_id: u64,
    /// Source worker identifier holding the unhashed pages.
    pub source_worker_id: WorkerId,
}

#[derive(Debug, Default)]
struct ResidueInner {
    /// Non-overlapping unpulled peer ranges indexed by `space_id -> guest_start`.
    spaces: BTreeMap<u64, BTreeMap<u64, PeerRangeDescriptor>>,
    /// Remaining unpulled bytes per `(move_id, source_worker_id)`.
    peer_bytes: HashMap<ReleasedPeer, u64>,
    /// Total outstanding unpulled bytes across all spaces and origin peers.
    total_pending_bytes: u64,
    /// Number of active [`ResiduePullGuard`] handles currently in flight.
    active_pull_guards: usize,
}

impl ResidueInner {
    fn insert_coalesced(&mut self, desc: PeerRangeDescriptor) -> Result<(), SnapshotError> {
        let new_start = desc.guest_start;
        let new_end = desc.end_exclusive()?;

        let space_map = self.spaces.entry(desc.space_id).or_default();

        // Check predecessor for overlap or coalescing.
        let prev_key = space_map
            .range(..=new_start)
            .next_back()
            .map(|(&k, &v)| (k, v));
        if let Some((_, prev)) = prev_key {
            let prev_end = prev.end_exclusive()?;
            if new_start < prev_end {
                return Err(SnapshotError::InvalidManifest(format!(
                    "overlapping residue range in space {}: existing [{:#x}, {:#x}) overlaps new [{:#x}, {:#x})",
                    desc.space_id, prev.guest_start, prev_end, new_start, new_end
                )));
            }
        }

        // Check successor for overlap.
        let next_key = space_map.range(new_start..).next().map(|(&k, &v)| (k, v));
        if let Some((_, next)) = next_key
            && new_end > next.guest_start
        {
            return Err(SnapshotError::InvalidManifest(format!(
                "overlapping residue range in space {}: new [{:#x}, {:#x}) overlaps existing [{:#x}, ..)",
                desc.space_id, new_start, new_end, next.guest_start
            )));
        }

        let peer = desc.peer_key();
        let new_total = self
            .total_pending_bytes
            .checked_add(desc.len_bytes)
            .ok_or_else(|| {
                SnapshotError::InvalidManifest("residue total_pending_bytes overflow".into())
            })?;
        let prev_peer_bytes = self.peer_bytes.get(&peer).copied().unwrap_or(0);
        let new_peer_bytes = prev_peer_bytes
            .checked_add(desc.len_bytes)
            .ok_or_else(|| SnapshotError::InvalidManifest("residue peer_bytes overflow".into()))?;

        // Merge with adjacent predecessor / successor if same origin.
        let mut merged = desc;
        if let Some((pk, prev)) = prev_key {
            let prev_end = prev.end_exclusive()?;
            if prev_end == merged.guest_start && prev.same_origin(&merged) {
                space_map.remove(&pk);
                merged.guest_start = prev.guest_start;
                merged.len_bytes =
                    merged
                        .len_bytes
                        .checked_add(prev.len_bytes)
                        .ok_or_else(|| {
                            SnapshotError::InvalidManifest("coalesced range len overflow".into())
                        })?;
            }
        }
        if let Some((nk, next)) = next_key {
            let merged_end = merged.end_exclusive()?;
            if merged_end == next.guest_start && merged.same_origin(&next) {
                space_map.remove(&nk);
                merged.len_bytes =
                    merged
                        .len_bytes
                        .checked_add(next.len_bytes)
                        .ok_or_else(|| {
                            SnapshotError::InvalidManifest("coalesced range len overflow".into())
                        })?;
            }
        }

        space_map.insert(merged.guest_start, merged);
        self.total_pending_bytes = new_total;
        self.peer_bytes.insert(peer, new_peer_bytes);
        Ok(())
    }

    fn subtract_range(
        &mut self,
        space_id: u64,
        pull_start: u64,
        pull_end: u64,
    ) -> Result<Vec<ReleasedPeer>, SnapshotError> {
        let Some(space_map) = self.spaces.get_mut(&space_id) else {
            return Ok(Vec::new());
        };

        // Collect all keys whose intervals intersect [pull_start, pull_end).
        let mut intersecting: Vec<u64> = Vec::new();
        if let Some((&k, &prev)) = space_map.range(..=pull_start).next_back() {
            let prev_end = prev.end_exclusive()?;
            if prev_end > pull_start {
                intersecting.push(k);
            }
        }
        for (&k, _) in space_map.range(pull_start..pull_end) {
            if intersecting.last().copied() != Some(k) {
                intersecting.push(k);
            }
        }

        let mut released: Vec<ReleasedPeer> = Vec::new();

        for key in intersecting {
            let Some(desc) = space_map.remove(&key) else {
                continue;
            };
            let d_start = desc.guest_start;
            let d_end = desc.end_exclusive()?;

            let ov_start = d_start.max(pull_start);
            let ov_end = d_end.min(pull_end);
            if ov_start >= ov_end {
                space_map.insert(d_start, desc);
                continue;
            }
            let removed = ov_end - ov_start;

            // Left remainder [d_start, ov_start).
            if d_start < ov_start {
                let mut left = desc;
                left.len_bytes = ov_start - d_start;
                space_map.insert(left.guest_start, left);
            }
            // Right remainder [ov_end, d_end).
            if ov_end < d_end {
                let mut right = desc;
                right.guest_start = ov_end;
                right.len_bytes = d_end - ov_end;
                space_map.insert(right.guest_start, right);
            }

            self.total_pending_bytes = self.total_pending_bytes.saturating_sub(removed);
            let peer = desc.peer_key();
            if let Some(rem) = self.peer_bytes.get_mut(&peer) {
                *rem = rem.saturating_sub(removed);
                if *rem == 0 {
                    self.peer_bytes.remove(&peer);
                    released.push(peer);
                }
            }
        }

        if space_map.is_empty() {
            self.spaces.remove(&space_id);
        }

        released.sort_unstable();
        released.dedup();
        Ok(released)
    }
}

#[derive(Debug, Default)]
struct ResidueState {
    inner: Mutex<ResidueInner>,
    drained_cv: Condvar,
}

/// Thread-safe tracker of outstanding unpulled peer-backed memory ranges across
/// one or multiple chained live migrations (`A -> B -> C`).
///
/// Enforces the M11 invariant:
/// - **Voluntary operations** (voluntary moves, durable snapshots, warden upgrades)
///   must wait until `pending_residue_bytes() == 0` ([`Self::can_start_voluntary_op`],
///   [`Self::wait_until_drained`]).
/// - **Involuntary/evacuation moves** may proceed immediately by forwarding
///   unpulled origin peer ranges via [`Self::export_chained_residue`].
#[derive(Clone, Debug, Default)]
pub struct PeerResidueTracker {
    state: Arc<ResidueState>,
}

impl PeerResidueTracker {
    /// Create an empty [`PeerResidueTracker`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Register all `peer_ranges` from a validated [`TransientMigrationManifest`].
    pub fn register_manifest(
        &self,
        manifest: &TransientMigrationManifest,
    ) -> Result<(), SnapshotError> {
        manifest.validate()?;
        self.register_ranges(&manifest.peer_ranges)
    }

    /// Register a slice of [`PeerRangeDescriptor`]s atomically (all-or-nothing on error).
    pub fn register_ranges(&self, ranges: &[PeerRangeDescriptor]) -> Result<(), SnapshotError> {
        for r in ranges {
            r.validate()?;
        }
        let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());

        // Validate against current state by staging into a temporary clone on non-empty
        // batches only if needed; check overlaps directly first for all-or-nothing safety.
        let mut staging: BTreeMap<u64, Vec<(u64, u64)>> = BTreeMap::new();
        for r in ranges {
            let end = r.end_exclusive()?;
            if let Some(space_map) = inner.spaces.get(&r.space_id) {
                if let Some((_, prev)) = space_map.range(..=r.guest_start).next_back()
                    && r.guest_start < prev.end_exclusive()?
                {
                    return Err(SnapshotError::InvalidManifest(format!(
                        "peer range [{:#x}, {:#x}) in space {} overlaps existing residue",
                        r.guest_start, end, r.space_id
                    )));
                }
                if let Some((_, next)) = space_map.range(r.guest_start..).next()
                    && end > next.guest_start
                {
                    return Err(SnapshotError::InvalidManifest(format!(
                        "peer range [{:#x}, {:#x}) in space {} overlaps existing residue",
                        r.guest_start, end, r.space_id
                    )));
                }
            }
            staging
                .entry(r.space_id)
                .or_default()
                .push((r.guest_start, end));
        }
        for (space_id, mut spans) in staging {
            spans.sort_unstable();
            for pair in spans.windows(2) {
                if pair[1].0 < pair[0].1 {
                    return Err(SnapshotError::InvalidManifest(format!(
                        "overlapping peer ranges in batch for space {space_id}"
                    )));
                }
            }
        }

        // Verify no total_pending_bytes overflow before mutating.
        let mut add_bytes: u64 = 0;
        for r in ranges {
            add_bytes = add_bytes.checked_add(r.len_bytes).ok_or_else(|| {
                SnapshotError::InvalidManifest("batch residue bytes overflow".into())
            })?;
        }
        if inner.total_pending_bytes.checked_add(add_bytes).is_none() {
            return Err(SnapshotError::InvalidManifest(
                "total residue bytes would overflow u64".into(),
            ));
        }

        for &r in ranges {
            inner.insert_coalesced(r)?;
        }
        Ok(())
    }

    /// Mark `[guest_start, guest_start + len_bytes)` in `space_id` as pulled,
    /// splitting any partially-covered peer ranges while preserving exact origin metadata.
    ///
    /// Returns all `(move_id, source_worker_id)` peers whose remaining byte count
    /// reached zero so the caller can issue pager `release` RPCs.
    pub fn mark_pulled(
        &self,
        space_id: u64,
        guest_start: u64,
        len_bytes: u64,
    ) -> Result<Vec<ReleasedPeer>, SnapshotError> {
        let range = GuestPageRange::new(space_id, guest_start, len_bytes)?;
        let pull_end = range.end_exclusive()?;

        let (released, is_drained) = {
            let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            let released = inner.subtract_range(space_id, guest_start, pull_end)?;
            (released, inner.total_pending_bytes == 0)
        };

        if is_drained {
            self.state.drained_cv.notify_all();
        }
        Ok(released)
    }

    /// Begin an in-flight pull guarded by a [`ResiduePullGuard`].
    ///
    /// If the guard is dropped without calling [`ResiduePullGuard::complete`],
    /// the range remains tracked as unpulled.
    pub fn begin_pull(
        &self,
        space_id: u64,
        guest_start: u64,
        len_bytes: u64,
    ) -> Result<ResiduePullGuard, SnapshotError> {
        let range = GuestPageRange::new(space_id, guest_start, len_bytes)?;
        {
            let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.active_pull_guards = inner.active_pull_guards.saturating_add(1);
        }
        Ok(ResiduePullGuard {
            tracker: self.clone(),
            range,
            completed: false,
        })
    }

    /// Total outstanding unpulled residue bytes across all origin peers.
    pub fn pending_residue_bytes(&self) -> u64 {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .total_pending_bytes
    }

    /// Number of distinct `(move_id, source_worker_id)` origin peers still holding
    /// at least one unpulled page.
    pub fn pending_peer_count(&self) -> usize {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peer_bytes
            .len()
    }

    /// Number of active [`ResiduePullGuard`] handles currently in flight.
    pub fn active_pull_guards(&self) -> usize {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_pull_guards
    }

    /// Snapshot of all currently unpulled [`PeerRangeDescriptor`]s sorted by
    /// `(space_id, guest_start)`.
    pub fn pending_ranges(&self) -> Vec<PeerRangeDescriptor> {
        let inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for space_map in inner.spaces.values() {
            out.extend(space_map.values().copied());
        }
        out
    }

    /// Returns `true` iff a voluntary operation (voluntary move, durable snapshot,
    /// or warden upgrade) is permitted to start (`pending_residue_bytes() == 0`).
    pub fn can_start_voluntary_op(&self) -> bool {
        self.pending_residue_bytes() == 0
    }

    /// Block until `pending_residue_bytes() == 0` or `timeout` elapses.
    ///
    /// Uses `rvisor_kernel_core::host().monotonic_nanos()` (Rule H1) and a
    /// `Condvar` to handle spurious wakeups without holding locks across callbacks.
    /// Returns `true` if drained, `false` if timed out.
    pub fn wait_until_drained(&self, timeout: Duration) -> bool {
        let timeout_ns = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
        let deadline_ns = host().monotonic_nanos().saturating_add(timeout_ns);

        let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        while inner.total_pending_bytes > 0 {
            let now_ns = host().monotonic_nanos();
            if now_ns >= deadline_ns {
                return false;
            }
            let remaining = Duration::from_nanos(deadline_ns.saturating_sub(now_ns));
            let (guard, wait_res) = self
                .state
                .drained_cv
                .wait_timeout(inner, remaining)
                .unwrap_or_else(|e| e.into_inner());
            inner = guard;
            if inner.total_pending_bytes == 0 {
                return true;
            }
            if wait_res.timed_out() && host().monotonic_nanos() >= deadline_ns {
                return false;
            }
        }
        true
    }

    /// Export remaining unpulled origin peer ranges combined with `local_dirty`
    /// ranges owned by `local_worker_id` for an involuntary/evacuation chained
    /// move (`A -> B -> C`).
    ///
    /// - Unpulled ranges from `A` preserve `A`'s exact `source_worker_id`,
    ///   `move_token`, `placement_epoch`, `source_generation`, and `origin_move_id`.
    /// - Any bytes in `local_dirty` are emitted with `local_worker_id` and the new
    ///   move's metadata (and subtracted from any overlapping forwarded residue so
    ///   the exported descriptor list is guaranteed non-overlapping).
    /// - Adjacent descriptors sharing identical origin metadata are coalesced.
    pub fn export_chained_residue(
        &self,
        local_dirty: &[GuestPageRange],
        local_worker_id: WorkerId,
        new_move_id: u64,
        new_move_token: [u8; 32],
        new_epoch: PlacementEpoch,
        new_generation: u64,
    ) -> Result<Vec<PeerRangeDescriptor>, SnapshotError> {
        if local_worker_id == 0 {
            return Err(SnapshotError::InvalidManifest(
                "local_worker_id must be non-zero".into(),
            ));
        }
        if new_move_id == 0 {
            return Err(SnapshotError::InvalidManifest(
                "new_move_id must be non-zero".into(),
            ));
        }
        let canonical_local = canonicalize_guest_ranges(local_dirty.iter().copied())?;

        // Snapshot current unpulled residue into a local working ResidueInner so we
        // can subtract local_dirty cleanly without mutating live tracker state.
        let mut working = ResidueInner::default();
        {
            let inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            for space_map in inner.spaces.values() {
                for &desc in space_map.values() {
                    working.insert_coalesced(desc)?;
                }
            }
        }

        for r in &canonical_local {
            let end = r.end_exclusive()?;
            let _ = working.subtract_range(r.space_id, r.guest_start, end)?;
            working.insert_coalesced(PeerRangeDescriptor {
                space_id: r.space_id,
                guest_start: r.guest_start,
                len_bytes: r.len_bytes,
                source_worker_id: local_worker_id,
                move_token: new_move_token,
                placement_epoch: new_epoch,
                source_generation: new_generation,
                origin_move_id: new_move_id,
            })?;
        }

        let mut out = Vec::new();
        for space_map in working.spaces.values() {
            out.extend(space_map.values().copied());
        }
        Ok(out)
    }
}

/// RAII guard for an in-flight peer-range pull.
///
/// Calling [`Self::complete`] marks the range as pulled in the owning
/// [`PeerResidueTracker`] and returns any newly-released source peers.
/// Dropping without calling `complete` leaves the range pending so it can be
/// retried or forwarded on an evacuation move.
#[derive(Debug)]
pub struct ResiduePullGuard {
    tracker: PeerResidueTracker,
    range: GuestPageRange,
    completed: bool,
}

impl ResiduePullGuard {
    /// Return the guest page range covered by this pull guard.
    #[inline]
    pub const fn range(&self) -> GuestPageRange {
        self.range
    }

    /// Mark the guarded range as pulled and release the active pull guard.
    pub fn complete(mut self) -> Result<Vec<ReleasedPeer>, SnapshotError> {
        self.completed = true;
        let res = self.tracker.mark_pulled(
            self.range.space_id,
            self.range.guest_start,
            self.range.len_bytes,
        );
        self.decrement_guard();
        res
    }

    fn decrement_guard(&self) {
        let mut inner = self
            .tracker
            .state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        inner.active_pull_guards = inner.active_pull_guards.saturating_sub(1);
    }
}

impl Drop for ResiduePullGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.decrement_guard();
        }
    }
}
