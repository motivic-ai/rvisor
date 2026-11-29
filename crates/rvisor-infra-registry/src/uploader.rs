//! Freshness-aware dedupe existence cache and upload helper (`A:F12`).
//!
//! Uploaders may skip writing an already-present blob **only** if it is known to have
//! been written within `freshness_window_f_ms`. Otherwise the uploader rewrites the
//! blob idempotently, refreshing its write timestamp and storage version ID so concurrent
//! garbage collection (`G > F + max_commit + clock_slack`) never deletes a reused blob.

use std::collections::HashMap;
use std::sync::RwLock;

use rvisor_blob::{BlobId, BlobStore, IndexEnvelope, hash_data, hash_index};

use crate::clock::Clock;
use crate::error::RegistryError;

/// Result of [`upload_with_dedupe`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum UploadOutcome {
    /// Upload skipped because the local existence cache knew the blob was written within `F`.
    CacheHit,
    /// Upload skipped because `store.head` reported a write timestamp within `F`.
    StoreHeadHit,
    /// Blob was missing or older than `F`; uploaded via `store.put` (refreshing timestamp & version).
    Uploaded,
}

/// Thread-safe existence cache mapping `BlobId -> last_known_write_unix_ms` with TTL `F`.
#[derive(Debug)]
pub struct FreshnessExistenceCache {
    freshness_window_f_ms: u64,
    entries: RwLock<HashMap<BlobId, u64>>,
}

impl FreshnessExistenceCache {
    /// Create a new freshness existence cache trusting entries younger than `freshness_window_f_ms`.
    pub fn new(freshness_window_f_ms: u64) -> Self {
        Self {
            freshness_window_f_ms,
            entries: RwLock::new(HashMap::new()),
        }
    }

    /// Return the configured freshness window `F` in milliseconds.
    pub fn freshness_window_f_ms(&self) -> u64 {
        self.freshness_window_f_ms
    }

    /// Return the cached `last_written_unix_ms` for `id`, if present.
    pub fn get(&self, id: &BlobId) -> Option<u64> {
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        guard.get(id).copied()
    }

    /// Returns `true` if `id` is cached with a write timestamp strictly within `F` of `now_unix_ms`.
    pub fn is_fresh(&self, id: &BlobId, now_unix_ms: u64) -> bool {
        self.get(id).is_some_and(|written| {
            is_within_freshness(now_unix_ms, written, self.freshness_window_f_ms)
        })
    }

    /// Record or advance the known `last_written_unix_ms` timestamp for `id`.
    ///
    /// Keeps the maximum of any existing timestamp and `last_written_unix_ms` so concurrent
    /// threads never regress a fresher write record to an older timestamp.
    pub fn record(&self, id: BlobId, last_written_unix_ms: u64) {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        guard
            .entry(id)
            .and_modify(|existing| {
                if last_written_unix_ms > *existing {
                    *existing = last_written_unix_ms;
                }
            })
            .or_insert(last_written_unix_ms);
    }

    /// Remove `id` from the cache.
    pub fn invalidate(&self, id: &BlobId) {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(id);
    }

    /// Evict all entries older than or equal to `freshness_window_f_ms` at `now_unix_ms`.
    pub fn evict_expired(&self, now_unix_ms: u64) -> usize {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let before = guard.len();
        let f = self.freshness_window_f_ms;
        guard.retain(|_, &mut written| is_within_freshness(now_unix_ms, written, f));
        before - guard.len()
    }

    /// Return the number of currently cached entries.
    pub fn len(&self) -> usize {
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        guard.len()
    }

    /// Returns `true` if the cache contains no entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Dedupe-safe blob upload following the `A:F12` freshness rule:
///
/// 1. Check `cache`: if `id` is cached and `now - cached_written_ms < F`, skip upload.
/// 2. Otherwise call `store.head(id)`: if present and `now - meta.last_written_unix_ms < F`,
///    record `meta.last_written_unix_ms` in `cache` and skip upload.
/// 3. Otherwise (missing or older than `F`), call `store.put(id, data)` to write or
///    idempotently refresh the blob's timestamp and storage version, then update `cache`.
pub fn upload_with_dedupe<S, C>(
    store: &S,
    cache: &FreshnessExistenceCache,
    clock: &C,
    id: &BlobId,
    data: &[u8],
) -> Result<UploadOutcome, RegistryError>
where
    S: BlobStore + ?Sized,
    C: Clock + ?Sized,
{
    let f = cache.freshness_window_f_ms();
    let now = clock.now_unix_ms();

    if cache.is_fresh(id, now) {
        return Ok(UploadOutcome::CacheHit);
    }

    if let Some(meta) = store.head(id)?
        && is_within_freshness(now, meta.last_written_unix_ms, f)
    {
        cache.record(*id, meta.last_written_unix_ms);
        return Ok(UploadOutcome::StoreHeadHit);
    }

    let meta = store.put(id, data)?;
    cache.record(*id, meta.last_written_unix_ms);
    Ok(UploadOutcome::Uploaded)
}

/// Hash `data` as a `BlobClass::Data` blob and upload via [`upload_with_dedupe`].
pub fn upload_data_with_dedupe<S, C>(
    store: &S,
    cache: &FreshnessExistenceCache,
    clock: &C,
    data: &[u8],
) -> Result<(BlobId, UploadOutcome), RegistryError>
where
    S: BlobStore + ?Sized,
    C: Clock + ?Sized,
{
    let id = hash_data(data);
    let outcome = upload_with_dedupe(store, cache, clock, &id, data)?;
    Ok((id, outcome))
}

/// Encode `env`, hash it as a `BlobClass::Index` blob, and upload via [`upload_with_dedupe`].
pub fn upload_index_with_dedupe<S, C>(
    store: &S,
    cache: &FreshnessExistenceCache,
    clock: &C,
    env: &IndexEnvelope,
) -> Result<(BlobId, UploadOutcome), RegistryError>
where
    S: BlobStore + ?Sized,
    C: Clock + ?Sized,
{
    let bytes = env.encode()?;
    let id = hash_index(&bytes);
    let outcome = upload_with_dedupe(store, cache, clock, &id, &bytes)?;
    Ok((id, outcome))
}

#[inline]
fn is_within_freshness(now_unix_ms: u64, written_unix_ms: u64, freshness_window_f_ms: u64) -> bool {
    now_unix_ms.saturating_sub(written_unix_ms) < freshness_window_f_ms
}
