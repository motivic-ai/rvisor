//! Private-copy memfd upload path and freshness-safe existence cache (M4 P5, `A:F12`, `A:F12.4`).
//!
//! Wardens may keep uploaded memfds mapped writable or concurrently truncate them. To prevent
//! both TOCTOU mutation between hashing and uploading (`A:F12.4`) and `SIGBUS` / data-race UB,
//! [`PagerUploader::put_memfd_fd`] copies bytes into a process-private `Vec<u8>` via kernel
//! `pread(2)` (`rvisor_ring::MemfdRegion::read_at_private`) BEFORE computing the [`BlobId`] and
//! [`LeafManifest`] and uploading.
//!
//! To prevent deduplicating against a blob that garbage collection has already condemned
//! (`A:F12`), [`ExistenceCache`] obeys freshness window `F`: uploads are skipped ONLY when the
//! cached or `head()`-reported `last_written_unix_ms` satisfies
//! `now_ms - last_written_unix_ms < freshness_window_f_ms`. Stale entries are re-uploaded
//! idempotently via `store.put(...)`, refreshing their timestamp and version before returning.

use std::collections::HashMap;
use std::fmt;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use rvisor_blob::{BlobClass, BlobId, BlobMeta, DEFAULT_BLOB_CAP, DEFAULT_LEAF_SIZE, LeafManifest};
use rvisor_ring::MemfdRegion;

use crate::cache::PagerBlobStore;
use crate::error::PagerError;

/// Default freshness window `F` (60 seconds) within which an existing blob may be deduplicated
/// without re-uploading.
pub const DEFAULT_FRESHNESS_WINDOW_F_MS: u64 = 60_000;

/// Default upper bound on cached entries in [`ExistenceCache`].
pub const DEFAULT_MAX_EXISTENCE_ENTRIES: usize = 65_536;

/// Clock callback returning current Unix epoch time in milliseconds.
pub type ClockFn = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Return current wall-clock Unix timestamp in milliseconds.
pub fn system_now_unix_ms() -> u64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(dur.as_millis()).unwrap_or(u64::MAX)
}

/// Configuration for [`PagerUploader`].
#[derive(Clone)]
pub struct UploadConfig {
    /// Freshness window `F` in milliseconds (`contracts.md` section 3, `A:F12`).
    /// A value of `0` disables dedupe skipping and forces every upload to write through.
    pub freshness_window_f_ms: u64,
    /// Verification leaf size used when hashing uploaded blobs (default [`DEFAULT_LEAF_SIZE`]).
    pub leaf_size: u32,
    /// Maximum byte length permitted for a single `PutMemfd` upload (default [`DEFAULT_BLOB_CAP`]).
    pub max_upload_bytes: usize,
    /// Maximum number of entries retained in the in-memory [`ExistenceCache`].
    pub max_existence_entries: usize,
    /// Optional wall-clock override (useful for deterministic freshness-expiry tests).
    pub clock: Option<ClockFn>,
}

impl fmt::Debug for UploadConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UploadConfig")
            .field("freshness_window_f_ms", &self.freshness_window_f_ms)
            .field("leaf_size", &self.leaf_size)
            .field("max_upload_bytes", &self.max_upload_bytes)
            .field("max_existence_entries", &self.max_existence_entries)
            .field("custom_clock", &self.clock.is_some())
            .finish()
    }
}

impl Default for UploadConfig {
    fn default() -> Self {
        Self {
            freshness_window_f_ms: DEFAULT_FRESHNESS_WINDOW_F_MS,
            leaf_size: DEFAULT_LEAF_SIZE,
            max_upload_bytes: DEFAULT_BLOB_CAP,
            max_existence_entries: DEFAULT_MAX_EXISTENCE_ENTRIES,
            clock: None,
        }
    }
}

/// Returns `true` iff `last_written_unix_ms` falls strictly within freshness window `F` of `now_ms`.
#[inline]
pub const fn is_within_freshness_window(
    last_written_unix_ms: u64,
    now_ms: u64,
    freshness_window_f_ms: u64,
) -> bool {
    freshness_window_f_ms > 0
        && last_written_unix_ms > 0
        && now_ms.saturating_sub(last_written_unix_ms) < freshness_window_f_ms
}

/// Bounded in-memory existence cache enforcing freshness window `F` (`A:F12`).
#[derive(Debug)]
pub struct ExistenceCache {
    entries: RwLock<HashMap<BlobId, BlobMeta>>,
    max_entries: usize,
}

impl ExistenceCache {
    /// Construct an empty [`ExistenceCache`] capped at `max_entries`.
    pub fn new(max_entries: usize) -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            max_entries: max_entries.max(1),
        }
    }

    /// Look up `id` if present, matching `expected_size`, and strictly fresher than `F`.
    pub fn get_fresh(
        &self,
        id: &BlobId,
        expected_size: u64,
        now_ms: u64,
        freshness_window_f_ms: u64,
    ) -> Option<BlobMeta> {
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        let meta = guard.get(id)?;
        if meta.size == expected_size
            && is_within_freshness_window(meta.last_written_unix_ms, now_ms, freshness_window_f_ms)
        {
            Some(meta.clone())
        } else {
            None
        }
    }

    /// Record or update metadata for `id`, pruning expired or oldest entries if at capacity.
    pub fn insert(&self, id: BlobId, meta: BlobMeta, now_ms: u64, freshness_window_f_ms: u64) {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= self.max_entries && !guard.contains_key(&id) {
            guard.retain(|_, m| {
                is_within_freshness_window(m.last_written_unix_ms, now_ms, freshness_window_f_ms)
            });
            if guard.len() >= self.max_entries
                && let Some(oldest_id) = guard
                    .iter()
                    .min_by_key(|(_, m)| m.last_written_unix_ms)
                    .map(|(k, _)| *k)
            {
                guard.remove(&oldest_id);
            }
        }
        guard.insert(id, meta);
    }

    /// Remove `id` from the existence cache.
    pub fn remove(&self, id: &BlobId) {
        self.entries
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
    }

    /// Number of entries currently stored.
    pub fn len(&self) -> usize {
        self.entries.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Returns `true` if no entries are cached.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Metrics snapshot for [`PagerUploader`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UploadStats {
    pub uploads: u64,
    pub uploaded_bytes: u64,
    pub dedup_cache_hits: u64,
    pub dedup_head_hits: u64,
    pub existence_cache_len: usize,
}

/// Private-copy uploader with freshness-window `F` deduplication.
pub struct PagerUploader {
    config: UploadConfig,
    store: Arc<dyn PagerBlobStore>,
    existence: ExistenceCache,
    uploads: AtomicU64,
    uploaded_bytes: AtomicU64,
    dedup_cache_hits: AtomicU64,
    dedup_head_hits: AtomicU64,
}

impl fmt::Debug for PagerUploader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PagerUploader")
            .field("config", &self.config)
            .field("stats", &self.stats())
            .finish()
    }
}

impl PagerUploader {
    /// Construct a new [`PagerUploader`] backed by `store`.
    pub fn new(config: UploadConfig, store: Arc<dyn PagerBlobStore>) -> Self {
        let max_entries = config.max_existence_entries;
        Self {
            config,
            store,
            existence: ExistenceCache::new(max_entries),
            uploads: AtomicU64::new(0),
            uploaded_bytes: AtomicU64::new(0),
            dedup_cache_hits: AtomicU64::new(0),
            dedup_head_hits: AtomicU64::new(0),
        }
    }

    /// Return the current timestamp in milliseconds from the configured or system clock.
    pub fn now_ms(&self) -> u64 {
        match &self.config.clock {
            Some(clk) => clk(),
            None => system_now_unix_ms(),
        }
    }

    /// Copy `[offset, offset + len)` privately from `fd` via `pread(2)`, hash the private copy,
    /// check freshness-bounded existence, and upload durably when absent or stale.
    pub fn put_memfd_fd(
        &self,
        class: BlobClass,
        fd: OwnedFd,
        offset: u64,
        len: u64,
    ) -> Result<(BlobId, BlobMeta), PagerError> {
        let len_usize = usize::try_from(len).map_err(|_| {
            PagerError::InvalidRequest(format!("upload length {len} exceeds usize"))
        })?;
        if len_usize > self.config.max_upload_bytes {
            return Err(PagerError::InvalidRequest(format!(
                "upload length {len_usize} exceeds max_upload_bytes ({})",
                self.config.max_upload_bytes
            )));
        }
        let offset_usize = usize::try_from(offset).map_err(|_| {
            PagerError::InvalidRequest(format!("upload offset {offset} exceeds usize"))
        })?;

        // Step 1: Take a kernel-copied, process-private snapshot FIRST (`A:F12.4`).
        // The warden can never mutate `private_bytes` between hashing and uploading, and
        // concurrent `ftruncate` yields a clean `RingError::Truncated` instead of `SIGBUS`.
        let region = MemfdRegion::from_fd(fd)?;
        let private_bytes = region.read_at_private(offset_usize, len_usize)?;

        self.put_private_bytes(class, &private_bytes)
    }

    /// Hash and durably upload an already-private byte buffer, obeying freshness window `F`.
    pub fn put_private_bytes(
        &self,
        class: BlobClass,
        private_bytes: &[u8],
    ) -> Result<(BlobId, BlobMeta), PagerError> {
        if private_bytes.len() > self.config.max_upload_bytes {
            return Err(PagerError::InvalidRequest(format!(
                "upload length {} exceeds max_upload_bytes ({})",
                private_bytes.len(),
                self.config.max_upload_bytes
            )));
        }

        // Step 2: Hash the private copy into `(BlobId, LeafManifest)`.
        let (blob_id, leaf_manifest) =
            LeafManifest::compute(class, private_bytes, self.config.leaf_size)?;
        let expected_size = private_bytes.len() as u64;
        let now = self.now_ms();
        let window_f = self.config.freshness_window_f_ms;

        // Step 3a: Fast path — fresh hit in the in-memory existence cache.
        if let Some(meta) = self
            .existence
            .get_fresh(&blob_id, expected_size, now, window_f)
        {
            self.dedup_cache_hits.fetch_add(1, Ordering::Relaxed);
            return Ok((blob_id, meta));
        }

        // Step 3b: Check backing store `head()` for a fresh existing copy.
        if let Some(meta) = self.store.head(&blob_id)?
            && meta.size == expected_size
            && is_within_freshness_window(meta.last_written_unix_ms, now, window_f)
        {
            self.existence.insert(blob_id, meta.clone(), now, window_f);
            self.dedup_head_hits.fetch_add(1, Ordering::Relaxed);
            return Ok((blob_id, meta));
        }

        // Step 4: Absent or stale (>= F) — upload idempotently to refresh timestamp/version,
        // store the verified LeafManifest sidecar, and return ONLY after durable completion.
        let meta = self.store.put(&blob_id, private_bytes)?;
        self.store
            .put_leaf_manifest_sidecar(&blob_id, &leaf_manifest)?;
        self.existence.insert(blob_id, meta.clone(), now, window_f);
        self.uploads.fetch_add(1, Ordering::Relaxed);
        self.uploaded_bytes
            .fetch_add(expected_size, Ordering::Relaxed);
        Ok((blob_id, meta))
    }

    /// Return current upload and deduplication statistics.
    pub fn stats(&self) -> UploadStats {
        UploadStats {
            uploads: self.uploads.load(Ordering::Relaxed),
            uploaded_bytes: self.uploaded_bytes.load(Ordering::Relaxed),
            dedup_cache_hits: self.dedup_cache_hits.load(Ordering::Relaxed),
            dedup_head_hits: self.dedup_head_hits.load(Ordering::Relaxed),
            existence_cache_len: self.existence.len(),
        }
    }
}
