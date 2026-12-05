#[cfg(test)]
use crate::routes::generate_request_id;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Condvar, Mutex, RwLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::{ProjectId, RequestId};

use crate::function_store::{
    EntryCodecError, FunctionBackingError, FunctionStoreBacking, MemoryFunctionBacking,
    decode_entry, encode_entry, function_store_key, parse_function_store_key,
};
use crate::routes::{ApiState, now_unix_ms};

use super::cas_loop::resolve_intents;
use super::model::{
    FunctionCache, FunctionOpLockMap, FunctionPoolEntry, FunctionPoolError, FunctionPoolUpdate,
    FunctionRevision, MAX_FUNCTION_REVISIONS, REPLICA_REQ_ID_DOMAIN, RevisionCounterMap,
    RevisionKey, RevisionSampleMap, StoredRevision, normalize_optional_string,
};

pub struct FunctionPoolStore {
    pub(super) backing: Arc<dyn FunctionStoreBacking>,
    pub(super) cache: Arc<RwLock<FunctionCache>>,
    /// Per-`(tenant, name, revision)` in-process queue depth state.
    ///
    /// Bounded by the live functions and retained revisions (`MAX_FUNCTION_REVISIONS` per
    /// function) in `cache`: entries are removed on local delete, revision retirement,
    /// `create_entry`, and whenever a single-key read or write installs another incarnation
    /// (`cache_apply_if_unmodified`), and pruned to live cache keys after every full
    /// non-degraded sync from the backing (`sync_cache_from_backing`).
    pub(super) last_samples: Arc<RwLock<RevisionSampleMap>>,
    /// Per-`(tenant, name, revision)` admission counters of this API process since it started;
    /// with several API processes each reports its own.
    ///
    /// Bounded by the live functions and retained revisions (`MAX_FUNCTION_REVISIONS` per
    /// function) in `cache`: entries are removed on local delete, revision retirement,
    /// `create_entry`, and whenever a single-key read or write installs another incarnation
    /// (`cache_apply_if_unmodified`), and pruned to live cache keys after every full
    /// non-degraded sync from the backing (`sync_cache_from_backing`).
    pub(super) admission_counters: Arc<RwLock<RevisionCounterMap>>,
    pub(super) op_locks: Mutex<FunctionOpLockMap>,
    #[cfg(test)]
    pub(super) slot_seed: RequestId,
    pub(super) next_pool_gen: AtomicU64,
    pub(super) poll_stop: Arc<(Mutex<bool>, Condvar)>,
    pub(super) poll_thread: Mutex<Option<JoinHandle<()>>>,
}

impl Default for FunctionPoolStore {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for FunctionPoolStore {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl fmt::Debug for FunctionPoolStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.cache.read().map(|g| g.entries.len()).unwrap_or(0);
        f.debug_struct("FunctionPoolStore")
            .field("pools", &count)
            .finish()
    }
}

pub(super) struct LoadedEntry {
    pub(super) entry: FunctionPoolEntry,
    pub(super) raw: Vec<u8>,
}

pub(super) enum CasEntryError {
    Unavailable(String),
    Encode(String),
    CasMismatch { current: Option<Box<LoadedEntry>> },
}

pub(super) enum CasModifyAction<T, E> {
    /// Persist `next` (or delete when `None`) with compare-and-set, then return `value`.
    Write {
        next: Option<Box<FunctionPoolEntry>>,
        value: T,
    },
    /// Return `value` without writing to the backing.
    NoWrite(T),
    /// Stop and return an error without writing to the backing.
    Abort(E),
}

pub(super) fn format_undecodable_entry_error(raw_key: &str, err: &EntryCodecError) -> String {
    format!(
        "function store key `{raw_key}` cannot be decoded ({err}); the function store must be recreated"
    )
}

pub(super) fn decode_loaded_entry(raw_key: &str, raw: Vec<u8>) -> Result<LoadedEntry, String> {
    let entry = decode_entry(&raw).map_err(|err| format_undecodable_entry_error(raw_key, &err))?;
    Ok(LoadedEntry { entry, raw })
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum SyncMode {
    /// Initial load at startup: fail on any reachable undecodable entry.
    Initial,
    /// Periodic or manual sync after startup: skip undecodable entries (logging once per key)
    /// while loading every other entry.
    Refresh,
}

pub(super) fn sync_cache_from_backing(
    backing: &dyn FunctionStoreBacking,
    cache: &RwLock<FunctionCache>,
    last_samples: &RwLock<RevisionSampleMap>,
    admission_counters: &RwLock<RevisionCounterMap>,
    mode: SyncMode,
) -> Result<Option<Vec<(ProjectId, String)>>, String> {
    let start_epoch = cache.read().unwrap_or_else(|e| e.into_inner()).write_epoch;
    match backing.load_all() {
        Ok(items) => {
            let mut loaded = BTreeMap::new();
            let mut bad_entries: BTreeMap<(ProjectId, String), (String, String)> = BTreeMap::new();
            for (raw_key, raw_bytes) in items {
                let Some((tid, name)) = parse_function_store_key(&raw_key) else {
                    continue;
                };
                match decode_entry(&raw_bytes) {
                    Ok(entry) => {
                        loaded.insert((tid, name), entry);
                    }
                    Err(err) => {
                        let cause = format_undecodable_entry_error(&raw_key, &err);
                        if mode == SyncMode::Initial {
                            return Err(cause);
                        }
                        bad_entries.insert((tid, name), (raw_key, cause));
                    }
                }
            }
            let mut guard = cache.write().unwrap_or_else(|e| e.into_inner());
            let newer_keys: Vec<(ProjectId, String)> = guard
                .key_epochs
                .iter()
                .filter(|&(_, &epoch)| epoch > start_epoch)
                .map(|(k, _)| k.clone())
                .collect();
            for k in newer_keys {
                bad_entries.remove(&k);
                match guard.entries.get(&k).cloned() {
                    Some(local_entry) => {
                        loaded.insert(k, local_entry);
                    }
                    None => {
                        loaded.remove(&k);
                    }
                }
            }
            let pending_keys: Vec<(ProjectId, String)> = loaded
                .iter()
                .filter(|(_, entry)| entry.has_unresolved_intents())
                .map(|(k, _)| k.clone())
                .collect();
            for (key, (raw_key, cause)) in &bad_entries {
                if guard.logged_undecodable.insert(key.clone()) {
                    eprintln!(
                        "rvisor-infra-api: skipping undecodable function store key `{raw_key}`: {cause}"
                    );
                    #[cfg(test)]
                    {
                        guard.undecodable_log_lines += 1;
                    }
                }
            }
            guard
                .logged_undecodable
                .retain(|k| bad_entries.contains_key(k));
            guard.undecodable = bad_entries
                .into_iter()
                .map(|(k, (_, cause))| (k, cause))
                .collect();
            guard.write_epoch = guard.write_epoch.saturating_add(1);
            let sync_epoch = guard.write_epoch;
            let prev_entries = std::mem::replace(&mut guard.entries, loaded);
            guard.last_full_sync_epoch = sync_epoch;
            guard.key_epochs.retain(|_, epoch| *epoch > start_epoch);
            guard.last_sync_ok = Instant::now();
            guard.degraded = false;

            // Prune process-local maps to live (tenant, name, revision) keys in strict lock
            // order: `cache` (already write-locked) -> `last_samples` -> `admission_counters`.
            let is_live_rev = |tid: ProjectId, name: &str, rev: u64| -> bool {
                let key = (tid, name.to_owned());
                let Some(entry) = guard.entries.get(&key) else {
                    return false;
                };
                if !entry.revisions.contains_key(&rev) {
                    return false;
                }
                prev_entries.get(&key).is_none_or(|prev| {
                    prev.generation == entry.generation && prev.slot_seed == entry.slot_seed
                })
            };
            let mut samples_guard = last_samples.write().unwrap_or_else(|e| e.into_inner());
            samples_guard.retain(|(tid, name, rev), _| is_live_rev(*tid, name, *rev));
            let mut counters_guard = admission_counters
                .write()
                .unwrap_or_else(|e| e.into_inner());
            counters_guard.retain(|(tid, name, rev), _| is_live_rev(*tid, name, *rev));
            Ok(Some(pending_keys))
        }
        Err(_) => {
            let mut guard = cache.write().unwrap_or_else(|e| e.into_inner());
            guard.degraded = true;
            Ok(None)
        }
    }
}

/// Deterministically compute the opaque public function ID (`func-<20 Crockford base32>`)
/// from `(tenant_id, name, slot_seed)`.
pub fn function_id(tenant_id: ProjectId, name: &str, slot_seed: &[u8; 16]) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"rvisor.func-id.v1\0");
    ctx.update(&tenant_id.to_le_bytes());
    ctx.update(name.as_bytes());
    ctx.update(b"\0");
    ctx.update(slot_seed);
    let digest = ctx.finish();
    let mut hash16 = [0u8; 16];
    hash16.copy_from_slice(&digest.as_ref()[..16]);
    rvisor_common::id::format_opaque_id_from_bytes(rvisor_common::id::ID_PREFIX_FUNC, &hash16)
}

/// Deterministically derive a non-zero `u64` queue object ID for a function revision.
pub(super) fn derive_queue_object_id(
    tenant_id: ProjectId,
    name: &str,
    slot_seed: &[u8; 16],
    revision: u64,
    attempt: u32,
) -> u64 {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"rvisor.func-queue.v1\0");
    ctx.update(&tenant_id.to_le_bytes());
    ctx.update(name.as_bytes());
    ctx.update(b"\0");
    ctx.update(slot_seed);
    ctx.update(&revision.to_le_bytes());
    ctx.update(&attempt.to_le_bytes());
    let digest = ctx.finish();
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest.as_ref()[..8]);
    u64::from_le_bytes(bytes) | 1
}

/// Canonical `rvisor-infra-data` queue name for one revision of a function pool.
///
/// Created in the tenant's data namespace (`tenant-<tenant_id>`) and injected into
/// replica `env` as `RVISOR_FUNCTION_QUEUE`.
pub fn function_queue_name(name: &str, revision: u64) -> String {
    format!("fn/{name}/rev/{revision}")
}

pub(super) fn compute_replica_request_id(
    slot_seed: RequestId,
    pool_gen: u64,
    tenant_id: ProjectId,
    name: &str,
    revision: u64,
    slot: u64,
) -> RequestId {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(REPLICA_REQ_ID_DOMAIN);
    ctx.update(&slot_seed);
    ctx.update(&pool_gen.to_le_bytes());
    ctx.update(&tenant_id.to_le_bytes());
    ctx.update(&(name.len() as u64).to_le_bytes());
    ctx.update(name.as_bytes());
    ctx.update(&revision.to_le_bytes());
    ctx.update(&slot.to_le_bytes());
    let digest = ctx.finish();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest.as_ref()[..16]);
    out
}

pub(super) fn apply_update_to_entry(
    entry: &FunctionPoolEntry,
    patch: &FunctionPoolUpdate,
    provisioned_queue_id: Option<u64>,
) -> Result<FunctionPoolEntry, FunctionPoolError> {
    let existing = &entry.current;
    let mut candidate = existing.clone();
    if let Some(ref image) = patch.image {
        candidate.image = image.clone();
        normalize_optional_string(&mut candidate.image);
    }
    if let Some(ref spec_digest) = patch.spec_digest {
        candidate.spec_digest = spec_digest.clone();
        normalize_optional_string(&mut candidate.spec_digest);
    }
    if let Some(v) = patch.shape_class {
        candidate.shape_class = v;
    }
    if let Some(v) = patch.cpu_millis {
        candidate.cpu_millis = v;
    }
    if let Some(v) = patch.memory_mib {
        candidate.memory_mib = v;
    }
    if let Some(v) = patch.tier {
        candidate.tier = v;
    }
    if let Some(v) = patch.target_concurrency {
        candidate.target_concurrency = v;
        if patch.max_concurrency.is_none() {
            candidate.max_concurrency = candidate.max_concurrency.max(v);
        }
    }
    if let Some(v) = patch.max_concurrency {
        candidate.max_concurrency = v;
    }
    if let Some(v) = patch.min_replicas {
        candidate.min_replicas = v;
    }
    if let Some(v) = patch.max_replicas {
        candidate.max_replicas = v;
    }
    if let Some(v) = patch.buffer_replicas {
        candidate.buffer_replicas = v;
    }
    if let Some(v) = patch.scaleup_window_ms {
        candidate.scaleup_window_ms = v;
    }
    if let Some(v) = patch.scaledown_window_ms {
        candidate.scaledown_window_ms = v;
    }
    if let Some(v) = patch.stale_after_ms {
        candidate.stale_after_ms = v;
    }
    if let Some(v) = patch.queue_age_target_ms {
        candidate.queue_age_target_ms = v;
    }
    if let Some(v) = patch.max_queued {
        candidate.max_queued = v;
    }
    if let Some(v) = patch.init_snapshot {
        candidate.init_snapshot = v;
    }
    if let Some(ref snap_id) = patch.init_snapshot_id {
        candidate.init_snapshot_id = snap_id.clone();
        normalize_optional_string(&mut candidate.init_snapshot_id);
    }
    if let Some(ref base_snap_id) = patch.base_snapshot_id {
        candidate.base_snapshot_id = base_snap_id.clone();
        normalize_optional_string(&mut candidate.base_snapshot_id);
    }

    candidate.validate()?;

    if let Some(expected) = patch.expected_revision
        && entry.current.revision != expected
    {
        return Err(FunctionPoolError::RevisionConflict {
            expected,
            actual: Some(entry.current.revision),
        });
    }

    let creates_revision =
        candidate.image != existing.image || candidate.spec_digest != existing.spec_digest;

    let next_revision = entry
        .highest_revision
        .checked_add(1)
        .ok_or_else(|| FunctionPoolError::InvalidInput("revision counter overflow".to_owned()))?;

    let mut updated = entry.clone();
    if creates_revision {
        if updated.revisions.len() >= MAX_FUNCTION_REVISIONS {
            return Err(FunctionPoolError::InvalidInput(format!(
                "function pool already has {MAX_FUNCTION_REVISIONS} retained revisions; retire a revision first"
            )));
        }
        let queue_object_id = if let Some(qid) = provisioned_queue_id.filter(|&id| id != 0) {
            qid
        } else {
            let mut attempt = 0u32;
            loop {
                let qid = derive_queue_object_id(
                    existing.tenant_id,
                    &existing.name,
                    &entry.slot_seed,
                    next_revision,
                    attempt,
                );
                if !updated
                    .revisions
                    .values()
                    .any(|rev| rev.meta.queue_object_id == qid)
                {
                    break qid;
                }
                attempt = attempt.checked_add(1).ok_or_else(|| {
                    FunctionPoolError::Internal("exhausted queue object id attempts".to_owned())
                })?;
            }
        };
        let now = now_unix_ms().max(existing.updated_at_unix_ms);
        candidate.revision = next_revision;
        candidate.queue_object_id = queue_object_id;
        // A new image/spec revision invalidates the previous revision's captured init snapshot
        // unless the patch explicitly supplied one for the new revision.
        if patch.init_snapshot_id.is_none() {
            candidate.init_snapshot_id = None;
        }
        candidate.updated_at_unix_ms = now;
        updated.highest_revision = next_revision;
        updated.revisions.insert(
            next_revision,
            StoredRevision::new(FunctionRevision {
                revision: next_revision,
                image: candidate.image.clone(),
                spec_digest: candidate.spec_digest.clone(),
                init_snapshot_id: candidate.init_snapshot_id.clone(),
                queue_object_id: candidate.queue_object_id,
                created_at_unix_ms: now,
            }),
        );
        updated.current = candidate;
    } else {
        candidate.updated_at_unix_ms = now_unix_ms().max(existing.updated_at_unix_ms);
        if let Some(cur_rev) = updated.revisions.get_mut(&candidate.revision) {
            cur_rev.meta.init_snapshot_id = candidate.init_snapshot_id.clone();
        }
        updated.current = candidate;
    }

    Ok(updated)
}

pub(super) fn apply_rollback_to_entry(
    entry: &FunctionPoolEntry,
    revision: u64,
) -> Result<FunctionPoolEntry, FunctionPoolError> {
    if revision == 0 {
        return Err(FunctionPoolError::InvalidInput(
            "`revision` must be >= 1".to_owned(),
        ));
    }
    if entry.current.revision == revision {
        return Ok(entry.clone());
    }
    let mut updated = entry.clone();
    let Some(target_rev) = updated.revisions.get_mut(&revision) else {
        return Err(FunctionPoolError::NotFound);
    };
    let target = target_rev.meta.clone();
    if target_rev.desired_replicas < updated.current.min_replicas {
        target_rev.desired_replicas = updated.current.min_replicas;
    }
    updated.current.revision = target.revision;
    updated.current.image = target.image;
    updated.current.spec_digest = target.spec_digest;
    updated.current.init_snapshot_id = target.init_snapshot_id;
    updated.current.queue_object_id = target.queue_object_id;
    updated.current.updated_at_unix_ms = now_unix_ms().max(updated.current.updated_at_unix_ms);
    Ok(updated)
}

pub(super) fn apply_retire_to_entry(
    entry: &FunctionPoolEntry,
    revision: u64,
) -> Result<FunctionPoolEntry, FunctionPoolError> {
    if revision == 0 {
        return Err(FunctionPoolError::InvalidInput(
            "`revision` must be >= 1".to_owned(),
        ));
    }
    if entry.current.revision == revision {
        return Err(FunctionPoolError::InvalidInput(format!(
            "cannot retire current revision {revision}"
        )));
    }
    let mut updated = entry.clone();
    if updated.revisions.remove(&revision).is_none() {
        return Err(FunctionPoolError::NotFound);
    }
    Ok(updated)
}

impl FunctionPoolStore {
    /// Create an empty in-memory function pool store.
    pub fn new() -> Self {
        Self::with_backing(Arc::new(MemoryFunctionBacking::new()), None)
    }

    /// Construct a store backed by `backing`, optionally polling `load_all` on `poll_interval`.
    ///
    /// Returns `Err` if `backing` is reachable at startup and holds an entry that cannot be
    /// decoded (for example an incompatible older version). When `backing` is unreachable,
    /// startup succeeds with a degraded cache as before.
    pub(crate) fn try_with_backing(
        backing: Arc<dyn FunctionStoreBacking>,
        poll_interval: Option<Duration>,
    ) -> Result<Self, String> {
        let cache = Arc::new(RwLock::new(FunctionCache::new()));
        let last_samples = Arc::new(RwLock::new(BTreeMap::new()));
        let admission_counters = Arc::new(RwLock::new(BTreeMap::new()));
        let _ = sync_cache_from_backing(
            backing.as_ref(),
            &cache,
            &last_samples,
            &admission_counters,
            SyncMode::Initial,
        )?;

        let store = Self {
            backing,
            cache,
            last_samples,
            admission_counters,
            op_locks: Mutex::new(BTreeMap::new()),
            #[cfg(test)]
            slot_seed: generate_request_id(),
            next_pool_gen: AtomicU64::new(1),
            poll_stop: Arc::new((Mutex::new(false), Condvar::new())),
            poll_thread: Mutex::new(None),
        };
        if let Some(interval) = poll_interval {
            store.start_poll_loop(None, interval);
        }
        Ok(store)
    }

    /// Construct a store backed by `backing`, optionally polling `load_all` on `poll_interval`.
    pub(crate) fn with_backing(
        backing: Arc<dyn FunctionStoreBacking>,
        poll_interval: Option<Duration>,
    ) -> Self {
        Self::try_with_backing(backing, poll_interval).expect("initial function store load failed")
    }

    /// Start the background cache refresh and intent-resolution loop on `interval`.
    /// When `state` is `Some`, each poll tick also resolves pending slots and undelivered
    /// stop intents on entries that still carry them.
    pub(crate) fn start_poll_loop(&self, state: Option<Weak<ApiState>>, interval: Duration) {
        let mut slot = self.poll_thread.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return;
        }
        let backing = Arc::clone(&self.backing);
        let cache = Arc::clone(&self.cache);
        let last_samples = Arc::clone(&self.last_samples);
        let admission_counters = Arc::clone(&self.admission_counters);
        let stop = Arc::clone(&self.poll_stop);
        *slot = thread::Builder::new()
            .name("rvisor-fn-store-poll".to_owned())
            .spawn(move || {
                let (lock, cvar) = &*stop;
                let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*stopped {
                    let (next, _) = cvar
                        .wait_timeout(stopped, interval)
                        .unwrap_or_else(|e| e.into_inner());
                    stopped = next;
                    if *stopped {
                        break;
                    }
                    drop(stopped);
                    if let Ok(Some(pending_keys)) = sync_cache_from_backing(
                        backing.as_ref(),
                        &cache,
                        &last_samples,
                        &admission_counters,
                        SyncMode::Refresh,
                    ) && let Some(api_state) = state.as_ref().and_then(Weak::upgrade)
                    {
                        for (tenant_id, name) in pending_keys {
                            if *lock.lock().unwrap_or_else(|e| e.into_inner()) {
                                break;
                            }
                            let fn_lock = api_state.functions.lock_function(tenant_id, &name);
                            let Ok(_op_guard) = fn_lock.try_lock() else {
                                continue;
                            };
                            let _ = resolve_intents(&api_state, tenant_id, &name);
                        }
                    }
                    stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                }
            })
            .ok();
    }

    /// Stop the background cache poll thread, if one was started.
    pub(crate) fn shutdown(&self) {
        let (lock, cvar) = &*self.poll_stop;
        {
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            if *stopped {
                return;
            }
            *stopped = true;
            cvar.notify_all();
        }
        if let Some(handle) = self
            .poll_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }

    /// Refresh the in-process cache from the backing immediately.
    #[cfg(test)]
    pub(crate) fn poll_now(&self) -> bool {
        matches!(
            sync_cache_from_backing(
                self.backing.as_ref(),
                &self.cache,
                &self.last_samples,
                &self.admission_counters,
                SyncMode::Refresh,
            ),
            Ok(Some(_))
        )
    }

    /// Number of undecodable-key log lines emitted by this store (test helper).
    #[cfg(test)]
    pub(crate) fn undecodable_log_count(&self) -> usize {
        self.cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .undecodable_log_lines
    }

    #[cfg(test)]
    pub(super) fn has_admission_counter(
        &self,
        tenant_id: ProjectId,
        name: &str,
        revision: u64,
    ) -> bool {
        self.admission_counters
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&(tenant_id, name.to_owned(), revision))
    }

    #[cfg(test)]
    pub(super) fn has_any_admission_counter(&self, tenant_id: ProjectId, name: &str) -> bool {
        self.admission_counters
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .any(|(tid, n, _)| *tid == tenant_id && n == name)
    }

    #[cfg(test)]
    pub(super) fn has_last_sample(&self, tenant_id: ProjectId, name: &str, revision: u64) -> bool {
        self.last_samples
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&(tenant_id, name.to_owned(), revision))
    }

    #[cfg(test)]
    pub(super) fn has_any_last_sample(&self, tenant_id: ProjectId, name: &str) -> bool {
        self.last_samples
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .any(|(tid, n, _)| *tid == tenant_id && n == name)
    }

    /// Cache age in milliseconds when the backing store is unreachable/degraded, else `None`.
    #[cfg(test)]
    pub(crate) fn stale_cache_age_ms(&self) -> Option<u64> {
        let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
        guard
            .degraded
            .then(|| guard.last_sync_ok.elapsed().as_millis() as u64)
    }

    pub(super) fn cache_key_epoch(&self, tenant_id: ProjectId, name: &str) -> u64 {
        let key = (tenant_id, name.to_owned());
        let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
        guard.effective_key_epoch(&key)
    }

    /// Apply a backing read or write result to the cache only if no write or full sync has
    /// updated `(tenant_id, name)` since `read_epoch` was captured before the backing call.
    ///
    /// When the applied entry is a different incarnation of the function (another generation or
    /// slot seed, or the function appearing or disappearing), its samples and counters are
    /// dropped under the same cache write lock.
    pub(super) fn cache_apply_if_unmodified(
        &self,
        tenant_id: ProjectId,
        name: &str,
        read_epoch: u64,
        entry: Option<&FunctionPoolEntry>,
    ) {
        let key = (tenant_id, name.to_owned());
        {
            let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
            if guard.effective_key_epoch(&key) != read_epoch {
                return;
            }
            if !guard.undecodable.contains_key(&key)
                && !guard.logged_undecodable.contains(&key)
                && guard.entries.get(&key) == entry
            {
                return;
            }
        }
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        if guard.effective_key_epoch(&key) != read_epoch {
            return;
        }
        if !guard.undecodable.contains_key(&key)
            && !guard.logged_undecodable.contains(&key)
            && guard.entries.get(&key) == entry
        {
            return;
        }
        let same_incarnation = match (guard.entries.get(&key), entry) {
            (Some(prev), Some(next)) => {
                prev.generation == next.generation && prev.slot_seed == next.slot_seed
            }
            (None, None) => true,
            _ => false,
        };
        guard.apply_locked(key, entry);
        if same_incarnation {
            return;
        }
        // Samples and counters belong to the incarnation that just left the cache. Same lock
        // order as the full sync: `cache` (write-locked) -> `last_samples` -> `admission_counters`.
        let other_function = |(tid, n, _): &RevisionKey| !(*tid == tenant_id && n == name);
        self.last_samples
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|k, _| other_function(k));
        self.admission_counters
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|k, _| other_function(k));
    }

    pub(super) fn mark_degraded(&self) {
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        guard.degraded = true;
    }

    pub(super) fn record_undecodable(
        &self,
        tenant_id: ProjectId,
        name: &str,
        raw_key: &str,
        cause: String,
    ) {
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        guard.record_undecodable_locked((tenant_id, name.to_owned()), raw_key, cause);
    }

    pub(super) fn load_entry_fresh(
        &self,
        tenant_id: ProjectId,
        name: &str,
    ) -> Result<Option<LoadedEntry>, FunctionPoolError> {
        let read_epoch = self.cache_key_epoch(tenant_id, name);
        let raw_key = function_store_key(tenant_id, name);
        match self.backing.get(&raw_key) {
            Ok(Some(raw)) => match decode_loaded_entry(&raw_key, raw) {
                Ok(loaded) => {
                    self.cache_apply_if_unmodified(
                        tenant_id,
                        name,
                        read_epoch,
                        Some(&loaded.entry),
                    );
                    Ok(Some(loaded))
                }
                Err(msg) => {
                    self.record_undecodable(tenant_id, name, &raw_key, msg.clone());
                    Err(FunctionPoolError::Internal(msg))
                }
            },
            Ok(None) => {
                self.cache_apply_if_unmodified(tenant_id, name, read_epoch, None);
                Ok(None)
            }
            Err(FunctionBackingError::Unavailable(msg)) => {
                self.mark_degraded();
                Err(FunctionPoolError::Unavailable(msg))
            }
            Err(FunctionBackingError::CasMismatch { .. }) => Err(FunctionPoolError::Unavailable(
                "unexpected compare-and-set mismatch on read".to_owned(),
            )),
        }
    }

    pub(super) fn cas_entry(
        &self,
        tenant_id: ProjectId,
        name: &str,
        expected_raw: Option<&[u8]>,
        new_value: Option<&FunctionPoolEntry>,
    ) -> Result<Option<Vec<u8>>, CasEntryError> {
        let op_epoch = self.cache_key_epoch(tenant_id, name);
        let raw_key = function_store_key(tenant_id, name);
        let encoded = match new_value {
            Some(entry) => Some(
                encode_entry(entry)
                    .map_err(|err| CasEntryError::Encode(format!("encode failed: {err}")))?,
            ),
            None => None,
        };
        match self.backing.cas(&raw_key, expected_raw, encoded.as_deref()) {
            Ok(()) => {
                self.cache_apply_if_unmodified(tenant_id, name, op_epoch, new_value);
                Ok(encoded)
            }
            Err(FunctionBackingError::CasMismatch { current }) => {
                let decoded = match current {
                    Some(raw) => match decode_loaded_entry(&raw_key, raw) {
                        Ok(loaded) => Some(loaded),
                        Err(msg) => {
                            self.record_undecodable(tenant_id, name, &raw_key, msg.clone());
                            return Err(CasEntryError::Encode(msg));
                        }
                    },
                    None => None,
                };
                self.cache_apply_if_unmodified(
                    tenant_id,
                    name,
                    op_epoch,
                    decoded.as_ref().map(|loaded| &loaded.entry),
                );
                Err(CasEntryError::CasMismatch {
                    current: decoded.map(Box::new),
                })
            }
            Err(FunctionBackingError::Unavailable(msg)) => {
                self.mark_degraded();
                Err(CasEntryError::Unavailable(msg))
            }
        }
    }

    /// Read the fresh entry for `(tenant_id, name)`, run `build` to compute the next value
    /// (or skip/abort), and commit via compare-and-set with up to `max_retries` attempts.
    pub(super) fn cas_modify<T, E, F>(
        &self,
        tenant_id: ProjectId,
        name: &str,
        max_retries: usize,
        conflict_msg: &str,
        map_err: impl Fn(FunctionPoolError) -> E,
        mut build: F,
    ) -> Result<T, E>
    where
        F: FnMut(Option<&FunctionPoolEntry>) -> CasModifyAction<T, E>,
    {
        let mut current = self.load_entry_fresh(tenant_id, name).map_err(&map_err)?;
        for _ in 0..max_retries {
            let expected_raw = current.as_ref().map(|loaded| loaded.raw.as_slice());
            match build(current.as_ref().map(|loaded| &loaded.entry)) {
                CasModifyAction::Write { next, value } => {
                    match self.cas_entry(tenant_id, name, expected_raw, next.as_deref()) {
                        Ok(_) => return Ok(value),
                        Err(CasEntryError::CasMismatch { current: fresh }) => {
                            current = fresh.map(|b| *b);
                        }
                        Err(CasEntryError::Unavailable(msg)) => {
                            return Err(map_err(FunctionPoolError::Unavailable(msg)));
                        }
                        Err(CasEntryError::Encode(msg)) => {
                            return Err(map_err(FunctionPoolError::Internal(msg)));
                        }
                    }
                }
                CasModifyAction::NoWrite(value) => return Ok(value),
                CasModifyAction::Abort(err) => return Err(err),
            }
        }
        Err(map_err(FunctionPoolError::Conflict(
            conflict_msg.to_owned(),
        )))
    }
}
