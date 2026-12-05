//! Per-project time-partitioned Parquet segment catalog and persistence.
//!
//! Partitions incoming batches by `(project_id, dataset, bucket_start_unix_ms)`,
//! sorts rows within each partition to maximize Parquet row-group pruning and
//! `DELTA_BINARY_PACKED` compression, writes segments to [`BlobStore`], and
//! persists the catalog inside an [`IndexEnvelope`] (`IndexKind::Manifest`,
//! payload magic `b"RVSC"`) so every active segment `BlobId` is GC-rooted.

use std::collections::{BTreeMap, BTreeSet};

use rvisor_common::bin::{BinReader, BinWriter};
use rvisor_protocol::BlobId;

use crate::envelope::{IndexEnvelope, IndexKind};
use crate::error::BlobError;
use crate::segment::schemas::{
    DatasetKind, ExitedJobRecord, LogChunkRecord, MetricPointRecord, ProjectId,
    UsageIntervalRecord, exited_jobs_schema, exited_jobs_to_columns, job_logs_schema,
    job_logs_to_columns, job_metrics_schema, job_metrics_to_columns, usage_intervals_schema,
    usage_intervals_to_columns,
};
use crate::segment::thrift::KeyValue;
use crate::segment::writer::{ParquetSegmentWriter, SegmentWriteOptions};
use crate::store::BlobStore;

/// Default time-partition bucket width (1 hour = 3,600,000 ms).
pub const DEFAULT_PARTITION_MS: i64 = 3_600_000;

/// Binary payload magic for persisted [`SegmentCatalog`] blobs (`"RVSC"`).
pub const SEGMENT_CATALOG_MAGIC: [u8; 4] = *b"RVSC";

/// Current binary format version for [`SegmentCatalog`].
pub const SEGMENT_CATALOG_VERSION: u16 = 1;

const MAX_CATALOG_PARTITIONS: usize = 1_000_000;
const MAX_CATALOG_ENTRIES_PER_PARTITION: usize = 100_000;
const MAX_JOB_ID_BYTES: usize = 256;
/// Minimum encoded byte size of one `SegmentEntry` (`BlobId` + five 8-byte ints + two `u16` len prefixes).
const MIN_SEGMENT_ENTRY_BYTES: usize = BlobId::WIRE_LEN + 44;

/// Compute the aligned partition bucket start timestamp for `ts_unix_ms`.
pub const fn partition_bucket_start(ts_unix_ms: i64, partition_ms: i64) -> i64 {
    ts_unix_ms
        .div_euclid(partition_ms)
        .saturating_mul(partition_ms)
}

/// Partition key strictly scoping segments to one `(project_id, dataset, time_bucket)`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct SegmentPartitionKey {
    pub project_id: ProjectId,
    pub dataset: DatasetKind,
    pub bucket_start_unix_ms: i64,
}

/// Metadata for a single immutable Parquet segment blob in a partition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SegmentEntry {
    pub blob_id: BlobId,
    pub byte_len: u64,
    pub row_count: u64,
    pub min_ts_unix_ms: i64,
    pub max_ts_unix_ms: i64,
    pub min_job_id: String,
    pub max_job_id: String,
    pub created_unix_ms: u64,
}

/// Deduplicate replayed [`UsageIntervalRecord`]s by
/// `(project_id, job_id, attempt, start_unix_ms, end_unix_ms)`.
pub fn dedup_usage_intervals(records: Vec<UsageIntervalRecord>) -> Vec<UsageIntervalRecord> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(records.len());
    for rec in records {
        let key = (
            rec.project_id,
            rec.job_id.clone(),
            rec.attempt,
            rec.start_unix_ms,
            rec.end_unix_ms,
        );
        if seen.insert(key) {
            out.push(rec);
        }
    }
    out
}

/// Per-project time-partitioned catalog of Parquet history segments.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SegmentCatalog {
    partition_ms: i64,
    write_options: SegmentWriteOptions,
    partitions: BTreeMap<SegmentPartitionKey, Vec<SegmentEntry>>,
}

impl Default for SegmentCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl SegmentCatalog {
    /// Create an empty catalog with [`DEFAULT_PARTITION_MS`] and default [`SegmentWriteOptions`].
    pub fn new() -> Self {
        Self {
            partition_ms: DEFAULT_PARTITION_MS,
            write_options: SegmentWriteOptions::default(),
            partitions: BTreeMap::new(),
        }
    }

    /// Create an empty catalog with custom partition width and Parquet write options.
    pub fn with_options(
        partition_ms: i64,
        write_options: SegmentWriteOptions,
    ) -> Result<Self, BlobError> {
        if partition_ms <= 0 {
            return Err(BlobError::InvalidConfig(
                "partition_ms must be greater than zero".into(),
            ));
        }
        Ok(Self {
            partition_ms,
            write_options,
            partitions: BTreeMap::new(),
        })
    }

    pub const fn partition_ms(&self) -> i64 {
        self.partition_ms
    }

    pub const fn write_options(&self) -> SegmentWriteOptions {
        self.write_options
    }

    pub fn set_write_options(&mut self, options: SegmentWriteOptions) {
        self.write_options = options;
    }

    pub fn partitions(&self) -> &BTreeMap<SegmentPartitionKey, Vec<SegmentEntry>> {
        &self.partitions
    }

    /// Return all segment entries for `(project_id, dataset)` whose time range overlaps
    /// `[start_ms, end_ms]` (inclusive). Never inspects any other project's partitions.
    pub fn entries_in_range(
        &self,
        project_id: ProjectId,
        dataset: DatasetKind,
        start_ms: Option<i64>,
        end_ms: Option<i64>,
    ) -> Vec<&SegmentEntry> {
        if let (Some(s), Some(e)) = (start_ms, end_ms)
            && s > e
        {
            return Vec::new();
        }
        let lower_bucket = start_ms
            .map(|s| partition_bucket_start(s, self.partition_ms))
            .unwrap_or(i64::MIN);
        let upper_bucket = end_ms
            .map(|e| partition_bucket_start(e, self.partition_ms))
            .unwrap_or(i64::MAX);
        if lower_bucket > upper_bucket {
            return Vec::new();
        }

        let range_start = SegmentPartitionKey {
            project_id,
            dataset,
            bucket_start_unix_ms: lower_bucket,
        };
        let range_end = SegmentPartitionKey {
            project_id,
            dataset,
            bucket_start_unix_ms: upper_bucket,
        };

        let mut out = Vec::new();
        for (_key, entries) in self.partitions.range(range_start..=range_end) {
            for entry in entries {
                if let Some(s) = start_ms
                    && entry.max_ts_unix_ms < s
                {
                    continue;
                }
                if let Some(e) = end_ms
                    && entry.min_ts_unix_ms > e
                {
                    continue;
                }
                out.push(entry);
            }
        }
        out
    }

    /// Partition, sort, write, and register a batch of [`ExitedJobRecord`]s.
    pub fn append_exited_jobs(
        &mut self,
        store: &dyn BlobStore,
        records: &[ExitedJobRecord],
        created_unix_ms: u64,
    ) -> Result<Vec<SegmentEntry>, BlobError> {
        let mut grouped: BTreeMap<SegmentPartitionKey, Vec<ExitedJobRecord>> = BTreeMap::new();
        for rec in records {
            let key = SegmentPartitionKey {
                project_id: rec.project_id,
                dataset: DatasetKind::ExitedJobs,
                bucket_start_unix_ms: partition_bucket_start(rec.exited_unix_ms, self.partition_ms),
            };
            grouped.entry(key).or_default().push(rec.clone());
        }

        let mut created = Vec::with_capacity(grouped.len());
        for (key, mut batch) in grouped {
            batch.sort_by(|a, b| {
                a.job_id
                    .cmp(&b.job_id)
                    .then_with(|| a.exited_unix_ms.cmp(&b.exited_unix_ms))
            });
            let min_ts = batch
                .iter()
                .map(|r| r.exited_unix_ms)
                .min()
                .unwrap_or(key.bucket_start_unix_ms);
            let max_ts = batch
                .iter()
                .map(|r| r.exited_unix_ms)
                .max()
                .unwrap_or(key.bucket_start_unix_ms);
            let min_job_id = batch.first().map(|r| r.job_id.clone()).unwrap_or_default();
            let max_job_id = batch.last().map(|r| r.job_id.clone()).unwrap_or_default();

            let cols = exited_jobs_to_columns(&batch)?;
            let mut writer = ParquetSegmentWriter::new(exited_jobs_schema(), self.write_options)?
                .with_key_value_metadata(dataset_kv(key));
            writer.append_batch(&cols)?;
            let (blob_id, summary) = writer.write_to_blob_store(store)?;

            let entry = SegmentEntry {
                blob_id,
                byte_len: summary.byte_len,
                row_count: summary.row_count,
                min_ts_unix_ms: min_ts,
                max_ts_unix_ms: max_ts,
                min_job_id,
                max_job_id,
                created_unix_ms,
            };
            self.partitions.entry(key).or_default().push(entry.clone());
            created.push(entry);
        }
        Ok(created)
    }

    /// Partition, sort, write, and register a batch of [`LogChunkRecord`]s.
    pub fn append_log_chunks(
        &mut self,
        store: &dyn BlobStore,
        records: &[LogChunkRecord],
        created_unix_ms: u64,
    ) -> Result<Vec<SegmentEntry>, BlobError> {
        let mut grouped: BTreeMap<SegmentPartitionKey, Vec<LogChunkRecord>> = BTreeMap::new();
        for rec in records {
            let key = SegmentPartitionKey {
                project_id: rec.project_id,
                dataset: DatasetKind::JobLogs,
                bucket_start_unix_ms: partition_bucket_start(
                    rec.timestamp_unix_ms,
                    self.partition_ms,
                ),
            };
            grouped.entry(key).or_default().push(rec.clone());
        }

        let mut created = Vec::with_capacity(grouped.len());
        for (key, mut batch) in grouped {
            batch.sort_by(|a, b| {
                a.job_id
                    .cmp(&b.job_id)
                    .then_with(|| a.timestamp_unix_ms.cmp(&b.timestamp_unix_ms))
                    .then_with(|| a.seq.cmp(&b.seq))
            });
            let min_ts = batch
                .iter()
                .map(|r| r.timestamp_unix_ms)
                .min()
                .unwrap_or(key.bucket_start_unix_ms);
            let max_ts = batch
                .iter()
                .map(|r| r.timestamp_unix_ms)
                .max()
                .unwrap_or(key.bucket_start_unix_ms);
            let min_job_id = batch.first().map(|r| r.job_id.clone()).unwrap_or_default();
            let max_job_id = batch.last().map(|r| r.job_id.clone()).unwrap_or_default();

            let cols = job_logs_to_columns(&batch)?;
            let mut writer = ParquetSegmentWriter::new(job_logs_schema(), self.write_options)?
                .with_key_value_metadata(dataset_kv(key));
            writer.append_batch(&cols)?;
            let (blob_id, summary) = writer.write_to_blob_store(store)?;

            let entry = SegmentEntry {
                blob_id,
                byte_len: summary.byte_len,
                row_count: summary.row_count,
                min_ts_unix_ms: min_ts,
                max_ts_unix_ms: max_ts,
                min_job_id,
                max_job_id,
                created_unix_ms,
            };
            self.partitions.entry(key).or_default().push(entry.clone());
            created.push(entry);
        }
        Ok(created)
    }

    /// Partition, sort, write, and register a batch of [`MetricPointRecord`]s.
    pub fn append_metric_points(
        &mut self,
        store: &dyn BlobStore,
        records: &[MetricPointRecord],
        created_unix_ms: u64,
    ) -> Result<Vec<SegmentEntry>, BlobError> {
        let mut grouped: BTreeMap<SegmentPartitionKey, Vec<MetricPointRecord>> = BTreeMap::new();
        for rec in records {
            let key = SegmentPartitionKey {
                project_id: rec.project_id,
                dataset: DatasetKind::JobMetrics,
                bucket_start_unix_ms: partition_bucket_start(
                    rec.timestamp_unix_ms,
                    self.partition_ms,
                ),
            };
            grouped.entry(key).or_default().push(rec.clone());
        }

        let mut created = Vec::with_capacity(grouped.len());
        for (key, mut batch) in grouped {
            batch.sort_by(|a, b| {
                a.job_id
                    .cmp(&b.job_id)
                    .then_with(|| a.timestamp_unix_ms.cmp(&b.timestamp_unix_ms))
            });
            let min_ts = batch
                .iter()
                .map(|r| r.timestamp_unix_ms)
                .min()
                .unwrap_or(key.bucket_start_unix_ms);
            let max_ts = batch
                .iter()
                .map(|r| r.timestamp_unix_ms)
                .max()
                .unwrap_or(key.bucket_start_unix_ms);
            let min_job_id = batch.first().map(|r| r.job_id.clone()).unwrap_or_default();
            let max_job_id = batch.last().map(|r| r.job_id.clone()).unwrap_or_default();

            let cols = job_metrics_to_columns(&batch)?;
            let mut writer = ParquetSegmentWriter::new(job_metrics_schema(), self.write_options)?
                .with_key_value_metadata(dataset_kv(key));
            writer.append_batch(&cols)?;
            let (blob_id, summary) = writer.write_to_blob_store(store)?;

            let entry = SegmentEntry {
                blob_id,
                byte_len: summary.byte_len,
                row_count: summary.row_count,
                min_ts_unix_ms: min_ts,
                max_ts_unix_ms: max_ts,
                min_job_id,
                max_job_id,
                created_unix_ms,
            };
            self.partitions.entry(key).or_default().push(entry.clone());
            created.push(entry);
        }
        Ok(created)
    }

    /// Partition, sort, write, and register a batch of [`UsageIntervalRecord`]s.
    pub fn append_usage_intervals(
        &mut self,
        store: &dyn BlobStore,
        records: &[UsageIntervalRecord],
        created_unix_ms: u64,
    ) -> Result<Vec<SegmentEntry>, BlobError> {
        let mut grouped: BTreeMap<SegmentPartitionKey, Vec<UsageIntervalRecord>> = BTreeMap::new();
        for rec in records {
            let key = SegmentPartitionKey {
                project_id: rec.project_id,
                dataset: DatasetKind::UsageIntervals,
                bucket_start_unix_ms: partition_bucket_start(rec.start_unix_ms, self.partition_ms),
            };
            grouped.entry(key).or_default().push(rec.clone());
        }

        let mut created = Vec::with_capacity(grouped.len());
        for (key, mut batch) in grouped {
            batch.sort_by(|a, b| {
                a.app_id
                    .cmp(&b.app_id)
                    .then_with(|| a.env.cmp(&b.env))
                    .then_with(|| a.start_unix_ms.cmp(&b.start_unix_ms))
                    .then_with(|| a.job_id.cmp(&b.job_id))
                    .then_with(|| a.attempt.cmp(&b.attempt))
            });
            let min_ts = batch
                .iter()
                .map(|r| r.start_unix_ms)
                .min()
                .unwrap_or(key.bucket_start_unix_ms);
            let max_ts = batch
                .iter()
                .map(|r| r.end_unix_ms.max(r.start_unix_ms))
                .max()
                .unwrap_or(key.bucket_start_unix_ms);
            let min_job_id = batch
                .iter()
                .map(|r| r.job_id.as_str())
                .min()
                .unwrap_or_default()
                .to_owned();
            let max_job_id = batch
                .iter()
                .map(|r| r.job_id.as_str())
                .max()
                .unwrap_or_default()
                .to_owned();

            // Collect sorted distinct tag keys present in this segment as Parquet metadata.
            let mut tag_keys = BTreeSet::new();
            for r in &batch {
                for k in r.tags.keys() {
                    tag_keys.insert(k.as_str());
                }
            }
            let mut kv = dataset_kv(key);
            if !tag_keys.is_empty() {
                let joined: Vec<&str> = tag_keys.into_iter().collect();
                kv.push(KeyValue {
                    key: "rvisor.tag_keys".to_owned(),
                    value: Some(joined.join(",")),
                });
            }

            let cols = usage_intervals_to_columns(&batch)?;
            let mut writer =
                ParquetSegmentWriter::new(usage_intervals_schema(), self.write_options)?
                    .with_key_value_metadata(kv);
            writer.append_batch(&cols)?;
            let (blob_id, summary) = writer.write_to_blob_store(store)?;

            let entry = SegmentEntry {
                blob_id,
                byte_len: summary.byte_len,
                row_count: summary.row_count,
                min_ts_unix_ms: min_ts,
                max_ts_unix_ms: max_ts,
                min_job_id,
                max_job_id,
                created_unix_ms,
            };
            self.partitions.entry(key).or_default().push(entry.clone());
            created.push(entry);
        }
        Ok(created)
    }

    /// Prune all segments of `dataset` whose `max_ts_unix_ms < cutoff_unix_ms` and
    /// return their [`BlobId`]s for retention cleanup.
    pub fn prune_before(&mut self, dataset: DatasetKind, cutoff_unix_ms: i64) -> Vec<BlobId> {
        let mut pruned = Vec::new();
        let mut empty_keys = Vec::new();
        for (key, entries) in &mut self.partitions {
            if key.dataset != dataset {
                continue;
            }
            entries.retain(|e| {
                if e.max_ts_unix_ms < cutoff_unix_ms {
                    pruned.push(e.blob_id);
                    false
                } else {
                    true
                }
            });
            if entries.is_empty() {
                empty_keys.push(*key);
            }
        }
        for key in empty_keys {
            self.partitions.remove(&key);
        }
        pruned
    }

    /// Collect all unique segment [`BlobId`]s currently referenced by this catalog.
    pub fn all_segment_blob_ids(&self) -> Vec<BlobId> {
        let mut set = BTreeSet::new();
        for entries in self.partitions.values() {
            for e in entries {
                set.insert(e.blob_id);
            }
        }
        set.into_iter().collect()
    }

    /// Encode this catalog into its single current binary format (`b"RVSC"`, version `1`).
    pub fn encode(&self) -> Result<Vec<u8>, BlobError> {
        let mut w = BinWriter::with_capacity(256);
        w.put_bytes(&SEGMENT_CATALOG_MAGIC);
        w.put_u16(SEGMENT_CATALOG_VERSION);
        w.put_i64(self.partition_ms);
        let part_count = u32::try_from(self.partitions.len())
            .map_err(|_| BlobError::InvalidFormat("catalog partition count exceeds u32".into()))?;
        w.put_u32(part_count);

        for (key, entries) in &self.partitions {
            w.put_u64(key.project_id);
            w.put_u8(key.dataset as u8);
            w.put_i64(key.bucket_start_unix_ms);
            let entry_count = u32::try_from(entries.len())
                .map_err(|_| BlobError::InvalidFormat("catalog entry count exceeds u32".into()))?;
            w.put_u32(entry_count);

            for e in entries {
                w.put_bytes(&e.blob_id.to_bytes());
                w.put_u64(e.byte_len);
                w.put_u64(e.row_count);
                w.put_i64(e.min_ts_unix_ms);
                w.put_i64(e.max_ts_unix_ms);
                w.put_str_u16(&e.min_job_id)
                    .map_err(|err| BlobError::InvalidFormat(format!("min_job_id: {err}")))?;
                w.put_str_u16(&e.max_job_id)
                    .map_err(|err| BlobError::InvalidFormat(format!("max_job_id: {err}")))?;
                w.put_u64(e.created_unix_ms);
            }
        }

        Ok(w.into_vec())
    }

    /// Decode a [`SegmentCatalog`] from its binary format (`b"RVSC"`, version `1`).
    pub fn decode(bytes: &[u8]) -> Result<Self, BlobError> {
        let mut r = BinReader::new(bytes);
        let magic = r.get_exact::<4>().map_err(|_| BlobError::BufferTooShort {
            expected: 4,
            actual: bytes.len(),
        })?;
        if magic != SEGMENT_CATALOG_MAGIC {
            return Err(BlobError::InvalidMagic {
                expected: SEGMENT_CATALOG_MAGIC,
                actual: magic,
            });
        }
        let version = r
            .get_u16()
            .map_err(|e| BlobError::InvalidFormat(format!("catalog version: {e}")))?;
        if version != SEGMENT_CATALOG_VERSION {
            return Err(BlobError::UnsupportedVersion {
                kind: "segment_catalog",
                version,
            });
        }
        let partition_ms = r
            .get_i64()
            .map_err(|e| BlobError::InvalidFormat(format!("catalog partition_ms: {e}")))?;
        if partition_ms <= 0 {
            return Err(BlobError::InvalidFormat(format!(
                "catalog partition_ms must be positive, got {partition_ms}"
            )));
        }
        let part_count = r
            .get_u32()
            .map_err(|e| BlobError::InvalidFormat(format!("catalog part_count: {e}")))?
            as usize;
        if part_count > MAX_CATALOG_PARTITIONS {
            return Err(BlobError::InvalidFormat(format!(
                "catalog partition count {part_count} exceeds max {MAX_CATALOG_PARTITIONS}"
            )));
        }

        let mut partitions = BTreeMap::new();
        for _ in 0..part_count {
            let project_id = r
                .get_u64()
                .map_err(|e| BlobError::InvalidFormat(format!("catalog project_id: {e}")))?;
            let dataset = DatasetKind::from_u8(
                r.get_u8()
                    .map_err(|e| BlobError::InvalidFormat(format!("catalog dataset: {e}")))?,
            )?;
            let bucket_start_unix_ms = r
                .get_i64()
                .map_err(|e| BlobError::InvalidFormat(format!("catalog bucket_start: {e}")))?;
            let entry_count = r
                .get_u32()
                .map_err(|e| BlobError::InvalidFormat(format!("catalog entry_count: {e}")))?
                as usize;
            if entry_count > MAX_CATALOG_ENTRIES_PER_PARTITION {
                return Err(BlobError::InvalidFormat(format!(
                    "catalog entry count {entry_count} exceeds max {MAX_CATALOG_ENTRIES_PER_PARTITION}"
                )));
            }
            if entry_count > r.remaining() / MIN_SEGMENT_ENTRY_BYTES {
                return Err(BlobError::BufferTooShort {
                    expected: entry_count.saturating_mul(MIN_SEGMENT_ENTRY_BYTES),
                    actual: r.remaining(),
                });
            }

            let mut entries = Vec::with_capacity(entry_count);
            for _ in 0..entry_count {
                let id_bytes = r
                    .get_exact::<{ BlobId::WIRE_LEN }>()
                    .map_err(|e| BlobError::InvalidFormat(format!("catalog blob_id: {e}")))?;
                let blob_id = BlobId::from_bytes(id_bytes);
                let byte_len = r
                    .get_u64()
                    .map_err(|e| BlobError::InvalidFormat(format!("catalog byte_len: {e}")))?;
                let row_count = r
                    .get_u64()
                    .map_err(|e| BlobError::InvalidFormat(format!("catalog row_count: {e}")))?;
                let min_ts_unix_ms = r
                    .get_i64()
                    .map_err(|e| BlobError::InvalidFormat(format!("catalog min_ts: {e}")))?;
                let max_ts_unix_ms = r
                    .get_i64()
                    .map_err(|e| BlobError::InvalidFormat(format!("catalog max_ts: {e}")))?;
                let min_job_id = r
                    .get_str_u16(MAX_JOB_ID_BYTES)
                    .map_err(|e| BlobError::InvalidFormat(format!("catalog min_job_id: {e}")))?
                    .to_owned();
                let max_job_id = r
                    .get_str_u16(MAX_JOB_ID_BYTES)
                    .map_err(|e| BlobError::InvalidFormat(format!("catalog max_job_id: {e}")))?
                    .to_owned();
                let created_unix_ms = r
                    .get_u64()
                    .map_err(|e| BlobError::InvalidFormat(format!("catalog created_ms: {e}")))?;
                entries.push(SegmentEntry {
                    blob_id,
                    byte_len,
                    row_count,
                    min_ts_unix_ms,
                    max_ts_unix_ms,
                    min_job_id,
                    max_job_id,
                    created_unix_ms,
                });
            }

            let key = SegmentPartitionKey {
                project_id,
                dataset,
                bucket_start_unix_ms,
            };
            partitions.insert(key, entries);
        }

        r.finish_exact()
            .map_err(|e| BlobError::InvalidFormat(format!("catalog trailing bytes: {e}")))?;

        Ok(Self {
            partition_ms,
            write_options: SegmentWriteOptions::default(),
            partitions,
        })
    }

    /// Persist this catalog into `store` as an [`IndexEnvelope`] (`IndexKind::Manifest`)
    /// whose `refs` list roots every active segment [`BlobId`] for GC.
    pub fn store_to(&self, store: &dyn BlobStore) -> Result<BlobId, BlobError> {
        let payload = self.encode()?;
        let refs = self.all_segment_blob_ids();
        let env = IndexEnvelope::new(IndexKind::Manifest, refs, payload);
        let (id, _meta) = store.put_index(&env)?;
        Ok(id)
    }

    /// Load and verify a persisted [`SegmentCatalog`] from `store`.
    pub fn load_from(store: &dyn BlobStore, catalog_id: BlobId) -> Result<Self, BlobError> {
        let env = store.get_index(&catalog_id)?;
        if env.kind != IndexKind::Manifest {
            return Err(BlobError::InvalidFormat(format!(
                "expected IndexKind::Manifest for segment catalog, got {:?}",
                env.kind
            )));
        }
        Self::decode(&env.payload)
    }
}

fn dataset_kv(key: SegmentPartitionKey) -> Vec<KeyValue> {
    vec![
        KeyValue {
            key: "rvisor.dataset".to_owned(),
            value: Some(key.dataset.as_str().to_owned()),
        },
        KeyValue {
            key: "rvisor.project_id".to_owned(),
            value: Some(key.project_id.to_string()),
        },
        KeyValue {
            key: "rvisor.bucket_start_unix_ms".to_owned(),
            value: Some(key.bucket_start_unix_ms.to_string()),
        },
    ]
}
