#![forbid(unsafe_code)]

//! Batched worker telemetry builder and per-shard placement watermark tracker.
//!
//! Tracks the highest locally applied `JobId::sequence` per [`ShardId`] in a
//! sorted [`BTreeMap`] so scheduler shards only release pending placement
//! reservations once worker capacity reflects them. Watermarks advance ONLY
//! after a placement is admitted and accounted locally (never on refused
//! spawns).

use std::collections::BTreeMap;
use std::time::Instant;

use rvisor_protocol::{JobId, LeaseTerm, ShardId, ShardWatermark, TelemetryBatch, WorkerId};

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
