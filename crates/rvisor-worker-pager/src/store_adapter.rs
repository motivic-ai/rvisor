#![forbid(unsafe_code)]

//! [`BlobStore`] adapters over [`PagerClient`] (cross-process shared-memory `rvisor-ring` IPC)
//! and [`PagerCache`] (in-process verified cache).
//!
//! Enables any consumer that accepts `&dyn BlobStore` or `Arc<dyn BlobStore>` — including
//! `rvisor-warden`, `rvisor-warden-snapshot`, `rvisor-image::ImageReader`, and
//! `rvisor_blob::ExtentTree` — to read, upload, and prefetch blobs directly through
//! `rvisor-worker-pager` with cryptographic leaf verification and host page-cache sharing.
//!
//! # Local FD & Fetch-Unit Span Cache
//! On [`PagerClientBlobStore`], each `resolve_blob` IPC returns a read-only open cache [`File`]
//! covering a verified fetch-unit span `[present_offset, present_offset + present_len)`. Caching
//! up to `max_open_fds` (default `256`) open [`File`] handles together with their merged verified
//! spans lets subsequent 4 KiB page-fault reads inside the same 256 KiB fetch unit execute direct
//! `pread(2)` (`FileExt::read_exact_at`) against the host page cache with **zero extra ring IPC
//! round-trips** and bounded file descriptor usage.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rvisor_blob::{BlobClass, BlobError, BlobId, BlobMeta, BlobStore, ExtentTree};
use rvisor_protocol::JobId;
use rvisor_ring::MemfdRegion;

use crate::cache::PagerCache;
use crate::client::PagerClient;
use crate::error::{ErrorCode, PagerError};
use crate::profile::BlobProfile;
use crate::proto::PrefetchRange;

/// Default maximum number of cached open read-only blob cache FDs held by [`PagerClientBlobStore`].
pub const DEFAULT_MAX_CACHED_FDS: usize = 256;

/// Runtime hit/IPC counters observed on [`PagerClientBlobStore`] or [`PagerCacheBlobStore`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct PagerStoreStats {
    /// Reads satisfied directly from a cached open FD + verified fetch-unit span (zero ring IPC).
    pub local_span_hits: u64,
    /// `ResolveBlob` calls issued to the pager daemon / cache.
    pub pager_resolves: u64,
    /// `PutMemfd` / direct put uploads issued.
    pub pager_puts: u64,
    /// `Prefetch` range requests forwarded to the pager.
    pub prefetch_requests: u64,
    /// Total payload bytes returned by `get` / `get_range`.
    pub bytes_read: u64,
}

#[derive(Debug)]
struct CachedFdEntry {
    file: File,
    total_len: u64,
    /// Sorted, disjoint, coalesced verified byte intervals `[start, end)`.
    present_spans: Vec<(u64, u64)>,
    last_used_tick: u64,
}

impl CachedFdEntry {
    fn covers(&self, start: u64, end: u64) -> bool {
        if start == end {
            return start <= self.total_len;
        }
        for &(s, e) in &self.present_spans {
            if s <= start && end <= e {
                return true;
            }
            if s > start {
                break;
            }
        }
        false
    }

    fn merge_span(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        self.present_spans.push((start, end));
        self.present_spans.sort_unstable_by_key(|&(s, _)| s);
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(self.present_spans.len());
        for (s, e) in self.present_spans.drain(..) {
            if let Some(last) = merged.last_mut()
                && s <= last.1
            {
                last.1 = last.1.max(e);
            } else {
                merged.push((s, e));
            }
        }
        self.present_spans = merged;
    }
}

#[derive(Debug)]
struct FdCache {
    max_fds: usize,
    tick: u64,
    entries: HashMap<BlobId, CachedFdEntry>,
}

impl FdCache {
    fn new(max_fds: usize) -> Self {
        Self {
            max_fds: max_fds.max(1),
            tick: 0,
            entries: HashMap::new(),
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn try_read_cached(
        &mut self,
        id: &BlobId,
        offset: u64,
        len: usize,
    ) -> Result<Option<Vec<u8>>, BlobError> {
        let end = offset
            .checked_add(len as u64)
            .ok_or(BlobError::OutOfBounds {
                offset,
                len: len as u64,
                total: u64::MAX,
            })?;
        let tick = self.next_tick();
        let Some(entry) = self.entries.get_mut(id) else {
            return Ok(None);
        };
        if end > entry.total_len {
            return Err(BlobError::OutOfBounds {
                offset,
                len: len as u64,
                total: entry.total_len,
            });
        }
        if !entry.covers(offset, end) {
            return Ok(None);
        }
        entry.last_used_tick = tick;
        if len == 0 {
            return Ok(Some(Vec::new()));
        }
        let mut buf = vec![0u8; len];
        entry.file.read_exact_at(&mut buf, offset)?;
        Ok(Some(buf))
    }

    fn record_resolved(
        &mut self,
        id: BlobId,
        file: File,
        total_len: u64,
        present_offset: u64,
        present_len: u64,
    ) {
        let tick = self.next_tick();
        let span_end = present_offset.saturating_add(present_len).min(total_len);
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.file = file;
            entry.total_len = total_len;
            entry.merge_span(present_offset, span_end);
            entry.last_used_tick = tick;
            return;
        }
        if self.entries.len() >= self.max_fds
            && let Some(evict_id) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used_tick)
                .map(|(k, _)| *k)
        {
            self.entries.remove(&evict_id);
        }
        let mut entry = CachedFdEntry {
            file,
            total_len,
            present_spans: Vec::new(),
            last_used_tick: tick,
        };
        entry.merge_span(present_offset, span_end);
        self.entries.insert(id, entry);
    }

    fn cached_total_len(&self, id: &BlobId) -> Option<u64> {
        self.entries.get(id).map(|e| e.total_len)
    }

    fn remove(&mut self, id: &BlobId) {
        self.entries.remove(id);
    }
}

/// Thread-safe [`BlobStore`] backed by a [`PagerClient`] session over `rvisor-ring`.
///
/// - `get` / `get_range` / `head`: resolve through `PagerDaemon` (pinning the blob and
///   verifying Merkle leaves), caching verified fetch-unit spans and read-only cache FDs locally
///   so subsequent faults inside the same fetch unit bypass IPC completely.
/// - `put`: copies `data` into an anonymous [`MemfdRegion`] and uploads via
///   [`PagerClient::put_memfd`] (`SCM_RIGHTS`), verifying the returned [`BlobId`] matches `id`.
/// - `delete` / `list`: intentionally unsupported on the warden-side pager client boundary
///   (warden sandboxes never delete or enumerate cluster blobs).
#[derive(Debug)]
pub struct PagerClientBlobStore {
    client: Mutex<PagerClient>,
    fd_cache: Mutex<FdCache>,
    local_span_hits: AtomicU64,
    pager_resolves: AtomicU64,
    pager_puts: AtomicU64,
    prefetch_requests: AtomicU64,
    bytes_read: AtomicU64,
}

impl PagerClientBlobStore {
    /// Wrap a connected [`PagerClient`] with the default FD cache cap (`256`).
    pub fn new(client: PagerClient) -> Self {
        Self::with_max_cached_fds(client, DEFAULT_MAX_CACHED_FDS)
    }

    /// Wrap a connected [`PagerClient`] with an explicit cached open-FD cap.
    pub fn with_max_cached_fds(client: PagerClient, max_cached_fds: usize) -> Self {
        Self {
            client: Mutex::new(client),
            fd_cache: Mutex::new(FdCache::new(max_cached_fds)),
            local_span_hits: AtomicU64::new(0),
            pager_resolves: AtomicU64::new(0),
            pager_puts: AtomicU64::new(0),
            prefetch_requests: AtomicU64::new(0),
            bytes_read: AtomicU64::new(0),
        }
    }

    /// Forward asynchronous prefetch hints to the connected `PagerDaemon`.
    pub fn prefetch(&self, targets: &[PrefetchRange]) -> Result<(), PagerError> {
        if targets.is_empty() {
            return Ok(());
        }
        self.prefetch_requests
            .fetch_add(targets.len() as u64, Ordering::Relaxed);
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        client.prefetch(targets)
    }

    /// Resolve a [`BlobProfile`] against `tree` (up to `max_bytes`, or unbounded if `None`) and
    /// forward all physical ranges to `PagerDaemon::prefetch`.
    pub fn prefetch_blob_profile(
        &self,
        profile: &BlobProfile,
        tree: &ExtentTree,
        max_bytes: Option<u64>,
    ) -> Result<usize, PagerError> {
        let ranges = profile.resolve_memory_prefetch(tree, max_bytes)?;
        let count = ranges.len();
        self.prefetch(&ranges)?;
        Ok(count)
    }

    /// Unpin `blob_id` at the pager daemon and evict any locally cached open FD for it.
    pub fn unpin_blob(&self, blob_id: BlobId) -> Result<(), PagerError> {
        self.fd_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&blob_id);
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        client.unpin_blob(blob_id)
    }

    /// Snapshot current hit/IPC statistics.
    pub fn stats(&self) -> PagerStoreStats {
        PagerStoreStats {
            local_span_hits: self.local_span_hits.load(Ordering::Relaxed),
            pager_resolves: self.pager_resolves.load(Ordering::Relaxed),
            pager_puts: self.pager_puts.load(Ordering::Relaxed),
            prefetch_requests: self.prefetch_requests.load(Ordering::Relaxed),
            bytes_read: self.bytes_read.load(Ordering::Relaxed),
        }
    }

    fn resolve_via_ipc(
        &self,
        id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<(File, u64, u64, u64), BlobError> {
        self.pager_resolves.fetch_add(1, Ordering::Relaxed);
        let resolved = {
            let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
            client
                .resolve_blob(id, offset, len)
                .map_err(|e| pager_err_to_blob_err(e, id))?
        };
        let total_len = resolved.total_len;
        let present_offset = resolved.present_offset;
        let present_len = resolved.present_len;
        let file = resolved.file;
        let dup_for_cache = file.try_clone()?;
        self.fd_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_resolved(id, dup_for_cache, total_len, present_offset, present_len);
        Ok((file, present_offset, present_len, total_len))
    }
}

impl BlobStore for PagerClientBlobStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        let _alg = id.tag.algorithm()?;
        let memfd = MemfdRegion::create("rvisor-pager-put", data.len())
            .map_err(|e| BlobError::Io(io::Error::other(e.to_string())))?;
        if !data.is_empty() {
            memfd
                .write_at(0, data)
                .map_err(|e| BlobError::Io(io::Error::other(e.to_string())))?;
        }
        self.pager_puts.fetch_add(1, Ordering::Relaxed);
        let (uploaded_id, meta) = {
            let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
            client
                .put_memfd(id.tag.class(), &memfd, 0, data.len() as u64)
                .map_err(|e| pager_err_to_blob_err(e, *id))?
        };
        if uploaded_id != *id {
            return Err(BlobError::BlobIdMismatch {
                expected: *id,
                actual: uploaded_id,
            });
        }
        Ok(meta)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        let _alg = id.tag.algorithm()?;
        // Fast path: if we already know `total_len` from a prior resolve/head, delegate directly
        // to `get_range(id, 0, total)` so either all bytes come from local span cache (0 IPCs) or
        // any missing units are fetched in a single `resolve_blob(id, 0, total)` IPC without a
        // redundant probe.
        let cached_len = self
            .fd_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cached_total_len(id);
        if let Some(total) = cached_len {
            let len_usize = usize::try_from(total).map_err(|_| {
                BlobError::InvalidFormat(format!("blob size {total} overflows usize"))
            })?;
            return self.get_range(id, 0, len_usize);
        }

        // Probe & fetch first unit via resolve_blob(id, 0, 0).
        let (file, present_offset, present_len, total_len) = self.resolve_via_ipc(*id, 0, 0)?;
        let total_usize = usize::try_from(total_len).map_err(|_| {
            BlobError::InvalidFormat(format!("blob size {total_len} overflows usize"))
        })?;
        if total_usize == 0 {
            return Ok(Vec::new());
        }
        let first_end = present_offset.saturating_add(present_len).min(total_len);
        if present_offset == 0 && first_end == total_len {
            let mut buf = vec![0u8; total_usize];
            file.read_exact_at(&mut buf, 0)?;
            self.bytes_read
                .fetch_add(buf.len() as u64, Ordering::Relaxed);
            return Ok(buf);
        }

        // Larger than one fetch unit: resolve the remaining tail and read all bytes.
        let remaining_start = first_end;
        let remaining_len = total_len - remaining_start;
        let (file_full, _, _, _) = self.resolve_via_ipc(*id, remaining_start, remaining_len)?;
        let mut buf = vec![0u8; total_usize];
        file_full.read_exact_at(&mut buf, 0)?;
        self.bytes_read
            .fetch_add(buf.len() as u64, Ordering::Relaxed);
        Ok(buf)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        let _alg = id.tag.algorithm()?;
        if let Some(bytes) = self
            .fd_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_read_cached(id, offset, len)?
        {
            self.local_span_hits.fetch_add(1, Ordering::Relaxed);
            self.bytes_read
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
            return Ok(bytes);
        }

        let (file, _, _, total_len) = self.resolve_via_ipc(*id, offset, len as u64)?;
        let end = offset
            .checked_add(len as u64)
            .ok_or(BlobError::OutOfBounds {
                offset,
                len: len as u64,
                total: total_len,
            })?;
        if end > total_len {
            return Err(BlobError::OutOfBounds {
                offset,
                len: len as u64,
                total: total_len,
            });
        }
        if len == 0 {
            return Ok(Vec::new());
        }
        let mut buf = vec![0u8; len];
        file.read_exact_at(&mut buf, offset)?;
        self.bytes_read
            .fetch_add(buf.len() as u64, Ordering::Relaxed);
        Ok(buf)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        let _alg = id.tag.algorithm()?;
        if let Some(total) = self
            .fd_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cached_total_len(id)
        {
            self.local_span_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(Some(BlobMeta {
                size: total,
                last_written_unix_ms: 0,
                version_id: None,
            }));
        }
        match self.resolve_via_ipc(*id, 0, 0) {
            Ok((_, _, _, total_len)) => Ok(Some(BlobMeta {
                size: total_len,
                last_written_unix_ms: 0,
                version_id: None,
            })),
            Err(BlobError::NotFound(_)) => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn delete(&self, _id: &BlobId, _expected_version: Option<&str>) -> Result<bool, BlobError> {
        Err(BlobError::Unauthorized(
            "PagerClientBlobStore does not allow deleting blobs from a sandbox client".into(),
        ))
    }

    fn list(&self, _class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        Err(BlobError::Unauthorized(
            "PagerClientBlobStore does not allow listing blobs from a sandbox client".into(),
        ))
    }
}

/// In-process [`BlobStore`] backed directly by an [`Arc<PagerCache>`] for a specific [`JobId`].
///
/// Reads flow through [`PagerCache::resolve`] (verified sparse cache + pinning), writes flow
/// through the cache's underlying [`crate::PagerBlobStore`], and `prefetch` / `prefetch_blob_profile`
/// warm the verified cache directly.
#[derive(Debug)]
pub struct PagerCacheBlobStore {
    cache: Arc<PagerCache>,
    job_id: JobId,
    pager_resolves: AtomicU64,
    pager_puts: AtomicU64,
    prefetch_requests: AtomicU64,
    bytes_read: AtomicU64,
}

impl PagerCacheBlobStore {
    /// Construct an in-process [`PagerCacheBlobStore`] pinning resolved blobs under `job_id`.
    pub fn new(cache: Arc<PagerCache>, job_id: JobId) -> Self {
        Self {
            cache,
            job_id,
            pager_resolves: AtomicU64::new(0),
            pager_puts: AtomicU64::new(0),
            prefetch_requests: AtomicU64::new(0),
            bytes_read: AtomicU64::new(0),
        }
    }

    /// Borrow the underlying [`PagerCache`].
    pub fn cache(&self) -> &Arc<PagerCache> {
        &self.cache
    }

    /// Return the owning [`JobId`].
    pub const fn job_id(&self) -> JobId {
        self.job_id
    }

    /// Synchronously warm `targets` into the underlying [`PagerCache`].
    pub fn prefetch(&self, targets: &[PrefetchRange]) -> Result<(), PagerError> {
        for t in targets {
            self.prefetch_requests.fetch_add(1, Ordering::Relaxed);
            self.cache.prefetch_range(t.blob_id, t.offset, t.len)?;
        }
        Ok(())
    }

    /// Resolve a [`BlobProfile`] against `tree` (up to `max_bytes`, or unbounded if `None`) and
    /// warm all physical ranges into the underlying [`PagerCache`].
    pub fn prefetch_blob_profile(
        &self,
        profile: &BlobProfile,
        tree: &ExtentTree,
        max_bytes: Option<u64>,
    ) -> Result<usize, PagerError> {
        let ranges = profile.resolve_memory_prefetch(tree, max_bytes)?;
        let count = ranges.len();
        self.prefetch(&ranges)?;
        Ok(count)
    }

    /// Release all blob pins held by this store's [`JobId`] in the underlying [`PagerCache`].
    pub fn release_all_pins(&self) {
        self.cache.release_all_pins(self.job_id);
    }

    /// Snapshot current counters.
    pub fn stats(&self) -> PagerStoreStats {
        PagerStoreStats {
            local_span_hits: 0,
            pager_resolves: self.pager_resolves.load(Ordering::Relaxed),
            pager_puts: self.pager_puts.load(Ordering::Relaxed),
            prefetch_requests: self.prefetch_requests.load(Ordering::Relaxed),
            bytes_read: self.bytes_read.load(Ordering::Relaxed),
        }
    }
}

impl BlobStore for PagerCacheBlobStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.pager_puts.fetch_add(1, Ordering::Relaxed);
        self.cache.store().put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.pager_resolves.fetch_add(1, Ordering::Relaxed);
        let first = self
            .cache
            .resolve(self.job_id, *id, 0, 0)
            .map_err(|e| pager_err_to_blob_err(e, *id))?;
        let total_usize = usize::try_from(first.total_len).map_err(|_| {
            BlobError::InvalidFormat(format!("blob size {} overflows usize", first.total_len))
        })?;
        if total_usize == 0 {
            return Ok(Vec::new());
        }
        let first_end = first
            .present_offset
            .saturating_add(first.present_len)
            .min(first.total_len);
        let file = if first.present_offset == 0 && first_end == first.total_len {
            first.file
        } else {
            self.pager_resolves.fetch_add(1, Ordering::Relaxed);
            self.cache
                .resolve(self.job_id, *id, first_end, first.total_len - first_end)
                .map_err(|e| pager_err_to_blob_err(e, *id))?
                .file
        };
        let mut buf = vec![0u8; total_usize];
        file.read_exact_at(&mut buf, 0)?;
        self.bytes_read
            .fetch_add(buf.len() as u64, Ordering::Relaxed);
        Ok(buf)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.pager_resolves.fetch_add(1, Ordering::Relaxed);
        let resolved = self
            .cache
            .resolve(self.job_id, *id, offset, len as u64)
            .map_err(|e| pager_err_to_blob_err(e, *id))?;
        if len == 0 {
            return Ok(Vec::new());
        }
        let mut buf = vec![0u8; len];
        resolved.file.read_exact_at(&mut buf, offset)?;
        self.bytes_read
            .fetch_add(buf.len() as u64, Ordering::Relaxed);
        Ok(buf)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.cache.store().head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.cache.store().delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.cache.store().list(class)
    }
}

fn pager_err_to_blob_err(err: PagerError, id: BlobId) -> BlobError {
    match err {
        PagerError::Blob(b) => b,
        PagerError::Io(e) => BlobError::Io(e),
        PagerError::NotFound(_) => BlobError::NotFound(id),
        PagerError::Unauthorized(msg) => BlobError::Unauthorized(msg),
        PagerError::OutOfBounds { offset, len, total } => {
            BlobError::OutOfBounds { offset, len, total }
        }
        PagerError::VerificationFailed(msg) => BlobError::InvalidFormat(msg),
        PagerError::Remote { code, message } => match code {
            ErrorCode::NotFound => BlobError::NotFound(id),
            ErrorCode::Unauthorized => BlobError::Unauthorized(message),
            ErrorCode::OutOfBounds => BlobError::OutOfBounds {
                offset: 0,
                len: 0,
                total: 0,
            },
            ErrorCode::VerificationFailed | ErrorCode::InvalidRequest => {
                BlobError::InvalidFormat(message)
            }
            _ => BlobError::Io(io::Error::other(message)),
        },
        other => BlobError::Io(io::Error::other(other.to_string())),
    }
}
