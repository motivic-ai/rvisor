#![forbid(unsafe_code)]

//! Lazy memory restore, `BlobProfile` warm preload, S5a resume hooks & clock
//! rebase, and S5b clone specialization (`new_job_id`, RNG reseed,
//! `sandbox_epoch` bump, eager socket/waiter/epoll resets).
//!
//! # Depth-Independent Restore (Issue #100)
//! Restoring from a snapshot at depth 1, 10, or 100 opens ONLY that snapshot's
//! own [`SnapshotManifest`], its [`TableImageIndex`] blobs, and its single
//! persistent CoW [`ExtentTreeReader`] root — **parent manifests are NEVER read
//! on restore**.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use rvisor_blob::{BlobId, BlobStore, DEFAULT_FETCH_UNIT};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED, MAP_STACK};
use rvisor_kernel_core::kind::{AddressSpace, FileContent};
use rvisor_kernel_core::{ObjectKind, Platform, Prot, host};
use rvisor_kernel_frames::{ExtentPool, ExtentSlice, PAGE_SIZE};
use rvisor_kernel_mm::{
    FileBacking, Madvise, MappingFlags, MmError, MmManager, PageInExtent, PageInOutcome,
};
use rvisor_kernel_table::{
    DeferredList, Handle, PersistError, RegisteredThread, Table, TableSchemaDescriptor,
    TableSchemaUpgrade, TableSnapshotInfo,
};
use rvisor_kernel_task::{ClockOffsets, ClockRebase, DeferredItem, TaskTables};
use rvisor_protocol::JobId;

use crate::capture::{
    LazyBackedRange, SnapshotEngine, SnapshotLineage, TableLineage, hash_dir_and_free,
};
use crate::error::SnapshotError;
use crate::extent_tree::{
    ExtentBacking, ExtentTreeReader, is_shared_anon_object_id, shared_anon_raw_id,
};
use crate::manifest::{SnapshotManifest, SnapshotParts, TableImageIndex, VmaSnapshotDesc};
use crate::profile::{BlobProfile, BlobProfileRecorder};
use crate::schema::SchemaRegistry;

const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;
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

/// Mode selected when restoring a [`SnapshotManifest`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RestoreMode {
    /// S5a Resume (stop/resume, move, upgrade, restart from pass): keeps job
    /// identity, rebases clocks, and rebuilds host-side resources.
    Resume,
    /// S5b Clone (template create, fork): assigns `new_job_id`, rewrites
    /// identity, reseeds RNG via `host().fill_random`, bumps `sandbox_epoch`,
    /// notifies waiters, and invokes clone reset hooks.
    Clone {
        new_job_id: JobId,
        new_network_identity: Option<String>,
    },
}

/// Context passed to every registered [`HostResourceRebuilder`] (S5a / X2 seam)
/// on both `Resume` and `Clone`.
pub struct RebuildContext<'a> {
    pub manifest: &'a SnapshotManifest,
    pub mode: &'a RestoreMode,
    pub effective_job_id: JobId,
    pub clock_offsets: ClockOffsets,
    pub sandbox_epoch: u64,
}

/// X2 seam implemented by subsystems holding host-side resources (open files,
/// timers, rings, sockets) so restore cleanly rebuilds them on both `Resume`
/// and `Clone` (Package S5a).
pub trait HostResourceRebuilder: Send + Sync {
    fn name(&self) -> &str;
    fn rebuild(&self, ctx: &RebuildContext<'_>) -> Result<(), SnapshotError>;
}

/// Hook invoked exclusively during `RestoreMode::Clone` (and `fork_in_memory`)
/// to rewrite sandbox/job identity metadata (Package S5b).
pub trait IdentityRewriteHook: Send + Sync {
    fn name(&self) -> &str;
    fn rewrite_identity(
        &self,
        new_job_id: JobId,
        new_network_identity: Option<&str>,
    ) -> Result<(), SnapshotError>;
}

/// Context passed to every registered [`CloneResetHook`] on `RestoreMode::Clone`
/// (never invoked on `Resume`).
pub struct CloneContext<'a> {
    pub new_job_id: JobId,
    pub new_network_identity: Option<&'a str>,
    pub sandbox_epoch: u64,
    pub reseeded_rng_seed: [u8; 32],
    pub clock_offsets: ClockOffsets,
}

/// Clone-only reset hook (Package S5b): eager TCP/socket reset, waiter
/// notification, and epoll epoch rescan/bump.
pub trait CloneResetHook: Send + Sync {
    fn name(&self) -> &str;
    fn on_clone_reset(&self, ctx: &CloneContext<'_>) -> Result<(), SnapshotError>;
}

/// Safe abstraction over any mutable target [`rvisor_kernel_table::Table<K>`]
/// being restored from a snapshot manifest.
pub trait SnapshotTableTarget {
    fn table_name(&self) -> &str;
    fn target_schema(&self) -> TableSchemaDescriptor;
    fn restore_from_images(
        &mut self,
        base_bytes: &[u8],
        deltas: &[&[u8]],
        upgrade: Option<&dyn TableSchemaUpgrade>,
    ) -> Result<TableSnapshotInfo, PersistError>;
}

/// Mutable adapter exposing `&mut Table<K>` as a [`SnapshotTableTarget`].
pub struct TableTarget<'a, K: ObjectKind> {
    name: String,
    table: &'a mut Table<K>,
}

impl<'a, K: ObjectKind> TableTarget<'a, K> {
    pub fn new(name: impl Into<String>, table: &'a mut Table<K>) -> Self {
        Self {
            name: name.into(),
            table,
        }
    }
}

impl<K: ObjectKind> SnapshotTableTarget for TableTarget<'_, K> {
    fn table_name(&self) -> &str {
        &self.name
    }

    fn target_schema(&self) -> TableSchemaDescriptor {
        self.table.schema_descriptor()
    }

    fn restore_from_images(
        &mut self,
        base_bytes: &[u8],
        deltas: &[&[u8]],
        upgrade: Option<&dyn TableSchemaUpgrade>,
    ) -> Result<TableSnapshotInfo, PersistError> {
        match upgrade {
            Some(up) => self.table.restore_full_with_upgrade(base_bytes, deltas, up),
            None => self.table.restore_full_with_deltas(base_bytes, deltas),
        }
    }
}

// ===========================================================================
// WarmPreloadCache & SnapshotExtentBacking (lazy FileBacking over ExtentTree)
// ===========================================================================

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
    buf: Arc<[u8]>,
    offset: usize,
    len: usize,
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
        blob_aligned: bool,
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
        let (sub_start, sub_end) = match entry.backing {
            ExtentBacking::Blob { blob_offset, .. } if blob_aligned => {
                let unit = u64::from(self.fetch_unit_pages);
                let in_entry = logical_page - entry.page_start;
                let into_unit = (u64::from(blob_offset) / PAGE_SIZE as u64 + in_entry) % unit;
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

        let self_next_entry = match self.page_in_for_object(
            self.object_id,
            logical_page,
            file_page,
            max_batch,
            self.blob_aligned,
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
            match self.page_in_for_object(fb_oid, fb_page, file_page, 1, false, pool)? {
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

/// Options controlling [`SnapshotEngine::restore_snapshot`].
#[derive(Clone, Debug)]
pub struct RestoreOptions {
    pub mode: RestoreMode,
    /// Running warden build number checked against `manifest.min_build`.
    pub current_build: u32,
    /// Fetch unit in 4 KiB pages for lazy [`SnapshotExtentBacking`] (default:
    /// `DEFAULT_FETCH_UNIT / PAGE_SIZE` = 64 pages = 256 KiB).
    pub fetch_unit_pages: u32,
    /// When `true`, a lazy page-in reads the whole fetch unit that holds the faulting
    /// page, at a multiple of the unit from byte zero of its blob (clamped to the extent
    /// and the mapping). When `false`, it reads from the faulting page forward. Default
    /// `true`: see "Fetch from the fault or from the blob unit" in `BENCHMARKS.md`.
    pub blob_aligned_fetch: bool,
    /// Optional [`BlobProfile`] used to warm-preload hot ranges on restore.
    pub preload_profile: Option<BlobProfile>,
    /// Maximum byte budget for [`Self::preload_profile`] (default: `usize::MAX`).
    pub preload_budget_bytes: usize,
    /// Maximum inter-range byte gap coalesced during [`Self::preload_profile`]
    /// (default: [`DEFAULT_PRELOAD_MAX_GAP_BYTES`] = `0`; set to
    /// [`WAN_PRELOAD_MAX_GAP_BYTES`] for high-RTT remote object stores).
    pub preload_max_gap_bytes: u32,
    /// When `true` and [`Self::preload_profile`] populated warm pages, bulk-install
    /// contiguous preloaded runs into `FileContent` and guest page tables during
    /// restore instead of demand-faulting them page-by-page.
    pub bulk_map_preloaded: bool,
    /// Optional profile key enabling first-touch recording into a new [`BlobProfileRecorder`].
    pub record_profile_key: Option<String>,
    /// Poll event mask broadcast to wait queues during S5b clone reset (`POLLERR | POLLHUP`).
    pub clone_reset_events: u32,
}

impl RestoreOptions {
    /// Construct options for `RestoreMode::Resume`.
    pub fn resume(current_build: u32) -> Self {
        Self {
            mode: RestoreMode::Resume,
            current_build,
            fetch_unit_pages: (DEFAULT_FETCH_UNIT / PAGE_SIZE) as u32,
            blob_aligned_fetch: true,
            preload_profile: None,
            preload_budget_bytes: usize::MAX,
            preload_max_gap_bytes: DEFAULT_PRELOAD_MAX_GAP_BYTES,
            bulk_map_preloaded: true,
            record_profile_key: None,
            clone_reset_events: 0x18, // POLLERR | POLLHUP
        }
    }

    /// Construct options for `RestoreMode::Clone`.
    pub fn clone_sandbox(
        current_build: u32,
        new_job_id: JobId,
        new_network_identity: Option<String>,
    ) -> Self {
        let mut opts = Self::resume(current_build);
        opts.mode = RestoreMode::Clone {
            new_job_id,
            new_network_identity,
        };
        opts
    }
}

/// Subsystems and hooks supplied to [`SnapshotEngine::restore_snapshot`].
pub struct RestoreInput<'a, P: Platform> {
    pub schema_registry: &'a SchemaRegistry,
    pub clock_rebase: &'a ClockRebase,
    pub tasks: Option<&'a TaskTables>,
    pub mm: Option<&'a MmManager<P>>,
    pub thread: Option<&'a RegisteredThread>,
    pub deferred: Option<&'a mut DeferredList>,
    pub tables: &'a mut [&'a mut dyn SnapshotTableTarget],
    pub resource_rebuilders: &'a [&'a dyn HostResourceRebuilder],
    pub identity_hook: Option<&'a dyn IdentityRewriteHook>,
    pub clone_hooks: &'a [&'a dyn CloneResetHook],
}

/// Summary returned by [`SnapshotEngine::restore_snapshot`].
pub struct RestoreResult {
    pub manifest_id: BlobId,
    pub manifest: SnapshotManifest,
    pub effective_job_id: JobId,
    pub sandbox_epoch: u64,
    pub clock_offsets: ClockOffsets,
    /// Fresh 32-byte CSPRNG seed generated via `host().fill_random` (present iff `Clone`).
    pub reseeded_rng_seed: Option<[u8; 32]>,
    pub restored_tables: Vec<(String, TableSnapshotInfo)>,
    pub restored_spaces: Vec<(u64, Handle<AddressSpace>)>,
    pub restored_files: Vec<(u64, Handle<FileContent>)>,
    /// Internal lazy-backing [`FileContent`] handles attached to restored anonymous/ELF/brk VMAs.
    /// Callers MUST destroy these via `mm.destroy_file_content(thread, fc)` after
    /// `mm.destroy_address_space(thread, as_handle)` so `ExtentPool::live_frames()` returns `0`.
    pub lazy_backing_files: Vec<Handle<FileContent>>,
    pub extent_tree: Option<Arc<ExtentTreeReader>>,
    pub warm_cache: Option<Arc<WarmPageCache>>,
    pub preload_report: PreloadReport,
    pub profile_recorder: Option<Arc<BlobProfileRecorder>>,
    pub backings: Vec<Arc<SnapshotExtentBacking>>,
    pub lineage: SnapshotLineage,
    pub rebuild_hooks_invoked: Vec<String>,
    pub clone_hooks_invoked: Vec<String>,
    pub clone_waiter_task_wakes: usize,
    pub clone_waiter_deferred_wakes: usize,
}

/// Clean pages fault from the mounted image. Restore only private CoW pages
/// present in the address-space tree, including all-zero overrides.
#[allow(clippy::too_many_arguments)]
fn restore_image_mapping<P: Platform>(
    mm: &MmManager<P>,
    thread: &RegisteredThread,
    space: Handle<AddressSpace>,
    vma: &VmaSnapshotDesc,
    fc: Handle<FileContent>,
    oid: u64,
    tree: &ExtentTreeReader,
    store: &dyn BlobStore,
    lineage: &mut SnapshotLineage,
) -> Result<(), SnapshotError> {
    let flags = MappingFlags(vma.flags);
    let prot = Prot(vma.prot);
    let mut pages = Vec::new();
    if !flags.is_shared() {
        let count = u32::try_from(vma.len.div_ceil(PAGE_SIZE_U64))
            .map_err(|_| SnapshotError::InvalidManifest("image mapping too large".into()))?;
        pages = tree.lookup_range(oid, vma.start / PAGE_SIZE_U64, count)?;
    }
    let install = if pages.is_empty() {
        prot
    } else {
        Prot::READ.union(Prot::WRITE)
    };
    mm.mmap_file_ext(
        thread,
        space,
        vma.start,
        vma.len,
        install,
        MAP_FIXED
            | if flags.contains(MappingFlags::STACK) {
                MAP_STACK
            } else {
                0
            }
            | if flags.is_shared() {
                MAP_SHARED
            } else {
                MAP_PRIVATE
            },
        fc,
        vma.file_offset,
        MappingFlags(flags.0 & MappingFlags::NO_MAYWRITE.0),
    )?;
    for run in pages {
        let start = run.page_start * PAGE_SIZE_U64;
        // The packer bounds data blobs. Explicit zero runs can be much larger,
        // so install them a page at a time.
        match run.backing {
            ExtentBacking::Zero { .. } => {
                for n in 0..run.page_count {
                    mm.copy_out(space, start + u64::from(n) * PAGE_SIZE_U64, &[0; PAGE_SIZE])?;
                }
            }
            ExtentBacking::Blob {
                blob_id,
                blob_offset,
                len,
            } => {
                let bytes = store.get_range(&blob_id, u64::from(blob_offset), len as usize)?;
                if bytes.len() != run.page_count as usize * PAGE_SIZE {
                    return Err(SnapshotError::InvalidExtentTree(
                        "short private image page run".into(),
                    ));
                }
                mm.copy_out(space, start, &bytes)?;
            }
            ExtentBacking::Peer { .. } => {
                return Err(SnapshotError::InvalidManifest(
                    "private image page references a peer".into(),
                ));
            }
        }
        // A later incremental checkpoint must remove a restored CoW page if
        // the guest unmaps it or drops it with madvise before that checkpoint.
        let records = lineage.clean_pages.entry(oid).or_default();
        for p in 0..run.page_count {
            records.insert(
                run.page_start + u64::from(p),
                crate::capture::CleanPageRecord {
                    extent_id: None,
                    extent_page: 0,
                    backing: run.backing.subslice_pages(p, 1)?,
                },
            );
        }
    }
    if install != prot {
        mm.mprotect(thread, space, vma.start, vma.len, prot)?;
    }
    Ok(())
}

impl SnapshotEngine {
    /// Restore a sandbox lazily from `manifest_id` in `store` (supporting both
    /// S5a `Resume` and S5b `Clone`, single/multi-hop schema upgrades, and
    /// `BlobProfile` warm preload).
    ///
    /// **Issue #100 invariant:** `manifest.parent_manifest` is NEVER read!
    pub fn restore_snapshot<P: Platform>(
        store: &Arc<dyn BlobStore>,
        manifest_id: &BlobId,
        options: RestoreOptions,
        input: &mut RestoreInput<'_, P>,
    ) -> Result<RestoreResult, SnapshotError> {
        // 1. Load & validate ONLY this snapshot's manifest (NEVER read parent_manifest!).
        let manifest = SnapshotManifest::load(store.as_ref(), manifest_id)?;
        Self::restore_with_image_files(store, manifest_id, manifest, options, input, |_, _| {
            Err(SnapshotError::InvalidManifest(
                "image mapping requires a mounted image root".into(),
            ))
        })
    }

    /// Restore from a verified manifest, resolving image mappings through the same
    /// file cache used by the guest's descriptors and pathname lookups.
    pub fn restore_with_image_files<P: Platform>(
        store: &Arc<dyn BlobStore>,
        manifest_id: &BlobId,
        manifest: SnapshotManifest,
        options: RestoreOptions,
        input: &mut RestoreInput<'_, P>,
        mut with_image_file: impl FnMut(
            u32,
            &mut dyn FnMut(Handle<FileContent>) -> Result<(), SnapshotError>,
        ) -> Result<(), SnapshotError>,
    ) -> Result<RestoreResult, SnapshotError> {
        SchemaRegistry::check_build_compat(manifest.min_build, options.current_build)?;

        if let Some(mm) = input.mm {
            let plat_arch = mm.platform().caps().arch;
            let arch_matches = matches!(
                (manifest.arch, plat_arch),
                (
                    rvisor_protocol::HostArch::Arm64,
                    rvisor_kernel_arch::ArchKind::Arm64
                ) | (
                    rvisor_protocol::HostArch::X86_64,
                    rvisor_kernel_arch::ArchKind::X86_64
                )
            );
            if !arch_matches {
                return Err(SnapshotError::InvalidManifest(format!(
                    "snapshot manifest arch {:?} does not match target platform arch {:?}",
                    manifest.arch, plat_arch
                )));
            }
            let dst_fp = mm.platform().caps().fp_state;
            for task in &manifest.live_tasks {
                if let Some(ref ext) = task.fp_ext {
                    crate::cpu_compat::validate_fp_ext_compat(ext, dst_fp)?;
                }
            }
        }

        let mut lineage = SnapshotLineage::with_family(manifest.family_id);
        lineage.last_manifest = Some(*manifest_id);
        lineage.last_memory_tree_root = manifest.memory_tree_root;

        // 2. Restore every registered table target via TableImageIndex + SchemaRegistry.
        let mut restored_tables = Vec::with_capacity(input.tables.len());
        for target in input.tables.iter_mut() {
            let name = target.table_name().to_owned();
            let entry = manifest
                .table_entry(&name)
                .ok_or_else(|| SnapshotError::TableNotFound(name.clone()))?;
            let target_schema = target.target_schema();
            let upgrade = input.schema_registry.resolve_upgrade(
                &name,
                entry.schema_version,
                target_schema.schema_version,
            )?;

            let idx = TableImageIndex::load_from(store.as_ref(), &entry.image_blob)?;
            let base_bytes = idx.load_base_bytes(store.as_ref())?;
            let delta_vecs = idx.load_delta_layers(store.as_ref())?;
            let delta_slices: Vec<&[u8]> = delta_vecs.iter().map(Vec::as_slice).collect();

            let upgrade_ref: Option<&dyn TableSchemaUpgrade> = match upgrade.as_deref() {
                Some(u) => Some(u),
                None => None,
            };
            let info = target
                .restore_from_images(&base_bytes, &delta_slices, upgrade_ref)
                .map_err(|e| match e {
                    PersistError::UnsupportedSchemaUpgrade {
                        from_version,
                        to_version,
                        reason,
                    } => SnapshotError::SchemaUpgradeFailed {
                        table_name: name.clone(),
                        from_epoch: from_version,
                        to_epoch: to_version,
                        reason,
                    },
                    other => SnapshotError::Persist(other),
                })?;

            lineage.tables.insert(
                name.clone(),
                TableLineage {
                    index: idx,
                    index_blob: entry.image_blob,
                    last_digest: info.image_digest,
                    last_retired_total: info.retired_total,
                    last_dir_free_digest: hash_dir_and_free(
                        &info.chunk_directory,
                        &info.chunk_free_state,
                    ),
                },
            );
            restored_tables.push((name, info));
        }

        // 3. Lazy memory restore over single ExtentTree root + optional BlobProfile preload.
        let profile_recorder = options
            .record_profile_key
            .as_ref()
            .map(|k| Arc::new(BlobProfileRecorder::new(k.clone())));

        let mut mm_guard = RestoreMmCleanupGuard {
            mm: input.mm,
            thread: input.thread,
            spaces: Vec::new(),
            files: Vec::new(),
            lazy_files: Vec::new(),
            armed: true,
        };
        let mut backings = Vec::new();
        let mut extent_tree: Option<Arc<ExtentTreeReader>> = None;
        let mut warm_cache: Option<Arc<WarmPageCache>> = None;
        let mut preload_report = PreloadReport::default();

        if manifest.parts.contains(SnapshotParts::MEMORY)
            && let Some(tree_root) = manifest.memory_tree_root
        {
            let tree = Arc::new(ExtentTreeReader::new(Arc::clone(store), tree_root));
            let cache = Arc::new(WarmPageCache::new());
            if let Some(ref prof) = options.preload_profile {
                preload_report = cache.preload_from_profile_with_gap(
                    store.as_ref(),
                    &tree,
                    prof,
                    options.preload_budget_bytes,
                    options.preload_max_gap_bytes,
                )?;
            }

            if let Some(mm) = input.mm {
                let thread = input.thread.ok_or_else(|| {
                    SnapshotError::InvalidArgument(
                        "RestoreInput.thread is required when restoring into MmManager".into(),
                    )
                })?;

                let mut fc_sizes: HashMap<u64, u64> =
                    HashMap::with_capacity(manifest.file_contents.len());
                for fc_desc in &manifest.file_contents {
                    if fc_sizes.insert(fc_desc.object_id, fc_desc.size).is_some() {
                        return Err(SnapshotError::InvalidManifest(format!(
                            "duplicate FileContentDesc object_id {:#x}",
                            fc_desc.object_id
                        )));
                    }
                }

                let shared_kinds = classify_shared_objects(&manifest, &fc_sizes)?;
                let mut shared_slice_guard = SharedSliceReleaseGuard {
                    pool: mm.pool(),
                    slices: Vec::new(),
                };
                let mut shared_anon_slices: HashMap<u64, ExtentSlice> = HashMap::new();
                let mut fc_by_oid: HashMap<u64, (Handle<FileContent>, u64)> = HashMap::new();
                for fc_desc in &manifest.file_contents {
                    if let Some(raw_shared_id) = shared_anon_raw_id(fc_desc.object_id) {
                        lineage.next_shared_anon_id = lineage
                            .next_shared_anon_id
                            .max(raw_shared_id.saturating_add(1));
                        match shared_kinds.get(&fc_desc.object_id).copied() {
                            Some(SharedObjectKind::Anon) => {
                                let total_pages = u32::try_from(fc_desc.size / PAGE_SIZE_U64)
                                    .map_err(|_| {
                                        SnapshotError::InvalidManifest(format!(
                                            "shared_anon object_id {:#x} exceeds u32 pages",
                                            fc_desc.object_id
                                        ))
                                    })?;
                                let slice = restore_shared_anon_extent(
                                    &mut shared_slice_guard,
                                    store.as_ref(),
                                    &tree,
                                    &cache,
                                    profile_recorder.as_deref(),
                                    fc_desc.object_id,
                                    total_pages,
                                    &mut lineage,
                                )?;
                                shared_anon_slices.insert(fc_desc.object_id, slice);
                                lineage
                                    .shared_anon_extents
                                    .insert(slice.extent, (fc_desc.object_id, 0));
                                continue;
                            }
                            None => {
                                return Err(SnapshotError::InvalidManifest(format!(
                                    "shared_anon object_id {:#x} is not referenced by any VMA",
                                    fc_desc.object_id
                                )));
                            }
                            Some(SharedObjectKind::File) => {}
                        }
                    }
                    let max_file_pages = fc_desc.size.div_ceil(PAGE_SIZE_U64);
                    let backing = Arc::new(
                        SnapshotExtentBacking::new(
                            Arc::clone(store),
                            Arc::clone(&tree),
                            fc_desc.object_id,
                            0,
                            options.fetch_unit_pages,
                            Some(Arc::clone(&cache)),
                            profile_recorder.clone(),
                        )
                        .with_max_file_pages(max_file_pages)
                        .with_blob_aligned_units(options.blob_aligned_fetch),
                    );
                    let fc_handle = mm.create_file_content_with_backing(
                        thread,
                        fc_desc.size,
                        Arc::clone(&backing) as Arc<dyn FileBacking>,
                    )?;
                    if is_shared_anon_object_id(fc_desc.object_id) {
                        mm_guard.lazy_files.push(fc_handle);
                        lineage.shared_anon_fcs.insert(fc_handle, fc_desc.object_id);
                    } else {
                        mm_guard.files.push((fc_desc.object_id, fc_handle));
                    }
                    if options.bulk_map_preloaded && preload_report.pages_preloaded > 0 {
                        let runs =
                            cache.contiguous_runs_in_range(fc_desc.object_id, 0, max_file_pages);
                        if !runs.is_empty() {
                            populate_fc_from_warm_runs(
                                mm,
                                fc_handle,
                                0,
                                runs,
                                profile_recorder.as_deref(),
                                fc_desc.object_id,
                            )?;
                        }
                    }
                    fc_by_oid.insert(fc_desc.object_id, (fc_handle, fc_desc.size));
                    backings.push(backing);
                    if max_file_pages > 0 {
                        lineage.lazy_backed_objects.insert(fc_desc.object_id);
                        lineage
                            .lazy_backed_ranges
                            .entry(fc_desc.object_id)
                            .or_default()
                            .push(LazyBackedRange {
                                page_start: 0,
                                page_end: max_file_pages,
                                file_content: fc_handle,
                                base_file_page: 0,
                            });
                    }
                }

                for space_desc in &manifest.memory_spaces {
                    let as_handle = mm.create_address_space(thread)?;
                    mm_guard.spaces.push((space_desc.object_id, as_handle));
                    if space_desc.brk_start != 0 {
                        let _ = mm.init_brk(as_handle, space_desc.brk_start);
                        if space_desc.brk_current > space_desc.brk_start {
                            let _ = mm.brk(thread, as_handle, space_desc.brk_current);
                        }
                    }
                    let mut space_has_lazy = false;
                    for vma in &space_desc.vmas {
                        let vma_flags = MappingFlags(vma.flags);
                        if vma_flags.is_immutable() {
                            continue;
                        }
                        let prot = Prot(vma.prot);
                        if let Some(inode) = vma
                            .file_object_id
                            .and_then(crate::extent_tree::image_file_inode)
                        {
                            with_image_file(inode, &mut |fc| {
                                restore_image_mapping(
                                    mm,
                                    thread,
                                    as_handle,
                                    vma,
                                    fc,
                                    space_desc.object_id,
                                    &tree,
                                    store.as_ref(),
                                    &mut lineage,
                                )
                            })?;
                            continue;
                        }
                        if vma_flags.is_shared() && vma_flags.is_anonymous() {
                            let abi_flags = MAP_SHARED
                                | MAP_ANONYMOUS
                                | MAP_FIXED
                                | if vma_flags.contains(MappingFlags::STACK) {
                                    MAP_STACK
                                } else {
                                    0
                                };
                            if let Some(fid) = vma.file_object_id
                                && let Some(&slice) = shared_anon_slices.get(&fid)
                            {
                                mm.mmap_anonymous(
                                    thread, as_handle, vma.start, vma.len, prot, abi_flags,
                                )?;
                                let sub = slice.subrange(
                                    (vma.file_offset / PAGE_SIZE_U64) as u32,
                                    (vma.len / PAGE_SIZE_U64) as u32,
                                )?;
                                mm.map_shared_anon_slice(as_handle, vma.start, sub)?;
                                continue;
                            }
                            if vma.file_object_id.is_none() {
                                mm.mmap_anonymous(
                                    thread, as_handle, vma.start, vma.len, prot, abi_flags,
                                )?;
                                continue;
                            }
                        }
                        if vma_flags.is_shared()
                            && let Some(fid) = vma.file_object_id
                            && let Some(&(fc_handle, _)) = fc_by_oid.get(&fid)
                        {
                            mm.mmap_file(
                                thread,
                                as_handle,
                                vma.start,
                                vma.len,
                                prot,
                                MAP_SHARED | MAP_FIXED,
                                fc_handle,
                                vma.file_offset,
                            )?;
                            if options.bulk_map_preloaded && preload_report.pages_preloaded > 0 {
                                preload_report.pages_bulk_mapped +=
                                    mm.prefault_file_range(as_handle, vma.start, vma.len)?;
                            }
                            continue;
                        }

                        // Anonymous / brk / ELF / MAP_PRIVATE file-backed VMA restored lazily!
                        let base_page_offset = vma.start / PAGE_SIZE_U64;
                        let max_vma_pages = vma.len.div_ceil(PAGE_SIZE_U64);
                        let mut backing_raw = SnapshotExtentBacking::new(
                            Arc::clone(store),
                            Arc::clone(&tree),
                            space_desc.object_id,
                            base_page_offset,
                            options.fetch_unit_pages,
                            Some(Arc::clone(&cache)),
                            profile_recorder.clone(),
                        )
                        .with_max_file_pages(max_vma_pages)
                        .with_blob_aligned_units(options.blob_aligned_fetch)
                        .with_direct_private(!vma_flags.is_shared());
                        let file_link = vma
                            .file_object_id
                            .filter(|fid| fc_by_oid.contains_key(fid))
                            .map(|fid| (fid, vma.file_offset / PAGE_SIZE_U64));
                        if let Some((fid, file_page)) = file_link {
                            backing_raw = backing_raw.with_fallback_object(fid, file_page);
                        }
                        let backing = Arc::new(backing_raw);
                        let lazy_fc = mm.create_file_content_with_backing(
                            thread,
                            vma.len,
                            Arc::clone(&backing) as Arc<dyn FileBacking>,
                        )?;
                        mm_guard.lazy_files.push(lazy_fc);
                        let abi_flags = if vma_flags.is_shared() {
                            MAP_SHARED | MAP_FIXED
                        } else {
                            MAP_PRIVATE | MAP_FIXED
                        };
                        mm.mmap_file(
                            thread, as_handle, vma.start, vma.len, prot, abi_flags, lazy_fc, 0,
                        )?;
                        if options.bulk_map_preloaded && preload_report.pages_preloaded > 0 {
                            let vma_page_end = base_page_offset.saturating_add(max_vma_pages);
                            let runs = cache.take_contiguous_runs_in_range(
                                space_desc.object_id,
                                base_page_offset,
                                vma_page_end,
                            );
                            if !runs.is_empty() {
                                populate_fc_from_warm_runs(
                                    mm,
                                    lazy_fc,
                                    base_page_offset,
                                    runs,
                                    profile_recorder.as_deref(),
                                    space_desc.object_id,
                                )?;
                                preload_report.pages_bulk_mapped +=
                                    mm.prefault_file_range(as_handle, vma.start, vma.len)?;
                            }
                        }
                        backings.push(backing);
                        if let Some(link) = file_link {
                            lineage.lazy_file_links.insert(lazy_fc, link);
                        }
                        if max_vma_pages > 0 {
                            let page_end =
                                base_page_offset.checked_add(max_vma_pages).ok_or_else(|| {
                                    SnapshotError::InvalidManifest(
                                        "restored VMA page range overflow".into(),
                                    )
                                })?;
                            lineage
                                .lazy_backed_ranges
                                .entry(space_desc.object_id)
                                .or_default()
                                .push(LazyBackedRange {
                                    page_start: base_page_offset,
                                    page_end,
                                    file_content: lazy_fc,
                                    base_file_page: 0,
                                });
                            space_has_lazy = true;
                        }
                    }
                    for vma in &space_desc.vmas {
                        let vma_flags = MappingFlags(vma.flags);
                        if !vma_flags.is_immutable() && vma_flags.is_dontfork() {
                            mm.madvise(thread, as_handle, vma.start, vma.len, Madvise::DontFork)?;
                        }
                    }
                    if space_has_lazy {
                        lineage.lazy_backed_objects.insert(space_desc.object_id);
                    }
                }
                // NOTE: Do NOT walk `tree.collect_all()` into a per-page `HashMap` here!
                // Startup stays strictly O(VMAs + FileContents + hot BlobProfile); subsequent
                // delta snapshots resolve base pointers on-demand through `ExtentTreeReader`
                // ONLY for pages the guest actually faults in, while `lazy_backed_ranges`
                // tracks exact VMA/FileContent lazy backing identity for unmap invalidation.
            }

            extent_tree = Some(tree);
            warm_cache = Some(cache);
        }

        // 4. S5a (BOTH Resume and Clone): Clock rebase via host() (Rule H1).
        let clock_offsets = input
            .clock_rebase
            .rebase_from_snapshot(manifest.saved_clocks.into());

        // Determine effective JobId and sandbox_epoch before invoking S5a/S5b hooks.
        let (effective_job_id, new_net_id, is_clone) = match &options.mode {
            RestoreMode::Resume => (manifest.job_id, None, false),
            RestoreMode::Clone {
                new_job_id,
                new_network_identity,
            } => (*new_job_id, new_network_identity.as_deref(), true),
        };

        let mut clone_waiter_task_wakes = 0usize;
        let mut clone_waiter_deferred_wakes = 0usize;
        let sandbox_epoch = if is_clone {
            if let Some(tasks) = input.tasks {
                // Atomically advance epoch in O(1) to strictly exceed BOTH the
                // table's current epoch AND manifest's saved epoch (rejecting u64::MAX).
                let bumped = tasks
                    .advance_sandbox_epoch_past(manifest.sandbox_epoch)
                    .ok_or_else(|| {
                        SnapshotError::InvalidManifest(
                            "manifest sandbox_epoch overflow on clone".into(),
                        )
                    })?;
                if let (Some(thread), Some(deferred)) =
                    (input.thread, input.deferred.as_deref_mut())
                {
                    let notify = tasks.wait_table().notify_all_queues_clone_reset(
                        options.clone_reset_events,
                        thread,
                        deferred,
                    )?;
                    clone_waiter_task_wakes = notify.task_wakes;
                    clone_waiter_deferred_wakes = notify.deferred_wakes;
                }
                bumped
            } else {
                manifest.sandbox_epoch.checked_add(1).ok_or_else(|| {
                    SnapshotError::InvalidManifest(
                        "manifest sandbox_epoch overflow on clone".into(),
                    )
                })?
            }
        } else {
            if let Some(tasks) = input.tasks {
                tasks.sync_sandbox_epoch(manifest.sandbox_epoch);
            }
            manifest.sandbox_epoch
        };

        // 5. S5a (BOTH Resume and Clone): Invoke registered HostResourceRebuilder hooks (X2 seam).
        let rebuild_ctx = RebuildContext {
            manifest: &manifest,
            mode: &options.mode,
            effective_job_id,
            clock_offsets,
            sandbox_epoch,
        };
        let mut rebuild_hooks_invoked = Vec::with_capacity(input.resource_rebuilders.len());
        for rebuilder in input.resource_rebuilders {
            rebuilder.rebuild(&rebuild_ctx)?;
            rebuild_hooks_invoked.push(rebuilder.name().to_owned());
        }

        // 6. S5b (CLONE ONLY): Identity rewrite, CSPRNG reseed, eager socket/waiter/epoll resets!
        let mut reseeded_rng_seed = None;
        let mut clone_hooks_invoked = Vec::new();
        if is_clone {
            let mut seed = [0u8; 32];
            host().fill_random(&mut seed)?;
            reseeded_rng_seed = Some(seed);

            if let Some(id_hook) = input.identity_hook {
                id_hook.rewrite_identity(effective_job_id, new_net_id)?;
                clone_hooks_invoked.push(id_hook.name().to_owned());
            }

            let clone_ctx = CloneContext {
                new_job_id: effective_job_id,
                new_network_identity: new_net_id,
                sandbox_epoch,
                reseeded_rng_seed: seed,
                clock_offsets,
            };
            for hook in input.clone_hooks {
                hook.on_clone_reset(&clone_ctx)?;
                clone_hooks_invoked.push(hook.name().to_owned());
            }
        }

        // Silence unused import warning for DeferredItem if used only via TaskTables types.
        let _ = core::mem::size_of::<DeferredItem>();

        mm_guard.armed = false;
        let restored_spaces = core::mem::take(&mut mm_guard.spaces);
        let restored_files = core::mem::take(&mut mm_guard.files);
        let lazy_backing_files = core::mem::take(&mut mm_guard.lazy_files);

        Ok(RestoreResult {
            manifest_id: *manifest_id,
            manifest,
            effective_job_id,
            sandbox_epoch,
            clock_offsets,
            reseeded_rng_seed,
            restored_tables,
            restored_spaces,
            restored_files,
            lazy_backing_files,
            extent_tree,
            warm_cache,
            preload_report,
            profile_recorder,
            backings,
            lineage,
            rebuild_hooks_invoked,
            clone_hooks_invoked,
            clone_waiter_task_wakes,
            clone_waiter_deferred_wakes,
        })
    }
}

/// RAII rollback guard destroying partially-restored address spaces and file
/// contents (spaces first so all VMA/rmap references drop cleanly) if
/// [`SnapshotEngine::restore_snapshot`] returns an error before completing.
struct RestoreMmCleanupGuard<'a, P: Platform> {
    mm: Option<&'a MmManager<P>>,
    thread: Option<&'a RegisteredThread>,
    spaces: Vec<(u64, Handle<AddressSpace>)>,
    files: Vec<(u64, Handle<FileContent>)>,
    lazy_files: Vec<Handle<FileContent>>,
    armed: bool,
}

impl<P: Platform> Drop for RestoreMmCleanupGuard<'_, P> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let (Some(mm), Some(thread)) = (self.mm, self.thread) {
            for (_, as_h) in self.spaces.drain(..) {
                let _ = mm.destroy_address_space(thread, as_h);
            }
            for fc in self.lazy_files.drain(..) {
                let _ = mm.destroy_file_content(thread, fc);
            }
            for (_, fc) in self.files.drain(..) {
                let _ = mm.destroy_file_content(thread, fc);
            }
        }
    }
}

struct SharedSliceReleaseGuard<'a> {
    pool: &'a ExtentPool,
    slices: Vec<ExtentSlice>,
}

impl Drop for SharedSliceReleaseGuard<'_> {
    fn drop(&mut self) {
        for slice in self.slices.drain(..) {
            let _ = self.pool.release_range(slice);
        }
    }
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum SharedObjectKind {
    Anon,
    File,
}

fn classify_shared_objects(
    manifest: &SnapshotManifest,
    fc_sizes: &HashMap<u64, u64>,
) -> Result<HashMap<u64, SharedObjectKind>, SnapshotError> {
    let mut kinds: HashMap<u64, SharedObjectKind> = HashMap::new();
    for space_desc in &manifest.memory_spaces {
        for vma in &space_desc.vmas {
            let vma_flags = MappingFlags(vma.flags);
            if vma_flags.is_immutable() {
                continue;
            }
            let Some(fid) = vma.file_object_id else {
                continue;
            };
            if !is_shared_anon_object_id(fid) {
                continue;
            }
            if !vma_flags.is_shared() {
                return Err(SnapshotError::InvalidManifest(format!(
                    "non-MAP_SHARED VMA [{:#x}..{:#x}) references shared_anon object_id {fid:#x}",
                    vma.start,
                    vma.start.saturating_add(vma.len),
                )));
            }
            let Some(&fc_size) = fc_sizes.get(&fid) else {
                return Err(SnapshotError::InvalidManifest(format!(
                    "VMA [{:#x}..{:#x}) references missing shared_anon object_id {fid:#x}",
                    vma.start,
                    vma.start.saturating_add(vma.len),
                )));
            };
            let end = vma.file_offset.checked_add(vma.len).ok_or_else(|| {
                SnapshotError::InvalidManifest(format!(
                    "shared_anon VMA [{:#x}..{:#x}) file_offset {:#x} + len {:#x} overflows u64",
                    vma.start,
                    vma.start.saturating_add(vma.len),
                    vma.file_offset,
                    vma.len,
                ))
            })?;
            if end.div_ceil(PAGE_SIZE_U64) > fc_size.div_ceil(PAGE_SIZE_U64) {
                return Err(SnapshotError::InvalidManifest(format!(
                    "shared_anon VMA [{:#x}..{:#x}) range [{:#x}..{:#x}) exceeds FileContent size {fc_size:#x} for object_id {fid:#x}",
                    vma.start,
                    vma.start.saturating_add(vma.len),
                    vma.file_offset,
                    end,
                )));
            }
            let kind = if vma_flags.is_anonymous() {
                if vma.len == 0
                    || !vma.file_offset.is_multiple_of(PAGE_SIZE_U64)
                    || !vma.len.is_multiple_of(PAGE_SIZE_U64)
                    || !fc_size.is_multiple_of(PAGE_SIZE_U64)
                {
                    return Err(SnapshotError::InvalidManifest(format!(
                        "shared_anon VMA [{:#x}..{:#x}) has unaligned range [{:#x}..{:#x}) for size {fc_size:#x} (object_id {fid:#x})",
                        vma.start,
                        vma.start.saturating_add(vma.len),
                        vma.file_offset,
                        end,
                    )));
                }
                SharedObjectKind::Anon
            } else {
                SharedObjectKind::File
            };
            if let Some(prev) = kinds.insert(fid, kind)
                && prev != kind
            {
                return Err(SnapshotError::InvalidManifest(format!(
                    "shared_anon object_id {fid:#x} referenced by both anonymous and file VMAs"
                )));
            }
        }
    }
    Ok(kinds)
}

#[allow(clippy::too_many_arguments)]
fn restore_shared_anon_extent(
    guard: &mut SharedSliceReleaseGuard<'_>,
    store: &dyn BlobStore,
    tree: &ExtentTreeReader,
    cache: &WarmPageCache,
    recorder: Option<&BlobProfileRecorder>,
    oid: u64,
    total_pages: u32,
    lineage: &mut SnapshotLineage,
) -> Result<ExtentSlice, SnapshotError> {
    let pool = guard.pool;
    let slice = pool.alloc_extent(total_pages)?;
    guard.slices.push(slice);

    let warm_runs = cache.take_contiguous_runs_in_range(oid, 0, u64::from(total_pages));
    let mut warm_intervals: Vec<(u64, u64)> = Vec::with_capacity(warm_runs.len());
    for (run_start, slices) in warm_runs {
        copy_warm_slices_to_extent(pool, slice.extent, run_start, &slices)?;
        let count = slices.len() as u32;
        if let Some(rec) = recorder {
            rec.record(oid, run_start, count);
        }
        warm_intervals.push((run_start, run_start + u64::from(count)));
    }

    for entry in tree.lookup_range(oid, 0, total_pages)? {
        let records = lineage.clean_pages.entry(oid).or_default();
        for p in 0..entry.page_count {
            let logical_page = entry.page_start + u64::from(p);
            let ext_page = slice.start_page + (logical_page as u32);
            records.insert(
                logical_page,
                crate::capture::CleanPageRecord {
                    extent_id: Some(slice.extent),
                    extent_page: ext_page,
                    backing: entry.backing.subslice_pages(p, 1)?,
                },
            );
        }
        match entry.backing {
            ExtentBacking::Zero { .. } => {}
            ExtentBacking::Peer { .. } => {
                return Err(SnapshotError::InvalidExtentTree(
                    "shared_anon extent references a peer".into(),
                ));
            }
            ExtentBacking::Blob { .. } => {
                let entry_end = entry.page_start + u64::from(entry.page_count);
                let mut cur = entry.page_start;
                let mut wi = warm_intervals.partition_point(|&(_, we)| we <= cur);
                while cur < entry_end {
                    let seg_end = if let Some(&(ws, we)) = warm_intervals.get(wi) {
                        if ws <= cur {
                            cur = we.min(entry_end);
                            wi += 1;
                            continue;
                        }
                        ws.min(entry_end)
                    } else {
                        entry_end
                    };
                    let rel = (cur - entry.page_start) as u32;
                    let cnt = (seg_end - cur) as u32;
                    let ExtentBacking::Blob {
                        blob_id,
                        blob_offset,
                        len,
                    } = entry.backing.subslice_pages(rel, cnt)?
                    else {
                        unreachable!()
                    };
                    if len > 0 {
                        let bytes =
                            store.get_range(&blob_id, u64::from(blob_offset), len as usize)?;
                        if bytes.len() != len as usize {
                            return Err(SnapshotError::InvalidExtentTree(
                                "short shared_anon blob read".into(),
                            ));
                        }
                        pool.copy_to_guest(slice.extent, cur * PAGE_SIZE_U64, &bytes)
                            .map_err(|_| SnapshotError::Mm(MmError::BackingIo))?;
                    }
                    if let Some(rec) = recorder {
                        rec.record(oid, cur, cnt);
                    }
                    cur = seg_end;
                }
            }
        }
    }

    // Safe without synchronization: `slice` is freshly allocated and not yet
    // mapped into any address space, and no guest or snapshot drain runs during restore.
    pool.clear_slice_dirty(slice)?;
    Ok(slice)
}

fn copy_warm_slices_to_extent(
    pool: &ExtentPool,
    extent: rvisor_kernel_frames::ExtentId,
    dst_page_offset: u64,
    chunk: &[WarmPageSlice],
) -> Result<(), SnapshotError> {
    let mut idx = 0usize;
    while idx < chunk.len() {
        let first = &chunk[idx];
        if first.len == 0 {
            idx += 1;
            continue;
        }
        let start_idx = idx;
        let buf_start = first.offset;
        let mut buf_end = first.offset + first.len;
        idx += 1;
        if first.len == PAGE_SIZE {
            while idx < chunk.len() {
                let next = &chunk[idx];
                if next.len == 0 || !Arc::ptr_eq(&first.buf, &next.buf) || next.offset != buf_end {
                    break;
                }
                buf_end += next.len;
                idx += 1;
                if next.len != PAGE_SIZE {
                    break;
                }
            }
        }
        let dst_off = dst_page_offset
            .checked_add(start_idx as u64)
            .and_then(|p| p.checked_mul(PAGE_SIZE_U64))
            .ok_or_else(|| SnapshotError::InvalidManifest("warm slice offset overflow".into()))?;
        pool.copy_to_guest(extent, dst_off, &first.buf[buf_start..buf_end])
            .map_err(|_| SnapshotError::Mm(MmError::BackingIo))?;
    }
    Ok(())
}

const MAX_BULK_EXTENT_PAGES: usize = 16 * 1024; // 64 MiB cap per ExtentPool allocation

fn populate_fc_from_warm_runs<P: Platform>(
    mm: &MmManager<P>,
    fc: Handle<FileContent>,
    base_page_offset: u64,
    runs: Vec<(u64, Vec<WarmPageSlice>)>,
    recorder: Option<&BlobProfileRecorder>,
    object_id: u64,
) -> Result<(), SnapshotError> {
    let pool = mm.pool();
    for (run_start_logical, slices) in runs {
        let mut cursor = 0usize;
        while cursor < slices.len() {
            let chunk_len = (slices.len() - cursor).min(MAX_BULK_EXTENT_PAGES);
            let chunk = &slices[cursor..cursor + chunk_len];
            let chunk_pages = chunk_len as u32;
            let chunk_logical_start = run_start_logical
                .checked_add(cursor as u64)
                .ok_or_else(|| SnapshotError::InvalidManifest("warm run page overflow".into()))?;
            let file_page_start = chunk_logical_start
                .checked_sub(base_page_offset)
                .ok_or_else(|| {
                    SnapshotError::InvalidManifest("warm run below VMA base page".into())
                })?;

            let ext_slice = pool.alloc_extent(chunk_pages)?;
            if let Err(err) = copy_warm_slices_to_extent(pool, ext_slice.extent, 0, chunk) {
                let _ = pool.release_range(ext_slice);
                return Err(err);
            }

            mm.insert_file_content_extent(fc, file_page_start, ext_slice, true)?;
            if let Some(rec) = recorder {
                rec.record(object_id, chunk_logical_start, chunk_pages);
            }
            cursor += chunk_len;
        }
    }
    Ok(())
}
