#![forbid(unsafe_code)]

//! Bounded in-memory CPU and memory time series per job attempt.
//!
//! Each live non-bare job attempt is sampled once per [`SERIES_POINT_INTERVAL`]
//! (10 s, doubling after each halving) through held cgroup v2 file descriptors
//! ([`CgroupSeriesFds`]), plus one final sample at exit. Points are stored in
//! struct-of-arrays columns ([`SeriesColumns`]) up to [`SERIES_MAX_POINTS`] (720)
//! points; when full, neighbouring pairs are merged in place and the interval
//! doubles, keeping memory per attempt fixed regardless of lifetime.
//!
//! When `memory.peak` can be opened read-write (Linux 6.12+), each sample reads
//! and resets the per-descriptor watermark for an exact interval peak
//! (`peaks_sampled == false`). Without a kernel interval peak (older kernels or
//! absent `memory.peak`), each point's `memory_peak_bytes` is the larger of
//! `memory.current` at the two ends of the interval (or that sample's
//! `memory.current` for the first point) and `peaks_sampled` is `true`.
//!
//! Live descriptors are held inside [`JobSeriesStore`] under its own [`RwLock`]
//! and closed when the attempt exits. Exited series are retained for
//! [`SERIES_EXITED_RETENTION`] (24 h) under a global cap of [`SERIES_MAX_EXITED`]
//! (4096) exited attempts, evicting the oldest exited attempts first and never a
//! live attempt.
//!
//! Nothing is persisted: a worker restart or live upgrade loses earlier
//! history, and re-attached live attempts start a fresh series from the time
//! they are re-attached.

use std::collections::{HashMap, VecDeque};
use std::mem;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rvisor_protocol::{Attempt, JobId, PlacementEpoch};

use crate::cgroup::{CgroupSeriesFds, CgroupSeriesSample};
use crate::journal::now_unix_ms;

/// Initial spacing between emitted series points (10 s).
pub const SERIES_POINT_INTERVAL: Duration = Duration::from_secs(10);

/// Maximum number of points stored for one job attempt before halving.
pub const SERIES_MAX_POINTS: usize = 720;

/// Retention duration for an exited attempt's series (24 h).
pub const SERIES_EXITED_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

/// Global cap on retained exited attempt series, evicted oldest-exited first.
pub const SERIES_MAX_EXITED: usize = 4096;

fn duration_to_interval_ms(interval: Duration) -> u64 {
    u64::try_from(interval.as_millis())
        .unwrap_or(u64::MAX)
        .max(1)
}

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
        /// `true` when `memory_peak_bytes` is derived from sampled `memory.current`
        /// endpoints rather than a kernel per-descriptor `memory.peak` watermark.
        peaks_sampled: bool,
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
    next_sample_ms: u64,
    last_cpu_usec: u64,
    last_memory_bytes: Option<u64>,
    peaks_sampled: bool,
}

impl AttemptSeries {
    /// Create a fresh empty series starting at `started_at_unix_ms`.
    pub fn new(started_at_unix_ms: u64) -> Self {
        Self::with_peaks_sampled(started_at_unix_ms, false)
    }

    /// Create a fresh empty series with an explicit `peaks_sampled` flag.
    pub fn with_peaks_sampled(started_at_unix_ms: u64, peaks_sampled: bool) -> Self {
        Self::with_interval(started_at_unix_ms, SERIES_POINT_INTERVAL, peaks_sampled)
    }

    /// Create a fresh empty series with an explicit point interval and `peaks_sampled` flag.
    pub fn with_interval(
        started_at_unix_ms: u64,
        point_interval: Duration,
        peaks_sampled: bool,
    ) -> Self {
        let interval_ms = duration_to_interval_ms(point_interval);
        Self {
            columns: SeriesColumns::default(),
            interval_ms,
            next_sample_ms: started_at_unix_ms.saturating_add(interval_ms),
            last_cpu_usec: 0,
            last_memory_bytes: None,
            peaks_sampled,
        }
    }

    /// Current point spacing in milliseconds (doubles on each halving).
    pub fn interval_ms(&self) -> u64 {
        self.interval_ms
    }

    /// Wall-clock timestamp (Unix ms) when this attempt is next due to be sampled.
    pub fn next_sample_ms(&self) -> u64 {
        self.next_sample_ms
    }

    /// Returns `true` when `now_unix_ms` has reached this attempt's next sample time.
    pub fn is_due(&self, now_unix_ms: u64) -> bool {
        now_unix_ms >= self.next_sample_ms
    }

    /// Returns `true` when peaks are sampled from `memory.current` rather than
    /// backed by a kernel per-descriptor `memory.peak` watermark.
    pub fn peaks_sampled(&self) -> bool {
        self.peaks_sampled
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

    fn emit_point(
        &mut self,
        t_unix_ms: u64,
        cpu_usec: u64,
        memory_bytes: u64,
        peak_bytes: u64,
        halve_when_full: bool,
    ) {
        let cpu_usec_total = cpu_usec.max(self.last_cpu_usec);
        self.last_cpu_usec = cpu_usec_total;
        let memory_peak_bytes = peak_bytes.max(memory_bytes);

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
        if halve_when_full && self.columns.len() >= SERIES_MAX_POINTS {
            self.halve();
        }
    }

    /// Record one cgroup sample taken at `t_unix_ms` (once per interval).
    ///
    /// A sample missing either CPU time or memory produces no point for this
    /// interval (a gap), never a zero. Advances `next_sample_ms` by whole steps
    /// on the attempt's fixed grid, re-anchoring only if the clock stepped
    /// backwards or more than one whole step was missed.
    pub fn record_sample(&mut self, t_unix_ms: u64, sample: &CgroupSeriesSample) {
        let scheduled_ms = self.next_sample_ms;
        let old_interval_ms = self.interval_ms;

        let prev_mem = self.last_memory_bytes;
        self.last_memory_bytes = sample.current_memory_bytes;

        if let (Some(cpu), Some(mem)) = (sample.cpu_usage_usec, sample.current_memory_bytes) {
            let peak = match sample.interval_peak_bytes {
                Some(p) => p.max(mem),
                None => {
                    self.peaks_sampled = true;
                    prev_mem.unwrap_or(mem).max(mem)
                }
            };
            self.emit_point(t_unix_ms, cpu, mem, peak, true);
        }

        self.next_sample_ms = if t_unix_ms < scheduled_ms
            || t_unix_ms >= scheduled_ms.saturating_add(old_interval_ms)
        {
            t_unix_ms.saturating_add(self.interval_ms)
        } else {
            scheduled_ms.saturating_add(self.interval_ms)
        };
    }

    fn fold_late_sample_peak(&mut self, sample: &CgroupSeriesSample) {
        let peak = match (sample.interval_peak_bytes, sample.current_memory_bytes) {
            (Some(p), Some(m)) => p.max(m),
            (Some(p), None) => p,
            (None, Some(m)) => m,
            (None, None) => return,
        };
        if let Some(last_peak) = self.columns.memory_peak_bytes.last_mut() {
            *last_peak = (*last_peak).max(peak);
        }
    }

    fn finish(&mut self, t_unix_ms: u64, final_sample: Option<&CgroupSeriesSample>) {
        if let Some(sample) = final_sample
            && let (Some(cpu), Some(mem)) = (sample.cpu_usage_usec, sample.current_memory_bytes)
        {
            let peak = match sample.interval_peak_bytes {
                Some(p) => p.max(mem),
                None => {
                    self.peaks_sampled = true;
                    self.last_memory_bytes.unwrap_or(mem).max(mem)
                }
            };
            self.emit_point(t_unix_ms, cpu, mem, peak, false);
        }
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
            peaks_sampled: self.peaks_sampled,
            columns,
        }
    }
}

enum LiveAttemptKind {
    Cgroup {
        series: AttemptSeries,
        fds: Option<Arc<CgroupSeriesFds>>,
    },
    Bare,
}

struct LiveAttemptEntry {
    epoch: PlacementEpoch,
    kind: LiveAttemptKind,
}

enum ExitedAttemptKind {
    Cgroup(AttemptSeries),
    Bare,
}

struct ExitedEntry {
    epoch: PlacementEpoch,
    kind: ExitedAttemptKind,
    exited_at_unix_ms: u64,
    exit_seq: u64,
}

#[derive(Default)]
struct SeriesTable {
    live: HashMap<SeriesKey, LiveAttemptEntry>,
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
        epoch: PlacementEpoch,
        kind: ExitedAttemptKind,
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
                epoch,
                kind,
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
/// Uses its own [`RwLock`] independent of the worker's main state lock and the
/// cgroup hook's lock. Holds each live attempt's [`CgroupSeriesFds`] until exit
/// so sampling runs without path lookups or per-attempt locking, and exited
/// retention holds no file descriptors.
pub struct JobSeriesStore {
    cgroup_enabled: bool,
    point_interval: Duration,
    retention_ms: u64,
    max_exited: usize,
    clock: SeriesClock,
    table: RwLock<SeriesTable>,
}

impl JobSeriesStore {
    /// Create a store using the system wall clock, [`SERIES_POINT_INTERVAL`],
    /// and default retention bounds.
    pub fn new(cgroup_enabled: bool) -> Self {
        Self::with_config(
            cgroup_enabled,
            SERIES_POINT_INTERVAL,
            SERIES_EXITED_RETENTION,
            SERIES_MAX_EXITED,
            Arc::new(now_unix_ms),
        )
    }

    /// Create a store with a custom point interval, retention bounds, and clock.
    pub fn with_config(
        cgroup_enabled: bool,
        point_interval: Duration,
        retention: Duration,
        max_exited: usize,
        clock: SeriesClock,
    ) -> Self {
        let retention_ms = u64::try_from(retention.as_millis()).unwrap_or(u64::MAX);
        Self {
            cgroup_enabled,
            point_interval,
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

    /// Configured initial spacing between emitted points.
    pub fn point_interval(&self) -> Duration {
        self.point_interval
    }

    /// Register a live cgroup-backed attempt without attached file descriptors.
    pub fn register_live(&self, job_id: JobId, attempt: Attempt, epoch: PlacementEpoch) {
        if !self.cgroup_enabled {
            return;
        }
        let now_ms = (self.clock)();
        let replaced = {
            let mut table = self.table.write().unwrap_or_else(|e| e.into_inner());
            let key = (job_id, attempt);
            table.exited.remove(&key);
            table.live.insert(
                key,
                LiveAttemptEntry {
                    epoch,
                    kind: LiveAttemptKind::Cgroup {
                        series: AttemptSeries::with_interval(now_ms, self.point_interval, false),
                        fds: None,
                    },
                },
            )
        };
        drop(replaced);
    }

    /// Register a live cgroup-backed attempt along with its held cgroup file
    /// descriptors.
    pub fn register_live_with_fds(
        &self,
        job_id: JobId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        fds: Arc<CgroupSeriesFds>,
    ) {
        if !self.cgroup_enabled {
            return;
        }
        let peaks_sampled = !fds.has_exact_peak();
        let now_ms = (self.clock)();
        let replaced = {
            let mut table = self.table.write().unwrap_or_else(|e| e.into_inner());
            let key = (job_id, attempt);
            table.exited.remove(&key);
            table.live.insert(
                key,
                LiveAttemptEntry {
                    epoch,
                    kind: LiveAttemptKind::Cgroup {
                        series: AttemptSeries::with_interval(
                            now_ms,
                            self.point_interval,
                            peaks_sampled,
                        ),
                        fds: Some(fds),
                    },
                },
            )
        };
        drop(replaced);
    }

    /// Register a live bare attempt (no cgroup; reads answer [`SeriesRead::RuntimeHasNoCgroup`]).
    pub fn register_bare(&self, job_id: JobId, attempt: Attempt, epoch: PlacementEpoch) {
        if !self.cgroup_enabled {
            return;
        }
        let replaced = {
            let mut table = self.table.write().unwrap_or_else(|e| e.into_inner());
            let key = (job_id, attempt);
            table.exited.remove(&key);
            table.live.insert(
                key,
                LiveAttemptEntry {
                    epoch,
                    kind: LiveAttemptKind::Bare,
                },
            )
        };
        drop(replaced);
    }

    /// Discard a live attempt and drop its held descriptors outside the table
    /// write lock without retaining an exited entry (used on retry teardown and
    /// re-attach rollback).
    pub fn discard_live(&self, job_id: JobId, attempt: Attempt) {
        if !self.cgroup_enabled {
            return;
        }
        let removed = {
            let mut table = self.table.write().unwrap_or_else(|e| e.into_inner());
            table.live.remove(&(job_id, attempt))
        };
        drop(removed);
    }

    /// Collect cloned descriptor handles for every live cgroup attempt due for a
    /// sample at `now_unix_ms` under a single shared read lock.
    pub fn collect_due_fds(
        &self,
        now_unix_ms: u64,
        out: &mut Vec<(JobId, Attempt, Arc<CgroupSeriesFds>)>,
    ) {
        out.clear();
        if !self.cgroup_enabled {
            return;
        }
        let table = self.table.read().unwrap_or_else(|e| e.into_inner());
        for (&(job_id, attempt), entry) in &table.live {
            if let LiveAttemptKind::Cgroup {
                series,
                fds: Some(fds),
            } = &entry.kind
                && series.is_due(now_unix_ms)
            {
                out.push((job_id, attempt, Arc::clone(fds)));
            }
        }
    }

    /// Return a cloned handle to a live attempt's cgroup descriptors, if any.
    pub fn fds_for_live(&self, job_id: JobId, attempt: Attempt) -> Option<Arc<CgroupSeriesFds>> {
        if !self.cgroup_enabled {
            return None;
        }
        let table = self.table.read().unwrap_or_else(|e| e.into_inner());
        match table.live.get(&(job_id, attempt)) {
            Some(LiveAttemptEntry {
                kind: LiveAttemptKind::Cgroup { fds, .. },
                ..
            }) => fds.as_ref().map(Arc::clone),
            _ => None,
        }
    }

    /// Record one telemetry sample for a live attempt at the current wall clock.
    ///
    /// If the attempt has just moved to the exited set (tick racing exit),
    /// folds the sample's peak into that series' final point.
    pub fn record_sample(&self, job_id: JobId, attempt: Attempt, sample: &CgroupSeriesSample) {
        if !self.cgroup_enabled {
            return;
        }
        let now_ms = (self.clock)();
        let mut table = self.table.write().unwrap_or_else(|e| e.into_inner());
        let key = (job_id, attempt);
        if let Some(entry) = table.live.get_mut(&key) {
            if let LiveAttemptKind::Cgroup { series, .. } = &mut entry.kind {
                series.record_sample(now_ms, sample);
            }
        } else if let Some(exited) = table.exited.get_mut(&key)
            && let ExitedAttemptKind::Cgroup(series) = &mut exited.kind
        {
            series.fold_late_sample_peak(sample);
        }
    }

    /// Record one round of telemetry samples under a single write lock.
    ///
    /// Allocates nothing per sample in the steady state once series capacities
    /// are established. Samples for attempts that just moved to the exited set
    /// fold their peak into that series' final point.
    pub fn record_samples_batch(
        &self,
        samples: &[(JobId, Attempt, CgroupSeriesSample)],
        now_unix_ms: u64,
    ) {
        if !self.cgroup_enabled || samples.is_empty() {
            return;
        }
        let mut table = self.table.write().unwrap_or_else(|e| e.into_inner());
        for (job_id, attempt, sample) in samples {
            let key = (*job_id, *attempt);
            if let Some(entry) = table.live.get_mut(&key) {
                if let LiveAttemptKind::Cgroup { series, .. } = &mut entry.kind {
                    series.record_sample(now_unix_ms, sample);
                }
            } else if let Some(exited) = table.exited.get_mut(&key)
                && let ExitedAttemptKind::Cgroup(series) = &mut exited.kind
            {
                series.fold_late_sample_peak(sample);
            }
        }
    }

    /// Mark a cgroup-backed attempt exited, dropping its held descriptors
    /// outside the store write lock and recording an optional final sample
    /// before moving it to exited retention.
    pub fn finish_attempt(
        &self,
        job_id: JobId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        final_sample: Option<&CgroupSeriesSample>,
    ) {
        if !self.cgroup_enabled {
            return;
        }
        let now_ms = (self.clock)();
        let dropped_fds = {
            let mut table = self.table.write().unwrap_or_else(|e| e.into_inner());
            let key = (job_id, attempt);
            let Some(entry) = table.live.remove(&key) else {
                return;
            };
            let (exited_kind, fds) = match entry.kind {
                LiveAttemptKind::Cgroup { mut series, fds } => {
                    series.finish(now_ms, final_sample);
                    (ExitedAttemptKind::Cgroup(series), fds)
                }
                LiveAttemptKind::Bare => (ExitedAttemptKind::Bare, None),
            };
            table.insert_exited(
                key,
                epoch,
                exited_kind,
                now_ms,
                self.retention_ms,
                self.max_exited,
            );
            fds
        };
        drop(dropped_fds);
    }

    /// Mark a bare attempt exited, retaining its `RuntimeHasNoCgroup` marker
    /// under the exited retention policy.
    pub fn finish_bare(&self, job_id: JobId, attempt: Attempt, epoch: PlacementEpoch) {
        if !self.cgroup_enabled {
            return;
        }
        let now_ms = (self.clock)();
        let removed = {
            let mut table = self.table.write().unwrap_or_else(|e| e.into_inner());
            let key = (job_id, attempt);
            let Some(entry) = table.live.remove(&key) else {
                return;
            };
            table.insert_exited(
                key,
                epoch,
                ExitedAttemptKind::Bare,
                now_ms,
                self.retention_ms,
                self.max_exited,
            );
            entry
        };
        drop(removed);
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
                LiveAttemptKind::Bare => SeriesRead::RuntimeHasNoCgroup,
                LiveAttemptKind::Cgroup { series, .. } => {
                    series.read_range(entry.epoch, t0_unix_ms, t1_unix_ms)
                }
            };
        }
        if let Some(exited) = table.exited.get(&key) {
            if now_ms.saturating_sub(exited.exited_at_unix_ms) >= self.retention_ms {
                return SeriesRead::Expired;
            }
            return match &exited.kind {
                ExitedAttemptKind::Bare => SeriesRead::RuntimeHasNoCgroup,
                ExitedAttemptKind::Cgroup(series) => {
                    series.read_range(exited.epoch, t0_unix_ms, t1_unix_ms)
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
        let map_slot_bytes = mem::size_of::<(SeriesKey, LiveAttemptEntry)>() + 1;
        let map_bytes = table.live.capacity().saturating_mul(map_slot_bytes);
        let arc_fds_bytes = mem::size_of::<CgroupSeriesFds>() + 2 * mem::size_of::<usize>();
        let col_bytes: usize = table
            .live
            .values()
            .map(|entry| match &entry.kind {
                LiveAttemptKind::Cgroup { series, fds } => series
                    .columns
                    .allocated_bytes()
                    .saturating_add(if fds.is_some() { arc_fds_bytes } else { 0 }),
                LiveAttemptKind::Bare => 0,
            })
            .sum();
        map_bytes.saturating_add(col_bytes)
    }
}

#[cfg(test)]
#[path = "job_series_test/mod.rs"]
mod tests;
