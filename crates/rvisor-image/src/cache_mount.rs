//! Persistent content-addressed build cache registry for `RUN --mount=type=cache`.
//!
//! Each named build cache (`(tenant_id, cache_id, platform)`) maps to the latest committed
//! `RVIM` tree [`BlobId`] stored in a [`BlobStore`](rvisor_blob::BlobStore), with BuildKit
//! [`CacheSharing`] concurrency semantics (`Shared`, `Locked`, `Private`) and optional
//! crash-safe atomic persistence via [`rvisor_common::fs::atomic_write_file`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

use rvisor_blob::{BlobId, format_blob_id_hex, parse_blob_id_hex};
use rvisor_common::fs::atomic_write_file;
use rvisor_common::json::{self, Map, Number, Value};

use crate::error::ImageError;
use crate::mounts::CacheSharing;
use crate::registry::TargetPlatform;

const INDEX_FILE_NAME: &str = "cache_mounts.json";
const INDEX_FORMAT_VERSION: u64 = 1;
const MAX_INDEX_FILE_BYTES: usize = 16 * 1024 * 1024;

/// Composite key identifying a persistent named build cache namespace.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct CacheMountKey {
    /// Tenant owning this build cache namespace (isolates caches across tenants).
    pub tenant_id: u64,
    /// Logical cache identifier (`CacheMountSpec::id`).
    pub cache_id: String,
    /// Target platform (`os/arch[/variant]`) to avoid cross-architecture cache pollution.
    pub platform: TargetPlatform,
}

impl CacheMountKey {
    /// Construct a [`CacheMountKey`], canonicalizing `platform`.
    pub fn new(tenant_id: u64, cache_id: impl Into<String>, platform: TargetPlatform) -> Self {
        Self {
            tenant_id,
            cache_id: cache_id.into(),
            platform: TargetPlatform::new(platform.os, platform.arch, platform.variant),
        }
    }

    fn canonicalized(&self) -> Result<Self, ImageError> {
        if self.cache_id.is_empty() || self.cache_id.as_bytes().contains(&0) {
            return Err(ImageError::BuildPlan(format!(
                "invalid cache_id {:?}: must be non-empty and contain no NUL bytes",
                self.cache_id
            )));
        }
        Ok(Self::new(
            self.tenant_id,
            self.cache_id.clone(),
            self.platform.clone(),
        ))
    }
}

#[derive(Default)]
struct StoreState {
    entries: BTreeMap<CacheMountKey, BlobId>,
    locked_keys: HashSet<CacheMountKey>,
    active_private: HashMap<CacheMountKey, usize>,
}

struct StoreInner {
    state: Mutex<StoreState>,
    condvar: Condvar,
    index_path: Option<PathBuf>,
}

/// Active lease over a named build cache acquired from [`BuildCacheStore::acquire`].
///
/// Dropping a [`CacheMountLease`] without calling [`BuildCacheStore::commit`] automatically
/// releases any exclusive (`Locked`) or `Private` hold without mutating the stored snapshot.
pub struct CacheMountLease {
    inner: Arc<StoreInner>,
    key: CacheMountKey,
    sharing: CacheSharing,
    read_only: bool,
    base_blob: Option<BlobId>,
    had_concurrent_private: bool,
    released: bool,
}

impl std::fmt::Debug for CacheMountLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CacheMountLease")
            .field("key", &self.key)
            .field("sharing", &self.sharing)
            .field("read_only", &self.read_only)
            .field("base_blob", &self.base_blob)
            .field("had_concurrent_private", &self.had_concurrent_private)
            .finish()
    }
}

impl CacheMountLease {
    /// Return the canonical [`CacheMountKey`] for this lease.
    pub fn key(&self) -> &CacheMountKey {
        &self.key
    }

    /// Return the [`CacheSharing`] mode under which this lease was acquired.
    pub fn sharing(&self) -> CacheSharing {
        self.sharing
    }

    /// Return `true` if this lease is read-only.
    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// Return the latest committed `RVIM` tree [`BlobId`] observed at acquisition time.
    pub fn base_blob(&self) -> Option<BlobId> {
        self.base_blob
    }

    /// Return `true` if another `Private` lease was already active on this key at acquisition time.
    pub fn had_concurrent_private_holder(&self) -> bool {
        self.had_concurrent_private
    }
}

impl Drop for CacheMountLease {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        release_lease_locked(&mut guard, &self.key, self.sharing);
        self.released = true;
        if self.sharing == CacheSharing::Locked {
            self.inner.condvar.notify_all();
        }
    }
}

fn release_lease_locked(state: &mut StoreState, key: &CacheMountKey, sharing: CacheSharing) {
    match sharing {
        CacheSharing::Shared => {}
        CacheSharing::Locked => {
            state.locked_keys.remove(key);
        }
        CacheSharing::Private => {
            if let Some(count) = state.active_private.get_mut(key) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    state.active_private.remove(key);
                }
            }
        }
    }
}

/// Thread-safe persistent registry mapping [`CacheMountKey`] to `RVIM` tree [`BlobId`]s.
#[derive(Clone)]
pub struct BuildCacheStore {
    inner: Arc<StoreInner>,
}

impl std::fmt::Debug for BuildCacheStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuildCacheStore")
            .field("index_path", &self.inner.index_path)
            .finish()
    }
}

impl BuildCacheStore {
    /// Create an ephemeral in-memory [`BuildCacheStore`] with no on-disk persistence.
    pub fn in_memory() -> Self {
        Self {
            inner: Arc::new(StoreInner {
                state: Mutex::new(StoreState::default()),
                condvar: Condvar::new(),
                index_path: None,
            }),
        }
    }

    /// Open (or initialize) a persisted [`BuildCacheStore`] rooted at `state_dir`.
    pub fn open(state_dir: impl AsRef<Path>) -> Result<Self, ImageError> {
        let dir = state_dir.as_ref();
        fs::create_dir_all(dir)?;
        let index_path = dir.join(INDEX_FILE_NAME);
        let entries = match fs::read(&index_path) {
            Ok(bytes) => decode_index(&bytes)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(err) => return Err(ImageError::Io(err)),
        };

        Ok(Self {
            inner: Arc::new(StoreInner {
                state: Mutex::new(StoreState {
                    entries,
                    locked_keys: HashSet::new(),
                    active_private: HashMap::new(),
                }),
                condvar: Condvar::new(),
                index_path: Some(index_path),
            }),
        })
    }

    /// Acquire a [`CacheMountLease`] for `key` under the requested [`CacheSharing`] mode.
    ///
    /// - `Shared`: reads the latest committed snapshot without blocking other shared leases.
    /// - `Locked`: acquires an exclusive per-key lock, blocking until any prior `Locked` holder
    ///   commits or drops its lease.
    /// - `Private`: snapshots the latest committed `Option<BlobId>` into an isolated lease.
    pub fn acquire(
        &self,
        key: &CacheMountKey,
        sharing: CacheSharing,
        read_only: bool,
    ) -> Result<CacheMountLease, ImageError> {
        let norm_key = key.canonicalized()?;
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        while guard.locked_keys.contains(&norm_key) {
            guard = self
                .inner
                .condvar
                .wait(guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }

        let mut had_concurrent_private = false;
        match sharing {
            CacheSharing::Shared => {}
            CacheSharing::Locked => {
                guard.locked_keys.insert(norm_key.clone());
            }
            CacheSharing::Private => {
                let count = guard.active_private.entry(norm_key.clone()).or_insert(0);
                had_concurrent_private = *count > 0;
                *count += 1;
            }
        }

        let base_blob = guard.entries.get(&norm_key).copied();
        Ok(CacheMountLease {
            inner: Arc::clone(&self.inner),
            key: norm_key,
            sharing,
            read_only,
            base_blob,
            had_concurrent_private,
            released: false,
        })
    }

    /// Commit a new `RVIM` tree [`BlobId`] for `lease`, persisting the updated index atomically
    /// when backed by a state directory.
    pub fn commit(
        &self,
        mut lease: CacheMountLease,
        new_tree_blob: BlobId,
    ) -> Result<(), ImageError> {
        if !Arc::ptr_eq(&self.inner, &lease.inner) {
            return Err(ImageError::BuildPlan(
                "CacheMountLease does not belong to this BuildCacheStore".into(),
            ));
        }
        if lease.read_only {
            return Err(ImageError::BuildPlan(format!(
                "cannot commit read-only cache mount lease for {:?}",
                lease.key.cache_id
            )));
        }
        validate_cache_blob(&new_tree_blob)?;

        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let prev = guard.entries.insert(lease.key.clone(), new_tree_blob);
        if let Some(ref path) = self.inner.index_path
            && let Err(err) = persist_index(path, &guard.entries)
        {
            match prev {
                Some(old) => {
                    guard.entries.insert(lease.key.clone(), old);
                }
                None => {
                    guard.entries.remove(&lease.key);
                }
            }
            return Err(err);
        }

        release_lease_locked(&mut guard, &lease.key, lease.sharing);
        lease.released = true;
        if lease.sharing == CacheSharing::Locked {
            self.inner.condvar.notify_all();
        }
        Ok(())
    }

    /// Look up the latest committed `RVIM` tree [`BlobId`] for `key`.
    pub fn get(&self, key: &CacheMountKey) -> Option<BlobId> {
        let norm_key = key.canonicalized().ok()?;
        let guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.entries.get(&norm_key).copied()
    }

    /// Return all cached keys belonging to `tenant_id` in deterministic sorted order.
    pub fn list_keys(&self, tenant_id: u64) -> Vec<CacheMountKey> {
        let guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .entries
            .keys()
            .filter(|k| k.tenant_id == tenant_id)
            .cloned()
            .collect()
    }

    /// Remove `key` from the store, persisting the update atomically if backed by disk.
    ///
    /// Returns `Ok(true)` if an entry was removed, or `Ok(false)` if `key` was not present.
    pub fn evict(&self, key: &CacheMountKey) -> Result<bool, ImageError> {
        let norm_key = key.canonicalized()?;
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let Some(prev) = guard.entries.remove(&norm_key) else {
            return Ok(false);
        };
        if let Some(ref path) = self.inner.index_path
            && let Err(err) = persist_index(path, &guard.entries)
        {
            guard.entries.insert(norm_key, prev);
            return Err(err);
        }
        Ok(true)
    }

    /// Return the deduplicated, sorted list of all `RVIM` tree [`BlobId`]s currently pinned by
    /// this build cache store for garbage collection marking.
    pub fn gc_roots(&self) -> Vec<BlobId> {
        let guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let unique: BTreeSet<BlobId> = guard.entries.values().copied().collect();
        unique.into_iter().collect()
    }
}

fn validate_cache_blob(id: &BlobId) -> Result<(), ImageError> {
    if id.is_zero() {
        return Err(ImageError::InvalidFormat(
            "BuildCacheStore cannot commit zero BlobId".into(),
        ));
    }
    let _alg = id.tag.algorithm().map_err(|e| {
        ImageError::InvalidFormat(format!("BuildCacheStore BlobId has invalid tag: {e}"))
    })?;
    Ok(())
}

fn persist_index(path: &Path, entries: &BTreeMap<CacheMountKey, BlobId>) -> Result<(), ImageError> {
    let encoded = encode_index(entries);
    atomic_write_file(path, encoded.as_bytes())?;
    Ok(())
}

fn encode_index(entries: &BTreeMap<CacheMountKey, BlobId>) -> String {
    let mut items = Vec::with_capacity(entries.len());
    for (key, blob_id) in entries {
        let mut obj = Map::new();
        obj.insert(
            "tenant_id".into(),
            Value::Number(Number::from(key.tenant_id)),
        );
        obj.insert("cache_id".into(), Value::String(key.cache_id.clone()));
        obj.insert("platform".into(), Value::String(key.platform.to_string()));
        obj.insert("blob_id".into(), Value::String(format_blob_id_hex(blob_id)));
        items.push(Value::Object(obj));
    }

    let mut root = Map::new();
    root.insert(
        "version".into(),
        Value::Number(Number::from(INDEX_FORMAT_VERSION)),
    );
    root.insert("entries".into(), Value::Array(items));
    json::to_string_pretty(&Value::Object(root))
}

fn decode_index(bytes: &[u8]) -> Result<BTreeMap<CacheMountKey, BlobId>, ImageError> {
    let value = json::parse_slice(bytes, MAX_INDEX_FILE_BYTES)
        .map_err(|e| ImageError::InvalidJson(format!("BuildCacheStore index: {e}")))?;
    let root = json::as_object(&value)
        .map_err(|e| ImageError::InvalidJson(format!("BuildCacheStore index: {e}")))?;
    let version = json::req_u64(root, "version")
        .map_err(|e| ImageError::InvalidJson(format!("BuildCacheStore index: {e}")))?;
    if version != INDEX_FORMAT_VERSION {
        return Err(ImageError::UnsupportedVersion(
            u16::try_from(version).unwrap_or(u16::MAX),
        ));
    }
    let arr = json::req_array(root, "entries")
        .map_err(|e| ImageError::InvalidJson(format!("BuildCacheStore index: {e}")))?;

    let mut entries = BTreeMap::new();
    for item in arr {
        let obj = json::as_object(item)
            .map_err(|e| ImageError::InvalidJson(format!("BuildCacheStore entry: {e}")))?;
        let tenant_id = json::req_u64(obj, "tenant_id")
            .map_err(|e| ImageError::InvalidJson(format!("BuildCacheStore entry: {e}")))?;
        let cache_id = json::req_str(obj, "cache_id")
            .map_err(|e| ImageError::InvalidJson(format!("BuildCacheStore entry: {e}")))?;
        let platform_str = json::req_str(obj, "platform")
            .map_err(|e| ImageError::InvalidJson(format!("BuildCacheStore entry: {e}")))?;
        let blob_hex = json::req_str(obj, "blob_id")
            .map_err(|e| ImageError::InvalidJson(format!("BuildCacheStore entry: {e}")))?;

        let platform = TargetPlatform::parse(platform_str)?;
        let blob_id = parse_blob_id_hex(blob_hex)?;
        validate_cache_blob(&blob_id)?;
        let key = CacheMountKey::new(tenant_id, cache_id, platform).canonicalized()?;
        entries.insert(key, blob_id);
    }

    Ok(entries)
}

#[cfg(test)]
#[path = "cache_mount_test.rs"]
mod tests;
