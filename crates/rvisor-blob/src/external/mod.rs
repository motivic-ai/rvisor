//! Bring-Your-Own-Bucket (BYOB) tenant-authorized, content-pinned external range store.
//!
//! External bucket objects are addressed by guessable `(bucket, key)` names rather than
//! unguessable content hashes, and external buckets may be unversioned and mutated by outside
//! writers. [`ExternalRangeStore`] enforces three invariants:
//!
//! 1. **Per-tenant grant authorization:** every operation is checked against a worker-registered
//!    [`BucketMountGrant`] belonging to `tenant_id`, rejecting unknown grants, path traversal
//!    (`..`), and prefix escapes with [`BlobError::Unauthorized`].
//! 2. **Strict tenant-keyed caching:** [`ExternalCacheKey`] includes `tenant_id`, so bytes
//!    cached for one tenant can never satisfy a lookup for another tenant.
//! 3. **Content pinning (zero torn reads):** objects are pinned by [`ExternalPin::VersionId`]
//!    on versioned buckets (`?versionId=...`) or [`ExternalPin::Etag`] on unversioned buckets
//!    (`If-Match: "<etag>"`). An HTTP `412 Precondition Failed` or `404 Not Found` on a pinned
//!    read maps cleanly to [`BlobError::ExternalContentChanged`].

mod list;
mod write;

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use crate::error::BlobError;
use crate::s3::{
    HttpResponse, HttpTransport, ParsedEndpoint, PlainHttpTransport, http_status_err,
    normalize_etag, parse_content_range_total, quote_etag, validate_bucket_name,
};
use crate::sigv4::{S3Credentials, parse_http_date_ms};
use crate::tls::RustlsHttpTransport;

/// Worker-registered mount grant authorizing a tenant to access objects under `prefix` in an
/// external S3-compatible bucket.
#[derive(Clone)]
pub struct BucketMountGrant {
    /// Owning tenant identifier.
    pub tenant_id: u64,
    /// Per-tenant handle used by sandboxes/wardens to refer to this mount.
    pub grant_id: u32,
    /// External S3 bucket name.
    pub bucket: String,
    /// Allowed object key prefix within `bucket` (empty string grants whole-bucket access).
    pub prefix: String,
    /// S3-compatible HTTP/HTTPS endpoint URL (e.g. `"http://127.0.0.1:9000"`).
    pub endpoint: String,
    /// Signing region (e.g. `"us-east-1"`).
    pub region: String,
    /// Credentials used to sign requests against this external bucket.
    pub credentials: S3Credentials,
    /// When `true`, write operations against this grant are denied with [`BlobError::Unauthorized`].
    pub read_only: bool,
}

impl fmt::Debug for BucketMountGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BucketMountGrant")
            .field("tenant_id", &self.tenant_id)
            .field("grant_id", &self.grant_id)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("credentials", &self.credentials)
            .field("read_only", &self.read_only)
            .finish()
    }
}

/// Content pin preventing torn reads if an external object is overwritten mid-read.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum ExternalPin {
    /// Immutable S3 version identifier (`?versionId=<id>`).
    VersionId(String),
    /// Entity tag sent via `If-Match` on every ranged fetch for unversioned buckets.
    Etag(String),
}

impl fmt::Display for ExternalPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::VersionId(v) => write!(f, "versionId={v}"),
            Self::Etag(e) => write!(f, "etag={}", quote_etag(e)),
        }
    }
}

/// Reference to an authorized, content-pinned object inside a mounted external bucket.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct ExternalObjectRef {
    /// Grant handle registered for the requesting tenant.
    pub grant_id: u32,
    /// Object key within the granted bucket and prefix.
    pub key: String,
    /// Content pin obtained from `HeadObject` or `PutObject` (version ID or ETag).
    pub pin: ExternalPin,
}

/// Strictly tenant-isolated cache key for external bucket objects.
///
/// Including `tenant_id` guarantees that cached bytes fetched under one tenant's credentials
/// can never be returned to another tenant even if both reference the same bucket, key, and pin.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct ExternalCacheKey {
    pub tenant_id: u64,
    pub bucket: String,
    pub key: String,
    pub pin: ExternalPin,
}

/// Metadata resolved by [`ExternalRangeStore::head_and_pin`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExternalObjectMeta {
    pub size: u64,
    pub pin: ExternalPin,
    pub last_modified_unix_ms: Option<u64>,
}

#[derive(Clone)]
pub(super) struct RegisteredGrant {
    pub(super) grant: BucketMountGrant,
    pub(super) endpoint: ParsedEndpoint,
    pub(super) normalized_prefix: String,
}

type CacheEntryKey = (ExternalCacheKey, u64, usize);

/// Tenant-authorized, content-pinned ranged reader/writer for Bring-Your-Own-Bucket (BYOB) mounts.
pub struct ExternalRangeStore {
    grants: RwLock<HashMap<(u64, u32), RegisteredGrant>>,
    grant_epoch: AtomicU64,
    cache: RwLock<HashMap<CacheEntryKey, Vec<u8>>>,
    pub(super) transport: Arc<dyn HttpTransport>,
    pub(super) path_style: bool,
}

impl fmt::Debug for ExternalRangeStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let grant_count = self.grants.read().unwrap_or_else(|e| e.into_inner()).len();
        let cache_count = self.cache.read().unwrap_or_else(|e| e.into_inner()).len();
        f.debug_struct("ExternalRangeStore")
            .field("grant_count", &grant_count)
            .field("cache_entries", &cache_count)
            .field("path_style", &self.path_style)
            .finish()
    }
}

impl Default for ExternalRangeStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ExternalRangeStore {
    /// Construct an [`ExternalRangeStore`] using the built-in [`PlainHttpTransport`].
    pub fn new() -> Self {
        Self::with_transport(Arc::new(PlainHttpTransport::default()))
    }

    /// Construct an [`ExternalRangeStore`] using [`RustlsHttpTransport`], supporting both
    /// `http://` and `https://` endpoints with WebPKI certificate verification and keep-alive.
    pub fn new_tls() -> Self {
        Self::with_transport(Arc::new(RustlsHttpTransport::default()))
    }

    /// Construct an [`ExternalRangeStore`] backed by a custom [`HttpTransport`].
    pub fn with_transport(transport: Arc<dyn HttpTransport>) -> Self {
        Self {
            grants: RwLock::new(HashMap::new()),
            grant_epoch: AtomicU64::new(0),
            cache: RwLock::new(HashMap::new()),
            transport,
            path_style: true,
        }
    }

    /// Toggle path-style (`true`, default) vs virtual-hosted-style (`false`) S3 addressing.
    pub fn with_path_style(mut self, path_style: bool) -> Self {
        self.path_style = path_style;
        self
    }

    /// Register (or replace) a [`BucketMountGrant`] for `(grant.tenant_id, grant.grant_id)`.
    pub fn register_grant(&self, grant: BucketMountGrant) -> Result<(), BlobError> {
        validate_bucket_name(&grant.bucket)?;
        if grant.region.is_empty() {
            return Err(BlobError::InvalidConfig(
                "BucketMountGrant region must not be empty".into(),
            ));
        }
        let endpoint = ParsedEndpoint::parse(&grant.endpoint)?;
        let normalized_prefix = normalize_and_validate_prefix(&grant.prefix)?;

        let key = (grant.tenant_id, grant.grant_id);
        let mut grants = self.grants.write().unwrap_or_else(|e| e.into_inner());
        self.grant_epoch.fetch_add(1, Ordering::AcqRel);
        grants.insert(
            key,
            RegisteredGrant {
                grant,
                endpoint,
                normalized_prefix,
            },
        );
        Ok(())
    }

    /// Revoke a single grant for `tenant_id` and purge any cached entries for its bucket.
    pub fn revoke_grant(&self, tenant_id: u64, grant_id: u32) -> bool {
        let mut grants = self.grants.write().unwrap_or_else(|e| e.into_inner());
        let removed = grants.remove(&(tenant_id, grant_id));
        if let Some(reg) = removed {
            self.grant_epoch.fetch_add(1, Ordering::AcqRel);
            self.cache
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(ck, _, _), _| {
                    !(ck.tenant_id == tenant_id && ck.bucket == reg.grant.bucket)
                });
            true
        } else {
            false
        }
    }

    /// Revoke all grants and purge all cached entries belonging to `tenant_id`.
    pub fn revoke_tenant(&self, tenant_id: u64) {
        let mut grants = self.grants.write().unwrap_or_else(|e| e.into_inner());
        self.grant_epoch.fetch_add(1, Ordering::AcqRel);
        grants.retain(|&(tid, _), _| tid != tenant_id);
        self.cache
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(ck, _, _), _| ck.tenant_id != tenant_id);
    }

    /// Validate that `tenant_id` owns `grant_id` and that `key` stays strictly within
    /// `grant.prefix` without path traversal.
    pub fn authorize(
        &self,
        tenant_id: u64,
        grant_id: u32,
        key: &str,
    ) -> Result<BucketMountGrant, BlobError> {
        let reg = self.resolve_authorized_grant(tenant_id, grant_id, key)?;
        Ok(reg.grant)
    }

    /// Derive the strictly tenant-keyed [`ExternalCacheKey`] after authorizing `(tenant_id, obj)`.
    pub fn cache_key(
        &self,
        tenant_id: u64,
        obj: &ExternalObjectRef,
    ) -> Result<ExternalCacheKey, BlobError> {
        let reg = self.resolve_authorized_grant(tenant_id, obj.grant_id, &obj.key)?;
        Ok(ExternalCacheKey {
            tenant_id,
            bucket: reg.grant.bucket,
            key: obj.key.clone(),
            pin: obj.pin.clone(),
        })
    }

    /// Issue a signed `HeadObject` to resolve the external object's byte length and pin it by
    /// `VersionId` (if the bucket returns `x-amz-version-id`) or by `ETag` (otherwise).
    pub fn head_and_pin(
        &self,
        tenant_id: u64,
        grant_id: u32,
        key: &str,
    ) -> Result<(ExternalObjectRef, ExternalObjectMeta), BlobError> {
        let reg = self.resolve_authorized_grant(tenant_id, grant_id, key)?;
        let req = reg.endpoint.build_signed_request(
            &reg.grant.bucket,
            self.path_style,
            key,
            "HEAD",
            &[],
            &[],
            Vec::new(),
            &reg.grant.region,
            &reg.grant.credentials,
        );
        let resp = self.transport.send(req)?;
        match resp.status {
            200 => {
                let size = resp
                    .header("content-length")
                    .ok_or_else(|| {
                        BlobError::InvalidFormat(
                            "external HEAD response missing Content-Length".into(),
                        )
                    })?
                    .parse::<u64>()
                    .map_err(|e| {
                        BlobError::InvalidFormat(format!(
                            "invalid external HEAD Content-Length: {e}"
                        ))
                    })?;
                let last_modified_unix_ms = resp
                    .header("last-modified")
                    .and_then(parse_http_date_ms)
                    .or_else(|| resp.header("date").and_then(parse_http_date_ms));

                let pin = extract_pin_from_response(&resp, "external HEAD")?;

                let obj_ref = ExternalObjectRef {
                    grant_id,
                    key: key.to_owned(),
                    pin: pin.clone(),
                };
                let meta = ExternalObjectMeta {
                    size,
                    pin,
                    last_modified_unix_ms,
                };
                Ok((obj_ref, meta))
            }
            404 => Err(BlobError::ExternalNotFound {
                bucket: reg.grant.bucket,
                key: key.to_owned(),
            }),
            401 | 403 => Err(BlobError::Unauthorized(format!(
                "external bucket s3://{}/{} denied HEAD (HTTP {})",
                reg.grant.bucket, key, resp.status
            ))),
            _ => Err(http_status_err(&resp)),
        }
    }

    /// Perform a content-pinned ranged read from an external bucket object.
    ///
    /// - When pinned with [`ExternalPin::VersionId`], sends `?versionId=<id>`.
    /// - When pinned with [`ExternalPin::Etag`], sends `If-Match: "<etag>"`.
    /// - Maps HTTP `412 Precondition Failed` or `404 Not Found` to
    ///   [`BlobError::ExternalContentChanged`], ensuring overwritten objects never deliver torn data.
    pub fn get_range(
        &self,
        tenant_id: u64,
        obj: &ExternalObjectRef,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, BlobError> {
        let reg = self.resolve_authorized_grant(tenant_id, obj.grant_id, &obj.key)?;
        let len_u64 = len as u64;

        let mut query = Vec::new();
        let mut headers = Vec::new();
        match &obj.pin {
            ExternalPin::VersionId(vid) => {
                query.push(("versionId".into(), vid.clone()));
            }
            ExternalPin::Etag(etag) => {
                headers.push(("if-match".into(), quote_etag(etag)));
            }
        }

        // Zero-length range: verify pin and bounds with conditional HEAD.
        if len == 0 {
            let req = reg.endpoint.build_signed_request(
                &reg.grant.bucket,
                self.path_style,
                &obj.key,
                "HEAD",
                &query,
                &headers,
                Vec::new(),
                &reg.grant.region,
                &reg.grant.credentials,
            );
            let resp = self.transport.send(req)?;
            return match resp.status {
                200 => {
                    let total = resp
                        .header("content-length")
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(0);
                    if offset > total {
                        Err(BlobError::OutOfBounds {
                            offset,
                            len: 0,
                            total,
                        })
                    } else {
                        Ok(Vec::new())
                    }
                }
                404 | 412 => Err(BlobError::ExternalContentChanged {
                    bucket: reg.grant.bucket,
                    key: obj.key.clone(),
                    expected_pin: obj.pin.to_string(),
                }),
                401 | 403 => Err(BlobError::Unauthorized(format!(
                    "external bucket s3://{}/{} denied pinned read (HTTP {})",
                    reg.grant.bucket, obj.key, resp.status
                ))),
                _ => Err(http_status_err(&resp)),
            };
        }

        let end_inclusive = offset
            .checked_add(len_u64 - 1)
            .ok_or(BlobError::OutOfBounds {
                offset,
                len: len_u64,
                total: u64::MAX,
            })?;
        headers.push(("range".into(), format!("bytes={offset}-{end_inclusive}")));

        let req = reg.endpoint.build_signed_request(
            &reg.grant.bucket,
            self.path_style,
            &obj.key,
            "GET",
            &query,
            &headers,
            Vec::new(),
            &reg.grant.region,
            &reg.grant.credentials,
        );
        let resp = self.transport.send(req)?;
        match resp.status {
            206 => {
                verify_response_pin(&resp, &reg.grant.bucket, obj)?;
                if resp.body.len() != len {
                    let total = resp
                        .header("content-range")
                        .and_then(parse_content_range_total)
                        .unwrap_or_else(|| offset.saturating_add(resp.body.len() as u64));
                    return Err(BlobError::OutOfBounds {
                        offset,
                        len: len_u64,
                        total,
                    });
                }
                Ok(resp.body)
            }
            200 => {
                verify_response_pin(&resp, &reg.grant.bucket, obj)?;
                let total = resp.body.len() as u64;
                let end = offset.checked_add(len_u64).ok_or(BlobError::OutOfBounds {
                    offset,
                    len: len_u64,
                    total,
                })?;
                if end > total {
                    return Err(BlobError::OutOfBounds {
                        offset,
                        len: len_u64,
                        total,
                    });
                }
                let start_usize = usize::try_from(offset).map_err(|_| BlobError::OutOfBounds {
                    offset,
                    len: len_u64,
                    total,
                })?;
                let end_usize = usize::try_from(end).map_err(|_| BlobError::OutOfBounds {
                    offset,
                    len: len_u64,
                    total,
                })?;
                Ok(resp.body[start_usize..end_usize].to_vec())
            }
            404 | 412 => Err(BlobError::ExternalContentChanged {
                bucket: reg.grant.bucket,
                key: obj.key.clone(),
                expected_pin: obj.pin.to_string(),
            }),
            416 => {
                let total = resp
                    .header("content-range")
                    .and_then(parse_content_range_total)
                    .unwrap_or(0);
                Err(BlobError::OutOfBounds {
                    offset,
                    len: len_u64,
                    total,
                })
            }
            401 | 403 => Err(BlobError::Unauthorized(format!(
                "external bucket s3://{}/{} denied pinned read (HTTP {})",
                reg.grant.bucket, obj.key, resp.status
            ))),
            _ => Err(http_status_err(&resp)),
        }
    }

    /// Perform a content-pinned ranged read backed by the strictly tenant-keyed cache.
    ///
    /// Authorization runs before any cache lookup, and the cache key includes `tenant_id`,
    /// ensuring one tenant can never hit another tenant's cached bytes.
    pub fn get_range_cached(
        &self,
        tenant_id: u64,
        obj: &ExternalObjectRef,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, BlobError> {
        let epoch_before = self.grant_epoch.load(Ordering::Acquire);
        let ck = self.cache_key(tenant_id, obj)?;
        let entry_key = (ck, offset, len);
        if let Some(hit) = self
            .cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&entry_key)
            .cloned()
        {
            return Ok(hit);
        }

        let bytes = self.get_range(tenant_id, obj, offset, len)?;
        // Hold grants read lock across epoch/grant check + cache insert so a concurrent
        // `revoke_grant` / `revoke_tenant` (which holds grants write lock) cannot interleave
        // and leave revoked-grant bytes stranded in `self.cache`.
        let _grants_guard = self.grants.read().unwrap_or_else(|e| e.into_inner());
        if self.grant_epoch.load(Ordering::Acquire) == epoch_before {
            self.cache
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .insert(entry_key, bytes.clone());
        }
        Ok(bytes)
    }

    /// Number of entries currently stored in the tenant-keyed range cache.
    pub fn cache_len(&self) -> usize {
        self.cache.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Clear all entries from the tenant-keyed range cache.
    pub fn clear_cache(&self) {
        self.cache
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub(super) fn purge_key_cache(&self, tenant_id: u64, bucket: &str, key: &str) {
        self.cache
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(ck, _, _), _| {
                !(ck.tenant_id == tenant_id && ck.bucket == bucket && ck.key == key)
            });
    }

    pub(super) fn resolve_grant_only(
        &self,
        tenant_id: u64,
        grant_id: u32,
    ) -> Result<RegisteredGrant, BlobError> {
        self.grants
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(tenant_id, grant_id))
            .cloned()
            .ok_or_else(|| {
                BlobError::Unauthorized(format!(
                    "no mount grant {grant_id} registered for tenant {tenant_id}"
                ))
            })
    }

    pub(super) fn resolve_authorized_grant(
        &self,
        tenant_id: u64,
        grant_id: u32,
        key: &str,
    ) -> Result<RegisteredGrant, BlobError> {
        let reg = self.resolve_grant_only(tenant_id, grant_id)?;
        validate_key_within_prefix(&reg.normalized_prefix, key)?;
        Ok(reg)
    }
}

pub(super) fn extract_pin_from_response(
    resp: &HttpResponse,
    op: &str,
) -> Result<ExternalPin, BlobError> {
    if let Some(vid) = resp
        .header("x-amz-version-id")
        .map(str::trim)
        .filter(|v| !v.is_empty() && *v != "null")
    {
        Ok(ExternalPin::VersionId(vid.to_owned()))
    } else if let Some(etag) = resp
        .header("etag")
        .map(normalize_etag)
        .filter(|e| !e.is_empty())
    {
        Ok(ExternalPin::Etag(etag))
    } else {
        Err(BlobError::InvalidFormat(format!(
            "{op} response missing both x-amz-version-id and ETag"
        )))
    }
}

fn verify_response_pin(
    resp: &HttpResponse,
    bucket: &str,
    obj: &ExternalObjectRef,
) -> Result<(), BlobError> {
    match &obj.pin {
        ExternalPin::Etag(expected) => {
            if let Some(actual) = resp.header("etag").map(normalize_etag)
                && !actual.is_empty()
                && actual != normalize_etag(expected)
            {
                return Err(BlobError::ExternalContentChanged {
                    bucket: bucket.to_owned(),
                    key: obj.key.clone(),
                    expected_pin: obj.pin.to_string(),
                });
            }
        }
        ExternalPin::VersionId(expected) => {
            if let Some(actual) = resp
                .header("x-amz-version-id")
                .map(str::trim)
                .filter(|v| !v.is_empty() && *v != "null")
                && actual != expected
            {
                return Err(BlobError::ExternalContentChanged {
                    bucket: bucket.to_owned(),
                    key: obj.key.clone(),
                    expected_pin: obj.pin.to_string(),
                });
            }
        }
    }
    Ok(())
}

/// Normalize and validate a bucket mount grant prefix, rejecting traversal and unsafe characters.
pub fn normalize_and_validate_prefix(prefix: &str) -> Result<String, BlobError> {
    let trimmed = prefix.trim_start_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.contains('\\')
        || trimmed.ends_with("//")
        || trimmed
            .bytes()
            .any(|b| b < 0x20 || b == 0x7F || b == b'?' || b == b'#')
    {
        return Err(BlobError::InvalidConfig(format!(
            "invalid grant prefix {prefix:?}"
        )));
    }
    let check_body = trimmed.trim_end_matches('/');
    for seg in check_body.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(BlobError::InvalidConfig(format!(
                "grant prefix {prefix:?} contains invalid path segment {seg:?}"
            )));
        }
    }
    Ok(trimmed.to_owned())
}

/// Strictly validate that `key` contains no path traversal or unsafe characters and stays
/// within `prefix`.
pub fn validate_key_within_prefix(prefix: &str, key: &str) -> Result<(), BlobError> {
    if key.is_empty() {
        return Err(BlobError::Unauthorized(
            "external key must not be empty".into(),
        ));
    }
    if key.starts_with('/') || key.contains('\\') {
        return Err(BlobError::Unauthorized(format!(
            "external key {key:?} contains forbidden leading slash or backslash"
        )));
    }
    if key
        .bytes()
        .any(|b| b < 0x20 || b == 0x7F || b == b'?' || b == b'#')
    {
        return Err(BlobError::Unauthorized(format!(
            "external key {key:?} contains forbidden control or query character"
        )));
    }
    // Reject percent-encoded traversal sequences defensively.
    let lower = key.to_ascii_lowercase();
    if lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c") {
        return Err(BlobError::Unauthorized(format!(
            "external key {key:?} contains forbidden percent-encoded path sequence"
        )));
    }
    for seg in key.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(BlobError::Unauthorized(format!(
                "external key {key:?} contains forbidden path traversal or empty segment"
            )));
        }
    }

    let norm_prefix = prefix.trim_start_matches('/');
    if norm_prefix.is_empty() {
        return Ok(());
    }
    if norm_prefix.ends_with('/') {
        if key.starts_with(norm_prefix) && key.len() > norm_prefix.len() {
            return Ok(());
        }
    } else if key == norm_prefix
        || (key.starts_with(norm_prefix) && key.as_bytes().get(norm_prefix.len()) == Some(&b'/'))
    {
        return Ok(());
    }

    Err(BlobError::Unauthorized(format!(
        "external key {key:?} escapes authorized prefix {prefix:?}"
    )))
}

/// Validate that a `ListObjectsV2` prefix stays strictly within `grant_prefix` without path
/// traversal, returning the effective prefix to send to the object store.
///
/// An empty `list_prefix` defaults to `grant_prefix`.
pub fn validate_prefix_within_grant(
    grant_prefix: &str,
    list_prefix: &str,
) -> Result<String, BlobError> {
    let norm_grant = grant_prefix.trim_start_matches('/');
    if list_prefix.is_empty() {
        return Ok(norm_grant.to_owned());
    }
    if list_prefix.starts_with('/') || list_prefix.contains('\\') {
        return Err(BlobError::Unauthorized(format!(
            "list prefix {list_prefix:?} contains forbidden leading slash or backslash"
        )));
    }
    if list_prefix
        .bytes()
        .any(|b| b < 0x20 || b == 0x7F || b == b'?' || b == b'#')
    {
        return Err(BlobError::Unauthorized(format!(
            "list prefix {list_prefix:?} contains forbidden control or query character"
        )));
    }
    let lower = list_prefix.to_ascii_lowercase();
    if lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c") {
        return Err(BlobError::Unauthorized(format!(
            "list prefix {list_prefix:?} contains forbidden percent-encoded path sequence"
        )));
    }
    let body = list_prefix.trim_end_matches('/');
    for seg in body.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(BlobError::Unauthorized(format!(
                "list prefix {list_prefix:?} contains forbidden path traversal or empty segment"
            )));
        }
    }

    if norm_grant.is_empty() {
        return Ok(list_prefix.to_owned());
    }

    let grant_base = norm_grant.trim_end_matches('/');
    if norm_grant.ends_with('/') {
        if list_prefix.starts_with(norm_grant) {
            return Ok(list_prefix.to_owned());
        }
        if list_prefix == grant_base {
            return Ok(norm_grant.to_owned());
        }
    } else if list_prefix == norm_grant
        || (list_prefix.starts_with(norm_grant)
            && list_prefix.as_bytes().get(norm_grant.len()) == Some(&b'/'))
    {
        return Ok(list_prefix.to_owned());
    }

    Err(BlobError::Unauthorized(format!(
        "list prefix {list_prefix:?} escapes authorized grant prefix {grant_prefix:?}"
    )))
}

#[cfg(test)]
mod tests;
