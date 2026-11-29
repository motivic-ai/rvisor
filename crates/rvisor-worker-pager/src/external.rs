//! Worker-authorized external bucket mount resolution and strictly tenant-isolated caching
//! (`A:F13`, `B:F17`).
//!
//! External bucket objects are addressed by guessable `(bucket, key)` names rather than
//! unguessable content hashes. The pager enforces:
//! 1. **Authoritative worker registration:** only `grant_id`s registered for a sandbox's `JobId`
//!    by `rvisor-worker` are permitted (the warden supplies nothing the pager trusts).
//! 2. **Strict prefix validation:** keys must stay within `grant.prefix` with no traversal (`..`).
//! 3. **Strict tenant-scoped cache paths:** bytes are cached under
//!    `<cache_dir>/ext/<tenant_id>/<64-hex-hash(bucket, key, pin)>` so two tenants can never
//!    share a cache file or satisfy each other's lookups.
//! 4. **Content pinning:** versioned buckets pin by `VersionId`, unversioned buckets pin by
//!    `If-Match: "<etag>"`; overwritten objects surface cleanly as
//!    [`PagerError::ExternalContentChanged`], never torn data.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

#[cfg(not(unix))]
use std::io::{Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::FileExt;

use rvisor_blob::{
    BlobError, BucketMountGrant, ExternalObjectRef, ExternalPin, ExternalRangeStore, hash_data,
    hex_encode, validate_key_within_prefix,
};
use rvisor_protocol::{JobId, PlacementEpoch, TenantId};

use crate::error::{ErrorCode, PagerError};
use crate::presence::cleanup_tmp_files;

/// Worker-supplied authoritative registration describing a sandbox's identity and permissions.
///
/// The pager checks every external resolve, peer transfer, and volume relay call against this
/// registration rather than trusting claims from the warden.
#[derive(Clone, Debug)]
pub struct SandboxRegistration {
    /// Globally unique job identifier of the sandbox.
    pub job_id: JobId,
    /// Owning tenant identifier.
    pub tenant_id: TenantId,
    /// Authoritative per-job placement epoch stamped onto outbound volume relay calls.
    pub placement_epoch: PlacementEpoch,
    /// External bucket mount grants authorized for this sandbox.
    pub bucket_grants: Vec<BucketMountGrant>,
    /// Shared volume IDs this sandbox is allowed to call through the volume relay.
    pub volume_allowlist: Vec<u64>,
    /// Optional kernel-authenticated peer UID checked via `SO_PEERCRED` on Unix socket attach.
    pub expected_peer_uid: Option<u32>,
    /// Optional kernel-authenticated peer PID checked via `SO_PEERCRED` on Unix socket attach.
    pub expected_peer_pid: Option<i32>,
}

impl SandboxRegistration {
    /// Construct a minimal registration with no external grants or volumes.
    pub fn new(job_id: JobId, tenant_id: TenantId, placement_epoch: PlacementEpoch) -> Self {
        Self {
            job_id,
            tenant_id,
            placement_epoch,
            bucket_grants: Vec::new(),
            volume_allowlist: Vec::new(),
            expected_peer_uid: None,
            expected_peer_pid: None,
        }
    }

    /// Attach external bucket mount grants.
    pub fn with_bucket_grants(mut self, grants: Vec<BucketMountGrant>) -> Self {
        self.bucket_grants = grants;
        self
    }

    /// Attach allowed shared volume IDs.
    pub fn with_volume_allowlist(mut self, allowlist: Vec<u64>) -> Self {
        self.volume_allowlist = allowlist;
        self
    }

    /// Require `SO_PEERCRED` UID/PID validation on incoming Unix socket connections.
    pub fn with_expected_peer_cred(mut self, uid: Option<u32>, pid: Option<i32>) -> Self {
        self.expected_peer_uid = uid;
        self.expected_peer_pid = pid;
        self
    }

    /// Find an authorized [`BucketMountGrant`] for `grant_id` belonging to this sandbox.
    pub fn find_grant(&self, grant_id: u32) -> Option<&BucketMountGrant> {
        self.bucket_grants
            .iter()
            .find(|g| g.grant_id == grant_id && g.tenant_id == self.tenant_id)
    }

    /// Returns `true` if `volume_id` is in this sandbox's worker-registered allowlist.
    pub fn is_volume_allowed(&self, volume_id: u64) -> bool {
        self.volume_allowlist.contains(&volume_id)
    }
}

/// Pluggable backend for content-pinned ranged reads from external object stores.
pub trait ExternalFetcher: Send + Sync {
    /// Register a worker-authorized [`BucketMountGrant`].
    fn register_grant(&self, grant: BucketMountGrant) -> Result<(), BlobError> {
        let _ = grant;
        Ok(())
    }

    /// Revoke a previously registered grant for `(tenant_id, grant_id)`.
    fn revoke_grant(&self, tenant_id: u64, grant_id: u32) {
        let _ = (tenant_id, grant_id);
    }

    /// Resolve the total byte size of a content-pinned external object.
    ///
    /// Must return [`BlobError::ExternalContentChanged`] if an unversioned object's current ETag
    /// no longer matches `pin`. Returning `Ok(None)` indicates the pinned object exists (e.g. a
    /// non-latest version on a versioned bucket) and its range should be fetched directly.
    fn head_pinned(
        &self,
        grant: &BucketMountGrant,
        key: &str,
        pin: &ExternalPin,
    ) -> Result<Option<u64>, BlobError>;

    /// Perform a content-pinned ranged read of `[offset, offset + len)`.
    ///
    /// Must return [`BlobError::ExternalContentChanged`] if the pinned version or ETag no longer
    /// matches.
    fn get_range_pinned(
        &self,
        grant: &BucketMountGrant,
        key: &str,
        pin: &ExternalPin,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, BlobError>;
}

/// Default [`ExternalFetcher`] backed by [`rvisor_blob::ExternalRangeStore`].
#[derive(Debug)]
pub struct ExternalRangeStoreFetcher {
    store: Arc<ExternalRangeStore>,
}

impl ExternalRangeStoreFetcher {
    /// Wrap an [`ExternalRangeStore`].
    pub fn new(store: Arc<ExternalRangeStore>) -> Self {
        Self { store }
    }

    /// Return the underlying [`ExternalRangeStore`].
    pub fn store(&self) -> &Arc<ExternalRangeStore> {
        &self.store
    }
}

impl ExternalFetcher for ExternalRangeStoreFetcher {
    fn register_grant(&self, grant: BucketMountGrant) -> Result<(), BlobError> {
        self.store.register_grant(grant)
    }

    fn revoke_grant(&self, tenant_id: u64, grant_id: u32) {
        let _ = self.store.revoke_grant(tenant_id, grant_id);
    }

    fn head_pinned(
        &self,
        grant: &BucketMountGrant,
        key: &str,
        pin: &ExternalPin,
    ) -> Result<Option<u64>, BlobError> {
        let (obj_ref, meta) = self
            .store
            .head_and_pin(grant.tenant_id, grant.grant_id, key)?;
        match (pin, &obj_ref.pin) {
            (ExternalPin::Etag(expected), ExternalPin::Etag(actual)) => {
                if normalize_etag_str(expected) != normalize_etag_str(actual) {
                    return Err(BlobError::ExternalContentChanged {
                        bucket: grant.bucket.clone(),
                        key: key.to_owned(),
                        expected_pin: pin.to_string(),
                    });
                }
                Ok(Some(meta.size))
            }
            (ExternalPin::Etag(_), ExternalPin::VersionId(_)) => {
                // Verify ETag conditionally via 0-byte pinned check.
                let obj = ExternalObjectRef {
                    grant_id: grant.grant_id,
                    key: key.to_owned(),
                    pin: pin.clone(),
                };
                self.store.get_range(grant.tenant_id, &obj, 0, 0)?;
                Ok(Some(meta.size))
            }
            (ExternalPin::VersionId(expected), ExternalPin::VersionId(actual)) => {
                if expected == actual {
                    Ok(Some(meta.size))
                } else {
                    // Older pinned version on a versioned bucket: confirm it still exists.
                    let obj = ExternalObjectRef {
                        grant_id: grant.grant_id,
                        key: key.to_owned(),
                        pin: pin.clone(),
                    };
                    self.store.get_range(grant.tenant_id, &obj, 0, 0)?;
                    Ok(None)
                }
            }
            (ExternalPin::VersionId(_), ExternalPin::Etag(_)) => {
                Err(BlobError::ExternalContentChanged {
                    bucket: grant.bucket.clone(),
                    key: key.to_owned(),
                    expected_pin: pin.to_string(),
                })
            }
        }
    }

    fn get_range_pinned(
        &self,
        grant: &BucketMountGrant,
        key: &str,
        pin: &ExternalPin,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, BlobError> {
        let obj = ExternalObjectRef {
            grant_id: grant.grant_id,
            key: key.to_owned(),
            pin: pin.clone(),
        };
        self.store.get_range(grant.tenant_id, &obj, offset, len)
    }
}

/// Resolved external object range returned by [`ExternalCache::resolve`].
#[derive(Debug)]
pub struct ResolvedExternalRange {
    /// Read-only file handle referring to the tenant-scoped sparse cache file.
    pub file: File,
    /// Starting byte offset of the present fetch-unit span.
    pub present_offset: u64,
    /// Byte length of the present fetch-unit span.
    pub present_len: u64,
    /// Total byte length of the external object.
    pub total_len: u64,
    /// Tenant-scoped cache file path (`<cache_dir>/ext/<tenant_id>/<hash>`).
    pub cache_path: PathBuf,
}

/// Compute the deterministic 64-hex hash of `(bucket, key, pin)` used as the filename under
/// `<cache_dir>/ext/<tenant_id>/`.
pub fn external_object_hash(bucket: &str, key: &str, pin: &ExternalPin) -> String {
    let mut buf = Vec::with_capacity(bucket.len() + key.len() + 64);
    buf.extend_from_slice(b"rvisor-ext-v1\0");
    buf.extend_from_slice(&(bucket.len() as u32).to_le_bytes());
    buf.extend_from_slice(bucket.as_bytes());
    buf.extend_from_slice(&(key.len() as u32).to_le_bytes());
    buf.extend_from_slice(key.as_bytes());
    match pin {
        ExternalPin::VersionId(v) => {
            buf.push(1);
            buf.extend_from_slice(&(v.len() as u32).to_le_bytes());
            buf.extend_from_slice(v.as_bytes());
        }
        ExternalPin::Etag(e) => {
            buf.push(2);
            let norm = normalize_etag_str(e);
            buf.extend_from_slice(&(norm.len() as u32).to_le_bytes());
            buf.extend_from_slice(norm.as_bytes());
        }
    }
    let id = hash_data(&buf);
    hex_encode(&id.digest)
}

#[derive(Debug)]
struct ExtCachedObject {
    path: PathBuf,
    total_len: u64,
    present_units: HashSet<u32>,
}

struct ExtInflight {
    state: Mutex<ExtInflightState>,
    cv: Condvar,
}

enum ExtInflightState {
    Running,
    Done(Result<(), (ErrorCode, String)>),
}

impl ExtInflight {
    fn new() -> Self {
        Self {
            state: Mutex::new(ExtInflightState::Running),
            cv: Condvar::new(),
        }
    }

    fn wait(&self) -> Result<(), PagerError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match &*guard {
                ExtInflightState::Running => {
                    guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
                ExtInflightState::Done(Ok(())) => return Ok(()),
                ExtInflightState::Done(Err((code, msg))) => {
                    return Err(PagerError::from_wire(*code, msg.clone()));
                }
            }
        }
    }

    fn complete(&self, res: Result<(), (ErrorCode, String)>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *guard = ExtInflightState::Done(res);
        self.cv.notify_all();
    }
}

type ExtCacheKey = (TenantId, String);
type ExtInflightKey = (TenantId, String, u32);
type ExtInflightMap = Mutex<HashMap<ExtInflightKey, Arc<ExtInflight>>>;

/// Strictly tenant-isolated sparse file cache for external bucket mounts (`A:F13`).
pub struct ExternalCache {
    ext_dir: PathBuf,
    fetch_unit_bytes: usize,
    fetcher: Arc<dyn ExternalFetcher>,
    objects: Mutex<HashMap<ExtCacheKey, ExtCachedObject>>,
    inflight: ExtInflightMap,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl fmt::Debug for ExternalCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalCache")
            .field("ext_dir", &self.ext_dir)
            .field("fetch_unit_bytes", &self.fetch_unit_bytes)
            .field("hits", &self.hits.load(Ordering::Relaxed))
            .field("misses", &self.misses.load(Ordering::Relaxed))
            .finish()
    }
}

impl ExternalCache {
    /// Initialize an [`ExternalCache`] rooted at `<cache_dir>/ext/`.
    pub fn new(
        cache_dir: &Path,
        fetch_unit_bytes: usize,
        fetcher: Arc<dyn ExternalFetcher>,
    ) -> Result<Self, PagerError> {
        if fetch_unit_bytes == 0 {
            return Err(PagerError::InvalidConfig(
                "external fetch_unit_bytes must be non-zero".into(),
            ));
        }
        let ext_dir = cache_dir.join("ext");
        fs::create_dir_all(&ext_dir)?;
        cleanup_tmp_files(&ext_dir)?;
        Ok(Self {
            ext_dir,
            fetch_unit_bytes,
            fetcher,
            objects: Mutex::new(HashMap::new()),
            inflight: Mutex::new(HashMap::new()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        })
    }

    /// Return the underlying [`ExternalFetcher`].
    pub fn fetcher(&self) -> &Arc<dyn ExternalFetcher> {
        &self.fetcher
    }

    /// Compute the tenant-scoped cache file path `<cache_dir>/ext/<tenant_id>/<hash>`.
    pub fn object_cache_path(
        &self,
        tenant_id: TenantId,
        bucket: &str,
        key: &str,
        pin: &ExternalPin,
    ) -> PathBuf {
        let hash = external_object_hash(bucket, key, pin);
        self.ext_dir.join(tenant_id.to_string()).join(hash)
    }

    /// Register all bucket grants of `reg` with the underlying [`ExternalFetcher`], verifying
    /// every grant belongs to `reg.tenant_id`.
    pub fn register_sandbox_grants(&self, reg: &SandboxRegistration) -> Result<(), PagerError> {
        for grant in &reg.bucket_grants {
            if grant.tenant_id != reg.tenant_id {
                return Err(PagerError::Unauthorized(format!(
                    "grant {} tenant {} does not match sandbox {:?} tenant {}",
                    grant.grant_id, grant.tenant_id, reg.job_id, reg.tenant_id
                )));
            }
            self.fetcher.register_grant(grant.clone())?;
        }
        Ok(())
    }

    /// Resolve `[offset, offset + len)` of an external bucket object authorized by `reg`.
    pub fn resolve(
        &self,
        reg: &SandboxRegistration,
        grant_id: u32,
        key: &str,
        pin: &ExternalPin,
        offset: u64,
        len: u64,
    ) -> Result<ResolvedExternalRange, PagerError> {
        // Step 1: Strictly authorize grant ownership against worker registration (`A:F13`).
        let grant = reg.find_grant(grant_id).ok_or_else(|| {
            PagerError::Unauthorized(format!(
                "sandbox {:?} (tenant {}) is not authorized for external grant {grant_id}",
                reg.job_id, reg.tenant_id
            ))
        })?;

        // Step 2: Enforce prefix containment & reject path traversal.
        validate_key_within_prefix(&grant.prefix, key)?;

        // Step 3: Derive strictly tenant-scoped path `<cache_dir>/ext/<tenant_id>/<hash>`.
        let hash = external_object_hash(&grant.bucket, key, pin);
        let tenant_dir = self.ext_dir.join(reg.tenant_id.to_string());
        fs::create_dir_all(&tenant_dir)?;
        let cache_path = tenant_dir.join(&hash);
        let cache_key = (reg.tenant_id, hash.clone());
        let unit_size = self.fetch_unit_bytes as u64;

        // Step 4: Determine total_len (from in-memory tenant cache or pinned HEAD).
        let cached_total = {
            let guard = self.objects.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(&cache_key).map(|o| o.total_len)
        };

        let total_len = match cached_total {
            Some(t) => t,
            None => match self.fetcher.head_pinned(grant, key, pin)? {
                Some(t) => t,
                None => {
                    // Older pinned version on a versioned bucket: fetch requested range directly.
                    let len_usize = usize::try_from(len).map_err(|_| {
                        PagerError::InvalidRequest("external range len exceeds usize".into())
                    })?;
                    let bytes = self
                        .fetcher
                        .get_range_pinned(grant, key, pin, offset, len_usize)?;
                    let end =
                        offset
                            .checked_add(bytes.len() as u64)
                            .ok_or(PagerError::OutOfBounds {
                                offset,
                                len,
                                total: u64::MAX,
                            })?;
                    let file = OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create(true)
                        .truncate(false)
                        .open(&cache_path)?;
                    if file.metadata()?.len() < end {
                        file.set_len(end)?;
                    }
                    write_all_at_offset(&file, &bytes, offset)?;
                    drop(file);
                    let ro = File::open(&cache_path)?;
                    return Ok(ResolvedExternalRange {
                        file: ro,
                        present_offset: offset,
                        present_len: bytes.len() as u64,
                        total_len: end,
                        cache_path,
                    });
                }
            },
        };

        // Step 5: Bounds check & compute fetch units covering `[offset, offset + len)`.
        let end = offset.checked_add(len).ok_or(PagerError::OutOfBounds {
            offset,
            len,
            total: total_len,
        })?;
        if end > total_len {
            return Err(PagerError::OutOfBounds {
                offset,
                len,
                total: total_len,
            });
        }

        if total_len == 0 || (len == 0 && offset == total_len) {
            let _ = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&cache_path)?;
            let ro = File::open(&cache_path)?;
            return Ok(ResolvedExternalRange {
                file: ro,
                present_offset: 0,
                present_len: 0,
                total_len,
                cache_path,
            });
        }

        let first_unit = (offset / unit_size) as u32;
        let last_unit = if len == 0 {
            first_unit
        } else {
            ((end - 1) / unit_size) as u32
        };

        for unit_idx in first_unit..=last_unit {
            let is_hit = {
                let guard = self.objects.lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .get(&cache_key)
                    .is_some_and(|o| o.present_units.contains(&unit_idx))
            };
            if is_hit {
                self.hits.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            self.misses.fetch_add(1, Ordering::Relaxed);
            self.fetch_unit(
                reg.tenant_id,
                &hash,
                &cache_path,
                grant,
                key,
                pin,
                total_len,
                unit_idx,
            )?;
        }

        let present_offset = u64::from(first_unit) * unit_size;
        let present_end = (u64::from(last_unit) + 1)
            .saturating_mul(unit_size)
            .min(total_len);
        let present_len = present_end.saturating_sub(present_offset);
        let ro = File::open(&cache_path)?;
        Ok(ResolvedExternalRange {
            file: ro,
            present_offset,
            present_len,
            total_len,
            cache_path,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn fetch_unit(
        &self,
        tenant_id: TenantId,
        hash: &str,
        cache_path: &Path,
        grant: &BucketMountGrant,
        key: &str,
        pin: &ExternalPin,
        total_len: u64,
        unit_idx: u32,
    ) -> Result<(), PagerError> {
        let inflight_key = (tenant_id, hash.to_owned(), unit_idx);
        let (op, is_leader) = {
            let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&inflight_key) {
                (Arc::clone(existing), false)
            } else {
                let op = Arc::new(ExtInflight::new());
                map.insert(inflight_key.clone(), Arc::clone(&op));
                (op, true)
            }
        };

        if !is_leader {
            return op.wait();
        }

        struct Cleanup<'a> {
            map: &'a ExtInflightMap,
            key: ExtInflightKey,
            op: Arc<ExtInflight>,
            done: bool,
        }
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                self.map
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&self.key);
                if !self.done {
                    self.op.complete(Err((
                        ErrorCode::Internal,
                        "external fetch aborted unexpectedly".into(),
                    )));
                }
            }
        }

        let mut cleanup = Cleanup {
            map: &self.inflight,
            key: inflight_key,
            op: Arc::clone(&op),
            done: false,
        };

        let unit_size = self.fetch_unit_bytes as u64;
        let unit_offset = u64::from(unit_idx) * unit_size;
        let unit_end = unit_offset.saturating_add(unit_size).min(total_len);
        let unit_len = usize::try_from(unit_end.saturating_sub(unit_offset))
            .map_err(|_| PagerError::InvalidConfig("external unit_len exceeds usize".into()))?;

        let result = (|| -> Result<(), PagerError> {
            let bytes = self
                .fetcher
                .get_range_pinned(grant, key, pin, unit_offset, unit_len)?;
            if bytes.len() != unit_len {
                return Err(PagerError::ExternalContentChanged(format!(
                    "s3://{}/{key} returned {} bytes, expected {unit_len}",
                    grant.bucket,
                    bytes.len()
                )));
            }

            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(cache_path)?;
            if file.metadata()?.len() != total_len {
                file.set_len(total_len)?;
            }
            write_all_at_offset(&file, &bytes, unit_offset)?;

            let mut guard = self.objects.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard
                .entry((tenant_id, hash.to_owned()))
                .or_insert_with(|| ExtCachedObject {
                    path: cache_path.to_path_buf(),
                    total_len,
                    present_units: HashSet::new(),
                });
            entry.present_units.insert(unit_idx);
            let _ = &entry.path;
            Ok(())
        })();

        match &result {
            Ok(()) => {
                cleanup.op.complete(Ok(()));
                cleanup.done = true;
            }
            Err(err) => {
                cleanup.op.complete(Err(err.to_wire()));
                cleanup.done = true;
            }
        }
        result
    }
}

fn normalize_etag_str(raw: &str) -> &str {
    raw.trim().trim_matches('"')
}

#[cfg(unix)]
fn write_all_at_offset(file: &File, data: &[u8], offset: u64) -> std::io::Result<()> {
    file.write_all_at(data, offset)
}

#[cfg(not(unix))]
fn write_all_at_offset(mut file: &File, data: &[u8], offset: u64) -> std::io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(data)
}
