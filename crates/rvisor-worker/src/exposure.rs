#![forbid(unsafe_code)]

//! Spot exposure accounting, EWMA drain-rate tracking, pass snapshot triggers,
//! and snapshot execution backend for `rvisor-worker`.
//!
//! Enforces the reclaimable-worker exposure invariant:
//!
//! ```text
//! exposure_bytes <= drain_rate_bps * (reclaim_notice_ms - reserve_ms) / 1000
//! ```
//!
//! Jobs with [`PreemptionOutcome::Terminate`] are excluded from exposure
//! accounting because they incur no snapshot/upload requirement on reclaim.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ENVELOPE_VERSION, IndexEnvelope, IndexKind, LocalDirStore};
use rvisor_protocol::{
    BlobId, JobId, PlacementEpoch, PreemptionOutcome, SnapshotMode, SnapshotParts, WardenSnapshot,
    WorkerId,
};

use crate::supervisor::SandboxControl;

/// Longest a worker waits for its warden to commit one CPU-only live snapshot.
pub const WARDEN_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(30);

/// Per-MiB device-memory allowance added to [`WARDEN_SNAPSHOT_TIMEOUT`] for GPU
/// sandbox snapshots (Issue #1951). Sized from the slower measured card (L40S:
/// ~2.3 ms/MiB live, ~3 ms/MiB at small sizes; RTX 5090: ~0.83 ms/MiB).
pub const WARDEN_GPU_SNAPSHOT_MS_PER_MIB: u64 = 3;

/// Upper bound on worker wait for a GPU sandbox snapshot: the warden's 180 s GPU
/// checkpoint helper timeout plus [`WARDEN_SNAPSHOT_TIMEOUT`] (30 s) for host
/// memory checkpoint commit.
pub const WARDEN_GPU_SNAPSHOT_MAX_TIMEOUT: Duration = Duration::from_secs(210);

/// Compute the worker's warden snapshot wait timeout for a sandbox (Issue #1951).
///
/// - CPU sandboxes (`!has_gpu`) keep [`WARDEN_SNAPSHOT_TIMEOUT`] (30 s).
/// - GPU sandboxes with known attached device memory get
///   `30 s + gpu_vram_mib * 3 ms`, capped at [`WARDEN_GPU_SNAPSHOT_MAX_TIMEOUT`] (210 s).
/// - GPU sandboxes whose device memory could not be determined (`gpu_vram_mib == 0`,
///   for example after adoption or under a mock broker) use
///   [`WARDEN_GPU_SNAPSHOT_MAX_TIMEOUT`] (210 s).
pub fn warden_snapshot_timeout(has_gpu: bool, gpu_vram_mib: u64) -> Duration {
    if !has_gpu {
        return WARDEN_SNAPSHOT_TIMEOUT;
    }
    if gpu_vram_mib == 0 {
        return WARDEN_GPU_SNAPSHOT_MAX_TIMEOUT;
    }
    let extra_ms = gpu_vram_mib.saturating_mul(WARDEN_GPU_SNAPSHOT_MS_PER_MIB);
    WARDEN_SNAPSHOT_TIMEOUT
        .saturating_add(Duration::from_millis(extra_ms))
        .min(WARDEN_GPU_SNAPSHOT_MAX_TIMEOUT)
}

/// Default initial drain rate seed (100 MiB/s) before real uploads refine EWMA.
pub const DEFAULT_INITIAL_DRAIN_RATE_BPS: u64 = 100 * 1024 * 1024;

/// Default maximum safety reserve subtracted from `reclaim_notice_ms` (15 s).
pub const DEFAULT_MAX_RESERVE_MS: u64 = 15_000;

/// Default pass-trigger threshold as a percentage of total exposure budget.
pub const DEFAULT_PASS_TRIGGER_PCT: u8 = 75;

/// Tightened pass-trigger threshold when an early rebalance notice is active.
pub const REBALANCE_PASS_TRIGGER_PCT: u8 = 50;

/// Return `true` when an error message from `rvisor-warden` or a snapshot
/// backend indicates a `NotCheckpointable` refusal (such as pre-lock UVM,
/// MIG, graphics/video, IMEX, or `/dev/dxg` disqualification).
pub fn is_not_checkpointable_error(message: &str) -> bool {
    message.to_ascii_lowercase().contains("notcheckpointable")
}

/// Configuration parameters for [`ExposureTracker`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ExposureConfig {
    /// Whether this worker runs on reclaimable (spot) capacity.
    pub reclaimable: bool,
    /// Configured reclaim warning budget in milliseconds (e.g. 120_000 on AWS).
    pub reclaim_notice_ms: u64,
    /// Safety margin subtracted from `reclaim_notice_ms` before upload deadline.
    pub reserve_ms: u64,
    /// Initial measured drain-rate seed in bytes per second.
    pub initial_drain_rate_bps: u64,
    /// Trigger pass snapshots once exposure reaches this percentage of budget.
    pub pass_trigger_pct: u8,
    /// Tightened pass trigger percentage while rebalance recommendation is active.
    pub rebalance_pass_trigger_pct: u8,
    /// Fixed-point EWMA smoothing factor numerator (`alpha = num / den`).
    pub ewma_alpha_num: u64,
    /// Fixed-point EWMA smoothing factor denominator.
    pub ewma_alpha_den: u64,
}

impl ExposureConfig {
    /// Build a default configuration for a worker with the given reclaimability
    /// and notice budget.
    ///
    /// When `explicit_reserve_ms` is `None`, reserves `min(15_000, notice / 4)` ms
    /// so 120 s notices keep a 15 s safety reserve while shorter notices scale
    /// proportionally.
    pub fn from_worker_flags(
        reclaimable: bool,
        reclaim_notice_ms: u32,
        explicit_reserve_ms: Option<u64>,
        initial_drain_rate_bps: Option<u64>,
    ) -> Self {
        let notice = u64::from(reclaim_notice_ms);
        let reserve_ms =
            explicit_reserve_ms.unwrap_or_else(|| (notice / 4).min(DEFAULT_MAX_RESERVE_MS));
        Self {
            reclaimable,
            reclaim_notice_ms: notice,
            reserve_ms,
            initial_drain_rate_bps: initial_drain_rate_bps
                .unwrap_or(DEFAULT_INITIAL_DRAIN_RATE_BPS)
                .max(1),
            pass_trigger_pct: DEFAULT_PASS_TRIGGER_PCT,
            rebalance_pass_trigger_pct: REBALANCE_PASS_TRIGGER_PCT,
            ewma_alpha_num: 3,
            ewma_alpha_den: 10,
        }
    }
}

/// Per-job unshipped exposure state tracked locally by the worker.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct JobExposureEntry {
    pub job_id: JobId,
    pub preemption_outcome: PreemptionOutcome,
    /// Dirty memory/table/file bytes accumulated since last committed durable pass.
    pub dirty_bytes: u64,
    /// Hashed snapshot bytes awaiting durable upload completion.
    pub pending_upload_bytes: u64,
    /// Attached GPU memory bytes requiring checkpoint on reclaim.
    pub gpu_bytes: u64,
    /// Monotonic timestamp of the job's registration or most recent committed pass.
    pub last_pass_at: Instant,
}

impl JobExposureEntry {
    /// Total unshipped exposure bytes attributable to this job.
    ///
    /// Jobs with [`PreemptionOutcome::Terminate`] always contribute `0` bytes.
    pub const fn exposure_bytes(&self) -> u64 {
        if matches!(self.preemption_outcome, PreemptionOutcome::Terminate) {
            0
        } else {
            self.dirty_bytes
                .saturating_add(self.pending_upload_bytes)
                .saturating_add(self.gpu_bytes)
        }
    }
}

/// Authority for local spot exposure accounting and pass-snapshot triggering.
#[derive(Clone, Debug)]
pub struct ExposureTracker {
    config: ExposureConfig,
    drain_rate_bps: u64,
    jobs: HashMap<JobId, JobExposureEntry>,
    rebalance_tightened: bool,
}

impl ExposureTracker {
    /// Construct a new exposure tracker from `config`.
    pub fn new(config: ExposureConfig) -> Self {
        let drain_rate_bps = config.initial_drain_rate_bps.max(1);
        Self {
            config,
            drain_rate_bps,
            jobs: HashMap::new(),
            rebalance_tightened: false,
        }
    }

    /// Return the static configuration of this tracker.
    pub const fn config(&self) -> &ExposureConfig {
        &self.config
    }

    /// Current EWMA measured drain/upload rate in bytes per second.
    pub const fn drain_rate_bps(&self) -> u64 {
        self.drain_rate_bps
    }

    /// Whether an early rebalance recommendation has tightened pass policy.
    pub const fn is_rebalance_tightened(&self) -> bool {
        self.rebalance_tightened
    }

    /// Enable or disable tightened pass triggering (set on IMDS rebalance notice).
    pub fn set_rebalance_tightened(&mut self, tightened: bool) {
        self.rebalance_tightened = tightened;
    }

    /// Effective steady-state pass interval, halved when a rebalance notice is active.
    pub fn effective_pass_interval(&self, base_interval: Duration) -> Duration {
        if self.rebalance_tightened {
            (base_interval / 2).max(Duration::from_millis(50))
        } else {
            base_interval
        }
    }

    /// Maximum permitted exposure bytes on a reclaimable worker:
    /// `drain_rate_bps * (reclaim_notice_ms - reserve_ms) / 1000`.
    ///
    /// Returns `None` on non-reclaimable (on-demand) workers.
    pub fn budget_bytes(&self) -> Option<u64> {
        if !self.config.reclaimable {
            return None;
        }
        let usable_ms = self
            .config
            .reclaim_notice_ms
            .saturating_sub(self.config.reserve_ms);
        let budget =
            u128::from(self.drain_rate_bps).saturating_mul(u128::from(usable_ms)) / 1_000u128;
        Some(u64::try_from(budget).unwrap_or(u64::MAX))
    }

    /// Sum of unshipped exposure bytes across all tracked non-`Terminate` jobs.
    pub fn total_exposure_bytes(&self) -> u64 {
        self.jobs
            .values()
            .fold(0u64, |acc, e| acc.saturating_add(e.exposure_bytes()))
    }

    /// Current exposure bytes for a specific job (`0` if untracked or `Terminate`).
    pub fn job_exposure_bytes(&self, job_id: JobId) -> u64 {
        self.jobs
            .get(&job_id)
            .map_or(0, JobExposureEntry::exposure_bytes)
    }

    /// Return the tracked [`PreemptionOutcome`] for `job_id`, if registered.
    pub fn job_preemption_outcome(&self, job_id: JobId) -> Option<PreemptionOutcome> {
        self.jobs.get(&job_id).map(|e| e.preemption_outcome)
    }

    /// Update the [`PreemptionOutcome`] for `job_id`.
    ///
    /// Downgrading a job to [`PreemptionOutcome::Terminate`] immediately zeroes
    /// its exposure contribution and excludes it from [`Self::jobs_needing_pass`]
    /// and [`Self::jobs_ordered_for_drain`]. Returns `true` if `job_id` was tracked.
    pub fn set_job_preemption_outcome(
        &mut self,
        job_id: JobId,
        outcome: PreemptionOutcome,
    ) -> bool {
        let Some(entry) = self.jobs.get_mut(&job_id) else {
            return false;
        };
        entry.preemption_outcome = outcome;
        true
    }

    /// Check whether admitting a job with `initial_exposure_bytes` and `outcome`
    /// preserves the reclaimable exposure invariant.
    pub fn can_admit(&self, initial_exposure_bytes: u64, outcome: PreemptionOutcome) -> bool {
        if matches!(outcome, PreemptionOutcome::Terminate) {
            return true;
        }
        let Some(budget) = self.budget_bytes() else {
            return true;
        };
        self.total_exposure_bytes()
            .saturating_add(initial_exposure_bytes)
            <= budget
    }

    /// Register a newly admitted sandbox in exposure tracking.
    pub fn register_job(
        &mut self,
        job_id: JobId,
        initial_dirty_bytes: u64,
        outcome: PreemptionOutcome,
        now: Instant,
    ) {
        self.jobs.insert(
            job_id,
            JobExposureEntry {
                job_id,
                preemption_outcome: outcome,
                dirty_bytes: initial_dirty_bytes,
                pending_upload_bytes: 0,
                gpu_bytes: 0,
                last_pass_at: now,
            },
        );
    }

    /// Remove a job from exposure tracking (on exit or startup failure).
    pub fn unregister_job(&mut self, job_id: JobId) {
        self.jobs.remove(&job_id);
    }

    /// Overwrite the tracked dirty byte estimate for `job_id`.
    pub fn set_job_dirty_bytes(&mut self, job_id: JobId, dirty_bytes: u64) {
        if let Some(entry) = self.jobs.get_mut(&job_id) {
            entry.dirty_bytes = dirty_bytes;
        }
    }

    /// Increment tracked dirty bytes for `job_id`.
    pub fn add_job_dirty_bytes(&mut self, job_id: JobId, delta_bytes: u64) {
        if let Some(entry) = self.jobs.get_mut(&job_id) {
            entry.dirty_bytes = entry.dirty_bytes.saturating_add(delta_bytes);
        }
    }

    /// Set pending upload and GPU exposure bytes for `job_id`.
    pub fn set_job_extra_exposure(
        &mut self,
        job_id: JobId,
        pending_upload_bytes: u64,
        gpu_bytes: u64,
    ) {
        if let Some(entry) = self.jobs.get_mut(&job_id) {
            entry.pending_upload_bytes = pending_upload_bytes;
            entry.gpu_bytes = gpu_bytes;
        }
    }

    /// Update live tracked GPU VRAM exposure bytes for `job_id` while preserving
    /// any `pending_upload_bytes`.
    pub fn set_job_gpu_bytes(&mut self, job_id: JobId, gpu_bytes: u64) {
        if let Some(entry) = self.jobs.get_mut(&job_id) {
            entry.gpu_bytes = gpu_bytes;
        }
    }

    /// Fold one measured upload throughput sample `(bytes, duration)` into the
    /// fixed-point EWMA drain rate.
    pub fn record_upload_sample(&mut self, bytes: u64, duration: Duration) {
        let nanos = duration.as_nanos();
        if bytes == 0 || nanos == 0 {
            return;
        }
        let sample_bps = u128::from(bytes).saturating_mul(1_000_000_000u128) / nanos;
        let sample_bps = u64::try_from(sample_bps.max(1)).unwrap_or(u64::MAX);

        let den = self.config.ewma_alpha_den.max(1);
        let num = self.config.ewma_alpha_num.min(den);
        let weighted = u128::from(num)
            .saturating_mul(u128::from(sample_bps))
            .saturating_add(u128::from(den - num).saturating_mul(u128::from(self.drain_rate_bps)))
            / u128::from(den);
        self.drain_rate_bps = u64::try_from(weighted.max(1)).unwrap_or(u64::MAX);
    }

    /// Update per-job exposure and EWMA upload rate after a snapshot commits.
    ///
    /// Committing `Pass`, `Stop`, or `Move` resets `dirty_bytes` and
    /// `pending_upload_bytes` to `0` because the dirty residue is now durable
    /// off the machine. `Fork` preserves the running job's dirty tracking unless
    /// explicitly checkpointed via a pass.
    pub fn record_snapshot_committed(
        &mut self,
        job_id: JobId,
        mode: SnapshotMode,
        uploaded_bytes: u64,
        duration: Duration,
        now: Instant,
    ) {
        if uploaded_bytes > 0 && !duration.is_zero() {
            self.record_upload_sample(uploaded_bytes, duration);
        }
        if matches!(
            mode,
            SnapshotMode::Pass | SnapshotMode::Stop | SnapshotMode::Move
        ) && let Some(entry) = self.jobs.get_mut(&job_id)
        {
            entry.dirty_bytes = 0;
            entry.pending_upload_bytes = 0;
            entry.last_pass_at = now;
        }
    }

    /// Returns `true` when this reclaimable worker is approaching or exceeding
    /// its pass-trigger exposure threshold.
    pub fn should_trigger_pass(&self) -> bool {
        let Some(budget) = self.budget_bytes() else {
            return false;
        };
        let exposure = self.total_exposure_bytes();
        if exposure == 0 {
            return false;
        }
        if budget == 0 {
            return true;
        }
        let pct = if self.rebalance_tightened {
            self.config.rebalance_pass_trigger_pct
        } else {
            self.config.pass_trigger_pct
        };
        let threshold = u128::from(budget).saturating_mul(u128::from(pct)) / 100u128;
        u128::from(exposure) >= threshold
    }

    /// Return tracked non-`Terminate` jobs with non-zero dirty exposure ordered
    /// dirtiest-first so steady-state passes shed maximum exposure quickly.
    pub fn jobs_needing_pass(&self) -> Vec<JobId> {
        if !self.should_trigger_pass() {
            return Vec::new();
        }
        let mut candidates: Vec<(u64, JobId)> = self
            .jobs
            .values()
            .filter_map(|e| {
                let exp = e.exposure_bytes();
                (exp > 0).then_some((exp, e.job_id))
            })
            .collect();
        candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        candidates.into_iter().map(|(_, jid)| jid).collect()
    }

    /// Return tracked non-`Terminate` jobs ordered smallest-residue-first for
    /// reclaim drain so the maximum number of sandboxes exit cleanly if upload
    /// time runs short.
    pub fn jobs_ordered_for_drain(&self) -> Vec<JobId> {
        let mut candidates: Vec<(u64, JobId)> = self
            .jobs
            .values()
            .filter(|e| !matches!(e.preemption_outcome, PreemptionOutcome::Terminate))
            .map(|e| (e.exposure_bytes(), e.job_id))
            .collect();
        candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        candidates.into_iter().map(|(_, jid)| jid).collect()
    }
}

/// Inputs passed to a [`SnapshotBackend`] implementation.
#[derive(Copy, Clone)]
pub struct SnapshotTask<'a> {
    pub worker_id: WorkerId,
    pub job_id: JobId,
    pub epoch: PlacementEpoch,
    pub mode: SnapshotMode,
    pub parts: SnapshotParts,
    pub dirty_bytes: u64,
    pub blob_dir: &'a Path,
    /// Control channel of the job's running warden.
    pub warden: &'a SandboxControl,
    /// Warden wait timeout sized for the job (Issue #1951).
    pub timeout: Duration,
}

/// Result produced by a successful [`SnapshotBackend::execute_snapshot`] call.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotExecution {
    pub manifest: BlobId,
    /// State parts actually captured by this snapshot.
    pub captured_parts: SnapshotParts,
    /// Dirty bytes captured and cleared by this snapshot (reported in `SnapshotResponse`).
    pub cleared_dirty_bytes: u64,
    /// Actual payload bytes transferred to remote durable storage (`0` for local
    /// metadata-only manifests so EWMA `drain_rate_bps` is never poisoned).
    pub uploaded_bytes: u64,
    pub elapsed: Duration,
    pub message: String,
}

/// Pluggable backend that executes a sandbox snapshot and stores its manifest
/// index blob durably.
pub trait SnapshotBackend: Send + Sync {
    fn execute_snapshot(&self, task: SnapshotTask<'_>) -> Result<SnapshotExecution, String>;
}

/// Default backend: asks the job's warden for a live snapshot over its control
/// socket and reports the manifest it committed into `--blob-dir`.
#[derive(Copy, Clone, Debug, Default)]
pub struct WardenSnapshotBackend;

impl SnapshotBackend for WardenSnapshotBackend {
    fn execute_snapshot(&self, task: SnapshotTask<'_>) -> Result<SnapshotExecution, String> {
        let start = Instant::now();
        let timeout = if task.timeout.is_zero() {
            WARDEN_SNAPSHOT_TIMEOUT
        } else {
            task.timeout
        };
        let committed = task.warden.request_snapshot(
            WardenSnapshot {
                epoch: task.epoch,
                mode: task.mode,
                parts: task.parts,
            },
            timeout,
        )?;
        Ok(SnapshotExecution {
            manifest: committed.manifest,
            captured_parts: committed.captured_parts,
            cleared_dirty_bytes: task.dirty_bytes,
            // Local blob-dir writes are not uploads; keep the EWMA drain rate seeded
            // until the pager upload path reports real uploaded bytes.
            uploaded_bytes: 0,
            elapsed: start.elapsed().max(Duration::from_micros(1)),
            message: format!(
                "committed {:?} snapshot ({} bytes written)",
                task.mode, committed.bytes_written
            ),
        })
    }
}

/// Local stand-in backend that writes a valid content-addressed
/// [`IndexEnvelope`] (`IndexKind::Manifest`) into `--blob-dir` using
/// `rvisor-blob`.
#[derive(Copy, Clone, Debug, Default)]
pub struct LocalSnapshotBackend;

impl SnapshotBackend for LocalSnapshotBackend {
    fn execute_snapshot(&self, task: SnapshotTask<'_>) -> Result<SnapshotExecution, String> {
        let start = Instant::now();
        let parts = task
            .parts
            .validate()
            .map_err(|e| format!("invalid snapshot parts: {e}"))?;
        let store = LocalDirStore::open(task.blob_dir)
            .map_err(|e| format!("failed to open local blob dir: {e}"))?;

        let mut payload = Vec::with_capacity(49);
        payload.extend_from_slice(b"RVSM");
        payload.extend_from_slice(&task.worker_id.to_le_bytes());
        payload.extend_from_slice(&task.job_id.to_le_bytes());
        payload.extend_from_slice(&task.epoch.0.to_le_bytes());
        payload.push(task.mode as u8);
        payload.push(parts.0);
        payload.extend_from_slice(&task.dirty_bytes.to_le_bytes());
        payload.extend_from_slice(&crate::journal::now_unix_ms().to_le_bytes());

        let env = IndexEnvelope {
            version: ENVELOPE_VERSION,
            kind: IndexKind::Manifest,
            refs: Vec::new(),
            payload,
        };
        let (manifest, _meta) = store
            .put_index(&env)
            .map_err(|e| format!("failed to persist snapshot manifest blob: {e}"))?;

        Ok(SnapshotExecution {
            manifest,
            captured_parts: parts,
            cleared_dirty_bytes: task.dirty_bytes,
            // Local metadata-only manifest write performs no remote upload; keep
            // `uploaded_bytes = 0` so EWMA `drain_rate_bps` is not inflated.
            uploaded_bytes: 0,
            elapsed: start.elapsed().max(Duration::from_micros(1)),
            message: format!("committed {:?} snapshot", task.mode),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn exposure_budget_invariant_excludes_terminate_and_resets_on_pass() {
        let cfg = ExposureConfig::from_worker_flags(
            true,
            10_000,                 // 10s notice
            Some(2_000),            // 2s reserve -> 8s usable
            Some(10 * 1024 * 1024), // 10 MiB/s -> 80 MiB budget
        );
        let mut tracker = ExposureTracker::new(cfg);
        assert_eq!(tracker.budget_bytes(), Some(80 * 1024 * 1024));

        let now = Instant::now();
        let j1 = JobId::new(1, 1);
        let j2 = JobId::new(1, 2);
        let j_term = JobId::new(1, 3);

        // Terminate-outcome job is outside exposure accounting even if larger than budget.
        assert!(tracker.can_admit(500 * 1024 * 1024, PreemptionOutcome::Terminate));
        tracker.register_job(j_term, 500 * 1024 * 1024, PreemptionOutcome::Terminate, now);
        assert_eq!(tracker.total_exposure_bytes(), 0);

        // 50 MiB job fits in 80 MiB budget.
        assert!(tracker.can_admit(50 * 1024 * 1024, PreemptionOutcome::Move));
        tracker.register_job(j1, 50 * 1024 * 1024, PreemptionOutcome::Move, now);
        assert_eq!(tracker.total_exposure_bytes(), 50 * 1024 * 1024);

        // 40 MiB job would reach 90 MiB > 80 MiB -> refused!
        assert!(!tracker.can_admit(40 * 1024 * 1024, PreemptionOutcome::Move));

        // 60 MiB reaches 75% of 80 MiB -> triggers pass on j1.
        tracker.set_job_dirty_bytes(j1, 60 * 1024 * 1024);
        assert!(tracker.should_trigger_pass());
        assert_eq!(tracker.jobs_needing_pass(), vec![j1]);

        // Fork does NOT reset dirty exposure.
        tracker.record_snapshot_committed(
            j1,
            SnapshotMode::Fork,
            0,
            Duration::from_millis(10),
            now,
        );
        assert_eq!(tracker.job_exposure_bytes(j1), 60 * 1024 * 1024);

        // Committed Pass resets dirty exposure to 0 and updates EWMA drain rate.
        tracker.record_snapshot_committed(
            j1,
            SnapshotMode::Pass,
            60 * 1024 * 1024,
            Duration::from_secs(3), // 20 MiB/s sample -> EWMA rises from 10 MiB/s to 13 MiB/s
            now,
        );
        assert_eq!(tracker.job_exposure_bytes(j1), 0);
        assert_eq!(tracker.total_exposure_bytes(), 0);
        assert_eq!(tracker.drain_rate_bps(), 13 * 1024 * 1024);
        assert!(tracker.can_admit(40 * 1024 * 1024, PreemptionOutcome::Move));

        // Rebalance tightening lowers pass threshold from 75% to 50% and halves pass interval.
        tracker.register_job(j2, 60 * 1024 * 1024, PreemptionOutcome::Stop, now);
        assert!(!tracker.should_trigger_pass()); // 60 MiB < 75% of 104 MiB (78 MiB)
        tracker.set_rebalance_tightened(true);
        assert!(tracker.should_trigger_pass()); // 60 MiB >= 50% of 104 MiB (52 MiB)
        assert_eq!(
            tracker.effective_pass_interval(Duration::from_secs(20)),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn drain_order_picks_smallest_residue_first() {
        let cfg = ExposureConfig::from_worker_flags(true, 120_000, None, None);
        let mut tracker = ExposureTracker::new(cfg);
        let now = Instant::now();
        let big = JobId::new(1, 1);
        let small = JobId::new(1, 2);
        let mid = JobId::new(1, 3);
        let term = JobId::new(1, 4);

        tracker.register_job(big, 300, PreemptionOutcome::Move, now);
        tracker.register_job(small, 50, PreemptionOutcome::Stop, now);
        tracker.register_job(mid, 120, PreemptionOutcome::Move, now);
        tracker.register_job(term, 10, PreemptionOutcome::Terminate, now);

        assert_eq!(tracker.jobs_ordered_for_drain(), vec![small, mid, big]);
    }

    #[test]
    fn local_snapshot_backend_persists_valid_index_manifest_blob_without_poisoning_ewma() {
        let tmp = TempDir::new("rvisor-worker-snap-backend");
        let cfg =
            ExposureConfig::from_worker_flags(true, 10_000, Some(2_000), Some(10 * 1024 * 1024));
        let mut tracker = ExposureTracker::new(cfg);
        let initial_rate = tracker.drain_rate_bps();
        let initial_budget = tracker.budget_bytes();
        let jid = JobId::new(2, 15);
        let dirty = 64 * 1024 * 1024;
        tracker.register_job(jid, dirty, PreemptionOutcome::Move, Instant::now());

        let backend = LocalSnapshotBackend;
        let exec = backend
            .execute_snapshot(SnapshotTask {
                worker_id: 9,
                job_id: jid,
                epoch: PlacementEpoch(3),
                mode: SnapshotMode::Pass,
                parts: SnapshotParts::FS_AND_MEMORY,
                dirty_bytes: dirty,
                blob_dir: &tmp.0,
                warden: &SandboxControl::new(),
                timeout: WARDEN_SNAPSHOT_TIMEOUT,
            })
            .unwrap();
        assert!(!exec.manifest.is_zero());
        assert_eq!(exec.captured_parts, SnapshotParts::FS_AND_MEMORY);
        assert_eq!(exec.cleared_dirty_bytes, dirty);
        assert_eq!(
            exec.uploaded_bytes, 0,
            "local metadata-only manifest must report uploaded_bytes=0"
        );

        tracker.record_snapshot_committed(
            jid,
            SnapshotMode::Pass,
            exec.uploaded_bytes,
            exec.elapsed,
            Instant::now(),
        );
        assert_eq!(tracker.job_exposure_bytes(jid), 0);
        assert_eq!(
            tracker.drain_rate_bps(),
            initial_rate,
            "local metadata write must NOT inflate EWMA drain_rate_bps"
        );
        assert_eq!(tracker.budget_bytes(), initial_budget);

        let store = LocalDirStore::open(&tmp.0).unwrap();
        let raw = store.get(&exec.manifest).unwrap();
        let decoded = IndexEnvelope::decode(&raw).unwrap();
        assert_eq!(decoded.kind, IndexKind::Manifest);
    }

    #[test]
    fn warden_snapshot_timeout_scales_with_gpu_vram_and_keeps_cpu_at_30s() {
        assert_eq!(warden_snapshot_timeout(false, 0), WARDEN_SNAPSHOT_TIMEOUT);
        assert_eq!(
            warden_snapshot_timeout(false, 81_920),
            WARDEN_SNAPSHOT_TIMEOUT
        );
        // 16 GiB card: 30 s + 16_384 * 3 ms = 79.152 s.
        assert_eq!(
            warden_snapshot_timeout(true, 16 * 1024),
            Duration::from_millis(30_000 + 16 * 1024 * 3)
        );
        // 32 GiB card (RTX 5090): 30 s + 32_768 * 3 ms = 128.304 s.
        assert_eq!(
            warden_snapshot_timeout(true, 32 * 1024),
            Duration::from_millis(30_000 + 32 * 1024 * 3)
        );
        // 46 GiB card (L40S): 30 s + 47_104 * 3 ms = 171.312 s.
        assert_eq!(
            warden_snapshot_timeout(true, 46 * 1024),
            Duration::from_millis(30_000 + 46 * 1024 * 3)
        );
        // 80 GiB card (H100) and overflow cap at 210 s.
        assert_eq!(
            warden_snapshot_timeout(true, 80 * 1024),
            WARDEN_GPU_SNAPSHOT_MAX_TIMEOUT
        );
        assert_eq!(
            warden_snapshot_timeout(true, u64::MAX),
            WARDEN_GPU_SNAPSHOT_MAX_TIMEOUT
        );
        // Unknown VRAM on a GPU job falls back to the 210 s cap rather than 30 s.
        assert_eq!(
            warden_snapshot_timeout(true, 0),
            WARDEN_GPU_SNAPSHOT_MAX_TIMEOUT
        );
    }
}
