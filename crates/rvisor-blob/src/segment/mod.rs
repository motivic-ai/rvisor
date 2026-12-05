//! Per-project time-partitioned standard Apache Parquet (`PAR1`) history segments,
//! ranged reader, catalog, and scoped query engine (`#1636`, `#1669`, `#1571`).

pub mod encoding;
pub mod partition;
pub mod query;
pub mod reader;
pub mod schemas;
pub mod thrift;
pub mod writer;

#[cfg(test)]
mod tests;

pub use encoding::{ColumnType, CompressionCodec, IntEncoding};
pub use partition::{
    DEFAULT_PARTITION_MS, SEGMENT_CATALOG_MAGIC, SEGMENT_CATALOG_VERSION, SegmentCatalog,
    SegmentEntry, SegmentPartitionKey, dedup_usage_intervals, partition_bucket_start,
};
pub use query::{
    AppUsageHourlyReport, HourlyUsageBucket, JobTagSearchPage, QueryScope, TaggedJobSummary,
    UsageTotals, query_app_usage_hourly, query_exited_job, query_job_logs, query_job_metrics,
    query_jobs_by_tags,
};
pub use reader::{ColumnPredicate, ParquetSegmentReader, ReadStats, RowGroupBatch};
pub use schemas::{
    DatasetKind, ExitedJobRecord, LogChunkRecord, MAX_TAG_KEY_BYTES, MAX_TAG_VALUE_BYTES,
    MAX_TAGS_PER_JOB, MetricPointRecord, ProjectId, UsageIntervalRecord, decode_tags_json,
    encode_tags_json, exited_jobs_schema, job_logs_schema, job_metrics_schema,
    usage_intervals_schema, validate_tags,
};
pub use writer::{
    ColumnSpec, ColumnValues, DEFAULT_MAX_SEGMENT_BYTES, DEFAULT_ROW_GROUP_ROWS, PARQUET_MAGIC,
    ParquetSegmentWriter, SegmentBlobSummary, SegmentWriteOptions,
};
