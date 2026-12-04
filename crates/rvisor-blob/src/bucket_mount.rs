//! Cloud bucket mount URI parsing, provider defaults, listing types, and multipart upload
//! configuration for Bring-Your-Own-Bucket (BYOB) mounts across S3, Cloudflare R2, and GCS.

use std::fmt;

use crate::error::BlobError;
use crate::external::{BucketMountGrant, normalize_and_validate_prefix};
use crate::s3::{ParsedEndpoint, validate_bucket_name};
use crate::sigv4::S3Credentials;

/// Minimum S3/R2/GCS multipart upload part size (5 MiB).
pub const MIN_MULTIPART_PART_SIZE: usize = 5 * 1024 * 1024;

/// Default multipart upload part size (8 MiB).
pub const DEFAULT_MULTIPART_PART_SIZE: usize = 8 * 1024 * 1024;

/// Default object size threshold above which uploads switch from single `PUT` to multipart (8 MiB).
pub const DEFAULT_MULTIPART_THRESHOLD: u64 = 8 * 1024 * 1024;

/// Maximum number of parts allowed by S3-compatible multipart uploads.
pub const MAX_MULTIPART_PARTS: u32 = 10_000;

/// Supported S3-compatible cloud object storage providers for bucket mounts.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum BucketProvider {
    /// Amazon S3 (`s3://`).
    S3,
    /// Cloudflare R2 (`r2://`).
    R2,
    /// Google Cloud Storage S3-compatible XML/HMAC API (`gs://`).
    Gcs,
}

impl BucketProvider {
    /// Canonical URI scheme string (without `://`).
    pub const fn scheme(self) -> &'static str {
        match self {
            Self::S3 => "s3",
            Self::R2 => "r2",
            Self::Gcs => "gs",
        }
    }

    /// Parse a provider from a URI scheme (`"s3"`, `"r2"`, or `"gs"`, case-insensitive).
    pub fn from_scheme(scheme: &str) -> Result<Self, BlobError> {
        if scheme.eq_ignore_ascii_case("s3") {
            Ok(Self::S3)
        } else if scheme.eq_ignore_ascii_case("r2") {
            Ok(Self::R2)
        } else if scheme.eq_ignore_ascii_case("gs") {
            Ok(Self::Gcs)
        } else {
            Err(BlobError::InvalidConfig(format!(
                "unsupported bucket URI scheme {scheme:?}: expected s3://, r2://, or gs://"
            )))
        }
    }
}

impl fmt::Display for BucketProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.scheme())
    }
}

/// Parsed cloud bucket mount URI (`s3://<bucket>[/<prefix>]`, `r2://<bucket>[/<prefix>]`,
/// `gs://<bucket>[/<prefix>]`).
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct BucketUri {
    /// Cloud storage provider identified by the URI scheme.
    pub provider: BucketProvider,
    /// Validated bucket name.
    pub bucket: String,
    /// Validated key prefix within `bucket` (empty string grants whole-bucket access).
    pub prefix: String,
}

impl BucketUri {
    /// Parse and validate a cloud bucket URI (`s3://`, `r2://`, or `gs://`).
    pub fn parse(uri: &str) -> Result<Self, BlobError> {
        let trimmed = uri.trim();
        let Some((scheme, rest)) = trimmed.split_once("://") else {
            return Err(BlobError::InvalidConfig(format!(
                "bucket URI {uri:?} must start with s3://, r2://, or gs://"
            )));
        };
        let provider = BucketProvider::from_scheme(scheme)?;
        let (bucket, raw_prefix) = match rest.split_once('/') {
            Some((b, p)) => (b, p),
            None => (rest, ""),
        };
        validate_bucket_name(bucket)?;

        if raw_prefix.starts_with('/') {
            return Err(BlobError::InvalidConfig(format!(
                "bucket URI {uri:?} contains empty path segment after bucket name"
            )));
        }
        let prefix = normalize_and_validate_prefix(raw_prefix)?;

        Ok(Self {
            provider,
            bucket: bucket.to_owned(),
            prefix,
        })
    }

    /// Default SigV4 signing region for this provider.
    pub const fn default_region(&self) -> &'static str {
        match self.provider {
            BucketProvider::S3 => "us-east-1",
            BucketProvider::R2 | BucketProvider::Gcs => "auto",
        }
    }

    /// Derive the provider's default HTTPS S3-compatible endpoint URL.
    pub fn default_endpoint(
        &self,
        region: &str,
        r2_account_id: Option<&str>,
    ) -> Result<String, BlobError> {
        match self.provider {
            BucketProvider::S3 => {
                if region.is_empty()
                    || !region
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    return Err(BlobError::InvalidConfig(format!(
                        "invalid S3 region {region:?}"
                    )));
                }
                Ok(format!("https://s3.{region}.amazonaws.com"))
            }
            BucketProvider::R2 => {
                let account_id = r2_account_id
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        BlobError::InvalidConfig(
                            "Cloudflare R2 bucket mount requires a non-empty r2_account_id".into(),
                        )
                    })?;
                if !account_id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    return Err(BlobError::InvalidConfig(format!(
                        "invalid Cloudflare R2 account_id {account_id:?}"
                    )));
                }
                Ok(format!("https://{account_id}.r2.cloudflarestorage.com"))
            }
            BucketProvider::Gcs => Ok("https://storage.googleapis.com".to_owned()),
        }
    }

    /// Convert this parsed URI into a worker-ready [`BucketMountGrant`].
    ///
    /// When `endpoint` or `region` is `None` (or empty), the provider's default is used.
    #[allow(clippy::too_many_arguments)]
    pub fn into_grant(
        &self,
        tenant_id: u64,
        grant_id: u32,
        endpoint: Option<&str>,
        region: Option<&str>,
        r2_account_id: Option<&str>,
        credentials: S3Credentials,
        read_only: bool,
    ) -> Result<BucketMountGrant, BlobError> {
        let resolved_region = region
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| self.default_region());
        let resolved_endpoint = match endpoint.map(str::trim).filter(|e| !e.is_empty()) {
            Some(ep) => ep.to_owned(),
            None => self.default_endpoint(resolved_region, r2_account_id)?,
        };
        let _ = ParsedEndpoint::parse(&resolved_endpoint)?;

        Ok(BucketMountGrant {
            tenant_id,
            grant_id,
            bucket: self.bucket.clone(),
            prefix: self.prefix.clone(),
            endpoint: resolved_endpoint,
            region: resolved_region.to_owned(),
            credentials,
            read_only,
        })
    }
}

impl fmt::Display for BucketUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.prefix.is_empty() {
            write!(f, "{}://{}", self.provider, self.bucket)
        } else {
            write!(f, "{}://{}/{}", self.provider, self.bucket, self.prefix)
        }
    }
}

/// Single object entry returned by [`crate::ExternalRangeStore::list_objects`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExternalListEntry {
    /// Full object key within the bucket.
    pub key: String,
    /// Object size in bytes.
    pub size: u64,
    /// Normalized entity tag (without surrounding quotes), when present.
    pub etag: Option<String>,
    /// Last-modified timestamp in milliseconds since Unix epoch, when present.
    pub last_modified_unix_ms: Option<u64>,
}

/// One page of `ListObjectsV2` results returned by [`crate::ExternalRangeStore::list_objects`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExternalListPage {
    /// Object entries matching the query.
    pub entries: Vec<ExternalListEntry>,
    /// Folded virtual-directory prefixes when a `delimiter` (such as `"/"`) was supplied.
    pub common_prefixes: Vec<String>,
    /// Opaque continuation token for fetching the next page when `is_truncated` is `true`.
    pub next_continuation_token: Option<String>,
    /// Whether additional keys remain beyond this page.
    pub is_truncated: bool,
}

/// Configuration for streaming uploads via [`crate::ExternalRangeStore::put_object_from_reader`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MultipartUploadConfig {
    /// Byte size of each uploaded part (except possibly the final part).
    pub part_size: usize,
    /// Objects strictly larger than this byte threshold use S3 Multipart Upload; smaller or equal
    /// objects use a single `PutObject`.
    pub multipart_threshold: u64,
}

impl Default for MultipartUploadConfig {
    fn default() -> Self {
        Self {
            part_size: DEFAULT_MULTIPART_PART_SIZE,
            multipart_threshold: DEFAULT_MULTIPART_THRESHOLD,
        }
    }
}

impl MultipartUploadConfig {
    /// Construct a multipart upload configuration with `part_size` (enforcing the S3/R2/GCS
    /// 5 MiB minimum) and `multipart_threshold = part_size`.
    pub fn with_part_size(part_size: usize) -> Result<Self, BlobError> {
        Self::new(part_size, part_size as u64)
    }

    /// Construct a multipart upload configuration with explicit `part_size` and
    /// `multipart_threshold`, enforcing `part_size >= MIN_MULTIPART_PART_SIZE`.
    pub fn new(part_size: usize, multipart_threshold: u64) -> Result<Self, BlobError> {
        if part_size < MIN_MULTIPART_PART_SIZE {
            return Err(BlobError::InvalidConfig(format!(
                "multipart part_size ({part_size}) must be at least {MIN_MULTIPART_PART_SIZE} bytes (5 MiB)"
            )));
        }
        Ok(Self {
            part_size,
            multipart_threshold,
        })
    }

    /// Construct a multipart upload configuration allowing part sizes below 5 MiB for tests.
    pub fn for_testing(part_size: usize, multipart_threshold: u64) -> Result<Self, BlobError> {
        if part_size == 0 {
            return Err(BlobError::InvalidConfig(
                "multipart part_size must be non-zero".into(),
            ));
        }
        Ok(Self {
            part_size,
            multipart_threshold,
        })
    }
}

#[cfg(test)]
#[path = "bucket_mount_test.rs"]
mod tests;
