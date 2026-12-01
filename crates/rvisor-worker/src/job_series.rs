#![forbid(unsafe_code)]

//! Bounded in-memory CPU and memory time series per job attempt.
//!
//! Each live non-bare job attempt accumulates samples from the worker's cgroup
//! telemetry loop into one point every [`SERIES_POINT_INTERVAL`] (10 s), kept in
//! struct-of-arrays columns ([`SeriesColumns`]) up to [`SERIES_MAX_POINTS`] (720)
//! points. When full, neighbouring pairs are merged in place and the series
//! interval doubles, keeping memory per attempt fixed regardless of lifetime.
//!
//! When an attempt exits, an optional final sample is recorded before cgroup
//! teardown and the series is retained for [`SERIES_EXITED_RETENTION`] (24 h)
//! under a global cap of [`SERIES_MAX_EXITED`] (4096) exited attempts, evicting
//! the oldest exited attempts first and never a live attempt.
//!
//! Nothing is persisted: a worker restart loses all series.

use std::collections::{HashMap, VecDeque};
use std::mem;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rvisor_protocol::{Attempt, JobId, PlacementEpoch};

use crate::cgroup::CgroupTelemetrySample;
use crate::journal::now_unix_ms;

/// Initial spacing between emitted series points (10 s).
pub const SERIES_POINT_INTERVAL: Duration = Duration::from_secs(10);

/// Maximum number of points stored for one job attempt before halving.
pub const SERIES_MAX_POINTS: usize = 720;

/// Retention duration for an exited attempt's series (24 h).
pub const SERIES_EXITED_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

/// Global cap on retained exited attempt series, evicted oldest-exited first.
pub const SERIES_MAX_EXITED: usize = 4096;

const SERIES_POINT_INTERVAL_MS: u64 = 10_000;

/// Wall-clock source returning Unix epoch milliseconds.
pub type SeriesClock = Arc<dyn Fn() -> u64 + Send + Sync>;

type SeriesKey = (JobId, Attempt);

/// Struct-of-arrays storage for one attempt's points.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SeriesColumns {
    pub t_unix_ms: Vec<u64>,
    pub cpu_usec_total: Vec<u64>,
    pub memory_bytes: Vec<u64>,
    pub memory_peak_bytes: Vec<u64>,
}

impl SeriesColumns {
    /// Number of points stored across all columns.
    pub fn len(&self) -> usize {
        self.t_unix_ms.len()
    }

    /// Returns `true` when no points have been stored.
    pub fn is_empty(&self) -> bool {
        self.t_unix_ms.is_empty()
    }

    /// Heap bytes reserved by the four column vectors, computed from capacities.
    pub fn allocated_bytes(&self) -> usize {
        self.t_unix_ms
            .capacity()
            .saturating_add(self.cpu_usec_total.capacity())
            .saturating_add(self.memory_bytes.capacity())
            .saturating_add(self.memory_peak_bytes.capacity())
            .saturating_mul(mem::size_of::<u64>())
    }

    fn push(
        &mut self,
        t_unix_ms: u64,
        cpu_usec_total: u64,
        memory_bytes: u64,
        memory_peak_bytes: u64,
    ) {
        let len = self.t_unix_ms.len();
        let cap = self.t_unix_ms.capacity();
        if len == cap && cap < SERIES_MAX_POINTS {
            let target = cap.saturating_mul(2).clamp(16, SERIES_MAX_POINTS);
            let add = target - len;
            self.t_unix_ms.reserve_exact(add);
            self.cpu_usec_total.reserve_exact(add);
            self.memory_bytes.reserve_exact(add);
            self.memory_peak_bytes.reserve_exact(add);
        }
        self.t_unix_ms.push(t_unix_ms);
        self.cpu_usec_total.push(cpu_usec_total);
        self.memory_bytes.push(memory_bytes);
        self.memory_peak_bytes.push(memory_peak_bytes);
    }

    fn shrink_to_fit(&mut self) {
        self.t_unix_ms.shrink_to_fit();
        self.cpu_usec_total.shrink_to_fit();
        self.memory_bytes.shrink_to_fit();
        self.memory_peak_bytes.shrink_to_fit();
    }

    fn slice(&self, start: usize, end: usize) -> Self {
        Self {
            t_unix_ms: self.t_unix_ms[start..end].to_vec(),
            cpu_usec_total: self.cpu_usec_total[start..end].to_vec(),
            memory_bytes: self.memory_bytes[start..end].to_vec(),
            memory_peak_bytes: self.memory_peak_bytes[start..end].to_vec(),
        }
    }
}

/// Result of reading one attempt's series over `[t0_unix_ms, t1_unix_ms]`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SeriesRead {
    /// Points inside the requested range with the series' current interval.
    Points {
        epoch: PlacementEpoch,
        interval_ms: u64,
        columns: SeriesColumns,
    },
    /// Attempt is or was known on this worker and has no recorded points.
    NeverSampled,
    /// Attempt is unknown here (evicted, past retention, or from before a restart).
    Expired,
    /// Attempt runs without a cgroup (bare job, or worker running without the cgroup hook).
    RuntimeHasNoCgroup,
}

/// Bounded series state for one cgroup-backed job attempt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttemptSeries {
    columns: SeriesColumns,
    interval_ms: u64,
    next_emit_ms: u64,
    last_cpu_usec: u64,
    pending_peak_bytes: Option<u64>,
}

impl AttemptSeries {
    /// Create a fresh empty series starting at `started_at_unix_ms`.
    pub fn new(started_at_unix_ms: u64) -> Self {
        Self {
            columns: SeriesColumns::default(),
            interval_ms: SERIES_POINT_INTERVAL_MS,
            next_emit_ms: started_at_unix_ms.saturating_add(SERIES_POINT_INTERVAL_MS),
            last_cpu_usec: 0,
            pending_peak_bytes: None,
        }
    }

    /// Current point spacing in milliseconds (doubles on each halving).
    pub fn interval_ms(&self) -> u64 {
        self.interval_ms
    }

    /// Columnar points currently stored.
    pub fn columns(&self) -> &SeriesColumns {
        &self.columns
    }

    /// Halve the series in place by merging neighbouring pairs and double its interval.
    ///
    /// Each merged pair keeps the later point's timestamp, cumulative CPU counter,
    /// and instantaneous `memory_bytes`, and the larger `memory_peak_bytes`.
    pub fn halve(&mut self) {
        let pairs = self.columns.len() / 2;
        if pairs == 0 {
            return;
        }
        for k in 0..pairs {
            let a = 2 * k;
            let b = a + 1;
            self.columns.t_unix_ms[k] = self.columns.t_unix_ms[b];
            self.columns.cpu_usec_total[k] = self.columns.cpu_usec_total[b];
            self.columns.memory_bytes[k] = self.columns.memory_bytes[b];
            self.columns.memory_peak_bytes[k] =
                self.columns.memory_peak_bytes[a].max(self.columns.memory_peak_bytes[b]);
        }
        self.columns.t_unix_ms.truncate(pairs);
        self.columns.cpu_usec_total.truncate(pairs);
        self.columns.memory_bytes.truncate(pairs);
        self.columns.memory_peak_bytes.truncate(pairs);
        self.interval_ms = self.interval_ms.saturating_mul(2);
    }

    fn emit_point(&mut self, t_unix_ms: u64, cpu_usec: u64, memory_bytes: u64, peak_bytes: u64) {
        let cpu_usec_total = cpu_usec.max(self.last_cpu_usec);
        self.last_cpu_usec = cpu_usec_total;
        let memory_peak_bytes = self
            .pending_peak_bytes
            .take()
            .unwrap_or(0)
            .max(peak_bytes)
            .max(memory_bytes);

        if let Some(&last_t) = self.columns.t_unix_ms.last()
            && t_unix_ms <= last_t
        {
            let idx = self.columns.len() - 1;
            self.columns.cpu_usec_total[idx] = self.columns.cpu_usec_total[idx].max(cpu_usec_total);
            self.columns.memory_bytes[idx] = memory_bytes;
            self.columns.memory_peak_bytes[idx] =
                self.columns.memory_peak_bytes[idx].max(memory_peak_bytes);
            return;
        }

        if self.columns.len() >= SERIES_MAX_POINTS {
            self.halve();
        }
        self.columns
            .push(t_unix_ms, cpu_usec_total, memory_bytes, memory_peak_bytes);
    }

    /// Fold one cgroup telemetry sample taken at `t_unix_ms` into the series.
    pub fn record_sample(&mut self, t_unix_ms: u64, sample: &CgroupTelemetrySample) {
        let complete = match (sample.cpu_usage_usec, sample.current_memory_bytes) {
            (Some(cpu), Some(mem)) => {
                let peak = sample.interval_peak_rss_bytes.unwrap_or(mem).max(mem);
                Some((cpu, mem, peak))
            }
            _ => None,
        };

        if t_unix_ms < self.next_emit_ms {
            if let Some((_, _, peak)) = complete {
                self.pending_peak_bytes = Some(self.pending_peak_bytes.unwrap_or(0).max(peak));
            }
            return;
        }

        match complete {
            Some((cpu, mem, peak)) => {
                self.emit_point(t_unix_ms, cpu, mem, peak);
                self.next_emit_ms = t_unix_ms.saturating_add(self.interval_ms);
            }
            None => {
                // Missing CPU or memory produces no point for this interval (gap), never zero.
                self.pending_peak_bytes = None;
                self.next_emit_ms = t_unix_ms.saturating_add(self.interval_ms);
            }
        }
    }

    fn finish(&mut self, t_unix_ms: u64, final_sample: Option<&CgroupTelemetrySample>) {
        if let Some(sample) = final_sample
            && let (Some(cpu), Some(mem)) = (sample.cpu_usage_usec, sample.current_memory_bytes)
        {
            let peak = sample.interval_peak_rss_bytes.unwrap_or(mem).max(mem);
            self.emit_point(t_unix_ms, cpu, mem, peak);
        }
        self.pending_peak_bytes = None;
        self.columns.shrink_to_fit();
    }

    fn read_range(&self, epoch: PlacementEpoch, t0_unix_ms: u64, t1_unix_ms: u64) -> SeriesRead {
        if self.columns.is_empty() {
            return SeriesRead::NeverSampled;
        }
        let start = self.columns.t_unix_ms.partition_point(|&t| t < t0_unix_ms);
        let end = self.columns.t_unix_ms.partition_point(|&t| t <= t1_unix_ms);
        let columns = if start < end {
            self.columns.slice(start, end)
        } else {
            SeriesColumns::default()
        };
        SeriesRead::Points {
            epoch,
            interval_ms: self.interval_ms,
            columns,
        }
    }
}

enum AttemptKind {
    Cgroup(AttemptSeries),
    Bare,
}

struct AttemptEntry {
    epoch: PlacementEpoch,
    kind: AttemptKind,
}

struct ExitedEntry {
    entry: AttemptEntry,
    exited_at_unix_ms: u64,
    exit_seq: u64,
}

#[derive(Default)]
struct SeriesTable {
    live: HashMap<SeriesKey, AttemptEntry>,
    exited: HashMap<SeriesKey, ExitedEntry>,
    exited_order: VecDeque<(SeriesKey, u64)>,
    next_exit_seq: u64,
}

impl SeriesTable {
    fn prune_exited(&mut self, now_ms: u64, retention_ms: u64, max_exited: usize) {
        while let Some(&(key, seq)) = self.exited_order.front() {
            let remove = match self.exited.get(&key) {
                Some(entry) if entry.exit_seq == seq => {
                    now_ms.saturating_sub(entry.exited_at_unix_ms) >= retention_ms
                }
                _ => true,
            };
            if !remove {
                break;
            }
            self.exited_order.pop_front();
            if self.exited.get(&key).is_some_and(|e| e.exit_seq == seq) {
                self.exited.remove(&key);
            }
        }

        while self.exited.len() > max_exited {
            let Some((key, seq)) = self.exited_order.pop_front() else {
                break;
            };
            if self.exited.get(&key).is_some_and(|e| e.exit_seq == seq) {
                self.exited.remove(&key);
            }
        }
    }

    fn insert_exited(
        &mut self,
        key: SeriesKey,
        entry: AttemptEntry,
        now_ms: u64,
        retention_ms: u64,
        max_exited: usize,
    ) {
        self.prune_exited(now_ms, retention_ms, max_exited);
        let seq = self.next_exit_seq;
        self.next_exit_seq = self.next_exit_seq.wrapping_add(1);
        self.exited.insert(
            key,
            ExitedEntry {
                entry,
                exited_at_unix_ms: now_ms,
                exit_seq: seq,
            },
        );
        self.exited_order.push_back((key, seq));
        self.prune_exited(now_ms, retention_ms, max_exited);
    }
}

/// Concurrent store of bounded per-attempt CPU and memory series for one worker.
///
/// Uses its own [`RwLock`] independent of the worker's main state lock so the
/// sampler appends and readers copy out without holding the worker state lock.
pub struct JobSeriesStore {
    cgroup_enabled: bool,
    retention_ms: u64,
    max_exited: usize,
    clock: SeriesClock,
    table: RwLock<SeriesTable>,
}

impl JobSeriesStore {
    /// Create a store using the system wall clock and default retention bounds.
    pub fn new(cgroup_enabled: bool) -> Self {
        Self::with_config(
            cgroup_enabled,
            SERIES_EXITED_RETENTION,
            SERIES_MAX_EXITED,
            Arc::new(now_unix_ms),
        )
    }

    /// Create a store with an injected clock and custom retention bounds.
    pub fn with_config(
        cgroup_enabled: bool,
        retention: Duration,
        max_exited: usize,
        clock: SeriesClock,
    ) -> Self {
        let retention_ms = u64::try_from(retention.as_millis()).unwrap_or(u64::MAX);
        Self {
            cgroup_enabled,
            retention_ms,
            max_exited,
            clock,
            table: RwLock::new(SeriesTable::default()),
        }
    }

    /// Current wall-clock timestamp in Unix milliseconds from the store's clock.
    pub fn now_unix_ms(&self) -> u64 {
        (self.clock)()
    }

    /// Returns `true` when the worker has an active cgroup hook.
    pub fn cgroup_enabled(&self) -> bool {
        self.cgroup_enabled
    }

    /// Register a live cgroup-backed attempt starting now.
    pub fn register_live(&self, job_id: JobId, attempt: Attempt, epoch: PlacementEpoch) {
        if !self.cgroup_enabled {
            return;
        }
        let now_ms = (self.clock)();
        let mut table = self.table.write().unwrap_or_else(|e| e.into_inner());
        let key = (job_id, attempt);
        table.exited.remove(&key);
        table.live.insert(
            key,
            AttemptEntry {
                epoch,
                kind: AttemptKind::Cgroup(AttemptSeries::new(now_ms)),
            },
        );
    }

    /// Register a live bare attempt (no cgroup; reads answer [`SeriesRead::RuntimeHasNoCgroup`]).
    pub fn register_bare(&self, job_id: JobId, attempt: Attempt, epoch: PlacementEpoch) {
        if !self.cgroup_enabled {
            return;
        }
        let mut table = self.table.write().unwrap_or_else(|e| e.into_inner());
        let key = (job_id, attempt);
        table.exited.remove(&key);
        table.live.insert(
            key,
            AttemptEntry {
                epoch,
                kind: AttemptKind::Bare,
            },
        );
    }

    /// Record one telemetry sample for a live attempt at the current wall clock.
    pub fn record_sample(&self, job_id: JobId, attempt: Attempt, sample: &CgroupTelemetrySample) {
        if !self.cgroup_enabled {
            return;
        }
        let now_ms = (self.clock)();
        let mut table = self.table.write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = table.live.get_mut(&(job_id, attempt))
            && let AttemptKind::Cgroup(series) = &mut entry.kind
        {
            series.record_sample(now_ms, sample);
        }
    }

    /// Record one round of telemetry samples under a single write lock.
    ///
    /// Allocates nothing per sample in the steady state once series capacities
    /// are established.
    pub fn record_samples_batch(
        &self,
        samples: &[(JobId, Attempt, CgroupTelemetrySample)],
        now_unix_ms: u64,
    ) {
        if !self.cgroup_enabled || samples.is_empty() {
            return;
        }
        let mut table = self.table.write().unwrap_or_else(|e| e.into_inner());
        for (job_id, attempt, sample) in samples {
            if let Some(entry) = table.live.get_mut(&(*job_id, *attempt))
                && let AttemptKind::Cgroup(series) = &mut entry.kind
            {
                series.record_sample(now_unix_ms, sample);
            }
        }
    }

    /// Mark a cgroup-backed attempt exited, recording an optional final sample
    /// before moving it to exited retention.
    pub fn finish_attempt(
        &self,
        job_id: JobId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        final_sample: Option<&CgroupTelemetrySample>,
    ) {
        if !self.cgroup_enabled {
            return;
        }
        let now_ms = (self.clock)();
        let mut table = self.table.write().unwrap_or_else(|e| e.into_inner());
        let key = (job_id, attempt);
        let Some(mut entry) = table.live.remove(&key) else {
            return;
        };
        entry.epoch = epoch;
        if let AttemptKind::Cgroup(series) = &mut entry.kind {
            series.finish(now_ms, final_sample);
        }
        table.insert_exited(key, entry, now_ms, self.retention_ms, self.max_exited);
    }

    /// Mark a bare attempt exited, retaining its `RuntimeHasNoCgroup` marker
    /// under the exited retention policy.
    pub fn finish_bare(&self, job_id: JobId, attempt: Attempt, epoch: PlacementEpoch) {
        if !self.cgroup_enabled {
            return;
        }
        let now_ms = (self.clock)();
        let mut table = self.table.write().unwrap_or_else(|e| e.into_inner());
        let key = (job_id, attempt);
        let Some(mut entry) = table.live.remove(&key) else {
            return;
        };
        entry.epoch = epoch;
        table.insert_exited(key, entry, now_ms, self.retention_ms, self.max_exited);
    }

    /// Read the points for `(job_id, attempt)` within `[t0_unix_ms, t1_unix_ms]`.
    ///
    /// Copies out at most [`SERIES_MAX_POINTS`] points under a shared read lock.
    pub fn read(
        &self,
        job_id: JobId,
        attempt: Attempt,
        t0_unix_ms: u64,
        t1_unix_ms: u64,
    ) -> SeriesRead {
        if !self.cgroup_enabled {
            return SeriesRead::RuntimeHasNoCgroup;
        }
        let now_ms = (self.clock)();
        let table = self.table.read().unwrap_or_else(|e| e.into_inner());
        let key = (job_id, attempt);
        if let Some(entry) = table.live.get(&key) {
            return match &entry.kind {
                AttemptKind::Bare => SeriesRead::RuntimeHasNoCgroup,
                AttemptKind::Cgroup(series) => {
                    series.read_range(entry.epoch, t0_unix_ms, t1_unix_ms)
                }
            };
        }
        if let Some(exited) = table.exited.get(&key) {
            if now_ms.saturating_sub(exited.exited_at_unix_ms) >= self.retention_ms {
                return SeriesRead::Expired;
            }
            return match &exited.entry.kind {
                AttemptKind::Bare => SeriesRead::RuntimeHasNoCgroup,
                AttemptKind::Cgroup(series) => {
                    series.read_range(exited.entry.epoch, t0_unix_ms, t1_unix_ms)
                }
            };
        }
        SeriesRead::Expired
    }

    /// Number of currently live tracked attempts.
    pub fn live_count(&self) -> usize {
        self.table
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .live
            .len()
    }

    /// Number of currently retained exited attempts.
    pub fn exited_count(&self) -> usize {
        self.table
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .exited
            .len()
    }

    /// Resident memory in bytes for all live series, computed from container
    /// capacities and struct sizes (excluding allocator metadata).
    pub fn computed_live_bytes(&self) -> usize {
        let table = self.table.read().unwrap_or_else(|e| e.into_inner());
        let map_slot_bytes = mem::size_of::<(SeriesKey, AttemptEntry)>() + 1;
        let map_bytes = table.live.capacity().saturating_mul(map_slot_bytes);
        let col_bytes: usize = table
            .live
            .values()
            .map(|entry| match &entry.kind {
                AttemptKind::Cgroup(series) => series.columns.allocated_bytes(),
                AttemptKind::Bare => 0,
            })
            .sum();
        map_bytes.saturating_add(col_bytes)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    struct FakeClock(Arc<AtomicU64>);

    impl FakeClock {
        fn new(start_ms: u64) -> Self {
            Self(Arc::new(AtomicU64::new(start_ms)))
        }

        fn clock(&self) -> SeriesClock {
            let inner = Arc::clone(&self.0);
            Arc::new(move || inner.load(Ordering::Acquire))
        }

        fn set(&self, ms: u64) {
            self.0.store(ms, Ordering::Release);
        }

        fn advance(&self, delta_ms: u64) {
            self.0.fetch_add(delta_ms, Ordering::AcqRel);
        }
    }

    fn sample(cpu: Option<u64>, mem: Option<u64>, peak: Option<u64>) -> CgroupTelemetrySample {
        CgroupTelemetrySample {
            current_memory_bytes: mem,
            interval_peak_rss_bytes: peak,
            cpu_usage_usec: cpu,
            memory_psi: None,
            cpu_psi: None,
        }
    }

    #[test]
    fn one_point_per_interval_from_1s_samples_and_peak_fallback() {
        let clock = FakeClock::new(1_000_000);
        let store = JobSeriesStore::with_config(
            true,
            SERIES_EXITED_RETENTION,
            SERIES_MAX_EXITED,
            clock.clock(),
        );
        let job = JobId::new(1, 10);
        let attempt = Attempt(1);
        let epoch = PlacementEpoch(3);
        store.register_live(job, attempt, epoch);

        // Before the first 10 s interval completes, no points are emitted.
        for sec in 1..=9u64 {
            clock.advance(1_000);
            // Peak spikes to 90 MiB at sec=5 without kernel memory.peak.
            let mem = if sec == 5 {
                90 * 1024 * 1024
            } else {
                40 * 1024 * 1024
            };
            store.record_sample(job, attempt, &sample(Some(sec * 100_000), Some(mem), None));
        }
        assert_eq!(
            store.read(job, attempt, 0, u64::MAX),
            SeriesRead::NeverSampled
        );

        // At 10 s: point 1 is emitted with memory_bytes=50 MiB and fallback peak=90 MiB.
        clock.advance(1_000);
        store.record_sample(
            job,
            attempt,
            &sample(Some(1_000_000), Some(50 * 1024 * 1024), None),
        );

        // Second 10 s interval uses kernel-provided interval_peak_rss_bytes when higher.
        for sec in 11..=19u64 {
            clock.advance(1_000);
            let peak = if sec == 14 {
                Some(120 * 1024 * 1024)
            } else {
                Some(60 * 1024 * 1024)
            };
            store.record_sample(
                job,
                attempt,
                &sample(Some(sec * 100_000), Some(55 * 1024 * 1024), peak),
            );
        }
        clock.advance(1_000);
        store.record_sample(
            job,
            attempt,
            &sample(
                Some(2_000_000),
                Some(60 * 1024 * 1024),
                Some(65 * 1024 * 1024),
            ),
        );

        assert_eq!(
            store.read(job, attempt, 0, u64::MAX),
            SeriesRead::Points {
                epoch,
                interval_ms: 10_000,
                columns: SeriesColumns {
                    t_unix_ms: vec![1_010_000, 1_020_000],
                    cpu_usec_total: vec![1_000_000, 2_000_000],
                    memory_bytes: vec![50 * 1024 * 1024, 60 * 1024 * 1024],
                    memory_peak_bytes: vec![90 * 1024 * 1024, 120 * 1024 * 1024],
                },
            }
        );
    }

    #[test]
    fn missing_cpu_or_memory_produces_gap_never_zero() {
        let clock = FakeClock::new(0);
        let store = JobSeriesStore::with_config(
            true,
            SERIES_EXITED_RETENTION,
            SERIES_MAX_EXITED,
            clock.clock(),
        );
        let job = JobId::new(1, 20);
        let attempt = Attempt(1);
        let epoch = PlacementEpoch(1);
        store.register_live(job, attempt, epoch);

        // Interval 1: valid (including explicit Some(0) CPU, which is valid and not missing).
        clock.set(10_000);
        store.record_sample(job, attempt, &sample(Some(0), Some(4096), None));

        // Interval 2: missing CPU -> produces a gap, never a zero.
        clock.set(20_000);
        store.record_sample(job, attempt, &sample(None, Some(8192), Some(16384)));

        // Interval 3: missing memory -> produces a gap, never a zero.
        clock.set(30_000);
        store.record_sample(job, attempt, &sample(Some(500), None, None));

        // Interval 4: valid again.
        clock.set(40_000);
        store.record_sample(job, attempt, &sample(Some(1_000), Some(12_288), None));

        assert_eq!(
            store.read(job, attempt, 0, u64::MAX),
            SeriesRead::Points {
                epoch,
                interval_ms: 10_000,
                columns: SeriesColumns {
                    t_unix_ms: vec![10_000, 40_000],
                    cpu_usec_total: vec![0, 1_000],
                    memory_bytes: vec![4096, 12_288],
                    memory_peak_bytes: vec![4096, 12_288],
                },
            }
        );
    }

    #[test]
    fn halving_at_bound_doubles_interval_preserves_span_and_monotonic_cpu() {
        let clock = FakeClock::new(0);
        let store = JobSeriesStore::with_config(
            true,
            SERIES_EXITED_RETENTION,
            SERIES_MAX_EXITED,
            clock.clock(),
        );
        let job = JobId::new(2, 1);
        let attempt = Attempt(1);
        let epoch = PlacementEpoch(5);
        store.register_live(job, attempt, epoch);

        // Fill exactly SERIES_MAX_POINTS (720) at 10 s intervals.
        for i in 1..=SERIES_MAX_POINTS as u64 {
            clock.set(i * 10_000);
            let peak = if i % 2 == 1 { i * 1000 + 500 } else { i * 1000 };
            store.record_sample(
                job,
                attempt,
                &sample(Some(i * 100), Some(i * 1000), Some(peak)),
            );
        }

        let SeriesRead::Points {
            interval_ms: before_interval,
            columns: before_cols,
            ..
        } = store.read(job, attempt, 0, u64::MAX)
        else {
            panic!("expected points at bound");
        };
        assert_eq!(before_interval, 10_000);
        assert_eq!(before_cols.len(), SERIES_MAX_POINTS);
        assert_eq!(before_cols.t_unix_ms[0], 10_000);
        assert_eq!(*before_cols.t_unix_ms.last().unwrap(), 7_200_000);

        // One more interval triggers halving (720 -> 360) and appends the 361st point.
        let trigger_t = (SERIES_MAX_POINTS as u64 + 1) * 10_000;
        clock.set(trigger_t);
        store.record_sample(
            job,
            attempt,
            &sample(Some(72_100), Some(999_000), Some(1_000_000)),
        );

        let SeriesRead::Points {
            interval_ms: after_interval,
            columns: after_cols,
            ..
        } = store.read(job, attempt, 0, u64::MAX)
        else {
            panic!("expected points after halving");
        };
        assert_eq!(after_interval, 20_000);
        assert_eq!(after_cols.len(), SERIES_MAX_POINTS / 2 + 1);
        assert!(after_cols.len() <= SERIES_MAX_POINTS);
        // First merged pair keeps the later point of (0, 1); last point is the newly appended one.
        assert_eq!(after_cols.t_unix_ms[0], before_cols.t_unix_ms[1]);
        assert_eq!(
            after_cols.t_unix_ms[SERIES_MAX_POINTS / 2 - 1],
            *before_cols.t_unix_ms.last().unwrap()
        );
        assert_eq!(*after_cols.t_unix_ms.last().unwrap(), trigger_t);

        // Verify pair merge semantics on merged points: later mem, max peak, monotonic CPU & time.
        for k in 0..(SERIES_MAX_POINTS / 2) {
            let a = 2 * k;
            let b = a + 1;
            assert_eq!(after_cols.t_unix_ms[k], before_cols.t_unix_ms[b]);
            assert_eq!(after_cols.cpu_usec_total[k], before_cols.cpu_usec_total[b]);
            assert_eq!(after_cols.memory_bytes[k], before_cols.memory_bytes[b]);
            assert_eq!(
                after_cols.memory_peak_bytes[k],
                before_cols.memory_peak_bytes[a].max(before_cols.memory_peak_bytes[b])
            );
        }
        for w in after_cols.t_unix_ms.windows(2) {
            assert!(w[0] < w[1], "timestamps must stay strictly increasing");
        }
        for w in after_cols.cpu_usec_total.windows(2) {
            assert!(w[0] <= w[1], "CPU counter must stay monotonic");
        }

        // Next point requires the doubled 20 s interval.
        clock.set(trigger_t + 10_000);
        store.record_sample(
            job,
            attempt,
            &sample(Some(72_200), Some(999_000), Some(1_500_000)),
        );
        let SeriesRead::Points { columns: mid, .. } = store.read(job, attempt, 0, u64::MAX) else {
            panic!("expected points");
        };
        assert_eq!(mid.len(), SERIES_MAX_POINTS / 2 + 1);

        clock.set(trigger_t + 20_000);
        store.record_sample(
            job,
            attempt,
            &sample(Some(72_300), Some(800_000), Some(850_000)),
        );
        let SeriesRead::Points {
            columns: next_cols, ..
        } = store.read(job, attempt, 0, u64::MAX)
        else {
            panic!("expected points");
        };
        assert_eq!(next_cols.len(), SERIES_MAX_POINTS / 2 + 2);
        assert_eq!(*next_cols.memory_peak_bytes.last().unwrap(), 1_500_000);
    }

    #[test]
    fn range_read_filters_inclusive_bounds() {
        let clock = FakeClock::new(0);
        let store = JobSeriesStore::with_config(
            true,
            SERIES_EXITED_RETENTION,
            SERIES_MAX_EXITED,
            clock.clock(),
        );
        let job = JobId::new(3, 1);
        let attempt = Attempt(2);
        let epoch = PlacementEpoch(9);
        store.register_live(job, attempt, epoch);

        for i in 1..=5u64 {
            clock.set(i * 10_000);
            store.record_sample(job, attempt, &sample(Some(i * 50), Some(i * 1024), None));
        }

        // Exact inclusive bounds [20_000, 40_000].
        assert_eq!(
            store.read(job, attempt, 20_000, 40_000),
            SeriesRead::Points {
                epoch,
                interval_ms: 10_000,
                columns: SeriesColumns {
                    t_unix_ms: vec![20_000, 30_000, 40_000],
                    cpu_usec_total: vec![100, 150, 200],
                    memory_bytes: vec![2048, 3072, 4096],
                    memory_peak_bytes: vec![2048, 3072, 4096],
                },
            }
        );

        // Non-overlapping window and inverted bounds return empty columns (not NeverSampled).
        assert_eq!(
            store.read(job, attempt, 60_000, 90_000),
            SeriesRead::Points {
                epoch,
                interval_ms: 10_000,
                columns: SeriesColumns::default(),
            }
        );
        assert_eq!(
            store.read(job, attempt, 40_000, 20_000),
            SeriesRead::Points {
                epoch,
                interval_ms: 10_000,
                columns: SeriesColumns::default(),
            }
        );
    }

    #[test]
    fn exited_retention_and_cap_evict_oldest_exited_and_never_live() {
        let clock = FakeClock::new(0);
        let retention = Duration::from_secs(60);
        let store = JobSeriesStore::with_config(true, retention, 2, clock.clock());

        let live_job = JobId::new(4, 1);
        let ex1 = JobId::new(4, 2);
        let ex2 = JobId::new(4, 3);
        let ex3 = JobId::new(4, 4);
        let attempt = Attempt(1);
        let epoch = PlacementEpoch(1);

        for job in [live_job, ex1, ex2, ex3] {
            store.register_live(job, attempt, epoch);
        }

        clock.set(10_000);
        for job in [live_job, ex1, ex2, ex3] {
            store.record_sample(job, attempt, &sample(Some(100), Some(4096), None));
        }

        // Exit ex1 at t=15s, ex2 at t=20s, ex3 at t=25s -> cap=2 evicts ex1 (oldest exited).
        clock.set(15_000);
        store.finish_attempt(
            ex1,
            attempt,
            epoch,
            Some(&sample(Some(150), Some(4096), None)),
        );
        clock.set(20_000);
        store.finish_attempt(
            ex2,
            attempt,
            epoch,
            Some(&sample(Some(200), Some(4096), None)),
        );
        clock.set(25_000);
        store.finish_attempt(
            ex3,
            attempt,
            epoch,
            Some(&sample(Some(250), Some(4096), None)),
        );

        assert_eq!(store.live_count(), 1);
        assert_eq!(store.exited_count(), 2);
        assert_eq!(store.read(ex1, attempt, 0, u64::MAX), SeriesRead::Expired);
        assert!(matches!(
            store.read(ex2, attempt, 0, u64::MAX),
            SeriesRead::Points { .. }
        ));
        assert!(matches!(
            store.read(ex3, attempt, 0, u64::MAX),
            SeriesRead::Points { .. }
        ));
        // Live attempt is never evicted.
        assert!(matches!(
            store.read(live_job, attempt, 0, u64::MAX),
            SeriesRead::Points { .. }
        ));

        // Advance past ex2's 60 s retention (t=80s): ex2 expires, ex3 (exited at 25s) remains.
        clock.set(80_000);
        assert_eq!(store.read(ex2, attempt, 0, u64::MAX), SeriesRead::Expired);
        assert!(matches!(
            store.read(ex3, attempt, 0, u64::MAX),
            SeriesRead::Points { .. }
        ));
        assert!(matches!(
            store.read(live_job, attempt, 0, u64::MAX),
            SeriesRead::Points { .. }
        ));

        // Advance past ex3's retention (t=85s): ex3 expires, live attempt still intact.
        clock.set(85_000);
        assert_eq!(store.read(ex3, attempt, 0, u64::MAX), SeriesRead::Expired);
        assert!(matches!(
            store.read(live_job, attempt, 0, u64::MAX),
            SeriesRead::Points { .. }
        ));
    }

    #[test]
    fn reads_return_all_three_no_sample_reasons() {
        let clock = FakeClock::new(1_000);
        let store = JobSeriesStore::with_config(
            true,
            SERIES_EXITED_RETENTION,
            SERIES_MAX_EXITED,
            clock.clock(),
        );

        let unknown = JobId::new(5, 1);
        let never = JobId::new(5, 2);
        let bare = JobId::new(5, 3);
        let attempt = Attempt(1);
        let epoch = PlacementEpoch(1);

        // Unknown attempt -> Expired.
        assert_eq!(
            store.read(unknown, attempt, 0, u64::MAX),
            SeriesRead::Expired
        );

        // Known attempt with no samples -> NeverSampled (both live and exited without final sample).
        store.register_live(never, attempt, epoch);
        assert_eq!(
            store.read(never, attempt, 0, u64::MAX),
            SeriesRead::NeverSampled
        );
        store.finish_attempt(never, attempt, epoch, None);
        assert_eq!(
            store.read(never, attempt, 0, u64::MAX),
            SeriesRead::NeverSampled
        );

        // Bare job -> RuntimeHasNoCgroup (both live and after exit).
        store.register_bare(bare, attempt, epoch);
        assert_eq!(
            store.read(bare, attempt, 0, u64::MAX),
            SeriesRead::RuntimeHasNoCgroup
        );
        store.finish_bare(bare, attempt, epoch);
        assert_eq!(
            store.read(bare, attempt, 0, u64::MAX),
            SeriesRead::RuntimeHasNoCgroup
        );

        // Store running without a cgroup hook -> RuntimeHasNoCgroup for every read.
        let no_cg = JobSeriesStore::with_config(
            false,
            SERIES_EXITED_RETENTION,
            SERIES_MAX_EXITED,
            clock.clock(),
        );
        assert_eq!(
            no_cg.read(unknown, attempt, 0, u64::MAX),
            SeriesRead::RuntimeHasNoCgroup
        );
    }

    #[test]
    fn cpu_counter_never_decreases_within_attempt_and_final_point_captured_on_exit() {
        let clock = FakeClock::new(0);
        let store = JobSeriesStore::with_config(
            true,
            SERIES_EXITED_RETENTION,
            SERIES_MAX_EXITED,
            clock.clock(),
        );
        let job = JobId::new(6, 1);
        let attempt = Attempt(1);
        let epoch = PlacementEpoch(2);
        store.register_live(job, attempt, epoch);

        clock.set(10_000);
        store.record_sample(job, attempt, &sample(Some(5_000), Some(1024), None));
        clock.set(20_000);
        // Simulate a regressed CPU reading: clamped to previous maximum.
        store.record_sample(job, attempt, &sample(Some(4_000), Some(2048), None));
        // Exit mid-interval at 23 s with a readable cgroup.
        clock.set(23_000);
        store.finish_attempt(
            job,
            attempt,
            epoch,
            Some(&sample(Some(6_500), Some(3072), Some(8192))),
        );

        assert_eq!(
            store.read(job, attempt, 0, u64::MAX),
            SeriesRead::Points {
                epoch,
                interval_ms: 10_000,
                columns: SeriesColumns {
                    t_unix_ms: vec![10_000, 20_000, 23_000],
                    cpu_usec_total: vec![5_000, 5_000, 6_500],
                    memory_bytes: vec![1024, 2048, 3072],
                    memory_peak_bytes: vec![1024, 2048, 8192],
                },
            }
        );
    }
}
