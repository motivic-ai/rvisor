//! Typed domain schemas for per-project history segments (`#1636`, `#1669`, `#1571`).
//!
//! Covers exited job history, job log chunks, job metric points, and billing/usage
//! intervals, with canonical deterministic JSON tag encoding and bounded tag validation.

use std::collections::BTreeMap;

use rvisor_common::json::{Map, Value, as_object, parse_str, to_string};

use crate::error::BlobError;
use crate::segment::writer::{ColumnSpec, ColumnValues};

/// Project / tenant identifier scoping every history partition and query.
pub type ProjectId = u64;

/// Maximum number of tags permitted on a single job / usage record.
pub const MAX_TAGS_PER_JOB: usize = 32;

/// Maximum UTF-8 byte length of a tag key.
pub const MAX_TAG_KEY_BYTES: usize = 64;

/// Maximum UTF-8 byte length of a tag value.
pub const MAX_TAG_VALUE_BYTES: usize = 256;

/// Maximum byte length accepted when parsing a serialized `tags_json` string.
const MAX_TAGS_JSON_BYTES: usize = 32 * 1024;

/// History dataset stored in time-partitioned Parquet segments.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(u8)]
pub enum DatasetKind {
    ExitedJobs = 1,
    JobLogs = 2,
    JobMetrics = 3,
    UsageIntervals = 4,
}

impl DatasetKind {
    pub const fn from_u8(v: u8) -> Result<Self, BlobError> {
        match v {
            1 => Ok(Self::ExitedJobs),
            2 => Ok(Self::JobLogs),
            3 => Ok(Self::JobMetrics),
            4 => Ok(Self::UsageIntervals),
            other => Err(BlobError::InvalidDiscriminant {
                field: "segment_catalog.dataset",
                value: other as u64,
            }),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExitedJobs => "exited_jobs",
            Self::JobLogs => "job_logs",
            Self::JobMetrics => "job_metrics",
            Self::UsageIntervals => "usage_intervals",
        }
    }
}

/// Exited job summary record (`#1636`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExitedJobRecord {
    pub project_id: ProjectId,
    pub job_id: String,
    pub env: String,
    pub app_id: String,
    pub kind: String,
    pub exit_code: i64,
    pub exit_reason: String,
    pub started_unix_ms: i64,
    pub exited_unix_ms: i64,
    pub tags_json: String,
}

/// Job log stream chunk record (`#1669`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogChunkRecord {
    pub project_id: ProjectId,
    pub job_id: String,
    /// `1` = stdout, `2` = stderr.
    pub stream: i64,
    pub seq: i64,
    pub timestamp_unix_ms: i64,
    pub payload: Vec<u8>,
}

/// Job resource metric sample record (`#1669`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetricPointRecord {
    pub project_id: ProjectId,
    pub job_id: String,
    pub timestamp_unix_ms: i64,
    pub cpu_usage_usec: i64,
    pub mem_current_bytes: i64,
    pub mem_limit_bytes: i64,
}

/// Job usage / billing interval record (`#1571`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UsageIntervalRecord {
    pub project_id: ProjectId,
    pub env: String,
    pub app_id: String,
    pub release_id: String,
    pub job_id: String,
    pub attempt: i64,
    pub start_unix_ms: i64,
    pub end_unix_ms: i64,
    pub alloc_cpu_millis: i64,
    pub alloc_mem_mib: i64,
    pub obs_cpu_usec: i64,
    pub obs_mem_mib_sec: i64,
    pub tags: BTreeMap<String, String>,
}

/// Validate tag cardinality and key/value byte limits.
pub fn validate_tags(tags: &BTreeMap<String, String>) -> Result<(), BlobError> {
    if tags.len() > MAX_TAGS_PER_JOB {
        return Err(BlobError::InvalidFormat(format!(
            "tag count {} exceeds max {MAX_TAGS_PER_JOB}",
            tags.len()
        )));
    }
    for (k, v) in tags {
        if k.is_empty() {
            return Err(BlobError::InvalidFormat("tag key must not be empty".into()));
        }
        if k.len() > MAX_TAG_KEY_BYTES {
            return Err(BlobError::InvalidFormat(format!(
                "tag key {k:?} length {} exceeds max {MAX_TAG_KEY_BYTES}",
                k.len()
            )));
        }
        if v.len() > MAX_TAG_VALUE_BYTES {
            return Err(BlobError::InvalidFormat(format!(
                "tag value for {k:?} length {} exceeds max {MAX_TAG_VALUE_BYTES}",
                v.len()
            )));
        }
    }
    Ok(())
}

/// Encode `tags` into a canonical deterministic JSON object string after validation.
pub fn encode_tags_json(tags: &BTreeMap<String, String>) -> Result<String, BlobError> {
    validate_tags(tags)?;
    let mut map = Map::new();
    for (k, v) in tags {
        map.insert(k.clone(), Value::String(v.clone()));
    }
    Ok(to_string(&Value::Object(map)))
}

/// Decode a JSON object string into a validated `BTreeMap<String, String>`.
pub fn decode_tags_json(raw: &str) -> Result<BTreeMap<String, String>, BlobError> {
    if raw.is_empty() {
        return Ok(BTreeMap::new());
    }
    let val = parse_str(raw, MAX_TAGS_JSON_BYTES)
        .map_err(|e| BlobError::InvalidFormat(format!("invalid tags_json: {e}")))?;
    let obj = as_object(&val)
        .map_err(|e| BlobError::InvalidFormat(format!("tags_json must be an object: {e}")))?;
    let mut out = BTreeMap::new();
    for (k, v) in obj {
        let s = v.as_str().ok_or_else(|| {
            BlobError::InvalidFormat(format!("tag value for {k:?} must be a string"))
        })?;
        out.insert(k.clone(), s.to_owned());
    }
    validate_tags(&out)?;
    Ok(out)
}

/// Parquet schema for [`ExitedJobRecord`].
pub fn exited_jobs_schema() -> Vec<ColumnSpec> {
    vec![
        ColumnSpec::i64("project_id"),
        ColumnSpec::utf8("job_id"),
        ColumnSpec::utf8("env"),
        ColumnSpec::utf8("app_id"),
        ColumnSpec::utf8("kind"),
        ColumnSpec::i64("exit_code"),
        ColumnSpec::utf8("exit_reason"),
        ColumnSpec::i64("started_unix_ms"),
        ColumnSpec::i64("exited_unix_ms"),
        ColumnSpec::utf8("tags_json"),
    ]
}

/// Parquet schema for [`LogChunkRecord`].
pub fn job_logs_schema() -> Vec<ColumnSpec> {
    vec![
        ColumnSpec::i64("project_id"),
        ColumnSpec::utf8("job_id"),
        ColumnSpec::i64("stream"),
        ColumnSpec::i64("seq"),
        ColumnSpec::i64("timestamp_unix_ms"),
        ColumnSpec::bytes("payload"),
    ]
}

/// Parquet schema for [`MetricPointRecord`].
pub fn job_metrics_schema() -> Vec<ColumnSpec> {
    vec![
        ColumnSpec::i64("project_id"),
        ColumnSpec::utf8("job_id"),
        ColumnSpec::i64("timestamp_unix_ms"),
        ColumnSpec::i64("cpu_usage_usec"),
        ColumnSpec::i64("mem_current_bytes"),
        ColumnSpec::i64("mem_limit_bytes"),
    ]
}

/// Parquet schema for [`UsageIntervalRecord`].
pub fn usage_intervals_schema() -> Vec<ColumnSpec> {
    vec![
        ColumnSpec::i64("project_id"),
        ColumnSpec::utf8("env"),
        ColumnSpec::utf8("app_id"),
        ColumnSpec::utf8("release_id"),
        ColumnSpec::utf8("job_id"),
        ColumnSpec::i64("attempt"),
        ColumnSpec::i64("start_unix_ms"),
        ColumnSpec::i64("end_unix_ms"),
        ColumnSpec::i64("alloc_cpu_millis"),
        ColumnSpec::i64("alloc_mem_mib"),
        ColumnSpec::i64("obs_cpu_usec"),
        ColumnSpec::i64("obs_mem_mib_sec"),
        ColumnSpec::utf8("tags_json"),
    ]
}

/// Convert [`ExitedJobRecord`] slice into columnar buffers matching [`exited_jobs_schema`].
pub fn exited_jobs_to_columns(records: &[ExitedJobRecord]) -> Result<Vec<ColumnValues>, BlobError> {
    let n = records.len();
    let mut project_id = Vec::with_capacity(n);
    let mut job_id = Vec::with_capacity(n);
    let mut env = Vec::with_capacity(n);
    let mut app_id = Vec::with_capacity(n);
    let mut kind = Vec::with_capacity(n);
    let mut exit_code = Vec::with_capacity(n);
    let mut exit_reason = Vec::with_capacity(n);
    let mut started_unix_ms = Vec::with_capacity(n);
    let mut exited_unix_ms = Vec::with_capacity(n);
    let mut tags_json = Vec::with_capacity(n);

    for r in records {
        project_id.push(project_id_to_i64(r.project_id)?);
        job_id.push(r.job_id.as_bytes().to_vec());
        env.push(r.env.as_bytes().to_vec());
        app_id.push(r.app_id.as_bytes().to_vec());
        kind.push(r.kind.as_bytes().to_vec());
        exit_code.push(r.exit_code);
        exit_reason.push(r.exit_reason.as_bytes().to_vec());
        started_unix_ms.push(r.started_unix_ms);
        exited_unix_ms.push(r.exited_unix_ms);
        tags_json.push(r.tags_json.as_bytes().to_vec());
    }

    Ok(vec![
        ColumnValues::Int64(project_id),
        ColumnValues::ByteArray(job_id),
        ColumnValues::ByteArray(env),
        ColumnValues::ByteArray(app_id),
        ColumnValues::ByteArray(kind),
        ColumnValues::Int64(exit_code),
        ColumnValues::ByteArray(exit_reason),
        ColumnValues::Int64(started_unix_ms),
        ColumnValues::Int64(exited_unix_ms),
        ColumnValues::ByteArray(tags_json),
    ])
}

/// Convert [`LogChunkRecord`] slice into columnar buffers matching [`job_logs_schema`].
pub fn job_logs_to_columns(records: &[LogChunkRecord]) -> Result<Vec<ColumnValues>, BlobError> {
    let n = records.len();
    let mut project_id = Vec::with_capacity(n);
    let mut job_id = Vec::with_capacity(n);
    let mut stream = Vec::with_capacity(n);
    let mut seq = Vec::with_capacity(n);
    let mut timestamp_unix_ms = Vec::with_capacity(n);
    let mut payload = Vec::with_capacity(n);

    for r in records {
        project_id.push(project_id_to_i64(r.project_id)?);
        job_id.push(r.job_id.as_bytes().to_vec());
        stream.push(r.stream);
        seq.push(r.seq);
        timestamp_unix_ms.push(r.timestamp_unix_ms);
        payload.push(r.payload.clone());
    }

    Ok(vec![
        ColumnValues::Int64(project_id),
        ColumnValues::ByteArray(job_id),
        ColumnValues::Int64(stream),
        ColumnValues::Int64(seq),
        ColumnValues::Int64(timestamp_unix_ms),
        ColumnValues::ByteArray(payload),
    ])
}

/// Convert [`MetricPointRecord`] slice into columnar buffers matching [`job_metrics_schema`].
pub fn job_metrics_to_columns(
    records: &[MetricPointRecord],
) -> Result<Vec<ColumnValues>, BlobError> {
    let n = records.len();
    let mut project_id = Vec::with_capacity(n);
    let mut job_id = Vec::with_capacity(n);
    let mut timestamp_unix_ms = Vec::with_capacity(n);
    let mut cpu_usage_usec = Vec::with_capacity(n);
    let mut mem_current_bytes = Vec::with_capacity(n);
    let mut mem_limit_bytes = Vec::with_capacity(n);

    for r in records {
        project_id.push(project_id_to_i64(r.project_id)?);
        job_id.push(r.job_id.as_bytes().to_vec());
        timestamp_unix_ms.push(r.timestamp_unix_ms);
        cpu_usage_usec.push(r.cpu_usage_usec);
        mem_current_bytes.push(r.mem_current_bytes);
        mem_limit_bytes.push(r.mem_limit_bytes);
    }

    Ok(vec![
        ColumnValues::Int64(project_id),
        ColumnValues::ByteArray(job_id),
        ColumnValues::Int64(timestamp_unix_ms),
        ColumnValues::Int64(cpu_usage_usec),
        ColumnValues::Int64(mem_current_bytes),
        ColumnValues::Int64(mem_limit_bytes),
    ])
}

/// Convert [`UsageIntervalRecord`] slice into columnar buffers matching [`usage_intervals_schema`].
pub fn usage_intervals_to_columns(
    records: &[UsageIntervalRecord],
) -> Result<Vec<ColumnValues>, BlobError> {
    let n = records.len();
    let mut project_id = Vec::with_capacity(n);
    let mut env = Vec::with_capacity(n);
    let mut app_id = Vec::with_capacity(n);
    let mut release_id = Vec::with_capacity(n);
    let mut job_id = Vec::with_capacity(n);
    let mut attempt = Vec::with_capacity(n);
    let mut start_unix_ms = Vec::with_capacity(n);
    let mut end_unix_ms = Vec::with_capacity(n);
    let mut alloc_cpu_millis = Vec::with_capacity(n);
    let mut alloc_mem_mib = Vec::with_capacity(n);
    let mut obs_cpu_usec = Vec::with_capacity(n);
    let mut obs_mem_mib_sec = Vec::with_capacity(n);
    let mut tags_json = Vec::with_capacity(n);

    for r in records {
        project_id.push(project_id_to_i64(r.project_id)?);
        env.push(r.env.as_bytes().to_vec());
        app_id.push(r.app_id.as_bytes().to_vec());
        release_id.push(r.release_id.as_bytes().to_vec());
        job_id.push(r.job_id.as_bytes().to_vec());
        attempt.push(r.attempt);
        start_unix_ms.push(r.start_unix_ms);
        end_unix_ms.push(r.end_unix_ms);
        alloc_cpu_millis.push(r.alloc_cpu_millis);
        alloc_mem_mib.push(r.alloc_mem_mib);
        obs_cpu_usec.push(r.obs_cpu_usec);
        obs_mem_mib_sec.push(r.obs_mem_mib_sec);
        tags_json.push(encode_tags_json(&r.tags)?.into_bytes());
    }

    Ok(vec![
        ColumnValues::Int64(project_id),
        ColumnValues::ByteArray(env),
        ColumnValues::ByteArray(app_id),
        ColumnValues::ByteArray(release_id),
        ColumnValues::ByteArray(job_id),
        ColumnValues::Int64(attempt),
        ColumnValues::Int64(start_unix_ms),
        ColumnValues::Int64(end_unix_ms),
        ColumnValues::Int64(alloc_cpu_millis),
        ColumnValues::Int64(alloc_mem_mib),
        ColumnValues::Int64(obs_cpu_usec),
        ColumnValues::Int64(obs_mem_mib_sec),
        ColumnValues::ByteArray(tags_json),
    ])
}

pub(crate) fn project_id_to_i64(project_id: ProjectId) -> Result<i64, BlobError> {
    i64::try_from(project_id).map_err(|_| {
        BlobError::InvalidFormat(format!("project_id {project_id} exceeds signed i64 range"))
    })
}

pub(crate) fn utf8_from_bytes(bytes: &[u8], col: &str) -> Result<String, BlobError> {
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| BlobError::InvalidFormat(format!("invalid UTF-8 in parquet column {col:?}")))
}
