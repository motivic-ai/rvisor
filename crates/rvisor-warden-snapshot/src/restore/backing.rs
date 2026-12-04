//! `WarmPageCache` preload and `SnapshotExtentBacking` lazy [`FileBacking`]
//! pager over a snapshot's single persistent CoW [`ExtentTreeReader`].

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use rvisor_blob::BlobStore;
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{FileBacking, MmError, PageInExtent, PageInOutcome};

#[cfg(doc)]
use super::RestoreOptions;
use crate::error::SnapshotError;
use crate::extent_tree::{ExtentBacking, ExtentTreeReader};
use crate::profile::{BlobProfile, BlobProfileRecorder};

/// Maximum contiguous zero-run span (in 4 KiB pages) reported by [`SnapshotExtentBacking`]
/// in each direction from the faulting page (matches `MmConfig::fault_around_max_pages`).
const ZERO_RUN_MAX_PAGES: u64 = 512;

/// Default warm-preload gap coalescing threshold for local/cached blob stores
/// (`0` bytes: coalesce contiguous ranges only to avoid gap over-read amplification).
pub const DEFAULT_PRELOAD_MAX_GAP_BYTES: u32 = 0;
/// Recommended warm-preload gap coalescing threshold for high-RTT remote stores (64 KiB).
pub const WAN_PRELOAD_MAX_GAP_BYTES: u32 = 64 * 1024;
/// Default maximum single coalesced preload read (1 MiB).
pub const DEFAULT_PRELOAD_MAX_READ_BYTES: u32 = 1024 * 1024;

/// Metrics reported after preloading warm ranges from a [`BlobProfile`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct PreloadReport {
    /// Number of 4 KiB pages populated into the warm preload cache.
    pub pages_preloaded: u64,
    /// Number of coalesced `BlobStore::get_range` calls issued.
    pub blob_reads: u64,
    /// Total bytes fetched from `BlobStore` during warm preload.
    pub bytes_read: u64,
    /// Number of preloaded 4 KiB pages bulk-installed into guest page tables
    /// during restore (when [`RestoreOptions::bulk_map_preloaded`] is enabled).
    pub pages_bulk_mapped: u64,
}

/// Zero-copy slice into a coalesced warm-preloaded blob batch buffer.
#[derive(Clone)]
pub struct WarmPageSlice {
    pub(super) buf: Arc<[u8]>,
    pub(super) offset: usize,
    pub(super) len: usize,
}

impl WarmPageSlice {
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf[self.offset..self.offset + self.len]
    }
}

/// Shared in-memory warm page cache preloaded from a [`BlobProfile`] and
/// consulted by [`SnapshotExtentBacking::page_in`] before issuing on-demand
/// blob reads.
///
/// Each coalesced preload batch shares a single `Arc<[u8]>` buffer across all
/// pages it covers (zero per-page heap allocations or copies during preload).
#[derive(Default)]
pub struct WarmPageCache {
    pages: RwLock<HashMap<u64, BTreeMap<u64, WarmPageSlice>>>,
}

impl WarmPageCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Resolve `profile` through `tree` up to `budget_bytes`, coalesce physical
    /// blob reads (merging gaps up to `max_gap_bytes`), and populate this cache
    /// with warm 4 KiB page slices.
    pub fn preload_from_profile(
        &self,
        store: &dyn BlobStore,
        tree: &ExtentTreeReader,
        profile: &BlobProfile,
        budget_bytes: usize,
    ) -> Result<PreloadReport, SnapshotError> {
        self.preload_from_profile_with_gap(
            store,
            tree,
            profile,
            budget_bytes,
            DEFAULT_PRELOAD_MAX_GAP_BYTES,
        )
    }

    /// Resolve `profile` through `tree` up to `budget_bytes` with an explicit
    /// `max_gap_bytes` coalescing threshold.
    pub fn preload_from_profile_with_gap(
        &self,
        store: &dyn BlobStore,
        tree: &ExtentTreeReader,
        profile: &BlobProfile,
        budget_bytes: usize,
        max_gap_bytes: u32,
    ) -> Result<PreloadReport, SnapshotError> {
        let resolved = profile.resolve(tree, budget_bytes)?;
        let batches =
            BlobProfile::coalesce_reads(&resolved, max_gap_bytes, DEFAULT_PRELOAD_MAX_READ_BYTES);

        let mut report = PreloadReport::default();
        let mut inserted: Vec<((u64, u64), WarmPageSlice)> = Vec::with_capacity(resolved.len());

        for batch in batches {
            let raw =
                store.get_range(&batch.blob_id, batch.blob_offset as u64, batch.len as usize)?;
            let raw_len = raw.len();
            report.blob_reads += 1;
            report.bytes_read += raw_len as u64;
            let shared_buf: Arc<[u8]> = Arc::from(raw);

            for seg in batch.segments {
                let rel_off = seg.blob_offset.saturating_sub(batch.blob_offset) as usize;
                let seg_end = rel_off.saturating_add(seg.len as usize).min(raw_len);
                for p_rel in 0..seg.page_count {
                    let Some(page_idx) = seg.page_start.checked_add(u64::from(p_rel)) else {
                        break;
                    };
                    let abs_s = rel_off.saturating_add((p_rel as usize).saturating_mul(PAGE_SIZE));
                    let abs_e = abs_s.saturating_add(PAGE_SIZE).min(seg_end);
                    let len = abs_e.saturating_sub(abs_s);
                    inserted.push((
                        (seg.object_id, page_idx),
                        WarmPageSlice {
                            buf: Arc::clone(&shared_buf),
                            offset: abs_s.min(raw_len),
                            len,
                        },
                    ));
                    report.pages_preloaded += 1;
                }
            }
        }

        if !inserted.is_empty() {
            let mut w = self.pages.write().expect("WarmPageCache lock");
            for ((oid, page_idx), slice) in inserted {
                w.entry(oid).or_default().insert(page_idx, slice);
            }
        }

        Ok(report)
    }

    /// Look up a preloaded 4 KiB page slice for `(object_id, logical_page)`.
    #[inline]
    pub fn get(&self, object_id: u64, logical_page: u64) -> Option<WarmPageSlice> {
        self.pages
            .read()
            .expect("WarmPageCache lock")
            .get(&object_id)
            .and_then(|m| m.get(&logical_page))
            .cloned()
    }

    /// Return the smallest preloaded page index `>= page` for `object_id`, if any.
    #[inline]
    pub fn next_page_at_or_after(&self, object_id: u64, page: u64) -> Option<u64> {
        self.pages
            .read()
            .expect("WarmPageCache lock")
            .get(&object_id)
            .and_then(|m| m.range(page..).next().map(|(&p, _)| p))
    }

    /// Return the largest preloaded page index `< page` for `object_id`, if any.
    #[inline]
    pub fn prev_page_before(&self, object_id: u64, page: u64) -> Option<u64> {
        self.pages
            .read()
            .expect("WarmPageCache lock")
            .get(&object_id)
            .and_then(|m| m.range(..page).next_back().map(|(&p, _)| p))
    }

    /// Extract sorted contiguous runs of preloaded pages for `object_id` within
    /// `[page_start, page_end)` without removing them from the cache.
    pub fn contiguous_runs_in_range(
        &self,
        object_id: u64,
        page_start: u64,
        page_end: u64,
    ) -> Vec<(u64, Vec<WarmPageSlice>)> {
        if page_start >= page_end {
            return Vec::new();
        }
        let guard = self.pages.read().expect("WarmPageCache lock");
        let Some(obj_map) = guard.get(&object_id) else {
            return Vec::new();
        };
        let mut runs: Vec<(u64, Vec<WarmPageSlice>)> = Vec::new();
        for (&page, slice) in obj_map.range(page_start..page_end) {
            if let Some((run_start, slices)) = runs.last_mut()
                && run_start.checked_add(slices.len() as u64) == Some(page)
            {
                slices.push(slice.clone());
            } else {
                runs.push((page, vec![slice.clone()]));
            }
        }
        runs
    }

    /// Remove and return sorted contiguous runs of preloaded pages for `object_id`
    /// within `[page_start, page_end)` so backing staging buffers can be freed
    /// immediately once copied into `ExtentPool`.
    pub fn take_contiguous_runs_in_range(
        &self,
        object_id: u64,
        page_start: u64,
        page_end: u64,
    ) -> Vec<(u64, Vec<WarmPageSlice>)> {
        if page_start >= page_end {
            return Vec::new();
        }
        let mut guard = self.pages.write().expect("WarmPageCache lock");
        let Some(obj_map) = guard.get_mut(&object_id) else {
            return Vec::new();
        };
        let keys: Vec<u64> = obj_map
            .range(page_start..page_end)
            .map(|(&k, _)| k)
            .collect();
        let mut runs: Vec<(u64, Vec<WarmPageSlice>)> = Vec::new();
        for page in keys {
            if let Some(slice) = obj_map.remove(&page) {
                if let Some((run_start, slices)) = runs.last_mut()
                    && run_start.checked_add(slices.len() as u64) == Some(page)
                {
                    slices.push(slice);
                } else {
                    runs.push((page, vec![slice]));
                }
            }
        }
        if obj_map.is_empty() {
            guard.remove(&object_id);
        }
        runs
    }

    /// Number of 4 KiB pages currently cached warm.
    #[inline]
    pub fn len(&self) -> usize {
        self.pages
            .read()
            .expect("WarmPageCache lock")
            .values()
            .map(BTreeMap::len)
            .sum()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Diagnostic counters exposed by [`SnapshotExtentBacking`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct BackingStatsSnapshot {
    pub page_in_calls: u64,
    pub pages_faulted: u64,
    pub warm_cache_hits: u64,
    pub blob_reads: u64,
    pub bytes_read: u64,
    pub zero_faults: u64,
}

#[derive(Default)]
struct BackingStatsAtomic {
    page_in_calls: AtomicU64,
    pages_faulted: AtomicU64,
    warm_cache_hits: AtomicU64,
    blob_reads: AtomicU64,
    bytes_read: AtomicU64,
    zero_faults: AtomicU64,
}

/// Lazy [`FileBacking`] pager resolving guest page faults directly from a
/// snapshot's single persistent CoW [`ExtentTreeReader`] root (ZERO parent-chain
/// walking!), with optional [`WarmPageCache`] preload and [`BlobProfileRecorder`]
/// first-touch recording.
pub struct SnapshotExtentBacking {
    store: Arc<dyn BlobStore>,
    tree: Arc<ExtentTreeReader>,
    object_id: u64,
    base_page_offset: u64,
    /// Upper bound on valid `file_page` indices for this VMA / `FileContent` so
    /// multi-page fetch-unit / warm-cache batching never crosses VMA/file boundaries.
    max_file_pages: u64,
    /// Optional fallback `(object_id, base_page_offset)` used for `MAP_PRIVATE`
    /// file-backed VMAs so CoW-broken private pages in `self.object_id` override
    /// untouched pages from the underlying `FileContent` object.
    fallback: Option<(u64, u64)>,
    fetch_unit_pages: u32,
    /// Read whole fetch units at fixed offsets from the start of the blob, instead of
    /// from the faulting page forward.
    blob_aligned: bool,
    /// True when this backing exclusively serves a restored private VMA with no external
    /// file writers (enabling direct private zero-run mapping in `MmManager`).
    direct_private: bool,
    warm_cache: Option<Arc<WarmPageCache>>,
    recorder: Option<Arc<BlobProfileRecorder>>,
    stats: BackingStatsAtomic,
}

impl SnapshotExtentBacking {
    /// Construct a new lazy [`SnapshotExtentBacking`].
    pub fn new(
        store: Arc<dyn BlobStore>,
        tree: Arc<ExtentTreeReader>,
        object_id: u64,
        base_page_offset: u64,
        fetch_unit_pages: u32,
        warm_cache: Option<Arc<WarmPageCache>>,
        recorder: Option<Arc<BlobProfileRecorder>>,
    ) -> Self {
        Self {
            store,
            tree,
            object_id,
            base_page_offset,
            max_file_pages: u64::MAX,
            fallback: None,
            fetch_unit_pages: fetch_unit_pages.max(1),
            blob_aligned: false,
            direct_private: false,
            warm_cache,
            recorder,
            stats: BackingStatsAtomic::default(),
        }
    }

    /// See [`RestoreOptions::blob_aligned_fetch`].
    pub fn with_blob_aligned_units(mut self, blob_aligned: bool) -> Self {
        self.blob_aligned = blob_aligned;
        self
    }

    /// Mark whether this backing exclusively serves a restored private VMA with no
    /// external file writers.
    pub fn with_direct_private(mut self, direct_private: bool) -> Self {
        self.direct_private = direct_private;
        self
    }

    /// Cap multi-page batching strictly to `[0, max_file_pages)`.
    pub fn with_max_file_pages(mut self, max_file_pages: u64) -> Self {
        self.max_file_pages = max_file_pages;
        self
    }

    /// Configure a fallback backing object `(object_id, base_page_offset)` consulted
    /// when a page has no private override in `self.object_id`.
    pub fn with_fallback_object(mut self, object_id: u64, base_page_offset: u64) -> Self {
        self.fallback = Some((object_id, base_page_offset));
        self
    }

    #[inline]
    pub fn object_id(&self) -> u64 {
        self.object_id
    }

    #[inline]
    pub fn stats(&self) -> BackingStatsSnapshot {
        BackingStatsSnapshot {
            page_in_calls: self.stats.page_in_calls.load(Ordering::Relaxed),
            pages_faulted: self.stats.pages_faulted.load(Ordering::Relaxed),
            warm_cache_hits: self.stats.warm_cache_hits.load(Ordering::Relaxed),
            blob_reads: self.stats.blob_reads.load(Ordering::Relaxed),
            bytes_read: self.stats.bytes_read.load(Ordering::Relaxed),
            zero_faults: self.stats.zero_faults.load(Ordering::Relaxed),
        }
    }
}

enum PageInLookup {
    Found(PageInExtent),
    ExplicitZero { zero_start: u64, zero_end: u64 },
    Missing { next_entry_start: Option<u64> },
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum FetchAlign {
    /// Never walk backward before `logical_page` (required for `MAP_PRIVATE` fallback loads).
    None,
    /// Align to `fetch_unit_pages` from byte zero of the backing blob.
    BlobUnit,
    /// Align to `fetch_unit_pages` on the guest VMA's `file_page` boundary (used for >= 2 MiB
    /// dense GPU restore windows so 2 MiB fault-around matches 2 MiB backing slabs 1:1).
    FilePageUnit,
}

impl SnapshotExtentBacking {
    fn clamp_zero_run_to_warm_cache(
        &self,
        object_id: u64,
        logical_page: u64,
        mut lo: u64,
        mut hi: u64,
    ) -> (u64, u64) {
        if let Some(ref cache) = self.warm_cache {
            if let Some(prev) = cache.prev_page_before(object_id, logical_page) {
                lo = lo.max(prev.saturating_add(1));
            }
            if let Some(next) = cache.next_page_at_or_after(object_id, logical_page) {
                hi = hi.min(next);
            }
        }
        debug_assert!(lo <= logical_page && logical_page < hi);
        (lo, hi)
    }

    fn missing_gap_for_object(
        &self,
        object_id: u64,
        logical_page: u64,
        next_entry_start: Option<u64>,
        min_logical: u64,
        max_logical: u64,
    ) -> Result<(u64, u64), MmError> {
        let mut lo = min_logical;
        let hi = next_entry_start.map_or(max_logical, |n| max_logical.min(n));
        if logical_page > lo
            && let Some(prev) = self
                .tree
                .prev_entry_before(object_id, logical_page)
                .map_err(|_| MmError::BackingIo)?
        {
            let prev_end = prev.end_page().ok_or(MmError::BackingIo)?;
            lo = lo.max(prev_end);
        }
        Ok(self.clamp_zero_run_to_warm_cache(object_id, logical_page, lo, hi))
    }

    fn make_zero_run(&self, file_page: u64, zero_file_lo: u64, zero_file_hi: u64) -> PageInOutcome {
        let max_span = ZERO_RUN_MAX_PAGES.max(u64::from(self.fetch_unit_pages));
        let lo = zero_file_lo
            .max(file_page.saturating_sub(max_span - 1))
            .min(file_page);
        let hi = zero_file_hi
            .min(self.max_file_pages)
            .min(file_page.saturating_add(max_span))
            .max(file_page.saturating_add(1));
        let page_count = u32::try_from(hi - lo).unwrap_or(u32::MAX).max(1);
        PageInOutcome::ZeroRun {
            file_page_start: lo,
            page_count,
            direct_private: self.direct_private,
        }
    }

    fn page_in_for_object(
        &self,
        object_id: u64,
        logical_page: u64,
        file_page: u64,
        max_batch: u32,
        align: FetchAlign,
        pool: &ExtentPool,
    ) -> Result<PageInLookup, MmError> {
        // Fast path: check BlobProfile warm preload cache (0 BlobStore reads!).
        // Coalesce consecutive warm-cached pages up to `max_batch` (bounded by VMA/file
        // size and `fetch_unit_pages`) so warm hits enjoy multi-page batching without
        // crossing VMA or file boundaries.
        if let Some(ref cache) = self.warm_cache
            && let Some(first_slice) = cache.get(object_id, logical_page)
        {
            let mut warm_pages = Vec::with_capacity(max_batch as usize);
            warm_pages.push(first_slice);
            for delta in 1..max_batch {
                let Some(next_page) = logical_page.checked_add(u64::from(delta)) else {
                    break;
                };
                if let Some(next_slice) = cache.get(object_id, next_page) {
                    warm_pages.push(next_slice);
                } else {
                    break;
                }
            }
            let count = warm_pages.len() as u32;
            let slice = pool.alloc_extent(count)?;
            for (idx, page_slice) in warm_pages.iter().enumerate() {
                let src = page_slice.as_slice();
                if !src.is_empty()
                    && pool
                        .copy_to_guest(slice.extent, (idx * PAGE_SIZE) as u64, src)
                        .is_err()
                {
                    let _ = pool.release_range(slice);
                    return Err(MmError::BackingIo);
                }
            }
            if let Some(ref rec) = self.recorder {
                rec.record(object_id, logical_page, count);
            }
            self.stats
                .warm_cache_hits
                .fetch_add(count as u64, Ordering::Relaxed);
            self.stats
                .pages_faulted
                .fetch_add(count as u64, Ordering::Relaxed);
            return Ok(PageInLookup::Found(PageInExtent {
                file_page_start: file_page,
                slice,
                cow_on_write: true,
            }));
        }

        // Direct O(log N) lookup in the snapshot's single ExtentTree root (zero parent chain!).
        // `next_entry_at_or_after` returns either the covering entry or the earliest entry
        // strictly after `logical_page`, giving us the forward zero-gap bound in one hop.
        let entry = self
            .tree
            .next_entry_at_or_after(object_id, logical_page)
            .map_err(|_| MmError::BackingIo)?;
        let Some(entry) = entry else {
            return Ok(PageInLookup::Missing {
                next_entry_start: None,
            });
        };
        if entry.page_start > logical_page {
            return Ok(PageInLookup::Missing {
                next_entry_start: Some(entry.page_start),
            });
        }

        let entry_end = entry.end_page().ok_or(MmError::BackingIo)?;
        if matches!(entry.backing, ExtentBacking::Zero { .. }) {
            return Ok(PageInLookup::ExplicitZero {
                zero_start: entry.page_start,
                zero_end: entry_end,
            });
        }
        let forward_end = entry_end.min(
            logical_page
                .checked_add(u64::from(max_batch))
                .ok_or(MmError::BackingIo)?,
        );
        // A unit that starts at a multiple of the fetch unit from byte zero of the blob is
        // the same bytes whichever of its pages faults first, so no read overlaps another.
        let (sub_start, sub_end) = match (align, entry.backing) {
            (FetchAlign::BlobUnit, ExtentBacking::Blob { blob_offset, .. }) => {
                let unit = u64::from(self.fetch_unit_pages);
                let in_entry = logical_page - entry.page_start;
                let into_unit = (u64::from(blob_offset) / PAGE_SIZE as u64 + in_entry) % unit;
                let back = into_unit.min(in_entry).min(file_page);
                let unit_end = logical_page
                    .checked_add(unit - into_unit)
                    .ok_or(MmError::BackingIo)?;
                (logical_page - back, forward_end.min(unit_end))
            }
            (FetchAlign::FilePageUnit, _) if max_batch > 1 => {
                let unit = u64::from(self.fetch_unit_pages);
                let into_unit = file_page % unit;
                let in_entry = logical_page - entry.page_start;
                let back = into_unit.min(in_entry).min(file_page);
                let unit_end = logical_page
                    .checked_add(unit - into_unit)
                    .ok_or(MmError::BackingIo)?;
                (logical_page - back, forward_end.min(unit_end))
            }
            _ => (logical_page, forward_end),
        };
        let avail_pages = (sub_end - sub_start) as u32;
        let sub = entry
            .slice_pages(sub_start, sub_end)
            .map_err(|_| MmError::BackingIo)?;

        match sub.backing {
            ExtentBacking::Zero { .. } => Ok(PageInLookup::ExplicitZero {
                zero_start: entry.page_start,
                zero_end: entry_end,
            }),
            ExtentBacking::Blob {
                blob_id,
                blob_offset,
                len,
            } => {
                if let Some(ref rec) = self.recorder {
                    rec.record(object_id, logical_page, 1);
                    rec.record(object_id, sub_start, avail_pages);
                }
                let raw = self
                    .store
                    .get_range(&blob_id, blob_offset as u64, len as usize)
                    .map_err(|_| MmError::BackingIo)?;
                self.stats.blob_reads.fetch_add(1, Ordering::Relaxed);
                self.stats
                    .bytes_read
                    .fetch_add(raw.len() as u64, Ordering::Relaxed);
                self.stats
                    .pages_faulted
                    .fetch_add(avail_pages as u64, Ordering::Relaxed);

                let slice = pool.alloc_extent(avail_pages)?;
                if pool.copy_to_guest(slice.extent, 0, &raw).is_err() {
                    let _ = pool.release_range(slice);
                    return Err(MmError::BackingIo);
                }
                Ok(PageInLookup::Found(PageInExtent {
                    file_page_start: file_page - (logical_page - sub_start),
                    slice,
                    cow_on_write: true,
                }))
            }
            ExtentBacking::Peer { .. } => Err(MmError::BackingIo),
        }
    }
}

impl FileBacking for SnapshotExtentBacking {
    fn page_in(&self, file_page: u64, pool: &ExtentPool) -> Result<PageInOutcome, MmError> {
        self.stats.page_in_calls.fetch_add(1, Ordering::Relaxed);
        if file_page >= self.max_file_pages {
            self.stats.zero_faults.fetch_add(1, Ordering::Relaxed);
            return Ok(PageInOutcome::ZeroRun {
                file_page_start: file_page,
                page_count: 1,
                direct_private: false,
            });
        }
        let remaining_pages = self.max_file_pages - file_page;
        let max_batch = remaining_pages.min(u64::from(self.fetch_unit_pages)) as u32;
        let logical_page = self
            .base_page_offset
            .checked_add(file_page)
            .ok_or(MmError::BackingIo)?;
        let vma_logical_end = self.base_page_offset.saturating_add(self.max_file_pages);

        let primary_align = if self.blob_aligned {
            FetchAlign::BlobUnit
        } else if self.fetch_unit_pages >= 512 {
            FetchAlign::FilePageUnit
        } else {
            FetchAlign::None
        };
        let self_next_entry = match self.page_in_for_object(
            self.object_id,
            logical_page,
            file_page,
            max_batch,
            primary_align,
            pool,
        )? {
            PageInLookup::Found(ext) => return Ok(PageInOutcome::Loaded(ext)),
            PageInLookup::ExplicitZero {
                zero_start,
                zero_end,
            } => {
                // Explicit folded zero override in the private address space MUST NOT
                // fall through to non-zero bytes in the underlying fallback FileContent!
                let lo = zero_start.max(self.base_page_offset);
                let hi = zero_end.min(vma_logical_end);
                let (lo, hi) =
                    self.clamp_zero_run_to_warm_cache(self.object_id, logical_page, lo, hi);
                self.stats.zero_faults.fetch_add(1, Ordering::Relaxed);
                return Ok(self.make_zero_run(
                    file_page,
                    lo - self.base_page_offset,
                    hi - self.base_page_offset,
                ));
            }
            PageInLookup::Missing { next_entry_start } => next_entry_start,
        };

        let (self_lo, self_hi) = self.missing_gap_for_object(
            self.object_id,
            logical_page,
            self_next_entry,
            self.base_page_offset,
            vma_logical_end,
        )?;
        let mut zero_file_lo = self_lo - self.base_page_offset;
        let mut zero_file_hi = self_hi - self.base_page_offset;

        // For MAP_PRIVATE file-backed VMAs, fall back to the underlying FileContent object
        // ONLY when `self.object_id` has no entry (1 page at a time for data loads so adjacent
        // CoW private pages in `self.object_id` are never shadowed; zero runs intersect both gaps).
        if let Some((fb_oid, fb_base)) = self.fallback {
            let fb_page = fb_base.checked_add(file_page).ok_or(MmError::BackingIo)?;
            let fb_logical_end = fb_base.saturating_add(self.max_file_pages);
            match self.page_in_for_object(fb_oid, fb_page, file_page, 1, FetchAlign::None, pool)? {
                PageInLookup::Found(ext) => return Ok(PageInOutcome::Loaded(ext)),
                PageInLookup::ExplicitZero {
                    zero_start,
                    zero_end,
                } => {
                    let lo = zero_start.max(fb_base);
                    let hi = zero_end.min(fb_logical_end);
                    let (lo, hi) = self.clamp_zero_run_to_warm_cache(fb_oid, fb_page, lo, hi);
                    zero_file_lo = zero_file_lo.max(lo - fb_base);
                    zero_file_hi = zero_file_hi.min(hi - fb_base);
                }
                PageInLookup::Missing {
                    next_entry_start: fb_next,
                } => {
                    let (fb_lo, fb_hi) = self.missing_gap_for_object(
                        fb_oid,
                        fb_page,
                        fb_next,
                        fb_base,
                        fb_logical_end,
                    )?;
                    zero_file_lo = zero_file_lo.max(fb_lo - fb_base);
                    zero_file_hi = zero_file_hi.min(fb_hi - fb_base);
                }
            }
        }

        self.stats.zero_faults.fetch_add(1, Ordering::Relaxed);
        Ok(self.make_zero_run(file_page, zero_file_lo, zero_file_hi))
    }
}
