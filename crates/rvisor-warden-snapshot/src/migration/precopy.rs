use rvisor_kernel_core::host;
use rvisor_protocol::{PlacementEpoch, WorkerId};

use super::{GuestPageRange, PeerRangeDescriptor, canonicalize_guest_ranges};
use crate::error::SnapshotError;

/// Policy controlling iterative L3 pre-copy background rounds before STW freeze.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct PreCopyPolicy {
    /// Maximum number of pre-copy rounds to execute before entering freeze.
    pub max_rounds: u32,
    /// Stop early when a round's dirty set drops at or below this byte threshold.
    pub stop_threshold_bytes: u64,
    /// Maximum cumulative bytes to push across all pre-copy rounds (`0` = unlimited).
    pub max_total_bytes: u64,
    /// Minimum fractional dirty-set reduction required between consecutive rounds
    /// (in `0.0..=1.0`, e.g. `0.15` requires at least 15% reduction to avoid stalling).
    pub min_progress_ratio: f64,
    /// Number of consecutive stalled rounds before stopping with [`PreCopyStopReason::Stalled`].
    pub max_consecutive_stalls: u32,
    /// Optional absolute monotonic deadline in nanoseconds (`host().monotonic_nanos()`).
    pub deadline_ns: Option<u64>,
    /// Safety margin before `deadline_ns` reserved for STW freeze + manifest handoff.
    pub freeze_reserve_ns: u64,
}

impl PreCopyPolicy {
    /// Sensible default policy for voluntary live migrations.
    pub const fn default_voluntary() -> Self {
        Self {
            max_rounds: 8,
            stop_threshold_bytes: 2 * 1024 * 1024, // 2 MiB
            max_total_bytes: 0,
            min_progress_ratio: 0.15,
            max_consecutive_stalls: 2,
            deadline_ns: None,
            freeze_reserve_ns: 0,
        }
    }

    /// Policy configured with an interruption/evacuation monotonic deadline.
    pub const fn evacuation(deadline_ns: u64, freeze_reserve_ns: u64) -> Self {
        Self {
            max_rounds: 8,
            stop_threshold_bytes: 2 * 1024 * 1024,
            max_total_bytes: 0,
            min_progress_ratio: 0.15,
            max_consecutive_stalls: 1,
            deadline_ns: Some(deadline_ns),
            freeze_reserve_ns,
        }
    }
}

/// Reason why [`PreCopySession::run_passes`] stopped iterating and handed off to freeze.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PreCopyStopReason {
    /// Dirty set converged to `<= stop_threshold_bytes` (or zero dirty pages).
    Converged,
    /// Executed `policy.max_rounds` rounds.
    MaxRoundsReached,
    /// Cumulative pushed bytes reached `policy.max_total_bytes`.
    MaxBytesReached,
    /// Dirty rate failed to drop by `policy.min_progress_ratio`.
    Stalled,
    /// Monotonic clock approached `policy.deadline_ns - policy.freeze_reserve_ns`.
    DeadlineApproaching,
}

/// Per-round telemetry recorded by [`PreCopySession`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PreCopyRoundStats {
    pub round: u32,
    pub dirty_bytes: u64,
    pub pushed_bytes: u64,
    pub ranges_pushed: usize,
    pub duration_ns: u64,
}

/// Aggregate statistics returned by [`PreCopySession::run_passes`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreCopyStats {
    pub rounds_completed: u32,
    pub dirty_bytes_per_round: Vec<u64>,
    pub round_details: Vec<PreCopyRoundStats>,
    pub total_bytes_pushed: u64,
    pub total_ranges_pushed: u64,
    pub total_duration_ns: u64,
    pub stop_reason: PreCopyStopReason,
}

/// Source of dirty guest page ranges and driver/GPU-pinned ranges for L3 pre-copy.
///
/// Abstracts both hardware/KVM `take_dirty` bitmaps and write-protect fault trackers.
/// [`Self::pinned_ranges`] are always merged into the final post-STW freeze residue set
/// so DMA/driver-pinned pages are never missed.
pub trait DirtySource {
    /// Sample and clear the current set of dirty guest page ranges.
    fn take_dirty_ranges(&mut self) -> Result<Vec<GuestPageRange>, SnapshotError>;

    /// Return any driver/GPU-pinned guest page ranges that may be mutated outside
    /// normal page-table dirty tracking and must always be included at freeze.
    fn pinned_ranges(&self) -> Vec<GuestPageRange>;
}

/// Sink for streaming unhashed dirty page ranges to the target peer worker during L3 pre-copy.
pub trait PeerRangePusher {
    /// Push one page-aligned dirty range to the target peer, returning bytes pushed.
    fn push_range(&mut self, range: GuestPageRange) -> Result<u64, SnapshotError>;
}

/// Iterative L3 pre-copy background pass controller.
#[derive(Clone, Debug)]
pub struct PreCopySession {
    policy: PreCopyPolicy,
}

impl PreCopySession {
    /// Create a new [`PreCopySession`] with the given [`PreCopyPolicy`].
    pub const fn new(policy: PreCopyPolicy) -> Self {
        Self { policy }
    }

    /// Return the configured [`PreCopyPolicy`].
    #[inline]
    pub const fn policy(&self) -> &PreCopyPolicy {
        &self.policy
    }

    #[inline]
    fn deadline_reached(&self, now_ns: u64) -> bool {
        match self.policy.deadline_ns {
            Some(deadline) => now_ns.saturating_add(self.policy.freeze_reserve_ns) >= deadline,
            None => false,
        }
    }

    /// Run iterative pre-copy background rounds until convergence, stall, byte/round
    /// cap, or evacuation deadline.
    pub fn run_passes(
        &mut self,
        dirty: &mut dyn DirtySource,
        pusher: &mut dyn PeerRangePusher,
    ) -> Result<PreCopyStats, SnapshotError> {
        let session_start_ns = host().monotonic_nanos();
        let mut rounds_completed: u32 = 0;
        let mut dirty_bytes_per_round: Vec<u64> = Vec::new();
        let mut round_details: Vec<PreCopyRoundStats> = Vec::new();
        let mut total_bytes_pushed: u64 = 0;
        let mut total_ranges_pushed: u64 = 0;
        let mut prev_dirty_bytes: Option<u64> = None;
        let mut consecutive_stalls: u32 = 0;

        let stall_limit = self.policy.max_consecutive_stalls.max(1);
        let progress_ratio = if self.policy.min_progress_ratio.is_finite() {
            self.policy.min_progress_ratio.clamp(0.0, 1.0)
        } else {
            0.0
        };

        let stop_reason = loop {
            let now_ns = host().monotonic_nanos();
            if self.deadline_reached(now_ns) {
                break PreCopyStopReason::DeadlineApproaching;
            }
            if rounds_completed >= self.policy.max_rounds {
                break PreCopyStopReason::MaxRoundsReached;
            }
            if self.policy.max_total_bytes > 0 && total_bytes_pushed >= self.policy.max_total_bytes
            {
                break PreCopyStopReason::MaxBytesReached;
            }

            let round_start_ns = now_ns;
            let raw_dirty = dirty.take_dirty_ranges()?;
            let canonical = canonicalize_guest_ranges(raw_dirty)?;

            let mut round_dirty_bytes: u64 = 0;
            for r in &canonical {
                round_dirty_bytes =
                    round_dirty_bytes.checked_add(r.len_bytes).ok_or_else(|| {
                        SnapshotError::InvalidManifest("pre-copy round dirty bytes overflow".into())
                    })?;
            }
            dirty_bytes_per_round.push(round_dirty_bytes);

            if round_dirty_bytes == 0 {
                let round_end_ns = host().monotonic_nanos();
                rounds_completed = rounds_completed.saturating_add(1);
                round_details.push(PreCopyRoundStats {
                    round: rounds_completed,
                    dirty_bytes: 0,
                    pushed_bytes: 0,
                    ranges_pushed: 0,
                    duration_ns: round_end_ns.saturating_sub(round_start_ns),
                });
                break PreCopyStopReason::Converged;
            }

            let mut round_pushed_bytes: u64 = 0;
            let mut round_ranges_pushed: usize = 0;
            let mut mid_round_stop: Option<PreCopyStopReason> = None;

            for range in canonical {
                if self.deadline_reached(host().monotonic_nanos()) {
                    mid_round_stop = Some(PreCopyStopReason::DeadlineApproaching);
                    break;
                }
                if self.policy.max_total_bytes > 0
                    && total_bytes_pushed >= self.policy.max_total_bytes
                {
                    mid_round_stop = Some(PreCopyStopReason::MaxBytesReached);
                    break;
                }

                let pushed = pusher.push_range(range)?;
                round_pushed_bytes = round_pushed_bytes.saturating_add(pushed);
                total_bytes_pushed = total_bytes_pushed.saturating_add(pushed);
                round_ranges_pushed = round_ranges_pushed.saturating_add(1);
                total_ranges_pushed = total_ranges_pushed.saturating_add(1);
            }

            let round_end_ns = host().monotonic_nanos();
            rounds_completed = rounds_completed.saturating_add(1);
            round_details.push(PreCopyRoundStats {
                round: rounds_completed,
                dirty_bytes: round_dirty_bytes,
                pushed_bytes: round_pushed_bytes,
                ranges_pushed: round_ranges_pushed,
                duration_ns: round_end_ns.saturating_sub(round_start_ns),
            });

            if let Some(reason) = mid_round_stop {
                break reason;
            }

            if round_dirty_bytes <= self.policy.stop_threshold_bytes {
                break PreCopyStopReason::Converged;
            }

            if let Some(prev) = prev_dirty_bytes
                && progress_ratio > 0.0
            {
                let required_max = (prev as f64) * (1.0 - progress_ratio);
                if (round_dirty_bytes as f64) > required_max {
                    consecutive_stalls = consecutive_stalls.saturating_add(1);
                    if consecutive_stalls >= stall_limit {
                        break PreCopyStopReason::Stalled;
                    }
                } else {
                    consecutive_stalls = 0;
                }
            }
            prev_dirty_bytes = Some(round_dirty_bytes);
        };

        let session_end_ns = host().monotonic_nanos();
        Ok(PreCopyStats {
            rounds_completed,
            dirty_bytes_per_round,
            round_details,
            total_bytes_pushed,
            total_ranges_pushed,
            total_duration_ns: session_end_ns.saturating_sub(session_start_ns),
            stop_reason,
        })
    }

    /// Finalize the post-STW freeze residue set by combining `dirty.take_dirty_ranges()`
    /// with `dirty.pinned_ranges()`, deduplicating/coalescing into canonical sorted
    /// non-overlapping [`PeerRangeDescriptor`]s.
    ///
    /// Guarantees that driver/GPU-pinned ranges are ALWAYS included in the final
    /// residue even when `take_dirty_ranges()` returns empty.
    pub fn finalize_residue(
        &self,
        dirty: &mut dyn DirtySource,
        source_worker_id: WorkerId,
        origin_move_id: u64,
        move_token: [u8; 32],
        placement_epoch: PlacementEpoch,
        source_generation: u64,
    ) -> Result<(Vec<PeerRangeDescriptor>, Vec<GuestPageRange>), SnapshotError> {
        if source_worker_id == 0 {
            return Err(SnapshotError::InvalidManifest(
                "finalize_residue source_worker_id must be non-zero".into(),
            ));
        }
        if origin_move_id == 0 {
            return Err(SnapshotError::InvalidManifest(
                "finalize_residue origin_move_id must be non-zero".into(),
            ));
        }

        let final_dirty = dirty.take_dirty_ranges()?;
        let pinned_raw = dirty.pinned_ranges();
        let canonical_pinned = canonicalize_guest_ranges(pinned_raw)?;
        let combined = canonicalize_guest_ranges(
            final_dirty
                .into_iter()
                .chain(canonical_pinned.iter().copied()),
        )?;

        let mut descriptors = Vec::with_capacity(combined.len());
        for r in combined {
            let desc = PeerRangeDescriptor {
                space_id: r.space_id,
                guest_start: r.guest_start,
                len_bytes: r.len_bytes,
                source_worker_id,
                move_token,
                placement_epoch,
                source_generation,
                origin_move_id,
            };
            desc.validate()?;
            descriptors.push(desc);
        }

        Ok((descriptors, canonical_pinned))
    }
}
