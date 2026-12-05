#![forbid(unsafe_code)]

//! Batched worker telemetry builder and per-shard placement watermark tracker.
//!
//! Tracks the highest locally applied `JobId::sequence` per [`ShardId`] in a
//! sorted [`BTreeMap`] so scheduler shards only release pending placement
//! reservations once worker capacity reflects them. Watermarks advance ONLY
//! after a placement is admitted and accounted locally (never on refused
//! spawns).

use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

use rvisor_protocol::{
    JobActivitySample, JobId, LeaseTerm, MAX_TELEMETRY_JOB_ACTIVITY, ShardId, ShardWatermark,
    TelemetryBatch, WorkerId,
};

/// Static locality coordinates advertised in periodic [`TelemetryBatch`] frames.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct WorkerLocality {
    pub region_id: u16,
    pub az_id: u16,
    pub vpc_id: u32,
}

/// Monotonic per-shard highest-applied placement sequence tracker.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WatermarkTracker {
    per_shard: BTreeMap<ShardId, u64>,
}

impl WatermarkTracker {
    /// Create an empty watermark tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record that `job_id` has been admitted and accounted locally.
    ///
    /// Watermarks are strictly monotonic per shard and never regress if an
    /// older sequence is observed out of order.
    pub fn record_applied(&mut self, job_id: JobId) {
        let entry = self.per_shard.entry(job_id.shard).or_insert(0);
        if job_id.sequence > *entry {
            *entry = job_id.sequence;
        }
    }

    /// Return the current highest applied sequence for `shard_id`, if any.
    pub fn get(&self, shard_id: ShardId) -> Option<u64> {
        self.per_shard.get(&shard_id).copied()
    }

    /// Number of distinct shards tracked.
    pub fn len(&self) -> usize {
        self.per_shard.len()
    }

    /// Returns `true` if no placements have been applied yet.
    pub fn is_empty(&self) -> bool {
        self.per_shard.is_empty()
    }

    /// Export all tracked watermarks sorted in ascending [`ShardId`] order.
    pub fn snapshot(&self) -> Vec<ShardWatermark> {
        self.per_shard
            .iter()
            .map(|(&shard_id, &last_applied_sequence)| ShardWatermark {
                shard_id,
                last_applied_sequence,
            })
            .collect()
    }
}

/// Authoritative per-job dataplane last-activity tracker (`job_id -> last_active_ms`).
///
/// Tracks monotonic Unix-millisecond activity timestamps observed across network port
/// counters, console I/O, exec requests, and filesystem proxy operations.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct JobActivityTracker {
    per_job: BTreeMap<JobId, u64>,
    last_net_frames: HashMap<JobId, u64>,
}

impl JobActivityTracker {
    /// Create an empty job activity tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a newly admitted or recovered active job starting at `now_unix_ms`.
    pub fn register(&mut self, job_id: JobId, now_unix_ms: u64) {
        let entry = self.per_job.entry(job_id).or_insert(now_unix_ms);
        if now_unix_ms > *entry {
            *entry = now_unix_ms;
        }
    }

    /// Record dataplane activity for an active job monotonically.
    ///
    /// Ignores unknown/already-unregistered jobs so late events cannot resurrect exited entries.
    pub fn record_activity(&mut self, job_id: JobId, now_unix_ms: u64) {
        if let Some(ts) = self.per_job.get_mut(&job_id)
            && now_unix_ms > *ts
        {
            *ts = now_unix_ms;
        }
    }

    /// Observe cumulative network frame count (`rx + tx`) for `job_id`.
    ///
    /// Advances `last_active_ms` to `now_unix_ms` and returns `true` whenever the counter
    /// increases over the previously sampled baseline (or is non-zero on first observation).
    pub fn observe_network_frames(
        &mut self,
        job_id: JobId,
        total_frames: u64,
        now_unix_ms: u64,
    ) -> bool {
        if !self.per_job.contains_key(&job_id) {
            return false;
        }
        let changed = match self.last_net_frames.get(&job_id).copied() {
            Some(prev) => total_frames > prev,
            None => total_frames > 0,
        };
        self.last_net_frames.insert(job_id, total_frames);
        if changed {
            self.record_activity(job_id, now_unix_ms);
        }
        changed
    }

    /// Remove a job on exit or startup rollback.
    pub fn unregister(&mut self, job_id: JobId) {
        self.per_job.remove(&job_id);
        self.last_net_frames.remove(&job_id);
    }

    /// Return the latest tracked `last_active_ms` for `job_id`, if registered.
    pub fn get(&self, job_id: JobId) -> Option<u64> {
        self.per_job.get(&job_id).copied()
    }

    /// Number of active jobs currently tracked.
    pub fn len(&self) -> usize {
        self.per_job.len()
    }

    /// Returns `true` if no active jobs are tracked.
    pub fn is_empty(&self) -> bool {
        self.per_job.is_empty()
    }

    /// Export tracked per-job activity samples sorted by [`JobId`], bounded to
    /// [`MAX_TELEMETRY_JOB_ACTIVITY`].
    pub fn snapshot(&self) -> Vec<JobActivitySample> {
        self.per_job
            .iter()
            .take(MAX_TELEMETRY_JOB_ACTIVITY)
            .map(|(&job_id, &last_active_ms)| JobActivitySample {
                job_id,
                last_active_ms,
            })
            .collect()
    }
}

/// Point-in-time worker state inputs used to assemble a [`TelemetryBatch`].
#[derive(Clone, Debug)]
pub struct TelemetrySnapshotInput<'a> {
    pub worker_id: WorkerId,
    pub lease_term: LeaseTerm,
    pub locality: WorkerLocality,
    pub total_cpu_millis: u32,
    pub used_cpu_millis: u32,
    pub total_memory_mib: u32,
    pub used_memory_mib: u32,
    pub active_jobs: usize,
    pub pending_exits: usize,
    pub draining: bool,
    pub drain_deadline: Option<Instant>,
    pub reclaim_notice_received: bool,
    pub reclaim_deadline: Option<Instant>,
    pub exposure_bytes: u64,
    pub drain_rate_bps: u64,
    pub watermarks: &'a WatermarkTracker,
    pub job_activity: &'a JobActivityTracker,
    pub now: Instant,
}

/// Build a [`TelemetryBatch`] from current monotonic worker state.
///
/// All deadline fields are encoded as remaining monotonic milliseconds relative
/// to `input.now` (never wall-clock timestamps).
pub fn build_telemetry_batch(input: &TelemetrySnapshotInput<'_>) -> TelemetryBatch {
    let drain_deadline_ms = remaining_ms(input.drain_deadline, input.now);
    let reclaim_deadline_ms = if input.reclaim_notice_received {
        remaining_ms(input.reclaim_deadline, input.now)
    } else {
        0
    };

    TelemetryBatch {
        worker_id: input.worker_id,
        lease_term: input.lease_term,
        region_id: input.locality.region_id,
        az_id: input.locality.az_id,
        vpc_id: input.locality.vpc_id,
        free_cpu_millis: input.total_cpu_millis.saturating_sub(input.used_cpu_millis),
        free_memory_mib: input.total_memory_mib.saturating_sub(input.used_memory_mib),
        active_jobs: u32::try_from(input.active_jobs).unwrap_or(u32::MAX),
        pending_exits: u32::try_from(input.pending_exits).unwrap_or(u32::MAX),
        draining: input.draining,
        drain_deadline_ms,
        reclaim_notice_received: input.reclaim_notice_received,
        reclaim_deadline_ms,
        exposure_bytes: input.exposure_bytes,
        drain_rate_bps: input.drain_rate_bps,
        watermarks: input.watermarks.snapshot(),
        job_activity: input.job_activity.snapshot(),
    }
}

/// Compute remaining milliseconds until `deadline` as of `now` (`0` if absent or elapsed).
pub fn remaining_ms(deadline: Option<Instant>, now: Instant) -> u64 {
    match deadline {
        Some(dl) => {
            u64::try_from(dl.saturating_duration_since(now).as_millis()).unwrap_or(u64::MAX)
        }
        None => 0,
    }
}

#[cfg(test)]
#[path = "telemetry_test.rs"]
mod tests;
