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
//! up to `max_open_fds` (default `256`) open [`File`] handles together with their `(dev, ino)`
//! inode identity and merged verified spans lets subsequent 4 KiB page-fault reads inside the
//! same 256 KiB fetch unit execute direct `pread(2)` (`FileExt::read_exact_at`) against the host
//! page cache with **zero extra ring IPC round-trips** and bounded file descriptor usage. If a
//! backing cache file is evicted or quarantined and recreated with a new `(dev, ino)` or
//! `total_len`, stale spans are discarded immediately.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, DEFAULT_LEAF_SIZE, ExtentSource, ExtentTree,
    LeafManifest,
};
use rvisor_protocol::{JobId, ProjectId};
use rvisor_ring::MemfdRegion;

use crate::cache::{PagerBlobStore, PagerCache};
use crate::client::PagerClient;
use crate::error::{ErrorCode, PagerError};
use crate::profile::{
    BlobProfile, BlobProfileKey, BlobProfileRecorder, HotSetHintIndex, LogicalRange, LogicalSpace,
    ProfileTrigger,
};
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
    /// `(st_dev, st_ino)` of `file`, used to invalidate stale spans if the daemon evicted or
    /// quarantined and recreated the sparse cache file.
    file_identity: Option<(u64, u64)>,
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

fn file_identity(file: &File) -> Option<(u64, u64)> {
    file.metadata().ok().map(|m| (m.dev(), m.ino()))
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
        let new_ident = file_identity(&file);
        let span_end = present_offset.saturating_add(present_len).min(total_len);
        if let Some(entry) = self.entries.get_mut(&id) {
            let same_inode = new_ident.is_some()
                && entry.file_identity == new_ident
                && entry.total_len == total_len;
            if !same_inode {
                entry.present_spans.clear();
            }
            entry.file = file;
            entry.file_identity = new_ident;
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
            file_identity: new_ident,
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

/// Validate that a pager `Resolved` reply's verified span covers `[req_offset, req_offset + req_len)`.
fn validate_present_span(
    req_offset: u64,
    req_len: u64,
    present_offset: u64,
    present_len: u64,
    total_len: u64,
) -> Result<(u64, u64), BlobError> {
    let req_end = req_offset
        .checked_add(req_len)
        .ok_or(BlobError::OutOfBounds {
            offset: req_offset,
            len: req_len,
            total: total_len,
        })?;
    if req_end > total_len {
        return Err(BlobError::OutOfBounds {
            offset: req_offset,
            len: req_len,
            total: total_len,
        });
    }
    let present_end = present_offset.saturating_add(present_len).min(total_len);
    if req_len > 0 && (present_offset > req_offset || present_end < req_end) {
        return Err(BlobError::InvalidFormat(format!(
            "pager resolved span [{present_offset}, {present_end}) does not cover requested range [{req_offset}, {req_end}) (total_len={total_len})"
        )));
    }
    Ok((req_end, present_end))
}

/// Thread-safe [`BlobStore`] backed by a [`PagerClient`] session over `rvisor-ring`.
///
/// Lock order: whenever both locks are acquired (mutations in `resolve_via_ipc` and
/// `unpin_blob`), `client` is always acquired strictly before `fd_cache`. Fast-path read
/// lookups lock only `fd_cache` and drop it before ever touching `client`.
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
    ///
    /// Serializes with `resolve_via_ipc` under strict `client -> fd_cache` lock order so a
    /// concurrent resolve can never re-insert a stale FD after unpinning.
    pub fn unpin_blob(&self, blob_id: BlobId) -> Result<(), PagerError> {
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        self.fd_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&blob_id);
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
        // Hold `client` across `fd_cache.record_resolved` (strict `client -> fd_cache` lock order)
        // so `unpin_blob` cannot interleave between daemon resolution and local cache insertion.
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let resolved = client
            .resolve_blob(id, offset, len)
            .map_err(|e| pager_err_to_blob_err(e, id, Some((offset, len))))?;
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
                .map_err(|e| pager_err_to_blob_err(e, *id, None))?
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

        let mut buf = vec![0u8; total_usize];
        let first_end = present_offset.saturating_add(present_len).min(total_len);
        if present_offset == 0 && first_end > 0 {
            let first_usize = first_end as usize;
            // Read the verified prefix immediately from `file` so an interleaved eviction before
            // the tail resolve can never expose sparse zeroes in `[0, first_end)`.
            file.read_exact_at(&mut buf[..first_usize], 0)?;
            if first_end < total_len {
                let tail_len = total_len - first_end;
                let (tail_file, tail_off, tail_present_len, tail_total) =
                    self.resolve_via_ipc(*id, first_end, tail_len)?;
                if tail_total != total_len {
                    return Err(BlobError::InvalidFormat(format!(
                        "pager blob total_len changed mid-read: {total_len} -> {tail_total}"
                    )));
                }
                validate_present_span(first_end, tail_len, tail_off, tail_present_len, tail_total)?;
                tail_file.read_exact_at(&mut buf[first_usize..], first_end)?;
            }
        } else {
            // Probe did not cover offset 0: request the full `[0, total_len)` explicitly and verify.
            let (full_file, full_off, full_present_len, full_total) =
                self.resolve_via_ipc(*id, 0, total_len)?;
            if full_total != total_len {
                return Err(BlobError::InvalidFormat(format!(
                    "pager blob total_len changed mid-read: {total_len} -> {full_total}"
                )));
            }
            validate_present_span(0, total_len, full_off, full_present_len, full_total)?;
            full_file.read_exact_at(&mut buf, 0)?;
        }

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

        let (file, present_offset, present_len, total_len) =
            self.resolve_via_ipc(*id, offset, len as u64)?;
        validate_present_span(offset, len as u64, present_offset, present_len, total_len)?;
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
        let _alg = id.tag.algorithm()?;
        self.pager_puts.fetch_add(1, Ordering::Relaxed);
        self.cache.store().put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        let _alg = id.tag.algorithm()?;
        self.pager_resolves.fetch_add(1, Ordering::Relaxed);
        let first = self
            .cache
            .resolve(self.job_id, *id, 0, 0)
            .map_err(|e| pager_err_to_blob_err(e, *id, Some((0, 0))))?;
        let total_len = first.total_len;
        let total_usize = usize::try_from(total_len).map_err(|_| {
            BlobError::InvalidFormat(format!("blob size {total_len} overflows usize"))
        })?;
        if total_usize == 0 {
            return Ok(Vec::new());
        }

        let mut buf = vec![0u8; total_usize];
        let first_end = first
            .present_offset
            .saturating_add(first.present_len)
            .min(total_len);
        if first.present_offset == 0 && first_end > 0 {
            let first_usize = first_end as usize;
            first.file.read_exact_at(&mut buf[..first_usize], 0)?;
            if first_end < total_len {
                let tail_len = total_len - first_end;
                self.pager_resolves.fetch_add(1, Ordering::Relaxed);
                let tail = self
                    .cache
                    .resolve(self.job_id, *id, first_end, tail_len)
                    .map_err(|e| pager_err_to_blob_err(e, *id, Some((first_end, tail_len))))?;
                if tail.total_len != total_len {
                    return Err(BlobError::InvalidFormat(format!(
                        "pager blob total_len changed mid-read: {total_len} -> {}",
                        tail.total_len
                    )));
                }
                validate_present_span(
                    first_end,
                    tail_len,
                    tail.present_offset,
                    tail.present_len,
                    tail.total_len,
                )?;
                tail.file
                    .read_exact_at(&mut buf[first_usize..], first_end)?;
            }
        } else {
            self.pager_resolves.fetch_add(1, Ordering::Relaxed);
            let full = self
                .cache
                .resolve(self.job_id, *id, 0, total_len)
                .map_err(|e| pager_err_to_blob_err(e, *id, Some((0, total_len))))?;
            if full.total_len != total_len {
                return Err(BlobError::InvalidFormat(format!(
                    "pager blob total_len changed mid-read: {total_len} -> {}",
                    full.total_len
                )));
            }
            validate_present_span(
                0,
                total_len,
                full.present_offset,
                full.present_len,
                full.total_len,
            )?;
            full.file.read_exact_at(&mut buf, 0)?;
        }

        self.bytes_read
            .fetch_add(buf.len() as u64, Ordering::Relaxed);
        Ok(buf)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        let _alg = id.tag.algorithm()?;
        self.pager_resolves.fetch_add(1, Ordering::Relaxed);
        let resolved = self
            .cache
            .resolve(self.job_id, *id, offset, len as u64)
            .map_err(|e| pager_err_to_blob_err(e, *id, Some((offset, len as u64))))?;
        validate_present_span(
            offset,
            len as u64,
            resolved.present_offset,
            resolved.present_len,
            resolved.total_len,
        )?;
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
        let _alg = id.tag.algorithm()?;
        self.cache.store().head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        let _alg = id.tag.algorithm()?;
        self.cache.store().delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.cache.store().list(class)
    }
}

/// Uploads through [`PagerClientBlobStore::put`] traverse `PagerDaemon`'s uploader, which
/// automatically computes and persists verified [`LeafManifest`] sidecars on the backing store.
impl PagerBlobStore for PagerClientBlobStore {}

impl PagerBlobStore for PagerCacheBlobStore {
    fn get_leaf_manifest_sidecar(&self, id: &BlobId) -> Result<Option<LeafManifest>, BlobError> {
        self.cache.store().get_leaf_manifest_sidecar(id)
    }

    fn put_leaf_manifest_sidecar(
        &self,
        id: &BlobId,
        manifest: &LeafManifest,
    ) -> Result<(), BlobError> {
        self.cache.store().put_leaf_manifest_sidecar(id, manifest)
    }
}

/// Physical blob range read observed on [`ProfileRecordingBlobStore`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct PhysicalReadRange {
    pub blob_id: BlobId,
    pub offset: u64,
    pub len: u64,
}

/// Artifacts persisted when finalizing a [`ProfileRecordingBlobStore`] session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordedProfileArtifacts {
    /// Content-addressed [`BlobId`] of the stored [`BlobProfile`] (`RVBP`,
    /// `IndexKind::WorkingSetList`).
    pub profile_blob_id: BlobId,
    /// Finalized logical first-touch [`BlobProfile`].
    pub profile: BlobProfile,
    /// Optional content-addressed [`BlobId`] of the stored contiguous [`HotSetHintIndex`]
    /// (`RVHS`, `IndexKind::WorkingSetList`).
    pub hot_set_hint_blob_id: Option<BlobId>,
    /// Optional materialized contiguous [`HotSetHintIndex`].
    pub hot_set_hint: Option<HotSetHintIndex>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct ReverseExtentEntry {
    blob_offset: u64,
    len: u64,
    space: LogicalSpace,
    logical_offset: u64,
}

#[derive(Debug)]
struct ProfileRecordingState {
    recorder: BlobProfileRecorder,
    reverse_map: HashMap<BlobId, Vec<ReverseExtentEntry>>,
    seen_physical: HashSet<PhysicalReadRange>,
    physical_reads: Vec<PhysicalReadRange>,
}

impl ProfileRecordingState {
    fn insert_reverse_entries(
        &mut self,
        entries: impl IntoIterator<Item = (BlobId, ReverseExtentEntry)>,
    ) {
        let mut touched = HashSet::new();
        for (blob_id, entry) in entries {
            if entry.len > 0 {
                self.reverse_map.entry(blob_id).or_default().push(entry);
                touched.insert(blob_id);
            }
        }
        for blob_id in touched {
            if let Some(list) = self.reverse_map.get_mut(&blob_id) {
                list.sort_unstable_by_key(|e| (e.blob_offset, e.logical_offset, e.len));
                list.dedup();
            }
        }
    }

    fn note_physical_read(&mut self, blob_id: BlobId, offset: u64, len: u64) {
        if len == 0 {
            return;
        }
        let phys = PhysicalReadRange {
            blob_id,
            offset,
            len,
        };
        if self.seen_physical.insert(phys) {
            self.physical_reads.push(phys);
        }
        let Some(read_end) = offset.checked_add(len) else {
            return;
        };
        let Some(entries) = self.reverse_map.get(&blob_id) else {
            return;
        };
        for entry in entries {
            if entry.blob_offset >= read_end {
                break;
            }
            let entry_end = entry.blob_offset.saturating_add(entry.len);
            if entry_end <= offset {
                continue;
            }
            let ov_start = offset.max(entry.blob_offset);
            let ov_end = read_end.min(entry_end);
            if ov_start < ov_end {
                let logical_offset = entry
                    .logical_offset
                    .saturating_add(ov_start - entry.blob_offset);
                let logical_len = ov_end - ov_start;
                self.recorder
                    .record(entry.space, logical_offset, logical_len);
            }
        }
    }
}

/// [`BlobStore`] wrapper recording first-touch working sets into a tenant-isolated
/// [`BlobProfile`] (`RVBP`, `IndexKind::WorkingSetList`) and optional contiguous
/// [`HotSetHintIndex`] (`RVHS`).
///
/// Wraps [`PagerClientBlobStore`], [`PagerCacheBlobStore`], or any other [`BlobStore`].
/// Callers can record touches in two complementary ways:
/// 1. **Automatic recording on `get` / `get_range`:** register an [`ExtentTree`] (via
///    [`Self::with_memory_tree`] / [`Self::register_memory_tree`]) and/or filesystem blobs
///    (via [`Self::with_filesystem_blob`] / [`Self::register_filesystem_blob`]) so every
///    physical `(blob_id, offset, len)` read maps directly back to its logical
///    [`LogicalRange`] in strict first-touch order.
/// 2. **Explicit logical recording:** invoke [`Self::record_memory`], [`Self::record_filesystem`],
///    or [`Self::record`] directly from page-fault or guest-fs handlers.
///
/// Once the capture window closes (for example [`ProfileTrigger::FunctionBootToServed`]),
/// [`Self::stop_recording`] or any `finish_*` method flips an `AtomicBool` so subsequent reads
/// bypass the recording lock completely.
#[derive(Debug)]
pub struct ProfileRecordingBlobStore<S> {
    inner: S,
    recording: AtomicBool,
    state: Mutex<ProfileRecordingState>,
}

impl<S> ProfileRecordingBlobStore<S> {
    /// Wrap `inner` and start recording a [`BlobProfile`] under `(key, trigger)`.
    pub fn new(inner: S, key: BlobProfileKey, trigger: ProfileTrigger) -> Self {
        Self {
            inner,
            recording: AtomicBool::new(true),
            state: Mutex::new(ProfileRecordingState {
                recorder: BlobProfileRecorder::new(key, trigger),
                reverse_map: HashMap::new(),
                seen_physical: HashSet::new(),
                physical_reads: Vec::new(),
            }),
        }
    }

    /// Convenience constructor for serverless function cold-boot profiling
    /// (`ProfileTrigger::FunctionBootToServed`) scoped strictly to `tenant_id`.
    pub fn for_function_boot(
        inner: S,
        target_blob: BlobId,
        workload_key: impl Into<String>,
        tenant_id: ProjectId,
    ) -> Self {
        Self::new(
            inner,
            BlobProfileKey::new(target_blob, workload_key, tenant_id),
            ProfileTrigger::FunctionBootToServed,
        )
    }

    /// Index all `ExtentSource::Blob` runs from `tree` so `get` / `get_range` reads against those
    /// backing blobs automatically record [`LogicalSpace::Memory`] ranges (builder pattern).
    pub fn with_memory_tree(self, tree: &ExtentTree) -> Self {
        self.register_memory_tree(tree);
        self
    }

    /// Index all `ExtentSource::Blob` runs from `tree` into the reverse physical-to-logical map.
    pub fn register_memory_tree(&self, tree: &ExtentTree) {
        let entries = tree
            .all_runs()
            .into_iter()
            .filter_map(|run| match run.source {
                ExtentSource::Blob {
                    blob_id,
                    blob_offset,
                } => Some((
                    blob_id,
                    ReverseExtentEntry {
                        blob_offset: u64::from(blob_offset),
                        len: run.len,
                        space: LogicalSpace::Memory,
                        logical_offset: run.guest_offset,
                    },
                )),
                _ => None,
            });
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.insert_reverse_entries(entries);
    }

    /// Map reads of `blob_id` (`[0, len)`) to [`LogicalSpace::Filesystem`]`(mount_idx)` starting
    /// at `logical_offset` (builder pattern).
    pub fn with_filesystem_blob(
        self,
        mount_idx: u32,
        blob_id: BlobId,
        logical_offset: u64,
        len: u64,
    ) -> Self {
        self.register_filesystem_blob(mount_idx, blob_id, logical_offset, len);
        self
    }

    /// Map reads of `blob_id` (`[0, len)`) to [`LogicalSpace::Filesystem`]`(mount_idx)` starting
    /// at `logical_offset`.
    pub fn register_filesystem_blob(
        &self,
        mount_idx: u32,
        blob_id: BlobId,
        logical_offset: u64,
        len: u64,
    ) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.insert_reverse_entries([(
            blob_id,
            ReverseExtentEntry {
                blob_offset: 0,
                len,
                space: LogicalSpace::Filesystem(mount_idx),
                logical_offset,
            },
        )]);
    }

    /// Explicitly record a logical range access while recording is active.
    pub fn record(&self, space: LogicalSpace, offset: u64, len: u64) -> bool {
        if !self.recording.load(Ordering::Acquire) {
            return false;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !self.recording.load(Ordering::Acquire) {
            return false;
        }
        st.recorder.record(space, offset, len)
    }

    /// Explicitly record a guest memory range touch while recording is active.
    pub fn record_memory(&self, guest_offset: u64, len: u64) -> bool {
        self.record(LogicalSpace::Memory, guest_offset, len)
    }

    /// Explicitly record a filesystem mount range touch while recording is active.
    pub fn record_filesystem(&self, mount_idx: u32, offset: u64, len: u64) -> bool {
        self.record(LogicalSpace::Filesystem(mount_idx), offset, len)
    }

    /// Return `true` while first-touch recording is active.
    pub fn is_recording(&self) -> bool {
        self.recording.load(Ordering::Acquire)
    }

    /// Freeze recording so subsequent reads bypass the recording lock with zero overhead.
    pub fn stop_recording(&self) {
        self.recording.store(false, Ordering::Release);
    }

    /// Resume recording after [`Self::stop_recording`].
    pub fn resume_recording(&self) {
        self.recording.store(true, Ordering::Release);
    }

    /// Snapshot all recorded logical ranges in strict first-touch order.
    pub fn recorded_ranges(&self) -> Vec<LogicalRange> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.recorder.ranges().to_vec()
    }

    /// Snapshot all unique physical `(blob_id, offset, len)` reads observed in first-touch order.
    pub fn physical_reads(&self) -> Vec<PhysicalReadRange> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.physical_reads.clone()
    }

    /// Snapshot the current [`BlobProfile`] without stopping recording.
    pub fn snapshot_profile(&self) -> BlobProfile {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.recorder.snapshot()
    }

    /// Stop recording and return the finalized [`BlobProfile`].
    pub fn finish_profile(&self) -> BlobProfile {
        self.stop_recording();
        self.snapshot_profile()
    }

    /// Borrow the wrapped inner store.
    pub fn inner(&self) -> &S {
        &self.inner
    }

    /// Consume the wrapper and return the underlying store.
    pub fn into_inner(self) -> S {
        self.inner
    }
}

impl<S: BlobStore> ProfileRecordingBlobStore<S> {
    /// Stop recording, build the tenant-isolated [`BlobProfile`] (`RVBP`,
    /// `IndexKind::WorkingSetList`), and write it into the wrapped store.
    pub fn finish_and_store_profile(&self) -> Result<(BlobId, BlobProfile), PagerError> {
        self.finish_and_store_profile_to(&self.inner)
    }

    /// Stop recording, build the tenant-isolated [`BlobProfile`] (`RVBP`,
    /// `IndexKind::WorkingSetList`), and write it into `dest`.
    pub fn finish_and_store_profile_to<D: BlobStore + ?Sized>(
        &self,
        dest: &D,
    ) -> Result<(BlobId, BlobProfile), PagerError> {
        let profile = self.finish_profile();
        let (profile_blob_id, _) = profile.store_to(dest)?;
        Ok((profile_blob_id, profile))
    }

    /// Stop recording, persist the tenant-isolated [`BlobProfile`] (`RVBP`,
    /// `IndexKind::WorkingSetList`) into `hint_store` (with its verified [`LeafManifest`] sidecar),
    /// and optionally materialize and store a contiguous [`HotSetHintIndex`] (`RVHS`) packed from
    /// `tree` up to `max_hot_set_bytes`.
    pub fn finish_and_store_with_hot_set<H: PagerBlobStore + ?Sized>(
        &self,
        hint_store: &H,
        tree: &ExtentTree,
        max_hot_set_bytes: usize,
    ) -> Result<RecordedProfileArtifacts, PagerError> {
        let profile = self.finish_profile();
        let env = profile.to_envelope()?;
        let env_bytes = env.encode()?;
        let (profile_blob_id, profile_manifest) =
            LeafManifest::compute(BlobClass::Index, &env_bytes, DEFAULT_LEAF_SIZE)?;
        hint_store.put(&profile_blob_id, &env_bytes)?;
        hint_store.put_leaf_manifest_sidecar(&profile_blob_id, &profile_manifest)?;

        let has_memory_ranges = profile
            .ranges
            .iter()
            .any(|r| r.space == LogicalSpace::Memory);
        let built = if max_hot_set_bytes > 0 && has_memory_ranges {
            HotSetHintIndex::build_and_store(
                &self.inner,
                hint_store,
                profile.key.target_blob,
                tree,
                &profile,
                max_hot_set_bytes,
            )?
        } else {
            None
        };
        let (hot_set_hint_blob_id, hot_set_hint) = built.unzip();

        Ok(RecordedProfileArtifacts {
            profile_blob_id,
            profile,
            hot_set_hint_blob_id,
            hot_set_hint,
        })
    }
}

impl<S: BlobStore> BlobStore for ProfileRecordingBlobStore<S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        let bytes = self.inner.get(id)?;
        if self.recording.load(Ordering::Acquire) && !bytes.is_empty() {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if self.recording.load(Ordering::Acquire) {
                st.note_physical_read(*id, 0, bytes.len() as u64);
            }
        }
        Ok(bytes)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        let bytes = self.inner.get_range(id, offset, len)?;
        if self.recording.load(Ordering::Acquire) && !bytes.is_empty() {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if self.recording.load(Ordering::Acquire) {
                st.note_physical_read(*id, offset, bytes.len() as u64);
            }
        }
        Ok(bytes)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

impl<S: PagerBlobStore> PagerBlobStore for ProfileRecordingBlobStore<S> {
    fn get_leaf_manifest_sidecar(&self, id: &BlobId) -> Result<Option<LeafManifest>, BlobError> {
        self.inner.get_leaf_manifest_sidecar(id)
    }

    fn put_leaf_manifest_sidecar(
        &self,
        id: &BlobId,
        manifest: &LeafManifest,
    ) -> Result<(), BlobError> {
        self.inner.put_leaf_manifest_sidecar(id, manifest)
    }
}

fn pager_err_to_blob_err(err: PagerError, id: BlobId, range: Option<(u64, u64)>) -> BlobError {
    let (offset, len) = range.unwrap_or((0, 0));
    match err {
        PagerError::Blob(b) => b,
        PagerError::Io(e) => BlobError::Io(e),
        PagerError::NotFound(_) => BlobError::NotFound(id),
        PagerError::Unauthorized(msg) => BlobError::Unauthorized(msg),
        PagerError::QuotaExceeded(msg) => {
            BlobError::Io(io::Error::new(io::ErrorKind::QuotaExceeded, msg))
        }
        PagerError::OutOfBounds { offset, len, total } => {
            BlobError::OutOfBounds { offset, len, total }
        }
        PagerError::VerificationFailed(msg)
        | PagerError::InvalidRequest(msg)
        | PagerError::Protocol(msg) => BlobError::InvalidFormat(msg),
        PagerError::Remote { code, message } => match code {
            ErrorCode::NotFound => BlobError::NotFound(id),
            ErrorCode::Unauthorized => BlobError::Unauthorized(message),
            ErrorCode::OutOfBounds => BlobError::OutOfBounds {
                offset,
                len,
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
