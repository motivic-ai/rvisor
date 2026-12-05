#![forbid(unsafe_code)]

//! API-layer Bring-Your-Own-Bucket (BYOB) cloud bucket mount descriptors, validation,
//! parsing, and per-sandbox metadata registry (`CloudBucketMount`, Wave 2B #2898).

pub mod parse;

#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;

use rvisor_blob::{BucketProvider, BucketUri};
use rvisor_protocol::{JobId, JobRuntime};

use crate::json::{JsonObject, JsonValue};

/// Maximum number of cloud bucket mounts permitted on a single sandbox.
pub const MAX_BUCKET_MOUNTS_PER_SANDBOX: usize = 16;

/// Maximum byte length of a guest mount path (`PATH_MAX`).
pub const MAX_MOUNT_PATH_BYTES: usize = 4096;

/// Maximum byte length of a tenant credential secret name.
pub const MAX_SECRET_NAME_LEN: usize = 128;

/// Validated, credential-free cloud bucket mount descriptor attached to a sandbox.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApiCloudBucketMount {
    /// Normalized absolute guest mount path (e.g. `"/data"`).
    pub mount_path: String,
    /// Canonical bucket URI (`s3://<bucket>[/<prefix>]`, `r2://...`, `gs://...`).
    pub uri: String,
    /// Parsed cloud storage provider (`S3`, `R2`, or `Gcs`).
    pub provider: BucketProvider,
    /// Validated bucket name.
    pub bucket: String,
    /// Validated key prefix within `bucket` (empty string means whole bucket).
    pub prefix: String,
    /// `true` for V1 read-only mount; `false` for V2 read-write mount.
    pub read_only: bool,
    /// Optional tenant secret name referencing out-of-guest signing credentials.
    pub secret_name: Option<String>,
    /// Optional explicit S3-compatible endpoint URL.
    pub endpoint: Option<String>,
    /// Optional explicit SigV4 signing region.
    pub region: Option<String>,
}

impl ApiCloudBucketMount {
    /// Construct and validate an [`ApiCloudBucketMount`] from raw API fields.
    pub fn from_raw(
        mount_path: &str,
        uri: &str,
        read_only: bool,
        secret_name: Option<&str>,
        endpoint: Option<&str>,
        region: Option<&str>,
    ) -> Result<Self, String> {
        let mount_path = validate_mount_path(mount_path)?;
        let parsed_uri =
            BucketUri::parse(uri).map_err(|err| format!("invalid bucket mount `uri`: {err}"))?;
        let secret_name = secret_name.map(validate_secret_name).transpose()?;
        let endpoint = endpoint.map(validate_endpoint).transpose()?;
        let region = region.map(validate_region).transpose()?;

        Ok(Self {
            mount_path,
            uri: parsed_uri.to_string(),
            provider: parsed_uri.provider,
            bucket: parsed_uri.bucket,
            prefix: parsed_uri.prefix,
            read_only,
            secret_name,
            endpoint,
            region,
        })
    }

    /// Serialize this mount descriptor for `GET /v1/sandboxes/<id>` (never includes credentials).
    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "mount_path".into(),
            JsonValue::from(self.mount_path.as_str()),
        );
        obj.insert("uri".into(), JsonValue::from(self.uri.as_str()));
        obj.insert("provider".into(), JsonValue::from(self.provider.scheme()));
        obj.insert("bucket".into(), JsonValue::from(self.bucket.as_str()));
        obj.insert("prefix".into(), JsonValue::from(self.prefix.as_str()));
        obj.insert("read_only".into(), JsonValue::from(self.read_only));
        if let Some(ref secret) = self.secret_name {
            obj.insert("secret_name".into(), JsonValue::from(secret.as_str()));
        }
        if let Some(ref endpoint) = self.endpoint {
            obj.insert("endpoint".into(), JsonValue::from(endpoint.as_str()));
        }
        if let Some(ref region) = self.region {
            obj.insert("region".into(), JsonValue::from(region.as_str()));
        }
        JsonValue::Object(obj)
    }

    /// Convert this validated, credential-free API descriptor into a [`rvisor_blob::BucketMountSpec`]
    /// suitable for encoding into [`rvisor_blob::ColdBootOptions::bucket_mounts`].
    pub fn to_spec(&self) -> rvisor_blob::BucketMountSpec {
        rvisor_blob::BucketMountSpec {
            mount_path: self.mount_path.clone(),
            uri: self.uri.clone(),
            read_only: self.read_only,
            secret_name: self.secret_name.clone(),
            endpoint: self.endpoint.clone(),
            region: self.region.clone(),
        }
    }
}

/// Lightweight in-memory registry mapping live `JobId`s to their validated
/// [`ApiCloudBucketMount`] descriptors for `GET /v1/sandboxes/<id>`.
#[derive(Debug, Default)]
pub struct BucketMountRegistry {
    by_job: Mutex<HashMap<JobId, Vec<ApiCloudBucketMount>>>,
}

impl BucketMountRegistry {
    /// Create an empty [`BucketMountRegistry`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Record validated bucket mount descriptors for `job_id`.
    pub fn insert(&self, job_id: JobId, mounts: Vec<ApiCloudBucketMount>) {
        let mut guard = self.by_job.lock().unwrap_or_else(|e| e.into_inner());
        if mounts.is_empty() {
            guard.remove(&job_id);
        } else {
            guard.insert(job_id, mounts);
        }
    }

    /// Return the bucket mount descriptors recorded for `job_id` (empty if none).
    pub fn get(&self, job_id: JobId) -> Vec<ApiCloudBucketMount> {
        self.by_job
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&job_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Remove any recorded bucket mount descriptors for `job_id` (called on delete/exit).
    pub fn remove(&self, job_id: JobId) {
        self.by_job
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&job_id);
    }

    /// Number of sandboxes currently tracked with bucket mounts.
    pub fn len(&self) -> usize {
        self.by_job.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Returns `true` when no sandboxes have recorded bucket mounts.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Validate and normalize an absolute guest mount path.
pub fn validate_mount_path(path: &str) -> Result<String, String> {
    if path.is_empty() {
        return Err("bucket mount path must not be empty".to_owned());
    }
    if path.len() > MAX_MOUNT_PATH_BYTES {
        return Err(format!(
            "bucket mount path length {} exceeds maximum {MAX_MOUNT_PATH_BYTES} bytes",
            path.len()
        ));
    }
    if !path.starts_with('/') {
        return Err(format!(
            "bucket mount path {path:?} must be absolute (start with '/')"
        ));
    }
    if path.contains('\0') || path.contains('\\') || path.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(format!(
            "bucket mount path {path:?} contains forbidden NUL, backslash, or control character"
        ));
    }
    if path == "/" {
        return Err("bucket mount path must not be root '/'".to_owned());
    }
    if path.ends_with("//") {
        return Err(format!(
            "bucket mount path {path:?} contains empty path segment"
        ));
    }
    let normalized = path.strip_suffix('/').unwrap_or(path);
    if normalized.is_empty() {
        return Err("bucket mount path must not be root '/'".to_owned());
    }
    for seg in normalized[1..].split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(format!(
                "bucket mount path {path:?} contains forbidden segment {seg:?}"
            ));
        }
    }
    Ok(normalized.to_owned())
}

/// Validate a tenant secret name referenced by a cloud bucket mount.
pub fn validate_secret_name(raw: &str) -> Result<String, String> {
    let ok = !raw.is_empty()
        && raw.len() <= MAX_SECRET_NAME_LEN
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b));
    if !ok {
        return Err(format!(
            "invalid bucket mount secret name {raw:?}: expected 1..={MAX_SECRET_NAME_LEN} of [A-Za-z0-9._:/-]"
        ));
    }
    Ok(raw.to_owned())
}

/// Validate an explicit HTTP/HTTPS S3-compatible endpoint URL.
pub fn validate_endpoint(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .ok_or_else(|| {
            format!("invalid bucket mount `endpoint` {raw:?}: must start with http:// or https://")
        })?;
    if rest.is_empty()
        || rest.starts_with('/')
        || trimmed
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7F || b == b'?' || b == b'#')
    {
        return Err(format!(
            "invalid bucket mount `endpoint` {raw:?}: malformed host or forbidden character"
        ));
    }
    Ok(trimmed.to_owned())
}

/// Validate an explicit SigV4 signing region string.
pub fn validate_region(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(format!("invalid bucket mount `region` {raw:?}"));
    }
    Ok(trimmed.to_owned())
}

/// Validate cross-mount invariants and runtime compatibility for a sandbox's bucket mounts.
pub fn validate_bucket_mounts(
    mounts: &[ApiCloudBucketMount],
    runtime: JobRuntime,
) -> Result<(), String> {
    if mounts.is_empty() {
        return Ok(());
    }
    if runtime != JobRuntime::Rvisor {
        let rt = match runtime {
            JobRuntime::Rvisor => "rvisor",
            JobRuntime::Bare => "bare",
            JobRuntime::Vivid => "vivid",
        };
        return Err(format!(
            "runtime `{rt}` does not support cloud bucket mounts"
        ));
    }
    if mounts.len() > MAX_BUCKET_MOUNTS_PER_SANDBOX {
        return Err(format!(
            "sandbox specifies {} bucket mounts, exceeding maximum {MAX_BUCKET_MOUNTS_PER_SANDBOX}",
            mounts.len()
        ));
    }
    let mut seen = BTreeSet::new();
    for m in mounts {
        if !seen.insert(m.mount_path.as_str()) {
            return Err(format!("duplicate bucket mount path {:?}", m.mount_path));
        }
    }
    Ok(())
}
