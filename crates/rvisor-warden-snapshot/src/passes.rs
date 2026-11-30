#![forbid(unsafe_code)]

//! Timer/threshold incremental snapshot passes and spot exposure accounting
//! (Package S9).
//!
//! Keeps reclaimable/spot workers within their exposure bound (never holding
//! the only copy of more dirty bytes than can be uploaded inside a reclaim
//! notice minus reserve) by triggering incremental delta passes whenever
//! either the elapsed timer, dirty-byte threshold, or exposure budget fires.

use rvisor_blob::BlobId;
use rvisor_kernel_core::host;
use rvisor_kernel_frames::PAGE_SIZE;
use rvisor_protocol::{JobTier, PreemptionOutcome};

use crate::capture::CommittedSnapshot;
use crate::error::SnapshotError;
use crate::manifest::SnapshotMode;

const NANOS_PER_MS: u64 = 1_000_000;

/// Policy governing periodic and dirty-threshold snapshot passes for one sandbox.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PassPolicy {
    /// Scheduling tier (`JobTier::OnDemand` or `JobTier::Spot`).
    pub tier: JobTier,
    /// Preemption behaviour for `JobTier::Spot` jobs (`Move`, `Stop`, or `Terminate`).
    ///
    /// Spot jobs configured with [`PreemptionOutcome::Terminate`] opt out of
    /// exposure accounting and steady-state passes.
    pub preemption_outcome: PreemptionOutcome,
    /// Maximum elapsed monotonic time (in milliseconds) before triggering a timer pass.
    pub max_exposure_ms: u64,
    /// Maximum accumulated dirty bytes before triggering a threshold pass.
    pub max_dirty_bytes: u64,
    /// Measured worker upload drain rate in bytes/second (used for spot exposure
    /// budget calculation; `0` disables the rate-derived cap).
    pub drain_rate_bytes_per_sec: u64,
    /// Cloud reclaim notice window in milliseconds (e.g. 120_000 for AWS, 30_000 for Azure).
    pub reclaim_notice_ms: u64,
    /// Safety reserve subtracted from `reclaim_notice_ms` (in milliseconds).
    pub reclaim_reserve_ms: u64,
    /// Optional periodic full-snapshot compaction cadence (after `N` consecutive
    /// delta passes, run a `SnapshotMode::Full` pass; `0` = delta passes only).
    pub full_compaction_every: u32,
}

impl PassPolicy {
    /// Default spot-tier policy for a reclaimable worker with a 120 s notice.
    pub const fn spot_default(max_exposure_ms: u64, max_dirty_bytes: u64) -> Self {
        Self {
            tier: JobTier::Spot,
            preemption_outcome: PreemptionOutcome::Move,
            max_exposure_ms,
            max_dirty_bytes,
            drain_rate_bytes_per_sec: 0,
            reclaim_notice_ms: 120_000,
            reclaim_reserve_ms: 15_000,
            full_compaction_every: 0,
        }
    }

    /// Default on-demand policy (periodic checkpointing without spot reclaim pressure).
    pub const fn on_demand(max_exposure_ms: u64, max_dirty_bytes: u64) -> Self {
        Self {
            tier: JobTier::OnDemand,
            preemption_outcome: PreemptionOutcome::Move,
            max_exposure_ms,
            max_dirty_bytes,
            drain_rate_bytes_per_sec: 0,
            reclaim_notice_ms: 0,
            reclaim_reserve_ms: 0,
            full_compaction_every: 0,
        }
    }

    /// Configure measured worker upload rate and reclaim notice/reserve windows
    /// for spot exposure budget enforcement.
    pub const fn with_spot_drain_budget(
        mut self,
        drain_rate_bytes_per_sec: u64,
        reclaim_notice_ms: u64,
        reclaim_reserve_ms: u64,
    ) -> Self {
        self.drain_rate_bytes_per_sec = drain_rate_bytes_per_sec;
        self.reclaim_notice_ms = reclaim_notice_ms;
        self.reclaim_reserve_ms = reclaim_reserve_ms;
        self
    }

    /// Configure periodic `Full` compaction after `every_n_deltas` delta passes.
    pub const fn with_full_compaction_every(mut self, every_n_deltas: u32) -> Self {
        self.full_compaction_every = every_n_deltas;
        self
    }

    /// Returns `true` if steady-state passes are disabled (spot job with
    /// [`PreemptionOutcome::Terminate`]).
    #[inline]
    pub const fn is_exempt_from_exposure(&self) -> bool {
        self.tier.is_reclaimable()
            && matches!(self.preemption_outcome, PreemptionOutcome::Terminate)
    }

    /// Maximum unshipped exposure bytes allowed by `drain_rate * (notice - reserve)`,
    /// or `None` when `drain_rate_bytes_per_sec == 0`.
    #[inline]
    pub const fn drain_exposure_budget_bytes(&self) -> Option<u64> {
        if self.drain_rate_bytes_per_sec == 0 {
            return None;
        }
        let usable_ms = self
            .reclaim_notice_ms
            .saturating_sub(self.reclaim_reserve_ms);
        let bytes = ((self.drain_rate_bytes_per_sec as u128) * (usable_ms as u128)) / 1000u128;
        if bytes > u64::MAX as u128 {
            Some(u64::MAX)
        } else {
            Some(bytes as u64)
        }
    }
}

/// Reason why [`PassScheduler::should_trigger`] decided to launch a pass.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PassTrigger {
    /// No threshold exceeded; stay running.
    None,
    /// Elapsed monotonic time since last committed pass reached `max_exposure_ms`.
    TimerElapsed { elapsed_ms: u64 },
    /// Dirty bytes since last committed pass reached `max_dirty_bytes`.
    DirtyBytesThreshold { dirty_bytes: u64 },
    /// Total exposure bytes reached the worker's drain-rate exposure budget.
    ExposureBudgetExceeded {
        exposure_bytes: u64,
        budget_bytes: u64,
    },
}

impl PassTrigger {
    #[inline]
    pub const fn should_run(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Metrics recorded for every completed durable pass.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PassMetrics {
    pub pass_seq: u64,
    pub trigger: PassTrigger,
    pub mode: SnapshotMode,
    pub manifest_id: BlobId,
    pub pause_ns: u64,
    pub background_commit_ns: u64,
    pub pages_copied: u64,
    pub bytes_written: u64,
    pub data_bytes_written: u64,
    pub index_bytes_written: u64,
    pub false_dirty_skipped: u64,
    pub committed_at_ns: u64,
}

/// Live exposure accounting for a single sandbox between durable passes.
#[derive(Clone, Debug)]
pub struct ExposureTracker {
    policy: PassPolicy,
    last_committed_pass_ns: u64,
    last_committed_manifest: Option<BlobId>,
    dirty_pages_since_pass: u64,
    dirty_bytes_since_pass: u64,
    in_flight_uncommitted_bytes: u64,
    unpublished_volume_bytes: u64,
}

impl ExposureTracker {
    /// Construct a new [`ExposureTracker`] initialized at monotonic timestamp `start_ns`.
    pub fn new(policy: PassPolicy, start_ns: u64) -> Self {
        Self {
            policy,
            last_committed_pass_ns: start_ns,
            last_committed_manifest: None,
            dirty_pages_since_pass: 0,
            dirty_bytes_since_pass: 0,
            in_flight_uncommitted_bytes: 0,
            unpublished_volume_bytes: 0,
        }
    }

    /// Construct a new [`ExposureTracker`] seeded from `host().monotonic_nanos()`.
    pub fn start_now(policy: PassPolicy) -> Self {
        Self::new(policy, host().monotonic_nanos())
    }

    #[inline]
    pub fn policy(&self) -> PassPolicy {
        self.policy
    }

    /// Record `pages` newly dirtied 4 KiB pages since the last pass.
    #[inline]
    pub fn record_dirty_pages(&mut self, pages: u64) {
        self.dirty_pages_since_pass = self.dirty_pages_since_pass.saturating_add(pages);
        self.dirty_bytes_since_pass = self
            .dirty_bytes_since_pass
            .saturating_add(pages.saturating_mul(PAGE_SIZE as u64));
    }

    /// Record `bytes` newly dirtied since the last pass (updating page estimate too).
    #[inline]
    pub fn record_dirty_bytes(&mut self, bytes: u64) {
        self.dirty_bytes_since_pass = self.dirty_bytes_since_pass.saturating_add(bytes);
        self.dirty_pages_since_pass = self
            .dirty_pages_since_pass
            .saturating_add(bytes.div_ceil(PAGE_SIZE as u64));
    }

    /// Update the count of unpublished shared-volume dirty bytes held under lease.
    #[inline]
    pub fn set_unpublished_volume_bytes(&mut self, bytes: u64) {
        self.unpublished_volume_bytes = bytes;
    }

    /// Mark bytes as hashed / in-flight uploading before durable manifest commit.
    #[inline]
    pub fn set_in_flight_uncommitted_bytes(&mut self, bytes: u64) {
        self.in_flight_uncommitted_bytes = bytes;
    }

    #[inline]
    pub fn dirty_pages_since_pass(&self) -> u64 {
        self.dirty_pages_since_pass
    }

    #[inline]
    pub fn dirty_bytes_since_pass(&self) -> u64 {
        self.dirty_bytes_since_pass
    }

    #[inline]
    pub fn in_flight_uncommitted_bytes(&self) -> u64 {
        self.in_flight_uncommitted_bytes
    }

    #[inline]
    pub fn last_committed_manifest(&self) -> Option<BlobId> {
        self.last_committed_manifest
    }

    #[inline]
    pub fn last_committed_pass_ns(&self) -> u64 {
        self.last_committed_pass_ns
    }

    /// Elapsed monotonic time in milliseconds since the last durable pass.
    #[inline]
    pub fn elapsed_ms(&self, now_ns: u64) -> u64 {
        now_ns.saturating_sub(self.last_committed_pass_ns) / NANOS_PER_MS
    }

    /// Total unshipped exposure bytes held solely on this worker.
    ///
    /// Returns `0` for `JobTier::Spot` jobs with [`PreemptionOutcome::Terminate`].
    #[inline]
    pub fn total_exposure_bytes(&self) -> u64 {
        if self.policy.is_exempt_from_exposure() {
            return 0;
        }
        self.dirty_bytes_since_pass
            .saturating_add(self.in_flight_uncommitted_bytes)
            .saturating_add(self.unpublished_volume_bytes)
    }

    /// Returns `true` if exposure is within both the dirty-byte cap and the
    /// drain-rate exposure budget (when configured).
    pub fn is_within_budget(&self) -> bool {
        if self.policy.is_exempt_from_exposure() {
            return true;
        }
        if self.policy.max_dirty_bytes > 0
            && self.dirty_bytes_since_pass >= self.policy.max_dirty_bytes
        {
            return false;
        }
        if let Some(budget) = self.policy.drain_exposure_budget_bytes() {
            let exposure = self.total_exposure_bytes();
            if exposure > 0 && exposure >= budget {
                return false;
            }
        }
        true
    }

    /// Evaluate whether a snapshot pass should trigger at monotonic time `now_ns`.
    pub fn evaluate_trigger(&self, now_ns: u64) -> PassTrigger {
        if self.policy.is_exempt_from_exposure() {
            return PassTrigger::None;
        }

        if let Some(budget) = self.policy.drain_exposure_budget_bytes() {
            let exposure = self.total_exposure_bytes();
            if exposure > 0 && exposure >= budget {
                return PassTrigger::ExposureBudgetExceeded {
                    exposure_bytes: exposure,
                    budget_bytes: budget,
                };
            }
        }

        if self.policy.max_dirty_bytes > 0
            && self.dirty_bytes_since_pass >= self.policy.max_dirty_bytes
        {
            return PassTrigger::DirtyBytesThreshold {
                dirty_bytes: self.dirty_bytes_since_pass,
            };
        }

        if self.policy.max_exposure_ms > 0 {
            let elapsed_ms = self.elapsed_ms(now_ns);
            if elapsed_ms >= self.policy.max_exposure_ms {
                return PassTrigger::TimerElapsed { elapsed_ms };
            }
        }

        PassTrigger::None
    }

    /// Reset dirty exposure and advance committed lineage once a durable pass commits.
    pub fn record_durable_commit(&mut self, manifest_id: BlobId, committed_at_ns: u64) {
        self.last_committed_manifest = Some(manifest_id);
        self.last_committed_pass_ns = committed_at_ns;
        self.dirty_pages_since_pass = 0;
        self.dirty_bytes_since_pass = 0;
        self.in_flight_uncommitted_bytes = 0;
    }

    /// Clear in-flight uncommitted accounting when a pass aborts (keeping dirty
    /// exposure intact so the next scheduler tick retries).
    pub fn record_pass_aborted(&mut self) {
        self.in_flight_uncommitted_bytes = 0;
    }
}

/// Drives periodic timer and dirty-threshold snapshot passes, updating exposure
/// accounting and recording per-pass metrics.
#[derive(Clone, Debug)]
pub struct PassScheduler {
    tracker: ExposureTracker,
    pass_seq: u64,
    consecutive_deltas: u32,
    history: Vec<PassMetrics>,
}

impl PassScheduler {
    /// Create a new [`PassScheduler`] starting at monotonic time `start_ns`.
    pub fn new(policy: PassPolicy, start_ns: u64) -> Self {
        Self {
            tracker: ExposureTracker::new(policy, start_ns),
            pass_seq: 0,
            consecutive_deltas: 0,
            history: Vec::new(),
        }
    }

    /// Create a new [`PassScheduler`] seeded from `host().monotonic_nanos()`.
    pub fn start_now(policy: PassPolicy) -> Self {
        Self::new(policy, host().monotonic_nanos())
    }

    #[inline]
    pub fn tracker(&self) -> &ExposureTracker {
        &self.tracker
    }

    #[inline]
    pub fn tracker_mut(&mut self) -> &mut ExposureTracker {
        &mut self.tracker
    }

    #[inline]
    pub fn record_dirty_pages(&mut self, pages: u64) {
        self.tracker.record_dirty_pages(pages);
    }

    #[inline]
    pub fn record_dirty_bytes(&mut self, bytes: u64) {
        self.tracker.record_dirty_bytes(bytes);
    }

    #[inline]
    pub fn pass_count(&self) -> u64 {
        self.pass_seq
    }

    #[inline]
    pub fn history(&self) -> &[PassMetrics] {
        &self.history
    }

    #[inline]
    pub fn last_metrics(&self) -> Option<&PassMetrics> {
        self.history.last()
    }

    /// Check whether a pass should trigger at monotonic timestamp `now_ns`.
    #[inline]
    pub fn should_trigger(&self, now_ns: u64) -> PassTrigger {
        self.tracker.evaluate_trigger(now_ns)
    }

    /// Choose the [`SnapshotMode`] (`Delta` vs periodic `Full` compaction) for
    /// the next pass.
    #[inline]
    pub fn next_pass_mode(&self) -> SnapshotMode {
        let cadence = self.tracker.policy().full_compaction_every;
        if cadence > 0 && self.consecutive_deltas >= cadence {
            SnapshotMode::Full
        } else {
            SnapshotMode::Delta
        }
    }

    /// Evaluate triggers at `now_ns` and, if triggered, run `execute_pass(mode)`.
    ///
    /// On durable commit, resets exposure, updates committed manifest lineage,
    /// and returns `Ok(Some(metrics))`. On error (for example
    /// [`SnapshotError::StopTimedOut`]), preserves dirty exposure so the next
    /// tick retries cleanly.
    pub fn maybe_run_pass(
        &mut self,
        now_ns: u64,
        execute_pass: impl FnOnce(SnapshotMode) -> Result<CommittedSnapshot, SnapshotError>,
    ) -> Result<Option<PassMetrics>, SnapshotError> {
        self.maybe_run_pass_with_mode(now_ns, None, execute_pass)
    }

    /// Like [`Self::maybe_run_pass`], with an optional `force_mode` override
    /// (for example `Some(SnapshotMode::Full)` on the initial baseline pass) so
    /// `consecutive_deltas` and the recorded [`PassMetrics::mode`] accurately
    /// reflect the executed mode.
    pub fn maybe_run_pass_with_mode(
        &mut self,
        now_ns: u64,
        force_mode: Option<SnapshotMode>,
        execute_pass: impl FnOnce(SnapshotMode) -> Result<CommittedSnapshot, SnapshotError>,
    ) -> Result<Option<PassMetrics>, SnapshotError> {
        let trigger = self.should_trigger(now_ns);
        if !trigger.should_run() {
            return Ok(None);
        }
        let mode = force_mode.unwrap_or_else(|| self.next_pass_mode());
        let in_flight = self.tracker.dirty_bytes_since_pass();
        self.tracker.set_in_flight_uncommitted_bytes(in_flight);

        match execute_pass(mode) {
            Ok(committed) => {
                let committed_at = now_ns
                    .saturating_add(committed.stats.stw_pause_ns)
                    .saturating_add(committed.stats.background_commit_ns);
                self.tracker
                    .record_durable_commit(committed.manifest_id, committed_at);
                self.pass_seq = self.pass_seq.saturating_add(1);
                if mode == SnapshotMode::Full {
                    self.consecutive_deltas = 0;
                } else {
                    self.consecutive_deltas = self.consecutive_deltas.saturating_add(1);
                }
                let metrics = PassMetrics {
                    pass_seq: self.pass_seq,
                    trigger,
                    mode,
                    manifest_id: committed.manifest_id,
                    pause_ns: committed.stats.stw_pause_ns,
                    background_commit_ns: committed.stats.background_commit_ns,
                    pages_copied: committed.stats.dirty_pages_committed,
                    bytes_written: committed
                        .stats
                        .data_bytes_written
                        .saturating_add(committed.stats.index_bytes_written),
                    data_bytes_written: committed.stats.data_bytes_written,
                    index_bytes_written: committed.stats.index_bytes_written,
                    false_dirty_skipped: committed.stats.false_dirty_pages,
                    committed_at_ns: committed_at,
                };
                self.history.push(metrics);
                Ok(Some(metrics))
            }
            Err(err) => {
                self.tracker.record_pass_aborted();
                Err(err)
            }
        }
    }
}
