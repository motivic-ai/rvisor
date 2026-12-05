//! Scoped query engine over [`SegmentCatalog`] and [`ParquetSegmentReader`] (`#1636`, `#1669`, `#1571`).
//!
//! Enforces [`QueryScope`] (`project_id`, `allowed_envs`, `allowed_apps`) uniformly
//! across totals, grouped aggregations, tag searches, and drill-down lists while
//! leveraging partition pruning, Parquet row-group statistics pruning, and column
//! projection over [`BlobStore::get_range`].

use std::collections::{BTreeMap, BTreeSet};

use crate::error::BlobError;
use crate::segment::partition::{DEFAULT_PARTITION_MS, SegmentCatalog, partition_bucket_start};
use crate::segment::reader::{ColumnPredicate, ParquetSegmentReader, ReadStats};
use crate::segment::schemas::{
    DatasetKind, ExitedJobRecord, LogChunkRecord, MetricPointRecord, ProjectId, decode_tags_json,
    utf8_from_bytes,
};
use crate::store::BlobStore;

/// Authorization and tenant scope enforced on every history query.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueryScope {
    pub project_id: ProjectId,
    /// When `Some`, only records whose `env` is in this set are visible.
    pub allowed_envs: Option<BTreeSet<String>>,
    /// When `Some`, only records whose `app_id` is in this set are visible.
    pub allowed_apps: Option<BTreeSet<String>>,
}

impl QueryScope {
    /// Scope allowing all environments and apps within `project_id`.
    pub fn project(project_id: ProjectId) -> Self {
        Self {
            project_id,
            allowed_envs: None,
            allowed_apps: None,
        }
    }

    pub fn with_allowed_envs<I, S>(mut self, envs: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allowed_envs = Some(envs.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_allowed_apps<I, S>(mut self, apps: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allowed_apps = Some(apps.into_iter().map(Into::into).collect());
        self
    }

    /// Returns `true` iff `(env, app_id)` is permitted by this scope.
    pub fn allows(&self, env: &str, app_id: &str) -> bool {
        if let Some(ref envs) = self.allowed_envs
            && !envs.contains(env)
        {
            return false;
        }
        if let Some(ref apps) = self.allowed_apps
            && !apps.contains(app_id)
        {
            return false;
        }
        true
    }

    fn single_allowed_env(&self) -> Option<&str> {
        let envs = self.allowed_envs.as_ref()?;
        if envs.len() == 1 {
            envs.iter().next().map(String::as_str)
        } else {
            None
        }
    }
}

/// Aggregated resource usage totals across a report or bucket.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct UsageTotals {
    pub alloc_cpu_core_sec: f64,
    pub alloc_mem_gib_sec: f64,
    pub obs_cpu_core_sec: f64,
    pub obs_mem_gib_sec: f64,
    pub interval_count: u64,
}

impl UsageTotals {
    fn add_interval(
        &mut self,
        start_unix_ms: i64,
        end_unix_ms: i64,
        alloc_cpu_millis: i64,
        alloc_mem_mib: i64,
        obs_cpu_usec: i64,
        obs_mem_mib_sec: i64,
    ) {
        let dur_sec = end_unix_ms.saturating_sub(start_unix_ms).max(0) as f64 / 1_000.0;
        self.alloc_cpu_core_sec += (alloc_cpu_millis as f64 / 1_000.0) * dur_sec;
        self.alloc_mem_gib_sec += (alloc_mem_mib as f64 / 1024.0) * dur_sec;
        self.obs_cpu_core_sec += obs_cpu_usec as f64 / 1_000_000.0;
        self.obs_mem_gib_sec += obs_mem_mib_sec as f64 / 1024.0;
        self.interval_count += 1;
    }
}

/// Single hourly usage bucket grouped by optional tag value (`#1571` Query 1).
#[derive(Clone, Debug, PartialEq)]
pub struct HourlyUsageBucket {
    pub hour_start_unix_ms: i64,
    /// Value of `group_by_tag`, or `None` for jobs missing that tag (or when ungrouped).
    pub group_value: Option<String>,
    pub totals: UsageTotals,
    /// Sorted unique `(job_id, attempt)` pairs contributing to this bucket.
    pub contributing_jobs: Vec<(String, i64)>,
}

/// Result of [`query_app_usage_hourly`] (`#1571` Query 1).
#[derive(Clone, Debug, PartialEq)]
pub struct AppUsageHourlyReport {
    pub buckets: Vec<HourlyUsageBucket>,
    pub totals: UsageTotals,
    pub stats: ReadStats,
}

/// Summary of a job discovered by [`query_jobs_by_tags`] (`#1571` Query 2).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaggedJobSummary {
    pub job_id: String,
    pub env: String,
    pub app_id: String,
    pub release_id: String,
    pub tags: BTreeMap<String, String>,
    pub first_seen_unix_ms: i64,
    pub last_seen_unix_ms: i64,
}

/// Paginated result of [`query_jobs_by_tags`] (`#1571` Query 2).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobTagSearchPage {
    pub jobs: Vec<TaggedJobSummary>,
    pub next_cursor: Option<String>,
    pub stats: ReadStats,
}

/// Look up an exited job by `job_id` within `scope` and optional `time_window` (`#1636`).
pub fn query_exited_job(
    catalog: &SegmentCatalog,
    store: &dyn BlobStore,
    scope: &QueryScope,
    job_id: &str,
    time_window: Option<(i64, i64)>,
) -> Result<(Option<ExitedJobRecord>, ReadStats), BlobError> {
    let (start_ms, end_ms) = match time_window {
        Some((s, e)) => (Some(s), Some(e)),
        None => (None, None),
    };
    let entries =
        catalog.entries_in_range(scope.project_id, DatasetKind::ExitedJobs, start_ms, end_ms);
    let mut total_stats = ReadStats::default();
    let mut best: Option<ExitedJobRecord> = None;

    let mut predicates = vec![ColumnPredicate::BytesEq {
        column: "job_id".to_owned(),
        value: job_id.as_bytes().to_vec(),
    }];
    if start_ms.is_some() || end_ms.is_some() {
        predicates.push(ColumnPredicate::I64Range {
            column: "exited_unix_ms".to_owned(),
            min: start_ms,
            max: end_ms,
        });
    }
    if let Some(env) = scope.single_allowed_env() {
        predicates.push(ColumnPredicate::BytesEq {
            column: "env".to_owned(),
            value: env.as_bytes().to_vec(),
        });
    }

    let projected = [
        "project_id",
        "job_id",
        "env",
        "app_id",
        "kind",
        "exit_code",
        "exit_reason",
        "started_unix_ms",
        "exited_unix_ms",
        "tags_json",
    ];

    for entry in entries {
        if job_id < entry.min_job_id.as_str() || job_id > entry.max_job_id.as_str() {
            continue;
        }
        let mut reader = ParquetSegmentReader::open(store, entry.blob_id, entry.byte_len)?;
        let batches = reader.read_projected(store, &projected, &predicates)?;
        total_stats.add(&reader.stats());

        for batch in batches {
            let project_ids = batch.i64_col("project_id")?;
            let job_ids = batch.bytes_col("job_id")?;
            let envs = batch.bytes_col("env")?;
            let app_ids = batch.bytes_col("app_id")?;
            let kinds = batch.bytes_col("kind")?;
            let exit_codes = batch.i64_col("exit_code")?;
            let exit_reasons = batch.bytes_col("exit_reason")?;
            let started = batch.i64_col("started_unix_ms")?;
            let exited = batch.i64_col("exited_unix_ms")?;
            let tags_jsons = batch.bytes_col("tags_json")?;

            for i in 0..batch.num_rows {
                if project_ids[i] as u64 != scope.project_id {
                    continue;
                }
                if job_ids[i].as_slice() != job_id.as_bytes() {
                    continue;
                }
                if let Some(s) = start_ms
                    && exited[i] < s
                {
                    continue;
                }
                if let Some(e) = end_ms
                    && exited[i] > e
                {
                    continue;
                }
                let env = utf8_from_bytes(&envs[i], "env")?;
                let app_id = utf8_from_bytes(&app_ids[i], "app_id")?;
                if !scope.allows(&env, &app_id) {
                    continue;
                }
                let rec = ExitedJobRecord {
                    project_id: scope.project_id,
                    job_id: job_id.to_owned(),
                    env,
                    app_id,
                    kind: utf8_from_bytes(&kinds[i], "kind")?,
                    exit_code: exit_codes[i],
                    exit_reason: utf8_from_bytes(&exit_reasons[i], "exit_reason")?,
                    started_unix_ms: started[i],
                    exited_unix_ms: exited[i],
                    tags_json: utf8_from_bytes(&tags_jsons[i], "tags_json")?,
                };
                if best
                    .as_ref()
                    .is_none_or(|prev| rec.exited_unix_ms >= prev.exited_unix_ms)
                {
                    best = Some(rec);
                }
            }
        }
    }

    Ok((best, total_stats))
}

/// Ranged query for job log chunks within `scope` (`#1669`).
///
/// Scopes by `scope.project_id` because the job-logs schema does not store `env` or `app_id`;
/// callers enforcing `allowed_envs` or `allowed_apps` must authorize `job_id` against
/// [`ExitedJobRecord`] first.
pub fn query_job_logs(
    catalog: &SegmentCatalog,
    store: &dyn BlobStore,
    scope: &QueryScope,
    job_id: &str,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    limit: Option<usize>,
) -> Result<(Vec<LogChunkRecord>, ReadStats), BlobError> {
    let entries =
        catalog.entries_in_range(scope.project_id, DatasetKind::JobLogs, start_ms, end_ms);
    let mut total_stats = ReadStats::default();
    let mut rows = Vec::new();

    let mut predicates = vec![ColumnPredicate::BytesEq {
        column: "job_id".to_owned(),
        value: job_id.as_bytes().to_vec(),
    }];
    if start_ms.is_some() || end_ms.is_some() {
        predicates.push(ColumnPredicate::I64Range {
            column: "timestamp_unix_ms".to_owned(),
            min: start_ms,
            max: end_ms,
        });
    }

    let projected = [
        "project_id",
        "job_id",
        "stream",
        "seq",
        "timestamp_unix_ms",
        "payload",
    ];

    for entry in entries {
        if job_id < entry.min_job_id.as_str() || job_id > entry.max_job_id.as_str() {
            continue;
        }
        let mut reader = ParquetSegmentReader::open(store, entry.blob_id, entry.byte_len)?;
        let batches = reader.read_projected(store, &projected, &predicates)?;
        total_stats.add(&reader.stats());

        for batch in batches {
            let project_ids = batch.i64_col("project_id")?;
            let job_ids = batch.bytes_col("job_id")?;
            let streams = batch.i64_col("stream")?;
            let seqs = batch.i64_col("seq")?;
            let timestamps = batch.i64_col("timestamp_unix_ms")?;
            let payloads = batch.bytes_col("payload")?;

            for i in 0..batch.num_rows {
                if project_ids[i] as u64 != scope.project_id {
                    continue;
                }
                if job_ids[i].as_slice() != job_id.as_bytes() {
                    continue;
                }
                let ts = timestamps[i];
                if let Some(s) = start_ms
                    && ts < s
                {
                    continue;
                }
                if let Some(e) = end_ms
                    && ts > e
                {
                    continue;
                }
                rows.push(LogChunkRecord {
                    project_id: scope.project_id,
                    job_id: job_id.to_owned(),
                    stream: streams[i],
                    seq: seqs[i],
                    timestamp_unix_ms: ts,
                    payload: payloads[i].clone(),
                });
            }
        }
    }

    rows.sort_by(|a, b| {
        a.timestamp_unix_ms
            .cmp(&b.timestamp_unix_ms)
            .then_with(|| a.seq.cmp(&b.seq))
    });
    if let Some(max_rows) = limit {
        rows.truncate(max_rows);
    }

    Ok((rows, total_stats))
}

/// Ranged query for job resource metric series within `scope` (`#1669`).
///
/// Scopes by `scope.project_id` because the job-metrics schema does not store `env` or `app_id`;
/// callers enforcing `allowed_envs` or `allowed_apps` must authorize `job_id` against
/// [`ExitedJobRecord`] first.
pub fn query_job_metrics(
    catalog: &SegmentCatalog,
    store: &dyn BlobStore,
    scope: &QueryScope,
    job_id: &str,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    limit: Option<usize>,
) -> Result<(Vec<MetricPointRecord>, ReadStats), BlobError> {
    let entries =
        catalog.entries_in_range(scope.project_id, DatasetKind::JobMetrics, start_ms, end_ms);
    let mut total_stats = ReadStats::default();
    let mut rows = Vec::new();

    let mut predicates = vec![ColumnPredicate::BytesEq {
        column: "job_id".to_owned(),
        value: job_id.as_bytes().to_vec(),
    }];
    if start_ms.is_some() || end_ms.is_some() {
        predicates.push(ColumnPredicate::I64Range {
            column: "timestamp_unix_ms".to_owned(),
            min: start_ms,
            max: end_ms,
        });
    }

    let projected = [
        "project_id",
        "job_id",
        "timestamp_unix_ms",
        "cpu_usage_usec",
        "mem_current_bytes",
        "mem_limit_bytes",
    ];

    for entry in entries {
        if job_id < entry.min_job_id.as_str() || job_id > entry.max_job_id.as_str() {
            continue;
        }
        let mut reader = ParquetSegmentReader::open(store, entry.blob_id, entry.byte_len)?;
        let batches = reader.read_projected(store, &projected, &predicates)?;
        total_stats.add(&reader.stats());

        for batch in batches {
            let project_ids = batch.i64_col("project_id")?;
            let job_ids = batch.bytes_col("job_id")?;
            let timestamps = batch.i64_col("timestamp_unix_ms")?;
            let cpu_us = batch.i64_col("cpu_usage_usec")?;
            let mem_cur = batch.i64_col("mem_current_bytes")?;
            let mem_lim = batch.i64_col("mem_limit_bytes")?;

            for i in 0..batch.num_rows {
                if project_ids[i] as u64 != scope.project_id {
                    continue;
                }
                if job_ids[i].as_slice() != job_id.as_bytes() {
                    continue;
                }
                let ts = timestamps[i];
                if let Some(s) = start_ms
                    && ts < s
                {
                    continue;
                }
                if let Some(e) = end_ms
                    && ts > e
                {
                    continue;
                }
                rows.push(MetricPointRecord {
                    project_id: scope.project_id,
                    job_id: job_id.to_owned(),
                    timestamp_unix_ms: ts,
                    cpu_usage_usec: cpu_us[i],
                    mem_current_bytes: mem_cur[i],
                    mem_limit_bytes: mem_lim[i],
                });
            }
        }
    }

    rows.sort_by_key(|r| r.timestamp_unix_ms);
    if let Some(max_rows) = limit {
        rows.truncate(max_rows);
    }

    Ok((rows, total_stats))
}

/// Hourly usage aggregation for `app_id` with optional tag filters and `group_by_tag` (`#1571` Query 1).
///
/// Deduplicates replayed intervals by `(job_id, attempt, start_unix_ms, end_unix_ms)`,
/// groups jobs missing `group_by_tag` under `group_value: None`, and enforces [`QueryScope`]
/// uniformly across totals, groups, and drill-down job lists.
#[allow(clippy::too_many_arguments)]
pub fn query_app_usage_hourly(
    catalog: &SegmentCatalog,
    store: &dyn BlobStore,
    scope: &QueryScope,
    app_id: &str,
    start_ms: i64,
    end_ms: i64,
    tag_filters: &BTreeMap<String, String>,
    group_by_tag: Option<&str>,
) -> Result<AppUsageHourlyReport, BlobError> {
    if let Some(ref allowed_apps) = scope.allowed_apps
        && !allowed_apps.contains(app_id)
    {
        return Ok(AppUsageHourlyReport {
            buckets: Vec::new(),
            totals: UsageTotals::default(),
            stats: ReadStats::default(),
        });
    }

    // Widen partition lookup by one bucket to catch intervals that began in the prior
    // bucket and overlap `[start_ms, end_ms]`.
    let lookup_start = start_ms.saturating_sub(catalog.partition_ms());
    let entries = catalog.entries_in_range(
        scope.project_id,
        DatasetKind::UsageIntervals,
        Some(lookup_start),
        Some(end_ms),
    );

    let mut predicates = vec![
        ColumnPredicate::BytesEq {
            column: "app_id".to_owned(),
            value: app_id.as_bytes().to_vec(),
        },
        ColumnPredicate::I64Range {
            column: "start_unix_ms".to_owned(),
            min: None,
            max: Some(end_ms),
        },
        ColumnPredicate::I64Range {
            column: "end_unix_ms".to_owned(),
            min: Some(start_ms),
            max: None,
        },
    ];
    if let Some(env) = scope.single_allowed_env() {
        predicates.push(ColumnPredicate::BytesEq {
            column: "env".to_owned(),
            value: env.as_bytes().to_vec(),
        });
    }

    let projected = [
        "project_id",
        "env",
        "app_id",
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

    type UsageGroupKey = (i64, Option<String>);
    type UsageGroupAcc = (UsageTotals, BTreeSet<(String, i64)>);

    let mut total_stats = ReadStats::default();
    let mut seen_intervals: BTreeSet<(String, i64, i64, i64)> = BTreeSet::new();
    let mut grouped: BTreeMap<UsageGroupKey, UsageGroupAcc> = BTreeMap::new();
    let mut overall_totals = UsageTotals::default();

    for entry in entries {
        if entry.max_ts_unix_ms < start_ms || entry.min_ts_unix_ms > end_ms {
            continue;
        }
        let mut reader = ParquetSegmentReader::open(store, entry.blob_id, entry.byte_len)?;
        let batches = reader.read_projected(store, &projected, &predicates)?;
        total_stats.add(&reader.stats());

        for batch in batches {
            let project_ids = batch.i64_col("project_id")?;
            let envs = batch.bytes_col("env")?;
            let app_ids = batch.bytes_col("app_id")?;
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
                if project_ids[i] as u64 != scope.project_id {
                    continue;
                }
                if app_ids[i].as_slice() != app_id.as_bytes() {
                    continue;
                }
                let s_ts = starts[i];
                let e_ts = ends[i];
                if e_ts < start_ms || s_ts > end_ms {
                    continue;
                }
                let env = utf8_from_bytes(&envs[i], "env")?;
                if !scope.allows(&env, app_id) {
                    continue;
                }

                let tags_str = utf8_from_bytes(&tags_col[i], "tags_json")?;
                let tags = decode_tags_json(&tags_str)?;
                if !tags_match_filters(&tags, tag_filters) {
                    continue;
                }

                let job_id = utf8_from_bytes(&job_ids[i], "job_id")?;
                let attempt = attempts[i];
                if !seen_intervals.insert((job_id.clone(), attempt, s_ts, e_ts)) {
                    continue;
                }

                let hour_start = partition_bucket_start(s_ts, DEFAULT_PARTITION_MS);
                let group_value = group_by_tag.and_then(|k| tags.get(k).cloned());

                overall_totals.add_interval(
                    s_ts,
                    e_ts,
                    alloc_cpus[i],
                    alloc_mems[i],
                    obs_cpus[i],
                    obs_mems[i],
                );
                let (bucket_totals, contrib) =
                    grouped.entry((hour_start, group_value)).or_default();
                bucket_totals.add_interval(
                    s_ts,
                    e_ts,
                    alloc_cpus[i],
                    alloc_mems[i],
                    obs_cpus[i],
                    obs_mems[i],
                );
                contrib.insert((job_id, attempt));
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

    Ok(AppUsageHourlyReport {
        buckets,
        totals: overall_totals,
        stats: total_stats,
    })
}

/// Multi-tag job search across allowed apps and environments with deterministic cursor
/// pagination (`#1571` Query 2).
#[allow(clippy::too_many_arguments)]
pub fn query_jobs_by_tags(
    catalog: &SegmentCatalog,
    store: &dyn BlobStore,
    scope: &QueryScope,
    start_ms: i64,
    end_ms: i64,
    tag_filters: &BTreeMap<String, String>,
    cursor: Option<&str>,
    limit: usize,
) -> Result<JobTagSearchPage, BlobError> {
    if limit == 0 {
        return Ok(JobTagSearchPage {
            jobs: Vec::new(),
            next_cursor: None,
            stats: ReadStats::default(),
        });
    }

    let lookup_start = start_ms.saturating_sub(catalog.partition_ms());
    let entries = catalog.entries_in_range(
        scope.project_id,
        DatasetKind::UsageIntervals,
        Some(lookup_start),
        Some(end_ms),
    );

    let mut predicates = vec![
        ColumnPredicate::I64Range {
            column: "start_unix_ms".to_owned(),
            min: None,
            max: Some(end_ms),
        },
        ColumnPredicate::I64Range {
            column: "end_unix_ms".to_owned(),
            min: Some(start_ms),
            max: None,
        },
    ];
    if let Some(env) = scope.single_allowed_env() {
        predicates.push(ColumnPredicate::BytesEq {
            column: "env".to_owned(),
            value: env.as_bytes().to_vec(),
        });
    }
    if let Some(ref allowed_apps) = scope.allowed_apps
        && allowed_apps.len() == 1
        && let Some(only_app) = allowed_apps.iter().next()
    {
        predicates.push(ColumnPredicate::BytesEq {
            column: "app_id".to_owned(),
            value: only_app.as_bytes().to_vec(),
        });
    }

    // Column projection: skip numeric usage metric columns not needed for tag search.
    let projected = [
        "project_id",
        "env",
        "app_id",
        "release_id",
        "job_id",
        "start_unix_ms",
        "end_unix_ms",
        "tags_json",
    ];

    let mut total_stats = ReadStats::default();
    let mut matched: BTreeMap<String, TaggedJobSummary> = BTreeMap::new();

    for entry in entries {
        if entry.max_ts_unix_ms < start_ms || entry.min_ts_unix_ms > end_ms {
            continue;
        }
        let mut reader = ParquetSegmentReader::open(store, entry.blob_id, entry.byte_len)?;
        let batches = reader.read_projected(store, &projected, &predicates)?;
        total_stats.add(&reader.stats());

        for batch in batches {
            let project_ids = batch.i64_col("project_id")?;
            let envs = batch.bytes_col("env")?;
            let app_ids = batch.bytes_col("app_id")?;
            let release_ids = batch.bytes_col("release_id")?;
            let job_ids = batch.bytes_col("job_id")?;
            let starts = batch.i64_col("start_unix_ms")?;
            let ends = batch.i64_col("end_unix_ms")?;
            let tags_col = batch.bytes_col("tags_json")?;

            for i in 0..batch.num_rows {
                if project_ids[i] as u64 != scope.project_id {
                    continue;
                }
                let s_ts = starts[i];
                let e_ts = ends[i];
                if e_ts < start_ms || s_ts > end_ms {
                    continue;
                }
                let env = utf8_from_bytes(&envs[i], "env")?;
                let app_id = utf8_from_bytes(&app_ids[i], "app_id")?;
                if !scope.allows(&env, &app_id) {
                    continue;
                }
                let job_id = utf8_from_bytes(&job_ids[i], "job_id")?;
                if let Some(cur) = cursor
                    && job_id.as_str() <= cur
                {
                    continue;
                }

                let tags_str = utf8_from_bytes(&tags_col[i], "tags_json")?;
                let tags = decode_tags_json(&tags_str)?;
                if !tags_match_filters(&tags, tag_filters) {
                    continue;
                }

                let release_id = utf8_from_bytes(&release_ids[i], "release_id")?;
                matched
                    .entry(job_id.clone())
                    .and_modify(|existing| {
                        existing.first_seen_unix_ms = existing.first_seen_unix_ms.min(s_ts);
                        existing.last_seen_unix_ms = existing.last_seen_unix_ms.max(e_ts);
                    })
                    .or_insert(TaggedJobSummary {
                        job_id,
                        env,
                        app_id,
                        release_id,
                        tags,
                        first_seen_unix_ms: s_ts,
                        last_seen_unix_ms: e_ts,
                    });
            }
        }
    }

    let mut all: Vec<TaggedJobSummary> = matched.into_values().collect();
    let has_more = all.len() > limit;
    all.truncate(limit);
    let next_cursor = if has_more {
        all.last().map(|j| j.job_id.clone())
    } else {
        None
    };

    Ok(JobTagSearchPage {
        jobs: all,
        next_cursor,
        stats: total_stats,
    })
}

fn tags_match_filters(tags: &BTreeMap<String, String>, filters: &BTreeMap<String, String>) -> bool {
    filters
        .iter()
        .all(|(k, v)| tags.get(k).is_some_and(|actual| actual == v))
}
