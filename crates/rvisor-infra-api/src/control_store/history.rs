//! Bounded shard outbox -> per-project time-partitioned Parquet history segments
//! (`rvisor-blob::segment`) + bounded `Dict(capacity, ttl_ms)` hot cache (`#1669`, `#1571`).
//!
//! Guarantees:
//! 1. **Strictly bounded RAM:** [`HistoryOutbox`] enforces hard caps on both queued entry
//!    count and approximate queued bytes, applying deterministic backpressure instead of
//!    growing without bound under flood load.
//! 2. **Durable per-project Parquet cold storage:** [`HistoryStore::flush`] writes batched
//!    exited jobs, log chunks, metric points, and usage intervals into standard `PAR1`
//!    segments via [`SegmentCatalog`] on the configured [`BlobStore`], and persists the
//!    catalog `BlobId` in `rvisor.control` / `history.catalog`.
//! 3. **Bounded `Dict(capacity, ttl_ms)` hot cache + cold Parquet fallback:** recent records
//!    are cached in `rvisor.control` / `history.hot` (`Dict(capacity, ttl_ms)`), while older
//!    or evicted records are seamlessly read from per-project Parquet segments with
//!    deduplication and strict `ProjectId` (`ProjectId`) isolation.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, RwLock};

use rvisor_blob::segment::{
    ColumnPredicate, DEFAULT_PARTITION_MS, DatasetKind, ExitedJobRecord, HourlyUsageBucket,
    LogChunkRecord, MetricPointRecord, ParquetSegmentReader, QueryScope, ReadStats, SegmentCatalog,
    SegmentWriteOptions, UsageIntervalRecord, UsageTotals, decode_tags_json, encode_tags_json,
    partition_bucket_start, query_exited_job as parquet_query_exited_job,
    query_job_logs as parquet_query_job_logs, query_job_metrics as parquet_query_job_metrics,
};
use rvisor_blob::{BlobId, BlobStore, MemoryStore};
use rvisor_common::bin::{BinReader, BinWriter};

use super::client::{ControlStore, ControlStoreError};
use super::{CONTROL_HISTORY_CATALOG_DICT, CONTROL_HOT_HISTORY_DICT, ProjectId};

/// Default maximum queued records in [`HistoryOutbox`].
pub const DEFAULT_OUTBOX_MAX_ENTRIES: usize = 16_384;

/// Default maximum approximate queued bytes in [`HistoryOutbox`] (16 MiB).
pub const DEFAULT_OUTBOX_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Default capacity of the bounded `Dict(capacity, ttl_ms)` hot history cache.
pub const DEFAULT_HOT_CACHE_CAPACITY: u64 = 4_096;

/// Default per-entry TTL (ms) of the bounded `Dict(capacity, ttl_ms)` hot history cache (1 hour).
pub const DEFAULT_HOT_CACHE_TTL_MS: u64 = 3_600_000;

const HOT_RECORD_MAGIC: [u8; 4] = *b"RVHR";
const HOT_RECORD_VERSION: u16 = 1;
const MAX_HOT_STR_BYTES: usize = 32 * 1024;
const HOT_SCAN_LIMIT: usize = 4_096;
const CATALOG_LATEST_KEY: &[u8] = b"latest";

/// Backpressure policy when [`HistoryOutbox`] reaches its entry or byte cap.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum OutboxOverflowPolicy {
    /// Evict the oldest queued record(s) to make room for the newest record.
    #[default]
    DropOldest,
    /// Reject the incoming record while keeping already-queued records intact.
    RejectNew,
}

/// Configuration for [`HistoryOutbox`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct HistoryOutboxConfig {
    pub max_entries: usize,
    pub max_bytes: usize,
    pub overflow_policy: OutboxOverflowPolicy,
}

impl Default for HistoryOutboxConfig {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_OUTBOX_MAX_ENTRIES,
            max_bytes: DEFAULT_OUTBOX_MAX_BYTES,
            overflow_policy: OutboxOverflowPolicy::DropOldest,
        }
    }
}

/// Live accounting counters for [`HistoryOutbox`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct OutboxStats {
    pub queued_entries: usize,
    pub queued_bytes: usize,
    pub dropped_entries: u64,
    pub dropped_bytes: u64,
    pub flushed_entries: u64,
    pub flush_count: u64,
}

enum OutboxItem {
    ExitedJob(ExitedJobRecord),
    LogChunk(LogChunkRecord),
    MetricPoint(MetricPointRecord),
    UsageInterval(UsageIntervalRecord),
}

impl OutboxItem {
    fn approx_bytes(&self) -> usize {
        match self {
            Self::ExitedJob(r) => {
                64 + r.job_id.len()
                    + r.env.len()
                    + r.app_id.len()
                    + r.kind.len()
                    + r.exit_reason.len()
                    + r.tags_json.len()
            }
            Self::LogChunk(r) => 48 + r.job_id.len() + r.payload.len(),
            Self::MetricPoint(r) => 48 + r.job_id.len(),
            Self::UsageInterval(r) => {
                96 + r.env.len()
                    + r.app_id.len()
                    + r.release_id.len()
                    + r.job_id.len()
                    + r.tags
                        .iter()
                        .map(|(k, v)| k.len() + v.len() + 4)
                        .sum::<usize>()
            }
        }
    }
}

struct OutboxEntry {
    approx_bytes: usize,
    item: OutboxItem,
}

struct OutboxInner {
    queue: VecDeque<OutboxEntry>,
    queued_bytes: usize,
    dropped_entries: u64,
    dropped_bytes: u64,
    flushed_entries: u64,
    flush_count: u64,
}

/// Drained batch of records ready to flush to Parquet segments and hot cache.
#[derive(Clone, Debug, Default)]
pub struct HistoryBatch {
    pub exited_jobs: Vec<ExitedJobRecord>,
    pub log_chunks: Vec<LogChunkRecord>,
    pub metric_points: Vec<MetricPointRecord>,
    pub usage_intervals: Vec<UsageIntervalRecord>,
}

impl HistoryBatch {
    pub fn is_empty(&self) -> bool {
        self.exited_jobs.is_empty()
            && self.log_chunks.is_empty()
            && self.metric_points.is_empty()
            && self.usage_intervals.is_empty()
    }

    pub fn len(&self) -> usize {
        self.exited_jobs.len()
            + self.log_chunks.len()
            + self.metric_points.len()
            + self.usage_intervals.len()
    }
}

/// Strictly bounded in-memory shard outbox batching exited jobs, logs, metrics, and usage
/// intervals before durable Parquet flush (`#1669`).
pub struct HistoryOutbox {
    cfg: HistoryOutboxConfig,
    inner: Mutex<OutboxInner>,
}

impl HistoryOutbox {
    pub fn new(cfg: HistoryOutboxConfig) -> Self {
        Self {
            cfg: HistoryOutboxConfig {
                max_entries: cfg.max_entries.max(1),
                max_bytes: cfg.max_bytes.max(128),
                overflow_policy: cfg.overflow_policy,
            },
            inner: Mutex::new(OutboxInner {
                queue: VecDeque::new(),
                queued_bytes: 0,
                dropped_entries: 0,
                dropped_bytes: 0,
                flushed_entries: 0,
                flush_count: 0,
            }),
        }
    }

    pub const fn config(&self) -> HistoryOutboxConfig {
        self.cfg
    }

    fn push_item(&self, item: OutboxItem) -> bool {
        let size = item.approx_bytes();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if size > self.cfg.max_bytes {
            guard.dropped_entries = guard.dropped_entries.saturating_add(1);
            guard.dropped_bytes = guard.dropped_bytes.saturating_add(size as u64);
            return false;
        }
        match self.cfg.overflow_policy {
            OutboxOverflowPolicy::RejectNew => {
                if guard.queue.len() >= self.cfg.max_entries
                    || guard.queued_bytes.saturating_add(size) > self.cfg.max_bytes
                {
                    guard.dropped_entries = guard.dropped_entries.saturating_add(1);
                    guard.dropped_bytes = guard.dropped_bytes.saturating_add(size as u64);
                    return false;
                }
            }
            OutboxOverflowPolicy::DropOldest => {
                while guard.queue.len() >= self.cfg.max_entries
                    || guard.queued_bytes.saturating_add(size) > self.cfg.max_bytes
                {
                    let Some(evicted) = guard.queue.pop_front() else {
                        break;
                    };
                    guard.queued_bytes = guard.queued_bytes.saturating_sub(evicted.approx_bytes);
                    guard.dropped_entries = guard.dropped_entries.saturating_add(1);
                    guard.dropped_bytes = guard
                        .dropped_bytes
                        .saturating_add(evicted.approx_bytes as u64);
                }
            }
        }
        guard.queued_bytes = guard.queued_bytes.saturating_add(size);
        guard.queue.push_back(OutboxEntry {
            approx_bytes: size,
            item,
        });
        true
    }

    pub fn push_exited_job(&self, rec: ExitedJobRecord) -> bool {
        self.push_item(OutboxItem::ExitedJob(rec))
    }

    pub fn push_log_chunk(&self, rec: LogChunkRecord) -> bool {
        self.push_item(OutboxItem::LogChunk(rec))
    }

    pub fn push_metric_point(&self, rec: MetricPointRecord) -> bool {
        self.push_item(OutboxItem::MetricPoint(rec))
    }

    pub fn push_usage_interval(&self, rec: UsageIntervalRecord) -> bool {
        self.push_item(OutboxItem::UsageInterval(rec))
    }

    /// Drain all currently queued records into a [`HistoryBatch`].
    pub fn drain_batch(&self) -> HistoryBatch {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut batch = HistoryBatch::default();
        let drained = guard.queue.len() as u64;
        while let Some(entry) = guard.queue.pop_front() {
            match entry.item {
                OutboxItem::ExitedJob(r) => batch.exited_jobs.push(r),
                OutboxItem::LogChunk(r) => batch.log_chunks.push(r),
                OutboxItem::MetricPoint(r) => batch.metric_points.push(r),
                OutboxItem::UsageInterval(r) => batch.usage_intervals.push(r),
            }
        }
        guard.queued_bytes = 0;
        if drained > 0 {
            guard.flushed_entries = guard.flushed_entries.saturating_add(drained);
            guard.flush_count = guard.flush_count.saturating_add(1);
        }
        batch
    }

    /// Snapshot current queue depth, byte usage, and drop/flush counters.
    pub fn stats(&self) -> OutboxStats {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        OutboxStats {
            queued_entries: guard.queue.len(),
            queued_bytes: guard.queued_bytes,
            dropped_entries: guard.dropped_entries,
            dropped_bytes: guard.dropped_bytes,
            flushed_entries: guard.flushed_entries,
            flush_count: guard.flush_count,
        }
    }
}

/// Summary returned by [`HistoryStore::flush`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FlushReport {
    pub exited_jobs_flushed: usize,
    pub log_chunks_flushed: usize,
    pub metric_points_flushed: usize,
    pub usage_intervals_flushed: usize,
    pub segments_written: usize,
    pub hot_cache_written: usize,
    pub catalog_blob_id: Option<BlobId>,
}

/// Configuration for [`HistoryStore`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct HistoryStoreConfig {
    pub outbox: HistoryOutboxConfig,
    /// Bounded entry capacity of the `rvisor.control` / `history.hot` `Dict(capacity, ttl_ms)`.
    pub hot_cache_capacity: u64,
    /// Per-entry TTL (ms) of the `rvisor.control` / `history.hot` `Dict(capacity, ttl_ms)`.
    pub hot_cache_ttl_ms: u64,
    /// Parquet time-partition bucket width in ms (defaults to [`DEFAULT_PARTITION_MS`], 1 hour).
    pub partition_ms: i64,
}

impl Default for HistoryStoreConfig {
    fn default() -> Self {
        Self {
            outbox: HistoryOutboxConfig::default(),
            hot_cache_capacity: DEFAULT_HOT_CACHE_CAPACITY,
            hot_cache_ttl_ms: DEFAULT_HOT_CACHE_TTL_MS,
            partition_ms: DEFAULT_PARTITION_MS,
        }
    }
}

/// Scoped usage query parameters (`GET /v1/usage?app_id=...&tag=...&from_ms=...&to_ms=...`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UsageQuery {
    pub project_id: ProjectId,
    pub app_id: Option<String>,
    pub env: Option<String>,
    pub tag_filters: BTreeMap<String, String>,
    pub group_by_tag: Option<String>,
    pub from_ms: i64,
    pub to_ms: i64,
}

impl UsageQuery {
    pub fn for_project(project_id: ProjectId, from_ms: i64, to_ms: i64) -> Self {
        Self {
            project_id,
            app_id: None,
            env: None,
            tag_filters: BTreeMap::new(),
            group_by_tag: None,
            from_ms,
            to_ms,
        }
    }
}

/// Aggregated usage query result merging hot `Dict(capacity, ttl_ms)` cache and cold
/// per-project Parquet history segments without double counting.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageQueryResult {
    pub project_id: ProjectId,
    pub from_ms: i64,
    pub to_ms: i64,
    pub totals: UsageTotals,
    pub buckets: Vec<HourlyUsageBucket>,
    pub hot_cache_hits: u64,
    pub parquet_segments_read: u64,
    pub read_stats: ReadStats,
}

/// Bounded local fallback hot cache used when `ControlStore` is `None`.
struct LocalHotCache {
    capacity: usize,
    ttl_ms: u64,
    order: VecDeque<(Vec<u8>, u64)>,
    entries: BTreeMap<Vec<u8>, (Vec<u8>, u64)>,
}

impl LocalHotCache {
    fn new(capacity: u64, ttl_ms: u64) -> Self {
        Self {
            capacity: (capacity as usize).max(1),
            ttl_ms,
            order: VecDeque::new(),
            entries: BTreeMap::new(),
        }
    }

    fn put(&mut self, key: Vec<u8>, val: Vec<u8>, now_ms: u64) {
        let expires_at = if self.ttl_ms == 0 {
            0
        } else {
            now_ms.saturating_add(self.ttl_ms).max(1)
        };
        self.entries.insert(key.clone(), (val, expires_at));
        self.order.push_back((key, expires_at));
        while self.entries.len() > self.capacity {
            let Some((old_key, old_exp)) = self.order.pop_front() else {
                break;
            };
            if self
                .entries
                .get(&old_key)
                .is_some_and(|(_, cur_exp)| *cur_exp == old_exp)
            {
                self.entries.remove(&old_key);
            }
        }
    }

    fn get(&self, key: &[u8], now_ms: u64) -> Option<Vec<u8>> {
        let (val, exp) = self.entries.get(key)?;
        if *exp != 0 && now_ms >= *exp {
            return None;
        }
        Some(val.clone())
    }

    fn scan_prefix(&self, prefix: &[u8], now_ms: u64, limit: usize) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut out = Vec::new();
        for (k, (v, exp)) in self.entries.range(prefix.to_vec()..) {
            if !k.starts_with(prefix) {
                break;
            }
            if *exp != 0 && now_ms >= *exp {
                continue;
            }
            out.push((k.clone(), v.clone()));
            if out.len() >= limit {
                break;
            }
        }
        out
    }
}

struct HistoryStoreInner {
    cfg: HistoryStoreConfig,
    outbox: HistoryOutbox,
    blob_store: Arc<dyn BlobStore>,
    control_store: Option<ControlStore>,
    catalog: RwLock<SegmentCatalog>,
    catalog_blob_id: RwLock<Option<BlobId>>,
    local_hot: RwLock<LocalHotCache>,
}

/// Unified history and usage store combining a bounded shard outbox, per-project Parquet
/// segments (`rvisor-blob::segment`), and a bounded `Dict(capacity, ttl_ms)` hot cache.
#[derive(Clone)]
pub struct HistoryStore {
    inner: Arc<HistoryStoreInner>,
}

impl std::fmt::Debug for HistoryStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HistoryStore")
            .field("cfg", &self.inner.cfg)
            .field("outbox", &self.inner.outbox.stats())
            .field("has_control_store", &self.inner.control_store.is_some())
            .finish()
    }
}

impl HistoryStore {
    /// Construct a [`HistoryStore`] backed by `blob_store` and optional `control_store`.
    pub fn new(
        blob_store: Arc<dyn BlobStore>,
        control_store: Option<ControlStore>,
        cfg: HistoryStoreConfig,
    ) -> Result<Self, ControlStoreError> {
        let catalog =
            SegmentCatalog::with_options(cfg.partition_ms, SegmentWriteOptions::default())?;
        Ok(Self {
            inner: Arc::new(HistoryStoreInner {
                outbox: HistoryOutbox::new(cfg.outbox),
                blob_store,
                control_store,
                catalog: RwLock::new(catalog),
                catalog_blob_id: RwLock::new(None),
                local_hot: RwLock::new(LocalHotCache::new(
                    cfg.hot_cache_capacity,
                    cfg.hot_cache_ttl_ms,
                )),
                cfg,
            }),
        })
    }

    /// Construct an in-memory [`HistoryStore`] with default configuration.
    pub fn in_memory() -> Self {
        Self::new(
            Arc::new(MemoryStore::new()),
            None,
            HistoryStoreConfig::default(),
        )
        .expect("default HistoryStoreConfig is valid")
    }

    pub fn outbox(&self) -> &HistoryOutbox {
        &self.inner.outbox
    }

    pub fn outbox_stats(&self) -> OutboxStats {
        self.inner.outbox.stats()
    }

    pub fn blob_store(&self) -> &Arc<dyn BlobStore> {
        &self.inner.blob_store
    }

    pub fn catalog_blob_id(&self) -> Option<BlobId> {
        *self
            .inner
            .catalog_blob_id
            .read()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Enqueue an exited job summary into the bounded outbox.
    pub fn record_exited_job(&self, rec: ExitedJobRecord) -> bool {
        self.inner.outbox.push_exited_job(rec)
    }

    /// Enqueue a job log chunk into the bounded outbox.
    pub fn record_log_chunk(&self, rec: LogChunkRecord) -> bool {
        self.inner.outbox.push_log_chunk(rec)
    }

    /// Enqueue a job resource metric sample into the bounded outbox.
    pub fn record_metric_point(&self, rec: MetricPointRecord) -> bool {
        self.inner.outbox.push_metric_point(rec)
    }

    /// Enqueue an app/tag usage interval into the bounded outbox.
    pub fn record_usage_interval(&self, rec: UsageIntervalRecord) -> bool {
        self.inner.outbox.push_usage_interval(rec)
    }

    /// Drain the bounded outbox, write per-project Parquet history segments to `blob_store`,
    /// persist the updated [`SegmentCatalog`], and populate the bounded `Dict(capacity, ttl_ms)`
    /// hot cache.
    pub fn flush(&self, now_unix_ms: u64) -> Result<FlushReport, ControlStoreError> {
        let batch = self.inner.outbox.drain_batch();
        if batch.is_empty() {
            return Ok(FlushReport::default());
        }

        let mut report = FlushReport {
            exited_jobs_flushed: batch.exited_jobs.len(),
            log_chunks_flushed: batch.log_chunks.len(),
            metric_points_flushed: batch.metric_points.len(),
            usage_intervals_flushed: batch.usage_intervals.len(),
            segments_written: 0,
            hot_cache_written: 0,
            catalog_blob_id: None,
        };

        // 1. Write per-project time-partitioned Parquet segments and persist catalog.
        let catalog_id = {
            let mut catalog = self
                .inner
                .catalog
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if !batch.exited_jobs.is_empty() {
                let segs = catalog.append_exited_jobs(
                    &*self.inner.blob_store,
                    &batch.exited_jobs,
                    now_unix_ms,
                )?;
                report.segments_written += segs.len();
            }
            if !batch.log_chunks.is_empty() {
                let segs = catalog.append_log_chunks(
                    &*self.inner.blob_store,
                    &batch.log_chunks,
                    now_unix_ms,
                )?;
                report.segments_written += segs.len();
            }
            if !batch.metric_points.is_empty() {
                let segs = catalog.append_metric_points(
                    &*self.inner.blob_store,
                    &batch.metric_points,
                    now_unix_ms,
                )?;
                report.segments_written += segs.len();
            }
            if !batch.usage_intervals.is_empty() {
                let segs = catalog.append_usage_intervals(
                    &*self.inner.blob_store,
                    &batch.usage_intervals,
                    now_unix_ms,
                )?;
                report.segments_written += segs.len();
            }
            catalog.store_to(&*self.inner.blob_store)?
        };
        *self
            .inner
            .catalog_blob_id
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(catalog_id);
        report.catalog_blob_id = Some(catalog_id);

        if let Some(ref cs) = self.inner.control_store {
            cs.dict_put(
                CONTROL_HISTORY_CATALOG_DICT,
                CATALOG_LATEST_KEY,
                &catalog_id.to_bytes(),
                true,
            )?;
        }

        // 2. Populate the bounded Dict(capacity, ttl_ms) hot cache for fast recent reads.
        let mut hot_pairs: Vec<(Vec<u8>, Vec<u8>)> =
            Vec::with_capacity(batch.exited_jobs.len() + batch.usage_intervals.len());
        for rec in &batch.exited_jobs {
            hot_pairs.push((
                hot_exited_job_key(rec.project_id, &rec.job_id),
                encode_hot_exited_job(rec)?,
            ));
        }
        for rec in &batch.usage_intervals {
            hot_pairs.push((hot_usage_key(rec), encode_hot_usage_interval(rec)?));
        }
        report.hot_cache_written = hot_pairs.len();

        if !hot_pairs.is_empty() {
            if let Some(ref cs) = self.inner.control_store {
                cs.dict_put_batch_bounded(
                    CONTROL_HOT_HISTORY_DICT,
                    self.inner.cfg.hot_cache_capacity,
                    self.inner.cfg.hot_cache_ttl_ms,
                    &hot_pairs,
                    false,
                )?;
            } else {
                let mut local = self
                    .inner
                    .local_hot
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                for (k, v) in hot_pairs {
                    local.put(k, v, now_unix_ms);
                }
            }
        }

        Ok(report)
    }

    /// Refresh the local [`SegmentCatalog`] from `CONTROL_HISTORY_CATALOG_DICT` if another front
    /// persisted a newer catalog `BlobId`.
    pub fn refresh_catalog(&self) -> Result<(), ControlStoreError> {
        let Some(ref cs) = self.inner.control_store else {
            return Ok(());
        };
        let Some(raw) = cs.dict_get(CONTROL_HISTORY_CATALOG_DICT, CATALOG_LATEST_KEY)? else {
            return Ok(());
        };
        let bytes: [u8; BlobId::WIRE_LEN] = raw.try_into().map_err(|_| {
            ControlStoreError::Encoding("invalid catalog BlobId length in control store".to_owned())
        })?;
        let remote_id = BlobId::from_bytes(bytes);
        if self.catalog_blob_id() == Some(remote_id) {
            return Ok(());
        }
        let loaded = SegmentCatalog::load_from(&*self.inner.blob_store, remote_id)?;
        *self
            .inner
            .catalog
            .write()
            .unwrap_or_else(|e| e.into_inner()) = loaded;
        *self
            .inner
            .catalog_blob_id
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(remote_id);
        Ok(())
    }

    /// Look up an exited job strictly scoped to `project_id`: checks the bounded
    /// `Dict(capacity, ttl_ms)` hot cache first, then falls back to cold Parquet segments.
    pub fn query_exited_job(
        &self,
        project_id: ProjectId,
        job_id: &str,
        time_window: Option<(i64, i64)>,
        now_unix_ms: u64,
    ) -> Result<Option<ExitedJobRecord>, ControlStoreError> {
        let hot_key = hot_exited_job_key(project_id, job_id);
        let hot_raw = if let Some(ref cs) = self.inner.control_store {
            cs.dict_get_bounded(
                CONTROL_HOT_HISTORY_DICT,
                self.inner.cfg.hot_cache_capacity,
                self.inner.cfg.hot_cache_ttl_ms,
                &hot_key,
            )?
        } else {
            self.inner
                .local_hot
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&hot_key, now_unix_ms)
        };

        if let Some(bytes) = hot_raw
            && let Ok(rec) = decode_hot_exited_job(&bytes)
            && rec.project_id == project_id
            && rec.job_id == job_id
        {
            let in_window = match time_window {
                Some((s, e)) => rec.exited_unix_ms >= s && rec.exited_unix_ms <= e,
                None => true,
            };
            if in_window {
                return Ok(Some(rec));
            }
        }

        let _ = self.refresh_catalog();
        let catalog = self.inner.catalog.read().unwrap_or_else(|e| e.into_inner());
        let scope = QueryScope::project(project_id);
        let (rec, _stats) = parquet_query_exited_job(
            &catalog,
            &*self.inner.blob_store,
            &scope,
            job_id,
            time_window,
        )?;
        Ok(rec)
    }

    /// Query job log chunks strictly scoped to `project_id` from cold Parquet segments.
    pub fn query_job_logs(
        &self,
        project_id: ProjectId,
        job_id: &str,
        start_ms: Option<i64>,
        end_ms: Option<i64>,
        limit: Option<usize>,
    ) -> Result<Vec<LogChunkRecord>, ControlStoreError> {
        let _ = self.refresh_catalog();
        let catalog = self.inner.catalog.read().unwrap_or_else(|e| e.into_inner());
        let scope = QueryScope::project(project_id);
        let (rows, _stats) = parquet_query_job_logs(
            &catalog,
            &*self.inner.blob_store,
            &scope,
            job_id,
            start_ms,
            end_ms,
            limit,
        )?;
        Ok(rows)
    }

    /// Query job metric points strictly scoped to `project_id` from cold Parquet segments.
    pub fn query_job_metrics(
        &self,
        project_id: ProjectId,
        job_id: &str,
        start_ms: Option<i64>,
        end_ms: Option<i64>,
        limit: Option<usize>,
    ) -> Result<Vec<MetricPointRecord>, ControlStoreError> {
        let _ = self.refresh_catalog();
        let catalog = self.inner.catalog.read().unwrap_or_else(|e| e.into_inner());
        let scope = QueryScope::project(project_id);
        let (rows, _stats) = parquet_query_job_metrics(
            &catalog,
            &*self.inner.blob_store,
            &scope,
            job_id,
            start_ms,
            end_ms,
            limit,
        )?;
        Ok(rows)
    }

    /// Scoped usage aggregation merging the bounded `Dict(capacity, ttl_ms)` hot cache and
    /// cold per-project Parquet history segments, deduplicated by
    /// `(job_id, attempt, start_unix_ms, end_unix_ms)` and strictly isolated to
    /// `query.project_id`.
    pub fn query_usage(
        &self,
        query: &UsageQuery,
        now_unix_ms: u64,
    ) -> Result<UsageQueryResult, ControlStoreError> {
        type GroupKey = (i64, Option<String>);
        type GroupAcc = (UsageTotals, BTreeSet<(String, i64)>);

        let mut seen: BTreeSet<(String, i64, i64, i64)> = BTreeSet::new();
        let mut grouped: BTreeMap<GroupKey, GroupAcc> = BTreeMap::new();
        let mut overall = UsageTotals::default();
        let mut hot_cache_hits = 0u64;
        let mut parquet_segments_read = 0u64;
        let mut total_stats = ReadStats::default();

        // 1. Read hot cache entries strictly scoped to `query.project_id`.
        let hot_prefix = match query.app_id.as_deref() {
            Some(app) => format!("usage:{}:{app}:", query.project_id).into_bytes(),
            None => format!("usage:{}:", query.project_id).into_bytes(),
        };
        let hot_entries = if let Some(ref cs) = self.inner.control_store {
            cs.dict_scan_prefix(
                CONTROL_HOT_HISTORY_DICT,
                self.inner.cfg.hot_cache_capacity,
                self.inner.cfg.hot_cache_ttl_ms,
                &hot_prefix,
                HOT_SCAN_LIMIT,
            )?
        } else {
            self.inner
                .local_hot
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .scan_prefix(&hot_prefix, now_unix_ms, HOT_SCAN_LIMIT)
        };

        for (_k, raw) in hot_entries {
            let Ok(rec) = decode_hot_usage_interval(&raw) else {
                continue;
            };
            if !usage_matches_query(&rec, query) {
                continue;
            }
            if !seen.insert((
                rec.job_id.clone(),
                rec.attempt,
                rec.start_unix_ms,
                rec.end_unix_ms,
            )) {
                continue;
            }
            hot_cache_hits += 1;
            accumulate_usage_record(
                &rec,
                query.group_by_tag.as_deref(),
                &mut overall,
                &mut grouped,
            );
        }

        // 2. Read cold Parquet segments strictly scoped to `query.project_id`.
        let _ = self.refresh_catalog();
        let catalog = self.inner.catalog.read().unwrap_or_else(|e| e.into_inner());
        let lookup_start = query.from_ms.saturating_sub(catalog.partition_ms());
        let entries = catalog.entries_in_range(
            query.project_id,
            DatasetKind::UsageIntervals,
            Some(lookup_start),
            Some(query.to_ms),
        );

        let mut predicates = vec![
            ColumnPredicate::I64Range {
                column: "start_unix_ms".to_owned(),
                min: None,
                max: Some(query.to_ms),
            },
            ColumnPredicate::I64Range {
                column: "end_unix_ms".to_owned(),
                min: Some(query.from_ms),
                max: None,
            },
        ];
        if let Some(ref app) = query.app_id {
            predicates.push(ColumnPredicate::BytesEq {
                column: "app_id".to_owned(),
                value: app.as_bytes().to_vec(),
            });
        }
        if let Some(ref env) = query.env {
            predicates.push(ColumnPredicate::BytesEq {
                column: "env".to_owned(),
                value: env.as_bytes().to_vec(),
            });
        }

        let projected = [
            "project_id",
            "env",
            "app_id",
            "release_id",
            "job_id",
            "attempt",
            "start_unix_ms",
            "end_unix_ms",
            "alloc_cpu_millis",
            "alloc_mem_mib",
            "obs_cpu_usec",
            "obs_mem_mib_sec",
            "tags_json",
        ];

        for entry in entries {
            if entry.max_ts_unix_ms < query.from_ms || entry.min_ts_unix_ms > query.to_ms {
                continue;
            }
            let mut reader =
                ParquetSegmentReader::open(&*self.inner.blob_store, entry.blob_id, entry.byte_len)?;
            let batches =
                reader.read_projected(&*self.inner.blob_store, &projected, &predicates)?;
            total_stats.add(&reader.stats());
            parquet_segments_read += 1;

            for batch in batches {
                let project_ids = batch.i64_col("project_id")?;
                let envs = batch.bytes_col("env")?;
                let app_ids = batch.bytes_col("app_id")?;
                let release_ids = batch.bytes_col("release_id")?;
                let job_ids = batch.bytes_col("job_id")?;
                let attempts = batch.i64_col("attempt")?;
                let starts = batch.i64_col("start_unix_ms")?;
                let ends = batch.i64_col("end_unix_ms")?;
                let alloc_cpus = batch.i64_col("alloc_cpu_millis")?;
                let alloc_mems = batch.i64_col("alloc_mem_mib")?;
                let obs_cpus = batch.i64_col("obs_cpu_usec")?;
                let obs_mems = batch.i64_col("obs_mem_mib_sec")?;
                let tags_col = batch.bytes_col("tags_json")?;

                for i in 0..batch.num_rows {
                    if project_ids[i] as u64 != query.project_id {
                        continue;
                    }
                    let env = std::str::from_utf8(&envs[i])
                        .map_err(|_| ControlStoreError::Encoding("invalid UTF-8 in env".into()))?
                        .to_owned();
                    let app_id = std::str::from_utf8(&app_ids[i])
                        .map_err(|_| ControlStoreError::Encoding("invalid UTF-8 in app_id".into()))?
                        .to_owned();
                    let release_id = std::str::from_utf8(&release_ids[i])
                        .map_err(|_| {
                            ControlStoreError::Encoding("invalid UTF-8 in release_id".into())
                        })?
                        .to_owned();
                    let job_id = std::str::from_utf8(&job_ids[i])
                        .map_err(|_| ControlStoreError::Encoding("invalid UTF-8 in job_id".into()))?
                        .to_owned();
                    let tags_str = std::str::from_utf8(&tags_col[i]).map_err(|_| {
                        ControlStoreError::Encoding("invalid UTF-8 in tags_json".into())
                    })?;
                    let tags = decode_tags_json(tags_str)?;
                    let rec = UsageIntervalRecord {
                        project_id: query.project_id,
                        env,
                        app_id,
                        release_id,
                        job_id,
                        attempt: attempts[i],
                        start_unix_ms: starts[i],
                        end_unix_ms: ends[i],
                        alloc_cpu_millis: alloc_cpus[i],
                        alloc_mem_mib: alloc_mems[i],
                        obs_cpu_usec: obs_cpus[i],
                        obs_mem_mib_sec: obs_mems[i],
                        tags,
                    };
                    if !usage_matches_query(&rec, query) {
                        continue;
                    }
                    if !seen.insert((
                        rec.job_id.clone(),
                        rec.attempt,
                        rec.start_unix_ms,
                        rec.end_unix_ms,
                    )) {
                        continue;
                    }
                    accumulate_usage_record(
                        &rec,
                        query.group_by_tag.as_deref(),
                        &mut overall,
                        &mut grouped,
                    );
                }
            }
        }

        let buckets = grouped
            .into_iter()
            .map(
                |((hour_start_unix_ms, group_value), (totals, contrib))| HourlyUsageBucket {
                    hour_start_unix_ms,
                    group_value,
                    totals,
                    contributing_jobs: contrib.into_iter().collect(),
                },
            )
            .collect();

        Ok(UsageQueryResult {
            project_id: query.project_id,
            from_ms: query.from_ms,
            to_ms: query.to_ms,
            totals: overall,
            buckets,
            hot_cache_hits,
            parquet_segments_read,
            read_stats: total_stats,
        })
    }
}

fn usage_matches_query(rec: &UsageIntervalRecord, query: &UsageQuery) -> bool {
    if rec.project_id != query.project_id {
        return false;
    }
    if rec.end_unix_ms < query.from_ms || rec.start_unix_ms > query.to_ms {
        return false;
    }
    if let Some(ref app) = query.app_id
        && &rec.app_id != app
    {
        return false;
    }
    if let Some(ref env) = query.env
        && &rec.env != env
    {
        return false;
    }
    query
        .tag_filters
        .iter()
        .all(|(k, v)| rec.tags.get(k).is_some_and(|actual| actual == v))
}

fn add_usage_interval(totals: &mut UsageTotals, rec: &UsageIntervalRecord) {
    let dur_sec = rec.end_unix_ms.saturating_sub(rec.start_unix_ms).max(0) as f64 / 1_000.0;
    totals.alloc_cpu_core_sec += (rec.alloc_cpu_millis as f64 / 1_000.0) * dur_sec;
    totals.alloc_mem_gib_sec += (rec.alloc_mem_mib as f64 / 1024.0) * dur_sec;
    totals.obs_cpu_core_sec += rec.obs_cpu_usec as f64 / 1_000_000.0;
    totals.obs_mem_gib_sec += rec.obs_mem_mib_sec as f64 / 1024.0;
    totals.interval_count += 1;
}

type UsageGroupKey = (i64, Option<String>);
type UsageGroupAccumulator = (UsageTotals, BTreeSet<(String, i64)>);

fn accumulate_usage_record(
    rec: &UsageIntervalRecord,
    group_by_tag: Option<&str>,
    overall: &mut UsageTotals,
    grouped: &mut BTreeMap<UsageGroupKey, UsageGroupAccumulator>,
) {
    add_usage_interval(overall, rec);
    let hour_start = partition_bucket_start(rec.start_unix_ms, DEFAULT_PARTITION_MS);
    let group_value = group_by_tag.and_then(|k| rec.tags.get(k).cloned());
    let (bucket_totals, contrib) = grouped.entry((hour_start, group_value)).or_default();
    add_usage_interval(bucket_totals, rec);
    contrib.insert((rec.job_id.clone(), rec.attempt));
}

fn hot_exited_job_key(project_id: ProjectId, job_id: &str) -> Vec<u8> {
    format!("exited:{project_id}:{job_id}").into_bytes()
}

fn hot_usage_key(rec: &UsageIntervalRecord) -> Vec<u8> {
    format!(
        "usage:{}:{}:{}:{}:{}:{}",
        rec.project_id, rec.app_id, rec.job_id, rec.attempt, rec.start_unix_ms, rec.end_unix_ms
    )
    .into_bytes()
}

fn encode_hot_exited_job(rec: &ExitedJobRecord) -> Result<Vec<u8>, ControlStoreError> {
    let mut w = BinWriter::with_capacity(128);
    w.put_bytes(&HOT_RECORD_MAGIC);
    w.put_u16(HOT_RECORD_VERSION);
    w.put_u8(1);
    w.put_u64(rec.project_id);
    w.put_str_u16(&rec.job_id)
        .map_err(|e| ControlStoreError::Encoding(format!("job_id: {e}")))?;
    w.put_str_u16(&rec.env)
        .map_err(|e| ControlStoreError::Encoding(format!("env: {e}")))?;
    w.put_str_u16(&rec.app_id)
        .map_err(|e| ControlStoreError::Encoding(format!("app_id: {e}")))?;
    w.put_str_u16(&rec.kind)
        .map_err(|e| ControlStoreError::Encoding(format!("kind: {e}")))?;
    w.put_i64(rec.exit_code);
    w.put_str_u16(&rec.exit_reason)
        .map_err(|e| ControlStoreError::Encoding(format!("exit_reason: {e}")))?;
    w.put_i64(rec.started_unix_ms);
    w.put_i64(rec.exited_unix_ms);
    w.put_str_u16(&rec.tags_json)
        .map_err(|e| ControlStoreError::Encoding(format!("tags_json: {e}")))?;
    Ok(w.into_vec())
}

fn decode_hot_exited_job(bytes: &[u8]) -> Result<ExitedJobRecord, ControlStoreError> {
    let mut r = BinReader::new(bytes);
    let magic = r
        .get_exact::<4>()
        .map_err(|e| ControlStoreError::Encoding(format!("magic: {e}")))?;
    if magic != HOT_RECORD_MAGIC {
        return Err(ControlStoreError::Encoding(
            "invalid hot record magic".into(),
        ));
    }
    let version = r
        .get_u16()
        .map_err(|e| ControlStoreError::Encoding(format!("version: {e}")))?;
    if version != HOT_RECORD_VERSION {
        return Err(ControlStoreError::Encoding(format!(
            "unsupported hot record version {version}"
        )));
    }
    let kind = r
        .get_u8()
        .map_err(|e| ControlStoreError::Encoding(format!("kind: {e}")))?;
    if kind != 1 {
        return Err(ControlStoreError::Encoding(format!(
            "expected exited job record kind 1, got {kind}"
        )));
    }
    let project_id = r
        .get_u64()
        .map_err(|e| ControlStoreError::Encoding(format!("project_id: {e}")))?;
    let job_id = r
        .get_str_u16(MAX_HOT_STR_BYTES)
        .map_err(|e| ControlStoreError::Encoding(format!("job_id: {e}")))?
        .to_owned();
    let env = r
        .get_str_u16(MAX_HOT_STR_BYTES)
        .map_err(|e| ControlStoreError::Encoding(format!("env: {e}")))?
        .to_owned();
    let app_id = r
        .get_str_u16(MAX_HOT_STR_BYTES)
        .map_err(|e| ControlStoreError::Encoding(format!("app_id: {e}")))?
        .to_owned();
    let rec_kind = r
        .get_str_u16(MAX_HOT_STR_BYTES)
        .map_err(|e| ControlStoreError::Encoding(format!("rec_kind: {e}")))?
        .to_owned();
    let exit_code = r
        .get_i64()
        .map_err(|e| ControlStoreError::Encoding(format!("exit_code: {e}")))?;
    let exit_reason = r
        .get_str_u16(MAX_HOT_STR_BYTES)
        .map_err(|e| ControlStoreError::Encoding(format!("exit_reason: {e}")))?
        .to_owned();
    let started_unix_ms = r
        .get_i64()
        .map_err(|e| ControlStoreError::Encoding(format!("started_unix_ms: {e}")))?;
    let exited_unix_ms = r
        .get_i64()
        .map_err(|e| ControlStoreError::Encoding(format!("exited_unix_ms: {e}")))?;
    let tags_json = r
        .get_str_u16(MAX_HOT_STR_BYTES)
        .map_err(|e| ControlStoreError::Encoding(format!("tags_json: {e}")))?
        .to_owned();
    r.finish_exact()
        .map_err(|e| ControlStoreError::Encoding(format!("trailing bytes: {e}")))?;
    Ok(ExitedJobRecord {
        project_id,
        job_id,
        env,
        app_id,
        kind: rec_kind,
        exit_code,
        exit_reason,
        started_unix_ms,
        exited_unix_ms,
        tags_json,
    })
}

fn encode_hot_usage_interval(rec: &UsageIntervalRecord) -> Result<Vec<u8>, ControlStoreError> {
    let tags_json = encode_tags_json(&rec.tags)?;
    let mut w = BinWriter::with_capacity(128);
    w.put_bytes(&HOT_RECORD_MAGIC);
    w.put_u16(HOT_RECORD_VERSION);
    w.put_u8(2);
    w.put_u64(rec.project_id);
    w.put_str_u16(&rec.env)
        .map_err(|e| ControlStoreError::Encoding(format!("env: {e}")))?;
    w.put_str_u16(&rec.app_id)
        .map_err(|e| ControlStoreError::Encoding(format!("app_id: {e}")))?;
    w.put_str_u16(&rec.release_id)
        .map_err(|e| ControlStoreError::Encoding(format!("release_id: {e}")))?;
    w.put_str_u16(&rec.job_id)
        .map_err(|e| ControlStoreError::Encoding(format!("job_id: {e}")))?;
    w.put_i64(rec.attempt);
    w.put_i64(rec.start_unix_ms);
    w.put_i64(rec.end_unix_ms);
    w.put_i64(rec.alloc_cpu_millis);
    w.put_i64(rec.alloc_mem_mib);
    w.put_i64(rec.obs_cpu_usec);
    w.put_i64(rec.obs_mem_mib_sec);
    w.put_str_u16(&tags_json)
        .map_err(|e| ControlStoreError::Encoding(format!("tags_json: {e}")))?;
    Ok(w.into_vec())
}

fn decode_hot_usage_interval(bytes: &[u8]) -> Result<UsageIntervalRecord, ControlStoreError> {
    let mut r = BinReader::new(bytes);
    let magic = r
        .get_exact::<4>()
        .map_err(|e| ControlStoreError::Encoding(format!("magic: {e}")))?;
    if magic != HOT_RECORD_MAGIC {
        return Err(ControlStoreError::Encoding(
            "invalid hot record magic".into(),
        ));
    }
    let version = r
        .get_u16()
        .map_err(|e| ControlStoreError::Encoding(format!("version: {e}")))?;
    if version != HOT_RECORD_VERSION {
        return Err(ControlStoreError::Encoding(format!(
            "unsupported hot record version {version}"
        )));
    }
    let kind = r
        .get_u8()
        .map_err(|e| ControlStoreError::Encoding(format!("kind: {e}")))?;
    if kind != 2 {
        return Err(ControlStoreError::Encoding(format!(
            "expected usage interval record kind 2, got {kind}"
        )));
    }
    let project_id = r
        .get_u64()
        .map_err(|e| ControlStoreError::Encoding(format!("project_id: {e}")))?;
    let env = r
        .get_str_u16(MAX_HOT_STR_BYTES)
        .map_err(|e| ControlStoreError::Encoding(format!("env: {e}")))?
        .to_owned();
    let app_id = r
        .get_str_u16(MAX_HOT_STR_BYTES)
        .map_err(|e| ControlStoreError::Encoding(format!("app_id: {e}")))?
        .to_owned();
    let release_id = r
        .get_str_u16(MAX_HOT_STR_BYTES)
        .map_err(|e| ControlStoreError::Encoding(format!("release_id: {e}")))?
        .to_owned();
    let job_id = r
        .get_str_u16(MAX_HOT_STR_BYTES)
        .map_err(|e| ControlStoreError::Encoding(format!("job_id: {e}")))?
        .to_owned();
    let attempt = r
        .get_i64()
        .map_err(|e| ControlStoreError::Encoding(format!("attempt: {e}")))?;
    let start_unix_ms = r
        .get_i64()
        .map_err(|e| ControlStoreError::Encoding(format!("start_unix_ms: {e}")))?;
    let end_unix_ms = r
        .get_i64()
        .map_err(|e| ControlStoreError::Encoding(format!("end_unix_ms: {e}")))?;
    let alloc_cpu_millis = r
        .get_i64()
        .map_err(|e| ControlStoreError::Encoding(format!("alloc_cpu_millis: {e}")))?;
    let alloc_mem_mib = r
        .get_i64()
        .map_err(|e| ControlStoreError::Encoding(format!("alloc_mem_mib: {e}")))?;
    let obs_cpu_usec = r
        .get_i64()
        .map_err(|e| ControlStoreError::Encoding(format!("obs_cpu_usec: {e}")))?;
    let obs_mem_mib_sec = r
        .get_i64()
        .map_err(|e| ControlStoreError::Encoding(format!("obs_mem_mib_sec: {e}")))?;
    let tags_json = r
        .get_str_u16(MAX_HOT_STR_BYTES)
        .map_err(|e| ControlStoreError::Encoding(format!("tags_json: {e}")))?;
    r.finish_exact()
        .map_err(|e| ControlStoreError::Encoding(format!("trailing bytes: {e}")))?;
    let tags = decode_tags_json(tags_json)?;
    Ok(UsageIntervalRecord {
        project_id,
        env,
        app_id,
        release_id,
        job_id,
        attempt,
        start_unix_ms,
        end_unix_ms,
        alloc_cpu_millis,
        alloc_mem_mib,
        obs_cpu_usec,
        obs_mem_mib_sec,
        tags,
    })
}

#[cfg(test)]
#[path = "history_test.rs"]
mod tests;
