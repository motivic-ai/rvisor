//! Worker-authorized external bucket mount resolution and strictly tenant-isolated caching.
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
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::SystemTime;

#[cfg(not(unix))]
use std::io::{Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};

/// Platform `O_NONBLOCK` flag passed to `OpenOptionsExt::custom_flags` so cache-file opens never
/// stall for `lease-break-time` when a descriptor holder acquires an `F_SETLEASE` lease.
#[cfg(target_os = "linux")]
const O_NONBLOCK_FLAG: i32 = 0o4000;
#[cfg(target_os = "macos")]
const O_NONBLOCK_FLAG: i32 = 0x0004;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
const O_NONBLOCK_FLAG: i32 = 0o4000;

/// Maximum retries when detaching a leased or concurrently unlinked cache file.
const MAX_LEASE_RETRIES: usize = 4;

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

/// Point-in-time metrics and budget accounting snapshot for [`ExternalCache`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExternalCacheStats {
    /// Number of currently tracked cached external objects across all tenants.
    pub cached_objects: usize,
    /// Total accounted bytes across all cached external objects.
    pub accounted_bytes: u64,
    /// Configured global byte budget (`None` = unlimited).
    pub max_cache_bytes: Option<u64>,
    /// Configured per-tenant byte budget (`None` = unlimited).
    pub max_tenant_bytes: Option<u64>,
    /// Total fetch-unit cache hits.
    pub hits: u64,
    /// Total fetch-unit cache misses.
    pub misses: u64,
    /// Total objects evicted by LRU eviction.
    pub evictions: u64,
    /// Total bytes reclaimed by LRU eviction.
    pub evicted_bytes: u64,
    /// Total resolves refused with [`PagerError::QuotaExceeded`].
    pub quota_denials: u64,
    /// Total leased cache files detached after `O_NONBLOCK` returned `WouldBlock`.
    pub lease_detachments: u64,
    /// Number of pre-existing external cache files discovered during startup scan.
    pub recovered_objects: usize,
    /// Total bytes discovered during startup scan.
    pub recovered_bytes: u64,
}

#[derive(Debug)]
struct ExtCachedObject {
    path: PathBuf,
    total_len: u64,
    accounted_bytes: u64,
    present_units: HashSet<u32>,
    last_access_seq: u64,
    generation: u64,
    file_id: Option<(u64, u64)>,
    /// True for entries discovered on startup whose unit presence is unknown until re-fetched.
    recovered_only: bool,
}

#[derive(Debug, Default)]
struct ExtCacheState {
    objects: HashMap<ExtCacheKey, ExtCachedObject>,
    accounted_bytes: u64,
    tenant_bytes: HashMap<TenantId, u64>,
    /// Sum of `reserved_target(k).saturating_sub(accounted(k))` across all keys.
    reserved_bytes: u64,
    /// Per-tenant sum of `reserved_target(k).saturating_sub(accounted(k))`.
    tenant_reserved: HashMap<TenantId, u64>,
    /// Per-key cached excess `reserved_target(k).saturating_sub(accounted(k))` currently reflected
    /// in `reserved_bytes` and `tenant_reserved`.
    in_flight_excess: HashMap<ExtCacheKey, u64>,
    /// Target sizes registered by all active reservation handles for each key.
    in_flight_targets: HashMap<ExtCacheKey, Vec<u64>>,
    next_seq: u64,
    next_gen: u64,
    evictions: u64,
    evicted_bytes: u64,
    lease_detachments: u64,
}

impl ExtCacheState {
    fn next_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.saturating_add(1);
        self.next_seq
    }

    fn next_gen(&mut self) -> u64 {
        self.next_gen = self.next_gen.saturating_add(1);
        self.next_gen
    }

    fn global_used(&self) -> u64 {
        self.accounted_bytes.saturating_add(self.reserved_bytes)
    }

    fn tenant_accounted(&self, tenant_id: TenantId) -> u64 {
        self.tenant_bytes.get(&tenant_id).copied().unwrap_or(0)
    }

    fn tenant_used(&self, tenant_id: TenantId) -> u64 {
        self.tenant_accounted(tenant_id)
            .saturating_add(self.tenant_reserved.get(&tenant_id).copied().unwrap_or(0))
    }

    fn is_fetching(&self, key: &ExtCacheKey) -> bool {
        self.in_flight_targets
            .get(key)
            .is_some_and(|targets| !targets.is_empty())
    }

    fn reserved_target(&self, key: &ExtCacheKey) -> u64 {
        self.in_flight_targets
            .get(key)
            .and_then(|targets| targets.iter().copied().max())
            .unwrap_or(0)
    }

    fn add_accounted(&mut self, tenant_id: TenantId, bytes: u64) {
        if bytes == 0 {
            return;
        }
        self.accounted_bytes = self.accounted_bytes.saturating_add(bytes);
        *self.tenant_bytes.entry(tenant_id).or_insert(0) =
            self.tenant_accounted(tenant_id).saturating_add(bytes);
    }

    fn sub_accounted(&mut self, tenant_id: TenantId, bytes: u64) {
        if bytes == 0 {
            return;
        }
        self.accounted_bytes = self.accounted_bytes.saturating_sub(bytes);
        if let Some(t) = self.tenant_bytes.get_mut(&tenant_id) {
            *t = t.saturating_sub(bytes);
            if *t == 0 {
                self.tenant_bytes.remove(&tenant_id);
            }
        }
    }

    /// Reconcile `reserved_bytes` and `tenant_reserved` for `key` so that `key`'s total budget
    /// charge is always exact: `max(accounted_bytes(key), reserved_target(key))`.
    fn reconcile_key_reserved(&mut self, key: &ExtCacheKey) {
        let accounted = self
            .objects
            .get(key)
            .map(|o| o.accounted_bytes)
            .unwrap_or(0);
        let reserved_target = self.reserved_target(key);
        let new_excess = reserved_target.saturating_sub(accounted);
        let old_excess = self.in_flight_excess.get(key).copied().unwrap_or(0);
        if new_excess > old_excess {
            let diff = new_excess - old_excess;
            self.reserved_bytes = self.reserved_bytes.saturating_add(diff);
            *self.tenant_reserved.entry(key.0).or_insert(0) = self
                .tenant_reserved
                .get(&key.0)
                .copied()
                .unwrap_or(0)
                .saturating_add(diff);
        } else if old_excess > new_excess {
            let diff = old_excess - new_excess;
            self.reserved_bytes = self.reserved_bytes.saturating_sub(diff);
            if let Some(t) = self.tenant_reserved.get_mut(&key.0) {
                *t = t.saturating_sub(diff);
                if *t == 0 {
                    self.tenant_reserved.remove(&key.0);
                }
            }
        }
        if new_excess == 0 {
            self.in_flight_excess.remove(key);
        } else {
            self.in_flight_excess.insert(key.clone(), new_excess);
        }
        #[cfg(debug_assertions)]
        self.debug_assert_invariants();
    }

    #[cfg(debug_assertions)]
    fn debug_assert_invariants(&self) {
        let sum_accounted: u64 = self.objects.values().map(|o| o.accounted_bytes).sum();
        debug_assert_eq!(self.accounted_bytes, sum_accounted);
        let mut keys: HashSet<&ExtCacheKey> = self.objects.keys().collect();
        keys.extend(self.in_flight_targets.keys());
        let sum_charge: u64 = keys
            .iter()
            .map(|k| {
                let acc = self.objects.get(*k).map_or(0, |o| o.accounted_bytes);
                let res = self.reserved_target(k);
                acc.max(res)
            })
            .sum();
        debug_assert_eq!(self.global_used(), sum_charge);
    }

    fn set_entry_accounted(&mut self, key: &ExtCacheKey, new_bytes: u64) {
        let Some(entry) = self.objects.get_mut(key) else {
            return;
        };
        let old_bytes = entry.accounted_bytes;
        entry.accounted_bytes = new_bytes;
        if new_bytes >= old_bytes {
            self.add_accounted(key.0, new_bytes - old_bytes);
        } else {
            self.sub_accounted(key.0, old_bytes - new_bytes);
        }
        self.reconcile_key_reserved(key);
    }

    fn remove_object_entry(&mut self, key: &ExtCacheKey) -> Option<ExtCachedObject> {
        let removed = self.objects.remove(key)?;
        self.sub_accounted(key.0, removed.accounted_bytes);
        self.reconcile_key_reserved(key);
        Some(removed)
    }

    fn push_reservation(&mut self, key: &ExtCacheKey, target_bytes: u64) {
        self.in_flight_targets
            .entry(key.clone())
            .or_default()
            .push(target_bytes);
        self.reconcile_key_reserved(key);
    }

    fn pop_reservation(&mut self, key: &ExtCacheKey, target_bytes: u64) {
        if let Some(targets) = self.in_flight_targets.get_mut(key) {
            if let Some(pos) = targets.iter().position(|&t| t == target_bytes) {
                targets.swap_remove(pos);
            }
            if targets.is_empty() {
                self.in_flight_targets.remove(key);
            }
        }
        self.reconcile_key_reserved(key);
    }
}

struct ExtReservationGuard<'a> {
    state: &'a Mutex<ExtCacheState>,
    key: ExtCacheKey,
    target_bytes: u64,
    active: bool,
}

impl ExtReservationGuard<'_> {
    /// Update the cached object's accounted bytes to `final_bytes` while keeping the key-level
    /// reservation armed until the caller opens its shared read descriptor.
    fn commit_bytes(
        &mut self,
        path: &Path,
        total_len: u64,
        final_bytes: u64,
        file_id: Option<(u64, u64)>,
        mark_verified: bool,
    ) -> u64 {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let seq = guard.next_seq();
        let generation = if guard.objects.contains_key(&self.key) {
            let entry = guard.objects.get_mut(&self.key).expect("checked");
            entry.total_len = total_len;
            entry.last_access_seq = seq;
            if file_id.is_some() {
                entry.file_id = file_id;
            }
            if mark_verified {
                entry.recovered_only = false;
            }
            entry.generation
        } else {
            let generation = guard.next_gen();
            guard.objects.insert(
                self.key.clone(),
                ExtCachedObject {
                    path: path.to_path_buf(),
                    total_len,
                    accounted_bytes: 0,
                    present_units: HashSet::new(),
                    last_access_seq: seq,
                    generation,
                    file_id,
                    recovered_only: !mark_verified,
                },
            );
            generation
        };
        guard.set_entry_accounted(&self.key, final_bytes);
        generation
    }
}

impl Drop for ExtReservationGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // Defense in depth: if an entry exists for this key with fewer accounted bytes than its
        // on-disk length, bring its accounted bytes up to `total_len` before releasing this handle.
        if let Some(target_len) = guard
            .objects
            .get(&self.key)
            .filter(|o| o.accounted_bytes < o.total_len)
            .map(|o| o.total_len)
        {
            guard.set_entry_accounted(&self.key, target_len);
        }
        guard.pop_reservation(&self.key, self.target_bytes);
    }
}

struct ExtInflight {
    state: Mutex<ExtInflightState>,
    cv: Condvar,
}

enum ExtInflightState {
    Running,
    Done(Result<bool, (ErrorCode, String)>),
}

impl ExtInflight {
    fn new() -> Self {
        Self {
            state: Mutex::new(ExtInflightState::Running),
            cv: Condvar::new(),
        }
    }

    fn wait(&self) -> Result<bool, PagerError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match &*guard {
                ExtInflightState::Running => {
                    guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
                ExtInflightState::Done(Ok(detached)) => return Ok(*detached),
                ExtInflightState::Done(Err((code, msg))) => {
                    return Err(PagerError::from_wire(*code, msg.clone()));
                }
            }
        }
    }

    fn complete(&self, res: Result<bool, (ErrorCode, String)>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *guard = ExtInflightState::Done(res);
        self.cv.notify_all();
    }
}

type ExtCacheKey = (TenantId, String);
type ExtInflightKey = (TenantId, String, u32);
type ExtInflightMap = Mutex<HashMap<ExtInflightKey, Arc<ExtInflight>>>;

/// Strictly tenant-isolated sparse file cache for external bucket mounts.
pub struct ExternalCache {
    ext_dir: PathBuf,
    fetch_unit_bytes: usize,
    max_cache_bytes: Option<u64>,
    max_tenant_bytes: Option<u64>,
    fetcher: Arc<dyn ExternalFetcher>,
    state: Mutex<ExtCacheState>,
    inflight: ExtInflightMap,
    hits: AtomicU64,
    misses: AtomicU64,
    quota_denials: AtomicU64,
    recovered_objects: usize,
    recovered_bytes: u64,
}

impl fmt::Debug for ExternalCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalCache")
            .field("ext_dir", &self.ext_dir)
            .field("fetch_unit_bytes", &self.fetch_unit_bytes)
            .field("max_cache_bytes", &self.max_cache_bytes)
            .field("max_tenant_bytes", &self.max_tenant_bytes)
            .field("hits", &self.hits.load(Ordering::Relaxed))
            .field("misses", &self.misses.load(Ordering::Relaxed))
            .field("quota_denials", &self.quota_denials.load(Ordering::Relaxed))
            .finish()
    }
}

impl ExternalCache {
    /// Initialize an [`ExternalCache`] rooted at `<cache_dir>/ext/` with no byte caps (backward
    /// compatible default; configure caps via [`Self::with_budgets`], [`Self::with_max_cache_bytes`],
    /// or [`Self::with_max_tenant_bytes`]).
    pub fn new(
        cache_dir: &Path,
        fetch_unit_bytes: usize,
        fetcher: Arc<dyn ExternalFetcher>,
    ) -> Result<Self, PagerError> {
        Self::with_budgets(cache_dir, fetch_unit_bytes, None, None, fetcher)
    }

    /// Initialize an [`ExternalCache`] rooted at `<cache_dir>/ext/` with optional global and
    /// per-tenant byte budgets, scanning any pre-existing files under `<cache_dir>/ext/<tenant>/`
    /// so restarts inherit accurate byte accounting.
    pub fn with_budgets(
        cache_dir: &Path,
        fetch_unit_bytes: usize,
        max_cache_bytes: Option<u64>,
        max_tenant_bytes: Option<u64>,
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

        let mut state = ExtCacheState::default();
        let (recovered_objects, recovered_bytes) = scan_existing_ext_dir(&ext_dir, &mut state)?;

        Ok(Self {
            ext_dir,
            fetch_unit_bytes,
            max_cache_bytes,
            max_tenant_bytes,
            fetcher,
            state: Mutex::new(state),
            inflight: Mutex::new(HashMap::new()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            quota_denials: AtomicU64::new(0),
            recovered_objects,
            recovered_bytes,
        })
    }

    /// Configure the global external cache byte budget (`None` = unlimited).
    pub fn with_max_cache_bytes(mut self, max_bytes: Option<u64>) -> Self {
        self.max_cache_bytes = max_bytes;
        self
    }

    /// Configure the per-tenant external cache byte budget (`None` = unlimited).
    pub fn with_max_tenant_bytes(mut self, max_bytes: Option<u64>) -> Self {
        self.max_tenant_bytes = max_bytes;
        self
    }

    /// Return the configured global byte budget, if any.
    pub fn max_cache_bytes(&self) -> Option<u64> {
        self.max_cache_bytes
    }

    /// Return the configured per-tenant byte budget, if any.
    pub fn max_tenant_bytes(&self) -> Option<u64> {
        self.max_tenant_bytes
    }

    /// Return the currently accounted bytes for `tenant_id`.
    pub fn tenant_bytes(&self, tenant_id: TenantId) -> u64 {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.tenant_accounted(tenant_id)
    }

    /// Return a point-in-time [`ExternalCacheStats`] snapshot.
    pub fn stats(&self) -> ExternalCacheStats {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        ExternalCacheStats {
            cached_objects: guard.objects.len(),
            accounted_bytes: guard.accounted_bytes,
            max_cache_bytes: self.max_cache_bytes,
            max_tenant_bytes: self.max_tenant_bytes,
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            evictions: guard.evictions,
            evicted_bytes: guard.evicted_bytes,
            quota_denials: self.quota_denials.load(Ordering::Relaxed),
            lease_detachments: guard.lease_detachments,
            recovered_objects: self.recovered_objects,
            recovered_bytes: self.recovered_bytes,
        }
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
        // Step 1: Strictly authorize grant ownership against worker registration.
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

        let mut last_would_block: Option<std::io::Error> = None;
        for _attempt in 0..=MAX_LEASE_RETRIES {
            // Step 4: Determine total_len (from verified in-memory tenant cache or pinned HEAD).
            let cached_total = {
                let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .objects
                    .get(&cache_key)
                    .filter(|o| !o.recovered_only)
                    .map(|o| o.total_len)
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
                        let est_end = offset.checked_add(len).ok_or(PagerError::OutOfBounds {
                            offset,
                            len,
                            total: u64::MAX,
                        })?;
                        self.check_single_object_cap(reg.tenant_id, est_end)?;
                        self.misses.fetch_add(1, Ordering::Relaxed);
                        let bytes = self
                            .fetcher
                            .get_range_pinned(grant, key, pin, offset, len_usize)?;
                        let end = offset.checked_add(bytes.len() as u64).ok_or(
                            PagerError::OutOfBounds {
                                offset,
                                len,
                                total: u64::MAX,
                            },
                        )?;
                        let mut reservation =
                            self.reserve_budget(reg.tenant_id, &cache_key, end)?;
                        let (file, _, _) =
                            self.open_rw_with_lease_detach(&cache_key, &cache_path)?;
                        let file_id = file.metadata().ok().and_then(|m| file_dev_ino(&m));
                        let write_res = (|| -> Result<u64, PagerError> {
                            let cur_len = file.metadata()?.len();
                            let final_len = cur_len.max(end);
                            if cur_len < end {
                                file.set_len(end)?;
                            }
                            write_all_at_offset(&file, &bytes, offset)?;
                            Ok(final_len)
                        })();
                        drop(file);
                        let final_len = match write_res {
                            Ok(fl) => fl,
                            Err(e) => {
                                self.remove_orphan_ext_file(&cache_key, &cache_path, file_id);
                                return Err(e);
                            }
                        };
                        let generation = reservation.commit_bytes(
                            &cache_path,
                            final_len,
                            final_len,
                            file_id,
                            false,
                        );
                        match open_shared_nonblock(&cache_path) {
                            Ok(ro) => {
                                let ro_file_id = ro.metadata().ok().and_then(|m| file_dev_ino(&m));
                                let matches = match (file_id, ro_file_id) {
                                    (Some(exp), Some(act)) => exp == act,
                                    _ => {
                                        let guard =
                                            self.state.lock().unwrap_or_else(|e| e.into_inner());
                                        guard
                                            .objects
                                            .get(&cache_key)
                                            .is_some_and(|o| o.generation == generation)
                                    }
                                };
                                if matches {
                                    drop(reservation);
                                    return Ok(ResolvedExternalRange {
                                        file: ro,
                                        present_offset: offset,
                                        present_len: bytes.len() as u64,
                                        total_len: final_len,
                                        cache_path,
                                    });
                                }
                                drop(ro);
                                drop(reservation);
                                continue;
                            }
                            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                                drop(reservation);
                                self.detach_leased_entry(
                                    &cache_key,
                                    &cache_path,
                                    generation,
                                    file_id,
                                );
                                last_would_block = Some(e);
                                continue;
                            }
                            Err(e) if e.kind() == ErrorKind::NotFound => {
                                drop(reservation);
                                self.remove_stale_entry(&cache_key, generation);
                                continue;
                            }
                            Err(e) => return Err(PagerError::Io(e)),
                        }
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
                let mut reservation = self.reserve_budget(reg.tenant_id, &cache_key, total_len)?;
                let (file, _, _) = self.open_rw_with_lease_detach(&cache_key, &cache_path)?;
                let file_id = file.metadata().ok().and_then(|m| file_dev_ino(&m));
                let set_len_res = (|| -> Result<(), PagerError> {
                    if file.metadata()?.len() != total_len {
                        file.set_len(total_len)?;
                    }
                    Ok(())
                })();
                drop(file);
                if let Err(e) = set_len_res {
                    self.remove_orphan_ext_file(&cache_key, &cache_path, file_id);
                    return Err(e);
                }
                let generation =
                    reservation.commit_bytes(&cache_path, total_len, total_len, file_id, true);
                match open_shared_nonblock(&cache_path) {
                    Ok(ro) => {
                        let ro_file_id = ro.metadata().ok().and_then(|m| file_dev_ino(&m));
                        let matches = match (file_id, ro_file_id) {
                            (Some(exp), Some(act)) => exp == act,
                            _ => {
                                let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                                guard
                                    .objects
                                    .get(&cache_key)
                                    .is_some_and(|o| o.generation == generation)
                            }
                        };
                        if matches {
                            drop(reservation);
                            return Ok(ResolvedExternalRange {
                                file: ro,
                                present_offset: 0,
                                present_len: 0,
                                total_len,
                                cache_path,
                            });
                        }
                        drop(ro);
                        drop(reservation);
                        continue;
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        drop(reservation);
                        self.detach_leased_entry(&cache_key, &cache_path, generation, file_id);
                        last_would_block = Some(e);
                        continue;
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => {
                        drop(reservation);
                        self.remove_stale_entry(&cache_key, generation);
                        continue;
                    }
                    Err(e) => return Err(PagerError::Io(e)),
                }
            }

            let first_unit = (offset / unit_size) as u32;
            let last_unit = if len == 0 {
                first_unit
            } else {
                ((end - 1) / unit_size) as u32
            };
            let present_offset = u64::from(first_unit) * unit_size;
            let present_end = (u64::from(last_unit) + 1)
                .saturating_mul(unit_size)
                .min(total_len);
            let present_len = present_end.saturating_sub(present_offset);

            // Fast path: all requested units already present in memory.
            let fast_hit = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let is_all_present = guard.objects.get(&cache_key).is_some_and(|o| {
                    !o.recovered_only
                        && (first_unit..=last_unit).all(|u| o.present_units.contains(&u))
                });
                if is_all_present {
                    let seq = guard.next_seq();
                    let entry = guard.objects.get_mut(&cache_key).expect("checked");
                    entry.last_access_seq = seq;
                    Some((entry.generation, entry.file_id))
                } else {
                    None
                }
            };

            if let Some((generation, expected_file_id)) = fast_hit {
                match open_shared_nonblock(&cache_path) {
                    Ok(ro) => {
                        let ro_file_id = ro.metadata().ok().and_then(|m| file_dev_ino(&m));
                        let still_same = match (expected_file_id, ro_file_id) {
                            (Some(exp), Some(act)) => exp == act,
                            _ => {
                                let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                                guard
                                    .objects
                                    .get(&cache_key)
                                    .is_some_and(|o| o.generation == generation)
                            }
                        };
                        if still_same {
                            self.hits.fetch_add(
                                u64::from(last_unit - first_unit) + 1,
                                Ordering::Relaxed,
                            );
                            return Ok(ResolvedExternalRange {
                                file: ro,
                                present_offset,
                                present_len,
                                total_len,
                                cache_path,
                            });
                        }
                        drop(ro);
                        continue;
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        self.detach_leased_entry(
                            &cache_key,
                            &cache_path,
                            generation,
                            expected_file_id,
                        );
                        last_would_block = Some(e);
                        continue;
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => {
                        self.remove_stale_entry(&cache_key, generation);
                        continue;
                    }
                    Err(e) => return Err(PagerError::Io(e)),
                }
            }

            // Cold / partial-miss path: reserve budget (evicting LRU entries if needed) BEFORE
            // fetching or writing any bytes to disk.
            let reservation = self.reserve_budget(reg.tenant_id, &cache_key, total_len)?;

            for unit_idx in first_unit..=last_unit {
                let is_hit = {
                    let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    guard
                        .objects
                        .get(&cache_key)
                        .is_some_and(|o| !o.recovered_only && o.present_units.contains(&unit_idx))
                };
                if is_hit {
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                self.misses.fetch_add(1, Ordering::Relaxed);
                let _detached = self.fetch_unit(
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

            // Verify every requested unit is present on the current tracked inode, update LRU
            // and accounted bytes, and capture its generation + file_id before opening a shared
            // read descriptor.
            let commit_info = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let is_all_present = guard.objects.get(&cache_key).is_some_and(|o| {
                    !o.recovered_only
                        && (first_unit..=last_unit).all(|u| o.present_units.contains(&u))
                });
                if is_all_present {
                    let seq = guard.next_seq();
                    let (generation, expected_file_id) = {
                        let entry = guard.objects.get_mut(&cache_key).expect("checked");
                        entry.total_len = total_len;
                        entry.last_access_seq = seq;
                        (entry.generation, entry.file_id)
                    };
                    guard.set_entry_accounted(&cache_key, total_len);
                    Some((generation, expected_file_id))
                } else {
                    None
                }
            };

            let Some((generation, expected_file_id)) = commit_info else {
                drop(reservation);
                continue;
            };

            match open_shared_nonblock(&cache_path) {
                Ok(ro) => {
                    let ro_file_id = ro.metadata().ok().and_then(|m| file_dev_ino(&m));
                    let matches = match (expected_file_id, ro_file_id) {
                        (Some(exp), Some(act)) => exp == act,
                        _ => {
                            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                            guard
                                .objects
                                .get(&cache_key)
                                .is_some_and(|o| o.generation == generation)
                        }
                    };
                    if matches {
                        drop(reservation);
                        return Ok(ResolvedExternalRange {
                            file: ro,
                            present_offset,
                            present_len,
                            total_len,
                            cache_path,
                        });
                    }
                    drop(ro);
                    drop(reservation);
                    continue;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    drop(reservation);
                    self.detach_leased_entry(&cache_key, &cache_path, generation, expected_file_id);
                    last_would_block = Some(e);
                    continue;
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    drop(reservation);
                    self.remove_stale_entry(&cache_key, generation);
                    continue;
                }
                Err(e) => return Err(PagerError::Io(e)),
            }
        }

        Err(PagerError::Io(last_would_block.unwrap_or_else(|| {
            std::io::Error::new(
                ErrorKind::WouldBlock,
                format!(
                    "external cache path {} remained leased after {} retries",
                    cache_path.display(),
                    MAX_LEASE_RETRIES
                ),
            )
        })))
    }

    fn check_single_object_cap(
        &self,
        tenant_id: TenantId,
        object_bytes: u64,
    ) -> Result<(), PagerError> {
        if let Some(t_cap) = self.max_tenant_bytes
            && object_bytes > t_cap
        {
            self.quota_denials.fetch_add(1, Ordering::Relaxed);
            return Err(PagerError::QuotaExceeded(format!(
                "external object ({object_bytes} bytes) exceeds tenant {tenant_id} cache budget ({t_cap} bytes)"
            )));
        }
        if let Some(g_cap) = self.max_cache_bytes
            && object_bytes > g_cap
        {
            self.quota_denials.fetch_add(1, Ordering::Relaxed);
            return Err(PagerError::QuotaExceeded(format!(
                "external object ({object_bytes} bytes) exceeds global external cache budget ({g_cap} bytes)"
            )));
        }
        Ok(())
    }

    /// Reserve budget for `target_bytes` of `cache_key`, evicting least-recently-used unlocked
    /// entries (within `tenant_id` for `max_tenant_bytes` and globally for `max_cache_bytes`)
    /// before allowing any bytes to be written. Returns [`PagerError::QuotaExceeded`] without
    /// evicting innocent entries if the budget cannot be satisfied.
    fn reserve_budget(
        &self,
        tenant_id: TenantId,
        cache_key: &ExtCacheKey,
        target_bytes: u64,
    ) -> Result<ExtReservationGuard<'_>, PagerError> {
        self.check_single_object_cap(tenant_id, target_bytes)?;

        let evicted_handles: Vec<File>;

        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let existing_accounted = state
                .objects
                .get(cache_key)
                .map(|o| o.accounted_bytes)
                .unwrap_or(0);
            let existing_target = state.reserved_target(cache_key);
            let current_charge = existing_accounted.max(existing_target);
            let new_charge = current_charge.max(target_bytes);
            let delta = new_charge.saturating_sub(current_charge);

            let mut victims: Vec<(ExtCacheKey, Option<File>, u64)> = Vec::new();
            let mut chosen: HashSet<ExtCacheKey> = HashSet::new();
            let mut tenant_freed: u64 = 0;

            if delta > 0 {
                // Phase 1: Satisfy per-tenant cap by probing LRU unlocked entries of `tenant_id`.
                if let Some(t_cap) = self.max_tenant_bytes {
                    let t_used = state.tenant_used(tenant_id);
                    let t_need = t_used.saturating_add(delta).saturating_sub(t_cap);
                    if t_need > 0 {
                        let mut t_candidates: Vec<(u64, ExtCacheKey)> = state
                            .objects
                            .iter()
                            .filter(|(k, _)| {
                                k.0 == tenant_id && *k != cache_key && !state.is_fetching(k)
                            })
                            .map(|(k, o)| (o.last_access_seq, k.clone()))
                            .collect();
                        t_candidates.sort_unstable_by_key(|(seq, _)| *seq);

                        for (_, cand_key) in t_candidates {
                            if tenant_freed >= t_need {
                                break;
                            }
                            let Some(entry) = state.objects.get(&cand_key) else {
                                continue;
                            };
                            let Ok(lock_opt) = lock_unheld_nonblock(&entry.path) else {
                                continue;
                            };
                            let bytes = entry.accounted_bytes;
                            chosen.insert(cand_key.clone());
                            victims.push((cand_key, lock_opt, bytes));
                            tenant_freed = tenant_freed.saturating_add(bytes);
                        }

                        if tenant_freed < t_need {
                            drop(victims);
                            self.quota_denials.fetch_add(1, Ordering::Relaxed);
                            return Err(PagerError::QuotaExceeded(format!(
                                "tenant {tenant_id} external cache budget ({t_cap} bytes) exhausted: need {delta} more bytes, only {tenant_freed} evictable"
                            )));
                        }
                    }
                }

                // Phase 2: Satisfy global cap by probing LRU unlocked entries across all tenants.
                if let Some(g_cap) = self.max_cache_bytes {
                    let g_used_after_tenant = state.global_used().saturating_sub(tenant_freed);
                    let g_need = g_used_after_tenant
                        .saturating_add(delta)
                        .saturating_sub(g_cap);
                    if g_need > 0 {
                        let mut g_candidates: Vec<(u64, ExtCacheKey)> = state
                            .objects
                            .iter()
                            .filter(|(k, _)| {
                                *k != cache_key && !chosen.contains(*k) && !state.is_fetching(k)
                            })
                            .map(|(k, o)| (o.last_access_seq, k.clone()))
                            .collect();
                        g_candidates.sort_unstable_by_key(|(seq, _)| *seq);

                        let mut global_freed: u64 = 0;
                        for (_, cand_key) in g_candidates {
                            if global_freed >= g_need {
                                break;
                            }
                            let Some(entry) = state.objects.get(&cand_key) else {
                                continue;
                            };
                            let Ok(lock_opt) = lock_unheld_nonblock(&entry.path) else {
                                continue;
                            };
                            let bytes = entry.accounted_bytes;
                            chosen.insert(cand_key.clone());
                            victims.push((cand_key, lock_opt, bytes));
                            global_freed = global_freed.saturating_add(bytes);
                        }

                        if global_freed < g_need {
                            drop(victims);
                            self.quota_denials.fetch_add(1, Ordering::Relaxed);
                            return Err(PagerError::QuotaExceeded(format!(
                                "global external cache budget ({g_cap} bytes) exhausted: need {delta} more bytes, only {} evictable",
                                tenant_freed.saturating_add(global_freed)
                            )));
                        }
                    }
                }
            }

            // Phase 3: Commit all selected evictions by unlinking under the state lock so no
            // concurrent resolver can race and lose a newly created replacement file.
            let mut handles = Vec::with_capacity(victims.len());
            for (victim_key, lock_opt, _) in victims {
                if let Some(removed) = state.remove_object_entry(&victim_key) {
                    state.evictions = state.evictions.saturating_add(1);
                    state.evicted_bytes =
                        state.evicted_bytes.saturating_add(removed.accounted_bytes);
                    let _ = fs::remove_file(&removed.path);
                }
                if let Some(f) = lock_opt {
                    handles.push(f);
                }
            }
            evicted_handles = handles;

            state.push_reservation(cache_key, target_bytes);
        }

        // Drop evicted file handles outside the state lock so the kernel frees blocks without
        // blocking other callers.
        drop(evicted_handles);

        Ok(ExtReservationGuard {
            state: &self.state,
            key: cache_key.clone(),
            target_bytes,
            active: true,
        })
    }

    /// Detach and unlink a cache path whose `O_NONBLOCK` open returned `WouldBlock` (e.g. a
    /// tenant acquired an `F_SETLEASE` lease on a handed-out descriptor), verifying generation
    /// (or observed `(dev, ino)` on the cold path) under the state lock so a newly created
    /// replacement file is never unlinked.
    fn detach_leased_entry(
        &self,
        cache_key: &ExtCacheKey,
        cache_path: &Path,
        expected_gen: u64,
        observed_file_id: Option<(u64, u64)>,
    ) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match state.objects.get(cache_key) {
            Some(entry) if entry.generation == expected_gen => {
                let removed = state.remove_object_entry(cache_key).expect("checked");
                let _ = fs::remove_file(&removed.path);
                state.lease_detachments = state.lease_detachments.saturating_add(1);
            }
            None if expected_gen == 0 => {
                // Pre-existing leased file on disk not yet in state map: verify `(dev, ino)`
                // still matches what we observed before open so two concurrent cold resolvers
                // cannot unlink each other's fresh replacement file.
                #[cfg(unix)]
                let matches = {
                    let on_disk_id = fs::symlink_metadata(cache_path)
                        .ok()
                        .and_then(|m| file_dev_ino(&m));
                    observed_file_id.is_some() && on_disk_id == observed_file_id
                };
                #[cfg(not(unix))]
                let matches = {
                    let _ = observed_file_id;
                    true
                };
                if matches {
                    let _ = fs::remove_file(cache_path);
                    state.lease_detachments = state.lease_detachments.saturating_add(1);
                }
            }
            _ => {
                // Another thread already detached and replaced this key with a newer generation.
            }
        }
    }

    fn remove_stale_entry(&self, cache_key: &ExtCacheKey, expected_gen: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state
            .objects
            .get(cache_key)
            .is_some_and(|e| e.generation == expected_gen)
        {
            let _ = state.remove_object_entry(cache_key);
        }
    }

    /// Remove a newly created cache file after a failed `set_len` / write when it is not tracked
    /// in `state.objects` and the path on disk still refers to `file_id`, preventing orphan files
    /// on disk without unlinking a concurrent resolver's replacement inode.
    fn remove_orphan_ext_file(
        &self,
        cache_key: &ExtCacheKey,
        cache_path: &Path,
        file_id: Option<(u64, u64)>,
    ) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.objects.contains_key(cache_key) {
            return;
        }
        if let Some(expected_id) = file_id {
            let on_disk_id = fs::symlink_metadata(cache_path)
                .ok()
                .and_then(|m| file_dev_ino(&m));
            if on_disk_id != Some(expected_id) {
                return;
            }
        }
        let _ = fs::remove_file(cache_path);
    }

    /// Open `cache_path` read-write with `O_NONBLOCK`, detaching and replacing the inode if an
    /// `F_SETLEASE` lease causes `WouldBlock`. Returns `(file, detached_any, expected_gen)`.
    fn open_rw_with_lease_detach(
        &self,
        cache_key: &ExtCacheKey,
        cache_path: &Path,
    ) -> Result<(File, bool, Option<u64>), PagerError> {
        let mut detached_any = false;
        for attempt in 0..=MAX_LEASE_RETRIES {
            let (observed_gen, observed_file_id) = {
                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let gen_opt = state.objects.get(cache_key).map(|e| e.generation);
                let fid = fs::symlink_metadata(cache_path)
                    .ok()
                    .and_then(|m| file_dev_ino(&m));
                (gen_opt, fid)
            };
            match open_rw_nonblock(cache_path) {
                Ok(file) => return Ok((file, detached_any, observed_gen)),
                Err(e) if e.kind() == ErrorKind::WouldBlock && attempt < MAX_LEASE_RETRIES => {
                    self.detach_leased_entry(
                        cache_key,
                        cache_path,
                        observed_gen.unwrap_or(0),
                        observed_file_id,
                    );
                    detached_any = true;
                }
                Err(e) => return Err(PagerError::Io(e)),
            }
        }
        Err(PagerError::Io(std::io::Error::new(
            ErrorKind::WouldBlock,
            format!(
                "external cache path {} remained leased after {} retries",
                cache_path.display(),
                MAX_LEASE_RETRIES
            ),
        )))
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
    ) -> Result<bool, PagerError> {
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
        let cache_key = (tenant_id, hash.to_owned());

        let result = (|| -> Result<bool, PagerError> {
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

            let (file, detached, expected_gen) =
                self.open_rw_with_lease_detach(&cache_key, cache_path)?;
            let file_id = file.metadata().ok().and_then(|m| file_dev_ino(&m));
            let write_res = (|| -> Result<(), PagerError> {
                if file.metadata()?.len() != total_len {
                    file.set_len(total_len)?;
                }
                write_all_at_offset(&file, &bytes, unit_offset)?;
                Ok(())
            })();
            drop(file);
            if let Err(e) = write_res {
                self.remove_orphan_ext_file(&cache_key, cache_path, file_id);
                return Err(e);
            }

            let committed = self.commit_fetched_unit(
                &cache_key,
                cache_path,
                total_len,
                unit_idx,
                expected_gen,
                file_id,
            );
            if !committed {
                return Ok(true);
            }
            Ok(detached)
        })();

        match &result {
            Ok(detached) => {
                cleanup.op.complete(Ok(*detached));
                cleanup.done = true;
            }
            Err(err) => {
                cleanup.op.complete(Err(err.to_wire()));
                cleanup.done = true;
            }
        }
        result
    }

    /// Commit `unit_idx` into `state.objects[cache_key]` only if the entry still matches
    /// `expected_gen` and `file_id` (or, on a cold insert, `cache_path` on disk still refers to
    /// `file_id`). Returns `false` if a concurrent lease detachment replaced the inode, so the
    /// caller never poisons the replacement inode's `present_units` or `file_id`.
    fn commit_fetched_unit(
        &self,
        cache_key: &ExtCacheKey,
        cache_path: &Path,
        total_len: u64,
        unit_idx: u32,
        expected_gen: Option<u64>,
        file_id: Option<(u64, u64)>,
    ) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let seq = guard.next_seq();
        if guard.objects.contains_key(cache_key) {
            let matches = {
                let entry = guard.objects.get(cache_key).expect("checked");
                let gen_ok = expected_gen.is_none_or(|g| entry.generation == g);
                let id_ok = match (entry.file_id, file_id) {
                    (Some(exp), Some(act)) => exp == act,
                    (None, None) => true,
                    _ => false,
                };
                gen_ok && id_ok
            };
            if !matches {
                return false;
            }
            let need_account = {
                let entry = guard.objects.get_mut(cache_key).expect("checked");
                entry.total_len = total_len;
                entry.present_units.insert(unit_idx);
                entry.last_access_seq = seq;
                entry.recovered_only = false;
                entry.accounted_bytes < total_len
            };
            if need_account {
                guard.set_entry_accounted(cache_key, total_len);
            }
            true
        } else {
            if expected_gen.is_some() {
                return false;
            }
            if let Some(expected_id) = file_id {
                let on_disk_id = fs::symlink_metadata(cache_path)
                    .ok()
                    .and_then(|m| file_dev_ino(&m));
                if on_disk_id != Some(expected_id) {
                    return false;
                }
            }
            let generation = guard.next_gen();
            let mut present_units = HashSet::new();
            present_units.insert(unit_idx);
            guard.objects.insert(
                cache_key.clone(),
                ExtCachedObject {
                    path: cache_path.to_path_buf(),
                    total_len,
                    accounted_bytes: 0,
                    present_units,
                    last_access_seq: seq,
                    generation,
                    file_id,
                    recovered_only: false,
                },
            );
            guard.set_entry_accounted(cache_key, total_len);
            true
        }
    }
}

struct ScannedExtFile {
    mtime: SystemTime,
    tenant_id: TenantId,
    file_name: String,
    path: PathBuf,
    bytes: u64,
    file_id: Option<(u64, u64)>,
}

/// Scan pre-existing files under `<cache_dir>/ext/<tenant_id>/` at startup so restarts inherit
/// accurate global and per-tenant byte accounting and LRU ordering (oldest mtime first).
fn scan_existing_ext_dir(
    ext_dir: &Path,
    state: &mut ExtCacheState,
) -> Result<(usize, u64), PagerError> {
    let mut discovered: Vec<ScannedExtFile> = Vec::new();

    let tenant_dirs = match fs::read_dir(ext_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok((0, 0)),
        Err(e) => return Err(PagerError::Io(e)),
    };

    for tenant_entry in tenant_dirs {
        let tenant_entry = tenant_entry?;
        let tenant_path = tenant_entry.path();
        if !tenant_path.is_dir() {
            continue;
        }
        let Some(tenant_name) = tenant_path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(tenant_id) = tenant_name.parse::<TenantId>() else {
            continue;
        };
        cleanup_tmp_files(&tenant_path)?;

        for file_entry in fs::read_dir(&tenant_path)? {
            let file_entry = file_entry?;
            let path = file_entry.path();
            let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if file_name.starts_with('.') {
                continue;
            }
            let Ok(meta) = file_entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let bytes = meta.len();
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let file_id = file_dev_ino(&meta);
            discovered.push(ScannedExtFile {
                mtime,
                tenant_id,
                file_name: file_name.to_owned(),
                path,
                bytes,
                file_id,
            });
        }
    }

    // Order oldest mtime first so LRU eviction after restart evicts the stalest objects first.
    discovered.sort_unstable_by(|a, b| a.mtime.cmp(&b.mtime).then_with(|| a.path.cmp(&b.path)));

    let mut count = 0usize;
    let mut total_bytes = 0u64;
    for item in discovered {
        let seq = state.next_seq();
        let generation = state.next_gen();
        state.objects.insert(
            (item.tenant_id, item.file_name),
            ExtCachedObject {
                path: item.path,
                total_len: item.bytes,
                accounted_bytes: item.bytes,
                present_units: HashSet::new(),
                last_access_seq: seq,
                generation,
                file_id: item.file_id,
                recovered_only: true,
            },
        );
        state.add_accounted(item.tenant_id, item.bytes);
        count += 1;
        total_bytes = total_bytes.saturating_add(item.bytes);
    }

    Ok((count, total_bytes))
}

fn normalize_etag_str(raw: &str) -> &str {
    raw.trim().trim_matches('"')
}

struct InUse;

/// Open `path` read-only with `O_NONBLOCK` and probe an exclusive `flock`.
///
/// Succeeds with `Ok(Some(file))` only if no reader holds a shared/exclusive `flock` and no
/// write lease blocks the open. Returns `Ok(None)` if the file is already gone (`NotFound`), or
/// `Err(InUse)` if locked, leased (`WouldBlock`), or on any other error (fail-closed).
fn lock_unheld_nonblock(path: &Path) -> Result<Option<File>, InUse> {
    let file = match open_ro_nonblock(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(InUse),
    };
    file.try_lock().map_err(|_| InUse)?;
    Ok(Some(file))
}

/// Open `path` read-only with `O_NONBLOCK` and take a non-blocking shared `flock` so eviction
/// skips the file while the caller holds the returned descriptor.
fn open_shared_nonblock(path: &Path) -> std::io::Result<File> {
    let file = open_ro_nonblock(path)?;
    let _ = file.try_lock_shared();
    Ok(file)
}

fn open_ro_nonblock(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(O_NONBLOCK_FLAG);
    opts.open(path)
}

fn open_rw_nonblock(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    opts.custom_flags(O_NONBLOCK_FLAG);
    opts.open(path)
}

#[cfg(unix)]
fn file_dev_ino(meta: &fs::Metadata) -> Option<(u64, u64)> {
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_dev_ino(_meta: &fs::Metadata) -> Option<(u64, u64)> {
    None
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

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyFetcher;
    impl ExternalFetcher for DummyFetcher {
        fn head_pinned(
            &self,
            _grant: &BucketMountGrant,
            _key: &str,
            _pin: &ExternalPin,
        ) -> Result<Option<u64>, BlobError> {
            Ok(Some(8192))
        }

        fn get_range_pinned(
            &self,
            _grant: &BucketMountGrant,
            _key: &str,
            _pin: &ExternalPin,
            _offset: u64,
            len: usize,
        ) -> Result<Vec<u8>, BlobError> {
            Ok(vec![0u8; len])
        }
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            static CTR: AtomicU64 = AtomicU64::new(0);
            let id = CTR.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir()
                .join(format!("rvisor-ext-unit-{tag}-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn commit_fetched_unit_rejects_stale_inode_after_lease_detachment() {
        let tmp = TempDir::new("stale-inode");
        let cache = ExternalCache::with_budgets(
            &tmp.0,
            4096,
            Some(8192),
            Some(8192),
            Arc::new(DummyFetcher),
        )
        .unwrap();

        let tenant: TenantId = 10;
        let hash = "a".repeat(64);
        let cache_key = (tenant, hash.clone());
        let tenant_dir = tmp.0.join("ext").join(tenant.to_string());
        fs::create_dir_all(&tenant_dir).unwrap();
        let cache_path = tenant_dir.join(&hash);

        // Create inode I1 and commit unit 0.
        let f1 = open_rw_nonblock(&cache_path).unwrap();
        f1.set_len(8192).unwrap();
        let id1 = file_dev_ino(&f1.metadata().unwrap());
        assert!(cache.commit_fetched_unit(&cache_key, &cache_path, 8192, 0, None, id1));
        let gen1 = cache.state.lock().unwrap().objects[&cache_key].generation;
        assert_eq!(cache.stats().accounted_bytes, 8192);

        // Simulate concurrent lease detachment of I1 and replacement with fresh inode I2 (unit 1).
        cache.detach_leased_entry(&cache_key, &cache_path, gen1, id1);
        let f2 = open_rw_nonblock(&cache_path).unwrap();
        f2.set_len(8192).unwrap();
        let id2 = file_dev_ino(&f2.metadata().unwrap());
        #[cfg(unix)]
        assert_ne!(id1, id2, "replacement inode I2 must differ from I1");
        assert!(cache.commit_fetched_unit(&cache_key, &cache_path, 8192, 1, None, id2));
        drop(f1);
        drop(f2);

        // Now a slow thread that wrote unit 0 into I1 tries to commit onto cache_key.
        // It MUST be rejected so I2 never gets unit 0 in present_units or I1's file_id.
        let committed_with_gen =
            cache.commit_fetched_unit(&cache_key, &cache_path, 8192, 0, Some(gen1), id1);
        assert!(
            !committed_with_gen,
            "commit from detached gen1/I1 must be rejected"
        );
        let committed_cold = cache.commit_fetched_unit(&cache_key, &cache_path, 8192, 0, None, id1);
        assert!(
            !committed_cold,
            "cold commit with mismatched file_id I1 must be rejected"
        );

        let state = cache.state.lock().unwrap();
        let entry = &state.objects[&cache_key];
        assert_eq!(entry.file_id, id2, "I2's file_id must not be overwritten");
        assert!(entry.present_units.contains(&1));
        assert!(
            !entry.present_units.contains(&0),
            "I2 must never receive I1's unit 0 in present_units"
        );
        assert_eq!(entry.accounted_bytes, 8192);
    }

    #[test]
    fn detach_leased_entry_preserves_reservation_during_active_fetch() {
        let tmp = TempDir::new("mid-loop-detach");
        let cache = ExternalCache::with_budgets(
            &tmp.0,
            4096,
            Some(8192),
            Some(8192),
            Arc::new(DummyFetcher),
        )
        .unwrap();

        let tenant: TenantId = 20;
        let hash = "b".repeat(64);
        let cache_key = (tenant, hash.clone());
        let tenant_dir = tmp.0.join("ext").join(tenant.to_string());
        fs::create_dir_all(&tenant_dir).unwrap();
        let cache_path = tenant_dir.join(&hash);

        // Seed cached object with accounted_bytes == 8192.
        let f1 = open_rw_nonblock(&cache_path).unwrap();
        f1.set_len(8192).unwrap();
        let id1 = file_dev_ino(&f1.metadata().unwrap());
        drop(f1);
        assert!(cache.commit_fetched_unit(&cache_key, &cache_path, 8192, 0, None, id1));
        let gen1 = cache.state.lock().unwrap().objects[&cache_key].generation;

        // Start an active resolve reservation (delta == 0 because accounted == 8192).
        let guard = cache.reserve_budget(tenant, &cache_key, 8192).unwrap();
        {
            let state = cache.state.lock().unwrap();
            assert_eq!(state.global_used(), 8192);
            assert_eq!(state.tenant_used(tenant), 8192);
        }

        // Detach I1 mid-loop: accounted_bytes drops to 0, but reservation excess must hold 8192!
        cache.detach_leased_entry(&cache_key, &cache_path, gen1, id1);
        {
            let state = cache.state.lock().unwrap();
            assert_eq!(state.accounted_bytes, 0);
            assert_eq!(state.reserved_bytes, 8192);
            assert_eq!(state.global_used(), 8192);
            assert_eq!(state.tenant_used(tenant), 8192);
        }

        // Create I2 and commit unit 1: accounted_bytes immediately becomes 8192, excess drops to 0.
        let f2 = open_rw_nonblock(&cache_path).unwrap();
        f2.set_len(8192).unwrap();
        let id2 = file_dev_ino(&f2.metadata().unwrap());
        drop(f2);
        assert!(cache.commit_fetched_unit(&cache_key, &cache_path, 8192, 1, None, id2));
        {
            let state = cache.state.lock().unwrap();
            assert_eq!(state.accounted_bytes, 8192);
            assert_eq!(state.reserved_bytes, 0);
            assert_eq!(state.global_used(), 8192);
        }
        drop(guard);
        assert_eq!(cache.stats().accounted_bytes, 8192);
        assert_eq!(cache.tenant_bytes(tenant), 8192);
    }

    #[cfg(unix)]
    #[test]
    fn cold_detach_leased_entry_does_not_unlink_replacement_inode() {
        let tmp = TempDir::new("cold-detach");
        let cache =
            ExternalCache::with_budgets(&tmp.0, 4096, None, None, Arc::new(DummyFetcher)).unwrap();

        let tenant: TenantId = 30;
        let hash = "c".repeat(64);
        let cache_key = (tenant, hash.clone());
        let tenant_dir = tmp.0.join("ext").join(tenant.to_string());
        fs::create_dir_all(&tenant_dir).unwrap();
        let cache_path = tenant_dir.join(&hash);

        // Pre-existing file I1 not yet in state.objects (keep an open fd like a lease holder
        // does so the filesystem does not immediately recycle I1's inode number for I2).
        fs::write(&cache_path, vec![1u8; 4096]).unwrap();
        let _held_i1 = File::open(&cache_path).unwrap();
        let id1 = file_dev_ino(&fs::symlink_metadata(&cache_path).unwrap());

        // Thread 2 detaches I1 and creates fresh replacement I2.
        cache.detach_leased_entry(&cache_key, &cache_path, 0, id1);
        assert!(!cache_path.exists());
        fs::write(&cache_path, vec![2u8; 4096]).unwrap();
        let id2 = file_dev_ino(&fs::symlink_metadata(&cache_path).unwrap());
        assert_ne!(id1, id2);

        // Thread 1 (which had observed I1 before Thread 2 replaced it) runs cold detach with id1.
        // It must NOT unlink Thread 2's fresh I2.
        cache.detach_leased_entry(&cache_key, &cache_path, 0, id1);
        assert!(
            cache_path.exists(),
            "replacement inode I2 must remain on disk"
        );
        assert_eq!(
            file_dev_ino(&fs::symlink_metadata(&cache_path).unwrap()),
            id2
        );
    }
}
