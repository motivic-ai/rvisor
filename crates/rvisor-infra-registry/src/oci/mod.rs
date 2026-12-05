//! Standard OCI Distribution Specification v2 registry backed by `rvisor-blob`, `rvisor-image`,
//! and [`ManifestRegistry`].
//!
//! Supported endpoints under `/v2/`:
//! - `GET` / `HEAD /v2/` (API version check + Bearer auth challenge)
//! - `GET /v2/token` (workspace-token -> short-lived HMAC-SHA256 Bearer token exchange)
//! - `HEAD` / `GET /v2/<name>/blobs/<digest>` (including HTTP `Range` partial reads)
//! - `POST /v2/<name>/blobs/uploads/` (chunked session start, monolithic `?digest=`, same-tenant `?mount=&from=`)
//! - `GET` / `PATCH` / `PUT` / `DELETE /v2/<name>/blobs/uploads/<uuid>`
//! - `HEAD` / `GET` / `PUT` / `DELETE /v2/<name>/manifests/<reference>`
//! - `GET /v2/<name>/tags/list`

pub mod auth;
pub mod ingest;
pub mod routes;
pub mod uploads;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use rvisor_blob::{BlobId, BlobStore, hex_encode};
use rvisor_image::vivid_disk::RootLower;
use rvisor_protocol::ProjectId;

use crate::error::RegistryError;
use crate::http::{HttpRequest, HttpResponse};
use crate::registry::ManifestRegistry;
use crate::roots::LiveRootSource;

pub use auth::{
    IssuedBearerToken, OciAction, OciAuthError, OciPrincipal, OciTokenAuthenticator,
    WorkspaceTokenAuthenticator, WorkspaceTokenGrant,
};
pub use ingest::{OciDiskCache, OciIngestOutcome, oci_named_image_name};
pub use uploads::{UploadManager, UploadSessionInfo};

/// OCI Distribution v2 API version response header name.
pub const OCI_API_VERSION_HEADER: &str = "Docker-Distribution-Api-Version";
/// OCI Distribution v2 API version response header value.
pub const OCI_API_VERSION_VALUE: &str = "registry/2.0";
/// Default service name advertised in `WWW-Authenticate` Bearer challenges.
pub const DEFAULT_OCI_SERVICE_NAME: &str = "rvisor-registry";
/// Default maximum single OCI blob size (`512 MiB`).
pub const DEFAULT_MAX_OCI_BLOB_BYTES: u64 = 512 * 1024 * 1024;
/// Default maximum OCI manifest JSON size (`4 MiB`).
pub const DEFAULT_MAX_OCI_MANIFEST_BYTES: usize = 4 * 1024 * 1024;

/// Standard OCI Distribution Specification error codes.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum OciErrorCode {
    BlobUnknown,
    BlobUploadInvalid,
    BlobUploadUnknown,
    DigestInvalid,
    ManifestBlobUnknown,
    ManifestInvalid,
    ManifestUnknown,
    NameInvalid,
    NameUnknown,
    SizeInvalid,
    Unauthorized,
    Denied,
    Unsupported,
    RangeNotSatisfiable,
    PayloadTooLarge,
    Internal,
}

impl OciErrorCode {
    /// Wire error code string emitted inside `{"errors":[{"code":...}]}`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BlobUnknown => "BLOB_UNKNOWN",
            Self::BlobUploadInvalid | Self::RangeNotSatisfiable => "BLOB_UPLOAD_INVALID",
            Self::BlobUploadUnknown => "BLOB_UPLOAD_UNKNOWN",
            Self::DigestInvalid => "DIGEST_INVALID",
            Self::ManifestBlobUnknown => "MANIFEST_BLOB_UNKNOWN",
            Self::ManifestInvalid => "MANIFEST_INVALID",
            Self::ManifestUnknown => "MANIFEST_UNKNOWN",
            Self::NameInvalid => "NAME_INVALID",
            Self::NameUnknown => "NAME_UNKNOWN",
            Self::SizeInvalid | Self::PayloadTooLarge => "SIZE_INVALID",
            Self::Unauthorized => "UNAUTHORIZED",
            Self::Denied => "DENIED",
            Self::Unsupported => "UNSUPPORTED",
            Self::Internal => "UNKNOWN",
        }
    }

    /// HTTP status code and reason phrase for this error code.
    pub const fn http_status(self) -> (u16, &'static str) {
        match self {
            Self::BlobUnknown
            | Self::BlobUploadUnknown
            | Self::ManifestUnknown
            | Self::NameUnknown => (404, "Not Found"),
            Self::BlobUploadInvalid
            | Self::DigestInvalid
            | Self::ManifestBlobUnknown
            | Self::ManifestInvalid
            | Self::NameInvalid
            | Self::SizeInvalid => (400, "Bad Request"),
            Self::Unauthorized => (401, "Unauthorized"),
            Self::Denied => (403, "Forbidden"),
            Self::Unsupported => (405, "Method Not Allowed"),
            Self::PayloadTooLarge => (413, "Payload Too Large"),
            Self::RangeNotSatisfiable => (416, "Range Not Satisfiable"),
            Self::Internal => (500, "Internal Server Error"),
        }
    }
}

/// Typed OCI registry error rendered into an OCI Distribution v2 JSON error envelope.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OciError {
    pub code: OciErrorCode,
    pub message: String,
}

impl OciError {
    pub fn new(code: OciErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Format this error into an OCI Distribution v2 HTTP response.
    pub fn into_http_response(self) -> HttpResponse {
        let (status, reason) = self.code.http_status();
        let code_str = self.code.as_str();
        let msg_json =
            rvisor_common::json::to_string(&rvisor_common::json::Value::String(self.message));
        let body = format!("{{\"errors\":[{{\"code\":\"{code_str}\",\"message\":{msg_json}}}]}}\n");
        HttpResponse::json(status, reason, body)
            .with_header(OCI_API_VERSION_HEADER, OCI_API_VERSION_VALUE)
    }
}

impl fmt::Display for OciError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for OciError {}

/// Validate an OCI repository name per the OCI Distribution Specification:
/// `[a-z0-9]+([._-][a-z0-9]+)*(/[a-z0-9]+([._-][a-z0-9]+)*)*`, at most 255 bytes.
pub fn validate_repo_name(name: &str) -> Result<(), OciError> {
    if name.is_empty() || name.len() > 255 {
        return Err(OciError::new(
            OciErrorCode::NameInvalid,
            "repository name must be between 1 and 255 characters",
        ));
    }
    if name.contains("..") {
        return Err(OciError::new(
            OciErrorCode::NameInvalid,
            "repository name must not contain '..'",
        ));
    }
    for segment in name.split('/') {
        if segment.is_empty() {
            return Err(OciError::new(
                OciErrorCode::NameInvalid,
                "repository name contains an empty path segment",
            ));
        }
        let bytes = segment.as_bytes();
        if !is_lower_alnum(bytes[0]) || !is_lower_alnum(bytes[bytes.len() - 1]) {
            return Err(OciError::new(
                OciErrorCode::NameInvalid,
                "repository path segments must start and end with [a-z0-9]",
            ));
        }
        let mut prev_sep = false;
        for &b in bytes {
            if is_lower_alnum(b) {
                prev_sep = false;
            } else if matches!(b, b'.' | b'_' | b'-') {
                if prev_sep {
                    return Err(OciError::new(
                        OciErrorCode::NameInvalid,
                        "repository name must not contain consecutive separators",
                    ));
                }
                prev_sep = true;
            } else {
                return Err(OciError::new(
                    OciErrorCode::NameInvalid,
                    "repository name contains invalid character",
                ));
            }
        }
    }
    Ok(())
}

fn is_lower_alnum(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit()
}

/// Validate an OCI tag per the OCI Distribution Specification:
/// `[a-zA-Z0-9_][a-zA-Z0-9._-]{0,127}`.
pub fn validate_tag(tag: &str) -> Result<(), OciError> {
    if tag.is_empty() || tag.len() > 128 {
        return Err(OciError::new(
            OciErrorCode::ManifestInvalid,
            "tag must be between 1 and 128 characters",
        ));
    }
    let bytes = tag.as_bytes();
    if !(bytes[0].is_ascii_alphanumeric() || bytes[0] == b'_') {
        return Err(OciError::new(
            OciErrorCode::ManifestInvalid,
            "tag must start with an ASCII letter, digit, or '_'",
        ));
    }
    if !bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(OciError::new(
            OciErrorCode::ManifestInvalid,
            "tag contains invalid character",
        ));
    }
    Ok(())
}

/// Parse a canonical `sha256:<64 lowercase hex>` OCI digest into raw 32 bytes.
pub fn parse_sha256_digest(raw: &str) -> Result<[u8; 32], OciError> {
    let Some(hex) = raw.strip_prefix("sha256:") else {
        return Err(OciError::new(
            OciErrorCode::DigestInvalid,
            "digest must use the 'sha256:' algorithm prefix",
        ));
    };
    if hex.len() != 64 {
        return Err(OciError::new(
            OciErrorCode::DigestInvalid,
            "sha256 digest must be exactly 64 lowercase hex characters",
        ));
    }
    let mut out = [0u8; 32];
    let bytes = hex.as_bytes();
    for i in 0..32 {
        let hi = decode_lower_hex_nibble(bytes[i * 2])?;
        let lo = decode_lower_hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn decode_lower_hex_nibble(b: u8) -> Result<u8, OciError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        _ => Err(OciError::new(
            OciErrorCode::DigestInvalid,
            "sha256 digest must contain only lowercase hexadecimal characters",
        )),
    }
}

/// Format a 32-byte SHA-256 digest as `sha256:<64 lowercase hex>`.
pub fn format_sha256_digest(digest: &[u8; 32]) -> String {
    format!("sha256:{}", hex_encode(digest))
}

/// Configuration for [`OciRegistry`].
pub struct OciRegistryConfig {
    pub blob_store: Arc<dyn BlobStore>,
    pub registry: Arc<ManifestRegistry>,
    pub staging_dir: PathBuf,
    pub disk_cache_dir: Option<PathBuf>,
    pub disk_cache_max_bytes: Option<u64>,
    pub realm_url: String,
    pub service_name: String,
    pub max_blob_bytes: u64,
    pub max_manifest_bytes: usize,
}

impl OciRegistryConfig {
    /// Construct a configuration with standard defaults (`512 MiB` max blob, `4 MiB` max manifest).
    pub fn new(
        blob_store: Arc<dyn BlobStore>,
        registry: Arc<ManifestRegistry>,
        staging_dir: PathBuf,
    ) -> Self {
        Self {
            blob_store,
            registry,
            staging_dir,
            disk_cache_dir: None,
            disk_cache_max_bytes: None,
            realm_url: "/v2/token".to_owned(),
            service_name: DEFAULT_OCI_SERVICE_NAME.to_owned(),
            max_blob_bytes: DEFAULT_MAX_OCI_BLOB_BYTES,
            max_manifest_bytes: DEFAULT_MAX_OCI_MANIFEST_BYTES,
        }
    }
}

/// Stored metadata for a tenant-scoped OCI content blob.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OciBlobRecord {
    pub blob_id: BlobId,
    pub size: u64,
    pub media_type: Option<String>,
}

/// Stored metadata for a tenant-scoped OCI manifest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OciManifestRecord {
    pub digest: String,
    pub media_type: String,
    pub manifest_blob_id: BlobId,
    pub size: u64,
    pub image_blob_id: Option<BlobId>,
    pub named_image_name: Option<String>,
    pub layer_digests: Vec<String>,
    pub config_digest: Option<String>,
}

#[derive(Default)]
pub(crate) struct OciMetadataStore {
    pub(crate) blobs: HashMap<(ProjectId, String), OciBlobRecord>,
    pub(crate) repo_blobs: HashSet<(ProjectId, String, String)>,
    pub(crate) manifests_by_digest: HashMap<(ProjectId, String, String), OciManifestRecord>,
    pub(crate) tags: HashMap<(ProjectId, String), BTreeMap<String, String>>,
}

/// Standard OCI Distribution v2 registry service backed by `rvisor-blob` and [`ManifestRegistry`].
pub struct OciRegistry {
    pub(crate) blob_store: Arc<dyn BlobStore>,
    pub(crate) manifest_registry: Arc<ManifestRegistry>,
    pub(crate) authenticator: Arc<dyn OciTokenAuthenticator>,
    pub(crate) uploads: UploadManager,
    pub(crate) store: RwLock<OciMetadataStore>,
    pub(crate) disk_cache: Option<OciDiskCache>,
    pub(crate) staging_dir: PathBuf,
    pub(crate) realm_url: String,
    pub(crate) service_name: String,
    pub(crate) max_manifest_bytes: usize,
}

impl OciRegistry {
    /// Create a new [`OciRegistry`], initializing its staging directory and optional disk cache.
    pub fn new(
        config: OciRegistryConfig,
        authenticator: Arc<dyn OciTokenAuthenticator>,
    ) -> Result<Self, OciError> {
        std::fs::create_dir_all(&config.staging_dir).map_err(|err| {
            OciError::new(
                OciErrorCode::Internal,
                format!("failed to create OCI staging directory: {err}"),
            )
        })?;
        let uploads = UploadManager::new(config.staging_dir.clone(), config.max_blob_bytes)?;
        let disk_cache = match config.disk_cache_dir {
            Some(dir) => Some(OciDiskCache::new(dir, config.disk_cache_max_bytes)?),
            None => None,
        };
        Ok(Self {
            blob_store: config.blob_store,
            manifest_registry: config.registry,
            authenticator,
            uploads,
            store: RwLock::new(OciMetadataStore::default()),
            disk_cache,
            staging_dir: config.staging_dir,
            realm_url: config.realm_url,
            service_name: config.service_name,
            max_manifest_bytes: config.max_manifest_bytes,
        })
    }

    /// Dispatch a parsed `/v2/...` [`HttpRequest`] into an OCI Distribution v2 [`HttpResponse`].
    pub fn handle_request(&self, req: &HttpRequest) -> HttpResponse {
        routes::handle_oci_request(self, req)
    }

    /// Look up a stored OCI manifest record by `(tenant_id, repo, reference)` where `reference`
    /// is either a tag or a `sha256:<hex>` digest.
    pub fn lookup_manifest(
        &self,
        tenant_id: ProjectId,
        repo: &str,
        reference: &str,
    ) -> Option<OciManifestRecord> {
        let guard = self.store.read().unwrap_or_else(|e| e.into_inner());
        let digest = if reference.starts_with("sha256:") {
            reference.to_owned()
        } else {
            guard
                .tags
                .get(&(tenant_id, repo.to_owned()))?
                .get(reference)?
                .clone()
        };
        guard
            .manifests_by_digest
            .get(&(tenant_id, repo.to_owned(), digest))
            .cloned()
    }

    /// Lazily build or return the cached read-only EROFS lower image for `(tenant_id, repo, reference)`.
    pub fn ensure_erofs_lower(
        &self,
        tenant_id: ProjectId,
        repo: &str,
        reference: &str,
    ) -> Result<RootLower, OciError> {
        let cache = self.disk_cache.as_ref().ok_or_else(|| {
            OciError::new(
                OciErrorCode::Unsupported,
                "OCI disk cache is not configured",
            )
        })?;
        let image_blob_id = self.resolve_ingested_image_blob(tenant_id, repo, reference)?;
        cache.ensure_erofs_lower(self.blob_store.as_ref(), &image_blob_id)
    }

    /// Lazily build or return the cached ext4 root disk image for `(tenant_id, repo, reference)`.
    pub fn ensure_ext4_disk(
        &self,
        tenant_id: ProjectId,
        repo: &str,
        reference: &str,
        size_bytes: u64,
    ) -> Result<PathBuf, OciError> {
        let cache = self.disk_cache.as_ref().ok_or_else(|| {
            OciError::new(
                OciErrorCode::Unsupported,
                "OCI disk cache is not configured",
            )
        })?;
        let image_blob_id = self.resolve_ingested_image_blob(tenant_id, repo, reference)?;
        cache.ensure_ext4_disk(self.blob_store.as_ref(), &image_blob_id, size_bytes)
    }

    fn resolve_ingested_image_blob(
        &self,
        tenant_id: ProjectId,
        repo: &str,
        reference: &str,
    ) -> Result<BlobId, OciError> {
        let record = self
            .lookup_manifest(tenant_id, repo, reference)
            .ok_or_else(|| {
                OciError::new(
                    OciErrorCode::ManifestUnknown,
                    format!("manifest {repo}:{reference} not found"),
                )
            })?;
        record.image_blob_id.ok_or_else(|| {
            OciError::new(
                OciErrorCode::ManifestInvalid,
                format!("manifest {repo}:{reference} has no ingested rvisor image"),
            )
        })
    }

    /// Return the number of currently active chunked upload sessions.
    pub fn active_upload_count(&self) -> usize {
        self.uploads.active_count()
    }

    /// Return all `BlobId`s currently referenced by live OCI blobs, manifests, and ingested images.
    pub fn all_live_blob_ids(&self) -> Vec<BlobId> {
        let guard = self.store.read().unwrap_or_else(|e| e.into_inner());
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for rec in guard.blobs.values() {
            if seen.insert(rec.blob_id) {
                out.push(rec.blob_id);
            }
        }
        for rec in guard.manifests_by_digest.values() {
            if seen.insert(rec.manifest_blob_id) {
                out.push(rec.manifest_blob_id);
            }
            if let Some(img_id) = rec.image_blob_id
                && seen.insert(img_id)
            {
                out.push(img_id);
            }
        }
        out
    }
}

impl LiveRootSource for OciRegistry {
    fn live_job_roots(&self) -> Result<Vec<BlobId>, RegistryError> {
        Ok(self.all_live_blob_ids())
    }
}
