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
mod tests {
    use std::fs;
    use std::path::PathBuf;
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
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample(cpu: Option<u64>, mem: Option<u64>, peak: Option<u64>) -> CgroupSeriesSample {
        CgroupSeriesSample {
            current_memory_bytes: mem,
            interval_peak_bytes: peak,
            cpu_usage_usec: cpu,
        }
    }

    #[test]
    fn exact_interval_peak_can_drop_and_sampled_peak_uses_interval_endpoints() {
        let clock = FakeClock::new(1_000_000);
        let store = JobSeriesStore::with_config(
            true,
            SERIES_POINT_INTERVAL,
            SERIES_EXITED_RETENTION,
            SERIES_MAX_EXITED,
            clock.clock(),
        );
        let exact_job = JobId::new(1, 10);
        let sampled_job = JobId::new(1, 11);
        let attempt = Attempt(1);
        let epoch = PlacementEpoch(3);
        store.register_live(exact_job, attempt, epoch);
        store.register_live(sampled_job, attempt, epoch);

        // Exact kernel peaks: peak spikes to 120 MiB in interval 1, drops to 48 MiB in interval 2.
        clock.set(1_010_000);
        store.record_sample(
            exact_job,
            attempt,
            &sample(
                Some(1_000_000),
                Some(40 * 1024 * 1024),
                Some(120 * 1024 * 1024),
            ),
        );
        clock.set(1_020_000);
        store.record_sample(
            exact_job,
            attempt,
            &sample(
                Some(2_000_000),
                Some(42 * 1024 * 1024),
                Some(48 * 1024 * 1024),
            ),
        );
        assert_eq!(
            store.read(exact_job, attempt, 0, u64::MAX),
            SeriesRead::Points {
                epoch,
                interval_ms: 10_000,
                peaks_sampled: false,
                columns: SeriesColumns {
                    t_unix_ms: vec![1_010_000, 1_020_000],
                    cpu_usec_total: vec![1_000_000, 2_000_000],
                    memory_bytes: vec![40 * 1024 * 1024, 42 * 1024 * 1024],
                    memory_peak_bytes: vec![120 * 1024 * 1024, 48 * 1024 * 1024],
                },
            }
        );

        // Without kernel peak: peaks_sampled is true and each interval peak is
        // the larger of memory.current at the two ends of that interval.
        clock.set(1_010_000);
        store.record_sample(
            sampled_job,
            attempt,
            &sample(Some(1_000_000), Some(90 * 1024 * 1024), None),
        );
        clock.set(1_020_000);
        store.record_sample(
            sampled_job,
            attempt,
            &sample(Some(2_000_000), Some(30 * 1024 * 1024), None),
        );
        clock.set(1_030_000);
        store.record_sample(
            sampled_job,
            attempt,
            &sample(Some(3_000_000), Some(50 * 1024 * 1024), None),
        );
        assert_eq!(
            store.read(sampled_job, attempt, 0, u64::MAX),
            SeriesRead::Points {
                epoch,
                interval_ms: 10_000,
                peaks_sampled: true,
                columns: SeriesColumns {
                    t_unix_ms: vec![1_010_000, 1_020_000, 1_030_000],
                    cpu_usec_total: vec![1_000_000, 2_000_000, 3_000_000],
                    memory_bytes: vec![90 * 1024 * 1024, 30 * 1024 * 1024, 50 * 1024 * 1024],
                    memory_peak_bytes: vec![90 * 1024 * 1024, 90 * 1024 * 1024, 50 * 1024 * 1024],
                },
            }
        );
    }

    #[test]
    fn collect_due_fds_respects_point_interval_and_closes_on_exit() {
        let tmp = TempDir::new("rvisor-series-due");
        fs::write(tmp.0.join("memory.current"), "4096\n").unwrap();
        fs::write(tmp.0.join("memory.peak"), "8192\n").unwrap();
        fs::write(tmp.0.join("cpu.stat"), "usage_usec 100\n").unwrap();

        let clock = FakeClock::new(1_000_000);
        let store = JobSeriesStore::with_config(
            true,
            SERIES_POINT_INTERVAL,
            SERIES_EXITED_RETENTION,
            SERIES_MAX_EXITED,
            clock.clock(),
        );
        let job = JobId::new(1, 15);
        let attempt = Attempt(1);
        let epoch = PlacementEpoch(1);
        let fds = Arc::new(CgroupSeriesFds::open(&tmp.0).expect("open fake cgroup fds"));
        let weak_fds = Arc::downgrade(&fds);
        store.register_live_with_fds(job, attempt, epoch, fds);

        let mut due = Vec::new();
        // Not due before 10 s have elapsed.
        store.collect_due_fds(1_009_999, &mut due);
        assert!(due.is_empty());

        // Due at +10 s.
        store.collect_due_fds(1_010_000, &mut due);
        assert_eq!(due.len(), 1);
        due.clear();

        // Recording advances next_sample_ms to +20 s.
        store.record_samples_batch(
            &[(job, attempt, sample(Some(100), Some(4096), Some(8192)))],
            1_010_000,
        );
        store.collect_due_fds(1_019_999, &mut due);
        assert!(due.is_empty());
        store.collect_due_fds(1_020_000, &mut due);
        assert_eq!(due.len(), 1);
        due.clear();

        // Exiting drops the store's Arc<CgroupSeriesFds> immediately.
        assert!(weak_fds.upgrade().is_some());
        store.finish_attempt(job, attempt, epoch, None);
        assert!(weak_fds.upgrade().is_none());
    }

    #[test]
    fn missing_cpu_or_memory_produces_gap_never_zero() {
        let clock = FakeClock::new(0);
        let store = JobSeriesStore::with_config(
            true,
            SERIES_POINT_INTERVAL,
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
        store.record_sample(job, attempt, &sample(Some(0), Some(4096), Some(4096)));

        // Interval 2: missing CPU -> produces a gap, never a zero.
        clock.set(20_000);
        store.record_sample(job, attempt, &sample(None, Some(8192), Some(16384)));

        // Interval 3: missing memory -> produces a gap, never a zero.
        clock.set(30_000);
        store.record_sample(job, attempt, &sample(Some(500), None, None));

        // Interval 4: valid again.
        clock.set(40_000);
        store.record_sample(
            job,
            attempt,
            &sample(Some(1_000), Some(12_288), Some(16_384)),
        );

        assert_eq!(
            store.read(job, attempt, 0, u64::MAX),
            SeriesRead::Points {
                epoch,
                interval_ms: 10_000,
                peaks_sampled: false,
                columns: SeriesColumns {
                    t_unix_ms: vec![10_000, 40_000],
                    cpu_usec_total: vec![0, 1_000],
                    memory_bytes: vec![4096, 12_288],
                    memory_peak_bytes: vec![4096, 16_384],
                },
            }
        );
    }

    #[test]
    fn halving_at_bound_doubles_interval_preserves_span_and_monotonic_cpu() {
        let tmp = TempDir::new("rvisor-series-halve");
        fs::write(tmp.0.join("memory.current"), "4096\n").unwrap();
        fs::write(tmp.0.join("memory.peak"), "8192\n").unwrap();
        fs::write(tmp.0.join("cpu.stat"), "usage_usec 100\n").unwrap();

        let clock = FakeClock::new(0);
        let store = JobSeriesStore::with_config(
            true,
            SERIES_POINT_INTERVAL,
            SERIES_EXITED_RETENTION,
            SERIES_MAX_EXITED,
            clock.clock(),
        );
        let job = JobId::new(2, 1);
        let attempt = Attempt(1);
        let epoch = PlacementEpoch(5);
        store.register_live_with_fds(
            job,
            attempt,
            epoch,
            Arc::new(CgroupSeriesFds::open(&tmp.0).expect("open fake cgroup fds")),
        );

        // Fill SERIES_MAX_POINTS - 1 (719) points at 10 s intervals (just before halving).
        for i in 1..SERIES_MAX_POINTS as u64 {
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
            peaks_sampled: before_sampled,
            columns: before_cols,
            ..
        } = store.read(job, attempt, 0, u64::MAX)
        else {
            panic!("expected points before bound");
        };
        assert_eq!(before_interval, 10_000);
        assert!(!before_sampled);
        assert_eq!(before_cols.len(), SERIES_MAX_POINTS - 1);
        assert_eq!(before_cols.t_unix_ms[0], 10_000);
        assert_eq!(*before_cols.t_unix_ms.last().unwrap(), 7_190_000);

        // The 720th point fills the series and halves at once (720 -> 360, interval = 20 s).
        let trigger_i = SERIES_MAX_POINTS as u64;
        let trigger_t = trigger_i * 10_000;
        let trigger_cpu = trigger_i * 100;
        let trigger_mem = trigger_i * 1000;
        let trigger_peak = trigger_mem;
        clock.set(trigger_t);
        store.record_sample(
            job,
            attempt,
            &sample(Some(trigger_cpu), Some(trigger_mem), Some(trigger_peak)),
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
        assert_eq!(after_cols.len(), SERIES_MAX_POINTS / 2);
        assert!(after_cols.len() <= SERIES_MAX_POINTS);
        assert_eq!(after_cols.t_unix_ms[0], before_cols.t_unix_ms[1]);
        assert_eq!(*after_cols.t_unix_ms.last().unwrap(), trigger_t);

        for k in 0..(SERIES_MAX_POINTS / 2 - 1) {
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
        let last_k = SERIES_MAX_POINTS / 2 - 1;
        let prev_odd = SERIES_MAX_POINTS - 2;
        assert_eq!(after_cols.t_unix_ms[last_k], trigger_t);
        assert_eq!(after_cols.cpu_usec_total[last_k], trigger_cpu);
        assert_eq!(after_cols.memory_bytes[last_k], trigger_mem);
        assert_eq!(
            after_cols.memory_peak_bytes[last_k],
            before_cols.memory_peak_bytes[prev_odd].max(trigger_peak)
        );
        for w in after_cols.t_unix_ms.windows(2) {
            assert_eq!(w[1] - w[0], 20_000, "timestamps must stay on the 20 s grid");
        }
        for w in after_cols.cpu_usec_total.windows(2) {
            assert!(w[0] <= w[1], "CPU counter must stay monotonic");
        }

        // Next sample is not due until the doubled 20 s interval elapses from trigger_t.
        let mut due = Vec::new();
        store.collect_due_fds(trigger_t + 10_000, &mut due);
        assert!(due.is_empty());
        store.collect_due_fds(trigger_t + 19_999, &mut due);
        assert!(due.is_empty());
        store.collect_due_fds(trigger_t + 20_000, &mut due);
        assert_eq!(due.len(), 1);
    }

    #[test]
    fn range_read_filters_inclusive_bounds() {
        let clock = FakeClock::new(0);
        let store = JobSeriesStore::with_config(
            true,
            SERIES_POINT_INTERVAL,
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
            store.record_sample(
                job,
                attempt,
                &sample(Some(i * 50), Some(i * 1024), Some(i * 1024)),
            );
        }

        // Exact inclusive bounds [20_000, 40_000].
        assert_eq!(
            store.read(job, attempt, 20_000, 40_000),
            SeriesRead::Points {
                epoch,
                interval_ms: 10_000,
                peaks_sampled: false,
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
                peaks_sampled: false,
                columns: SeriesColumns::default(),
            }
        );
        assert_eq!(
            store.read(job, attempt, 40_000, 20_000),
            SeriesRead::Points {
                epoch,
                interval_ms: 10_000,
                peaks_sampled: false,
                columns: SeriesColumns::default(),
            }
        );
    }

    #[test]
    fn exited_retention_and_cap_evict_oldest_exited_and_never_live() {
        let clock = FakeClock::new(0);
        let retention = Duration::from_secs(60);
        let store =
            JobSeriesStore::with_config(true, SERIES_POINT_INTERVAL, retention, 2, clock.clock());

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
            SERIES_POINT_INTERVAL,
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
            SERIES_POINT_INTERVAL,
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
            SERIES_POINT_INTERVAL,
            SERIES_EXITED_RETENTION,
            SERIES_MAX_EXITED,
            clock.clock(),
        );
        let job = JobId::new(6, 1);
        let attempt = Attempt(1);
        let epoch = PlacementEpoch(2);
        store.register_live(job, attempt, epoch);

        clock.set(10_000);
        store.record_sample(job, attempt, &sample(Some(5_000), Some(1024), Some(2048)));
        clock.set(20_000);
        // Simulate a regressed CPU reading: clamped to previous maximum.
        store.record_sample(job, attempt, &sample(Some(4_000), Some(2048), Some(4096)));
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
                peaks_sampled: false,
                columns: SeriesColumns {
                    t_unix_ms: vec![10_000, 20_000, 23_000],
                    cpu_usec_total: vec![5_000, 5_000, 6_500],
                    memory_bytes: vec![1024, 2048, 3072],
                    memory_peak_bytes: vec![2048, 4096, 8192],
                },
            }
        );
    }

    #[test]
    fn halving_preserves_exact_grid_across_first_and_second_halving() {
        let mut series = AttemptSeries::new(1_000_000);
        let mut cpu = 0u64;

        // First 719 samples on the 10 s grid.
        for step in 1..SERIES_MAX_POINTS as u64 {
            let t = series.next_sample_ms();
            assert!(!series.is_due(t - 1));
            assert!(series.is_due(t));
            cpu += 100;
            series.record_sample(t, &sample(Some(cpu), Some(4096), Some(8192 + step)));
        }
        assert_eq!(series.interval_ms(), 10_000);
        assert_eq!(series.columns().len(), SERIES_MAX_POINTS - 1);
        for w in series.columns().t_unix_ms.windows(2) {
            assert_eq!(w[1] - w[0], 10_000);
        }

        // 720th point triggers immediate first halving (720 -> 360, interval = 20 s).
        let t_halve1 = series.next_sample_ms();
        assert_eq!(t_halve1, 1_000_000 + 7_200_000);
        cpu += 100;
        series.record_sample(t_halve1, &sample(Some(cpu), Some(4096), Some(99_999)));
        assert_eq!(series.interval_ms(), 20_000);
        assert_eq!(series.columns().len(), SERIES_MAX_POINTS / 2);
        assert_eq!(series.next_sample_ms(), t_halve1 + 20_000);
        for w in series.columns().t_unix_ms.windows(2) {
            assert_eq!(
                w[1] - w[0],
                20_000,
                "every adjacent pair after first halving must differ by 20 s"
            );
        }

        // Next 359 samples on the 20 s grid (len 361..=719).
        for step in 0..(SERIES_MAX_POINTS / 2 - 1) as u64 {
            let t = series.next_sample_ms();
            assert!(!series.is_due(t - 1));
            assert!(series.is_due(t));
            cpu += 200;
            series.record_sample(t, &sample(Some(cpu), Some(4096), Some(16_384 + step)));
        }
        assert_eq!(series.interval_ms(), 20_000);
        assert_eq!(series.columns().len(), SERIES_MAX_POINTS - 1);
        for w in series.columns().t_unix_ms.windows(2) {
            assert_eq!(
                w[1] - w[0],
                20_000,
                "every adjacent pair before second halving must differ by 20 s"
            );
        }

        // 720th point triggers immediate second halving (720 -> 360, interval = 40 s).
        let t_halve2 = series.next_sample_ms();
        assert_eq!(t_halve2, 1_000_000 + 14_400_000);
        cpu += 200;
        series.record_sample(t_halve2, &sample(Some(cpu), Some(4096), Some(88_888)));
        assert_eq!(series.interval_ms(), 40_000);
        assert_eq!(series.columns().len(), SERIES_MAX_POINTS / 2);
        assert_eq!(series.next_sample_ms(), t_halve2 + 40_000);
        for w in series.columns().t_unix_ms.windows(2) {
            assert_eq!(
                w[1] - w[0],
                40_000,
                "every adjacent pair after second halving must differ by 40 s"
            );
        }

        // Appending after the second halving keeps the exact 40 s spacing.
        let t_after2 = series.next_sample_ms();
        assert_eq!(t_after2, t_halve2 + 40_000);
        cpu += 400;
        series.record_sample(t_after2, &sample(Some(cpu), Some(4096), Some(32_768)));
        assert_eq!(series.columns().len(), SERIES_MAX_POINTS / 2 + 1);
        for w in series.columns().t_unix_ms.windows(2) {
            assert_eq!(
                w[1] - w[0],
                40_000,
                "post-second-halving point must cover a full 40 s step"
            );
        }
    }

    #[test]
    fn late_ticks_up_to_900ms_for_one_hour_produce_no_drift() {
        let start_ms = 5_000_000u64;
        let mut series = AttemptSeries::new(start_ms);

        // Simulate 1 hour (360 intervals of 10 s) where every tick arrives up to 900 ms late.
        for k in 1..=360u64 {
            let scheduled = start_ms + k * 10_000;
            let late_ms = if k % 3 == 0 {
                900
            } else {
                ((k * 251) % 900) + 1
            };
            let tick_t = scheduled + late_ms;
            assert!(
                !series.is_due(scheduled - 1),
                "interval {k} must not be due before its scheduled grid time"
            );
            assert!(
                series.is_due(tick_t),
                "interval {k} must be due at {tick_t} (scheduled {scheduled})"
            );
            series.record_sample(tick_t, &sample(Some(k * 1_000), Some(8192), Some(16_384)));
            assert_eq!(
                series.next_sample_ms(),
                scheduled + 10_000,
                "next_sample_ms must stay on the fixed grid at interval {k}"
            );
        }

        assert_eq!(series.columns().len(), 360);
        assert_eq!(series.next_sample_ms(), start_ms + 3_610_000);

        // Missed > 1 whole step re-anchors and leaves a gap; backward clock also re-anchors.
        let stalled_t = start_ms + 3_645_000;
        series.record_sample(stalled_t, &sample(Some(400_000), Some(8192), Some(16_384)));
        assert_eq!(series.next_sample_ms(), stalled_t + 10_000);

        let backward_t = stalled_t - 20_000;
        series.record_sample(backward_t, &sample(Some(400_000), Some(8192), Some(16_384)));
        assert_eq!(series.next_sample_ms(), backward_t + 10_000);
    }

    #[test]
    fn late_sample_after_exit_folds_higher_peak_into_final_point() {
        let clock = FakeClock::new(1_000_000);
        let store = JobSeriesStore::with_config(
            true,
            SERIES_POINT_INTERVAL,
            SERIES_EXITED_RETENTION,
            SERIES_MAX_EXITED,
            clock.clock(),
        );
        let job = JobId::new(7, 1);
        let attempt = Attempt(1);
        let epoch = PlacementEpoch(4);
        store.register_live(job, attempt, epoch);

        // First regular point.
        clock.set(1_010_000);
        store.record_sample(
            job,
            attempt,
            &sample(Some(1_000), Some(10 * 1024 * 1024), Some(20 * 1024 * 1024)),
        );

        // Simulate tick reading+resetting a high peak (120 MiB) just before exit.
        let earlier_tick_sample =
            sample(Some(1_900), Some(30 * 1024 * 1024), Some(120 * 1024 * 1024));

        // Attempt finishes first with a lower post-reset peak (45 MiB).
        clock.set(1_020_050);
        store.finish_attempt(
            job,
            attempt,
            epoch,
            Some(&sample(
                Some(2_050),
                Some(42 * 1024 * 1024),
                Some(45 * 1024 * 1024),
            )),
        );

        // The racing tick now records its earlier sample batch.
        store.record_samples_batch(&[(job, attempt, earlier_tick_sample)], 1_020_000);

        // Final point carries the higher peak (120 MiB) and nothing else from the late sample.
        assert_eq!(
            store.read(job, attempt, 0, u64::MAX),
            SeriesRead::Points {
                epoch,
                interval_ms: 10_000,
                peaks_sampled: false,
                columns: SeriesColumns {
                    t_unix_ms: vec![1_010_000, 1_020_050],
                    cpu_usec_total: vec![1_000, 2_050],
                    memory_bytes: vec![10 * 1024 * 1024, 42 * 1024 * 1024],
                    memory_peak_bytes: vec![20 * 1024 * 1024, 120 * 1024 * 1024],
                },
            }
        );

        // A subsequent late sample with a lower peak does not lower the final point's peak.
        store.record_sample(
            job,
            attempt,
            &sample(Some(9_999), Some(1024), Some(50 * 1024 * 1024)),
        );
        assert_eq!(
            store.read(job, attempt, 0, u64::MAX),
            SeriesRead::Points {
                epoch,
                interval_ms: 10_000,
                peaks_sampled: false,
                columns: SeriesColumns {
                    t_unix_ms: vec![1_010_000, 1_020_050],
                    cpu_usec_total: vec![1_000, 2_050],
                    memory_bytes: vec![10 * 1024 * 1024, 42 * 1024 * 1024],
                    memory_peak_bytes: vec![20 * 1024 * 1024, 120 * 1024 * 1024],
                },
            }
        );
    }

    #[test]
    fn custom_point_interval_governs_schedule_and_halving() {
        let tmp = TempDir::new("rvisor-series-custom-interval");
        fs::write(tmp.0.join("memory.current"), "4096\n").unwrap();
        fs::write(tmp.0.join("memory.peak"), "8192\n").unwrap();
        fs::write(tmp.0.join("cpu.stat"), "usage_usec 100\n").unwrap();

        let clock = FakeClock::new(100_000);
        let interval = Duration::from_secs(2);
        let store = JobSeriesStore::with_config(
            true,
            interval,
            SERIES_EXITED_RETENTION,
            SERIES_MAX_EXITED,
            clock.clock(),
        );
        assert_eq!(store.point_interval(), interval);

        let job = JobId::new(8, 1);
        let attempt = Attempt(1);
        let epoch = PlacementEpoch(1);
        store.register_live_with_fds(
            job,
            attempt,
            epoch,
            Arc::new(CgroupSeriesFds::open(&tmp.0).expect("open fake cgroup fds")),
        );

        let mut due = Vec::new();
        store.collect_due_fds(101_999, &mut due);
        assert!(due.is_empty());
        store.collect_due_fds(102_000, &mut due);
        assert_eq!(due.len(), 1);
        due.clear();

        // Fill through the 720th point on the 2 s grid -> halves to 4 s.
        for step in 1..=SERIES_MAX_POINTS as u64 {
            let t = 100_000 + step * 2_000;
            clock.set(t);
            store.record_sample(
                job,
                attempt,
                &sample(Some(step * 10), Some(4096), Some(8192)),
            );
        }
        let SeriesRead::Points {
            interval_ms,
            columns,
            ..
        } = store.read(job, attempt, 0, u64::MAX)
        else {
            panic!("expected points after halving");
        };
        assert_eq!(interval_ms, 4_000);
        assert_eq!(columns.len(), SERIES_MAX_POINTS / 2);
        for w in columns.t_unix_ms.windows(2) {
            assert_eq!(w[1] - w[0], 4_000);
        }

        let halved_at = 100_000 + SERIES_MAX_POINTS as u64 * 2_000;
        store.collect_due_fds(halved_at + 3_999, &mut due);
        assert!(due.is_empty());
        store.collect_due_fds(halved_at + 4_000, &mut due);
        assert_eq!(due.len(), 1);
    }
}
