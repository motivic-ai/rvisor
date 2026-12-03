#![forbid(unsafe_code)]

//! File backing content (`FileContent`), extent-backed page cache (`FileExtentMap`),
//! pluggable lazy backing (`FileBacking`), and reverse map (`ReverseMap`) (Package F3).
//!
//! # Lock Contract
//! - Every `FileContent` row lives in `Table<FileContent>` guarded by a padded per-row
//!   `LockColumn<FileContent>` at [`rvisor_kernel_core::LockLevel::FileContent`] (`50`),
//!   strictly between `AddressSpaceMapping` (`40`) and `AddressSpaceActive` (`100`).
//! - Reverse-map updates run under `AddressSpaceMapping (40)` -> `FileContent (50)`.
//! - Synchronous invalidations (`truncate`, extent copy-up replacement, snapshot write-protect)
//!   run under `FileContent (50)` -> `AddressSpaceActive (100)` (never acquiring `40`).
//! - Lazy page-in callbacks ([`FileBacking::page_in`]) are ALWAYS invoked with **zero
//!   kernel locks held** (`held_lock_count() == 0`).
//!
//! # Reverse-Map Representation
//! [`ReverseMap`] uses `SortedPrunedVec` (sorted by `(file_page_start, as_handle, vma_handle)`
//! with `max_span_pages` pruning), selected over `UnsortedVec` and `BTreePrunedMap` by
//! `--release` benchmarks in `benches/rmap_lookup.rs` (see `BENCHMARKS.md`).

use core::ops::Range;
use core::sync::atomic::AtomicBool;
use std::collections::VecDeque;
use std::sync::{Arc, RwLock};

use rvisor_kernel_core::kind::{AddressSpace, FileContent, Mapping};
use rvisor_kernel_frames::{ExtentPool, ExtentSlice, PAGE_SIZE};
use rvisor_kernel_table::Handle;

use crate::error::MmError;

const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;
const MAX_SHRINK_HISTORY: usize = 64;

/// Number of 4 KiB pages accessible before EOF (`SIGBUS` threshold) for a file of `size` bytes.
///
/// Any file page index `>= valid_file_pages(size)` is completely past EOF and faults with `SIGBUS`.
#[inline]
pub(crate) const fn valid_file_pages(size: u64) -> u64 {
    size.div_ceil(PAGE_SIZE_U64)
}

/// Extent descriptor returned by [`FileBacking::page_in`] when lazily populating a missing
/// file page (and optional contiguous read-ahead window) into a `FileContent`'s page cache.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PageInExtent {
    /// Starting 4 KiB file page index (`<= requested_page`).
    pub file_page_start: u64,
    /// Owned resident [`ExtentSlice`] in `ExtentPool` covering
    /// `[file_page_start, file_page_start + slice.page_count)`.
    pub slice: ExtentSlice,
    /// When `true`, this extent is read-only / shared and MUST be copied up on first write
    /// (e.g., an extentfs read-only base image extent).
    pub cow_on_write: bool,
}

/// Outcome returned by [`FileBacking::page_in`] when lazily resolving a missing file page.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PageInOutcome {
    /// Backing populated a resident extent covering the requested `file_page` into `pool`.
    /// Ownership of `ext.slice`'s refcount transfers to `FileContent`.
    Loaded(PageInExtent),
    /// Backing confirmed `[file_page_start, file_page_start + page_count)` is a contiguous
    /// zero-filled run containing the requested `file_page` (`page_count >= 1`).
    ZeroRun {
        file_page_start: u64,
        page_count: u32,
        /// True when this backing exclusively serves a restored private VMA with no
        /// external file writers (so `MAP_PRIVATE` faults may allocate and map a
        /// contiguous private zero run directly in `ActiveState`, skipping `FileContent`).
        direct_private: bool,
    },
}

/// Pluggable lazy page-in backing for a [`rvisor_kernel_core::kind::FileContent`]
/// (e.g., F2 extentfs base image files or M4 blob pager).
///
/// # Lock Contract
/// `MmManager` guarantees that [`Self::page_in`] is ALWAYS called with **zero kernel
/// locks held** (`rvisor_kernel_table::held_lock_count() == 0`). Implementations may
/// perform blocking I/O, decompress blob leaves, or allocate extents from `pool`.
pub trait FileBacking: Send + Sync + 'static {
    /// Populate the 4 KiB page at `file_page` (or a contiguous extent containing it) into `pool`.
    ///
    /// - Return `Ok(PageInOutcome::Loaded(ext))` with `ext.file_page_start <= file_page` and
    ///   `file_page < ext.file_page_start + ext.slice.page_count as u64` to cache `ext`.
    ///   Ownership of `ext.slice`'s refcount transfers to `FileContent`.
    /// - Return `Ok(PageInOutcome::ZeroRun { file_page_start, page_count, direct_private })`
    ///   with `page_count >= 1` and `file_page_start <= file_page < file_page_start + page_count`
    ///   if `file_page` lies in a sparse zero-filled run.
    /// - Return `Err(err)` on I/O or allocation failure (`MmError::BackingIo` / `MmError::OutOfMemory`).
    fn page_in(&self, file_page: u64, pool: &ExtentPool) -> Result<PageInOutcome, MmError>;
}

/// Descriptor for pre-populating an extent into a new `FileContent` (e.g., read-only image files).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct FileExtentInit {
    /// Starting 4 KiB file page index inside the file.
    pub file_page: u64,
    /// Resident [`ExtentSlice`] in `ExtentPool`.
    pub slice: ExtentSlice,
    /// If `true`, `MmManager` increments the slice's refcount via `ExtentPool::share_range`
    /// so the caller retains its own reference (and the extent is automatically marked `cow_on_write`).
    /// If `false`, ownership of `slice`'s reference transfers to `FileContent`.
    pub share_ref: bool,
    /// If `true`, writes MUST copy up this extent before mutating bytes.
    /// Automatically forced to `true` whenever `share_ref == true` or `pool.is_shared(slice)`.
    pub cow_on_write: bool,
}

/// Read-only diagnostic snapshot of a `FileContent` row.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct FileContentInfo {
    /// Exact byte length of the file.
    pub size: u64,
    /// Total 4 KiB pages currently resident in the page cache.
    pub cached_pages: u64,
    /// Number of coalesced extent entries in the page cache.
    pub extent_count: usize,
    /// Number of active reverse-map entries referencing this file.
    pub rmap_count: usize,
    /// Whether a lazy [`FileBacking`] is attached.
    pub has_backing: bool,
}

/// Single reverse-map entry linking a file page interval `[file_page_start, file_page_end)`
/// to a VMA in an `AddressSpace`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RmapEntry {
    /// Owning address space.
    pub as_handle: Handle<AddressSpace>,
    /// Canonical `Mapping` row handle inside `as_handle`.
    pub vma_handle: Handle<Mapping>,
    /// Page-aligned guest virtual start address in `as_handle`.
    pub guest_start: u64,
    /// Page-aligned byte length (`> 0`).
    pub guest_len: u64,
    /// Starting 4 KiB file page index mapped at `guest_start`.
    pub file_page_start: u64,
    /// Exclusive ending 4 KiB file page index (`file_page_start + guest_len / PAGE_SIZE`).
    pub file_page_end: u64,
    /// `true` for `MAP_SHARED`, `false` for `MAP_PRIVATE`.
    pub is_shared: bool,
}

impl RmapEntry {
    #[inline]
    pub const fn new(
        as_handle: Handle<AddressSpace>,
        vma_handle: Handle<Mapping>,
        guest_start: u64,
        guest_len: u64,
        file_offset: u64,
        is_shared: bool,
    ) -> Self {
        let file_page_start = file_offset / PAGE_SIZE_U64;
        let page_count = guest_len / PAGE_SIZE_U64;
        Self {
            as_handle,
            vma_handle,
            guest_start,
            guest_len,
            file_page_start,
            file_page_end: file_page_start + page_count,
            is_shared,
        }
    }

    #[inline]
    pub const fn key(&self) -> (u64, Handle<AddressSpace>, Handle<Mapping>) {
        (self.file_page_start, self.as_handle, self.vma_handle)
    }

    #[inline]
    pub const fn span_pages(&self) -> u64 {
        self.file_page_end - self.file_page_start
    }

    #[inline]
    pub const fn guest_end(&self) -> u64 {
        self.guest_start + self.guest_len
    }

    /// Compute the guest virtual address range `[va_start, va_end)` inside `self.as_handle`
    /// that corresponds to the overlap between `[self.file_page_start, self.file_page_end)`
    /// and `[q_page_start, q_page_end)`, or `None` if disjoint.
    #[inline]
    pub const fn overlap_guest_range(
        &self,
        q_page_start: u64,
        q_page_end: u64,
    ) -> Option<(u64, u64)> {
        let ov_start = if self.file_page_start > q_page_start {
            self.file_page_start
        } else {
            q_page_start
        };
        let ov_end = if self.file_page_end < q_page_end {
            self.file_page_end
        } else {
            q_page_end
        };
        if ov_start >= ov_end {
            return None;
        }
        let va_start = self.guest_start + (ov_start - self.file_page_start) * PAGE_SIZE_U64;
        let va_end = self.guest_start + (ov_end - self.file_page_start) * PAGE_SIZE_U64;
        Some((va_start, va_end))
    }
}

/// Contiguous extent entry in a `FileContent`'s page cache.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct FileExtent {
    /// Starting 4 KiB file page index.
    pub file_page: u64,
    /// Number of contiguous 4 KiB pages (`> 0`, always equals `slice.page_count`).
    pub page_count: u32,
    /// Owned reference into `ExtentPool` covering these exact `page_count` pages.
    pub slice: ExtentSlice,
    /// If `true`, writes MUST copy up before mutating bytes and invalidate `rmap`.
    pub cow_on_write: bool,
}

impl FileExtent {
    #[inline]
    pub(crate) fn new(file_page: u64, slice: ExtentSlice, cow_on_write: bool) -> Self {
        debug_assert!(slice.page_count > 0);
        debug_assert!(file_page.checked_add(slice.page_count as u64).is_some());
        Self {
            file_page,
            page_count: slice.page_count,
            slice,
            cow_on_write,
        }
    }

    #[inline]
    pub(crate) const fn end_page(self) -> u64 {
        self.file_page + (self.page_count as u64)
    }

    #[inline]
    pub(crate) fn slice_for_page(self, target_page: u64) -> ExtentSlice {
        debug_assert!(target_page >= self.file_page && target_page < self.end_page());
        let rel = (target_page - self.file_page) as u32;
        self.slice
            .subrange(rel, 1)
            .expect("FileExtent target_page in bounds")
    }

    #[inline]
    pub(crate) fn split_at_page(self, rel_page: u32) -> (Self, Self) {
        debug_assert!(rel_page > 0 && rel_page < self.page_count);
        let (left_slice, right_slice) = self
            .slice
            .split_at(rel_page)
            .expect("FileExtent split_at_page in bounds");
        let left = Self {
            file_page: self.file_page,
            page_count: rel_page,
            slice: left_slice,
            cow_on_write: self.cow_on_write,
        };
        let right = Self {
            file_page: self.file_page + (rel_page as u64),
            page_count: self.page_count - rel_page,
            slice: right_slice,
            cow_on_write: self.cow_on_write,
        };
        (left, right)
    }

    #[inline]
    pub(crate) fn can_coalesce_with(self, next: Self) -> bool {
        self.end_page() == next.file_page
            && self.slice.extent == next.slice.extent
            && self.slice.start_page.checked_add(self.slice.page_count)
                == Some(next.slice.start_page)
            && self.page_count.checked_add(next.page_count).is_some()
            && self.cow_on_write == next.cow_on_write
    }
}

/// Sorted, disjoint, coalesced extent page cache for one `FileContent`.
///
/// Always guarded by `LockLevel::FileContent` (Level 50).
#[derive(Clone, Debug, Default)]
pub(crate) struct FileExtentMap {
    extents: Vec<FileExtent>,
    cached_pages: u64,
}

impl FileExtentMap {
    pub(crate) fn new() -> Self {
        Self {
            extents: Vec::new(),
            cached_pages: 0,
        }
    }

    #[inline]
    pub(crate) fn extents(&self) -> &[FileExtent] {
        &self.extents
    }

    #[inline]
    pub(crate) fn cached_pages(&self) -> u64 {
        self.cached_pages
    }

    /// O(log E) lookup of the [`FileExtent`] containing `file_page`.
    #[inline]
    pub(crate) fn find(&self, file_page: u64) -> Option<FileExtent> {
        let idx = self.extents.partition_point(|e| e.end_page() <= file_page);
        let ext = *self.extents.get(idx)?;
        if file_page >= ext.file_page {
            Some(ext)
        } else {
            None
        }
    }

    /// Return the 1-page [`ExtentSlice`] and `cow_on_write` flag for `file_page`, if cached.
    #[inline]
    pub(crate) fn find_page_slice(&self, file_page: u64) -> Option<(ExtentSlice, bool)> {
        let ext = self.find(file_page)?;
        Some((ext.slice_for_page(file_page), ext.cow_on_write))
    }

    /// Return the starting `file_page` of the first cached extent strictly after `file_page`,
    /// or `None` if no cached extents exist beyond `file_page`.
    #[inline]
    pub(crate) fn next_extent_start_after(&self, file_page: u64) -> Option<u64> {
        let idx = self.extents.partition_point(|e| e.end_page() <= file_page);
        self.extents.get(idx).map(|e| e.file_page)
    }

    /// Return the maximal uncached `[start, end)` page span inside `[lo, hi)` containing
    /// uncached `file_page`.
    #[inline]
    pub(crate) fn uncached_span(&self, file_page: u64, lo: u64, hi: u64) -> (u64, u64) {
        let idx = self.extents.partition_point(|e| e.end_page() <= file_page);
        debug_assert!(
            self.extents
                .get(idx)
                .is_none_or(|e| e.file_page > file_page)
        );
        let start = idx
            .checked_sub(1)
            .map_or(lo, |i| lo.max(self.extents[i].end_page()));
        let end = self.extents.get(idx).map_or(hi, |e| hi.min(e.file_page));
        (start, end)
    }

    /// Split any boundary extents straddling `start_page` or `end_page` so the returned
    /// index range covers ONLY extents wholly inside `[start_page, end_page)`.
    pub(crate) fn split_boundaries(&mut self, start_page: u64, end_page: u64) -> Range<usize> {
        if start_page >= end_page {
            return 0..0;
        }

        let left_idx = self.extents.partition_point(|e| e.end_page() <= start_page);
        if let Some(&ext) = self.extents.get(left_idx)
            && ext.file_page < start_page
            && ext.end_page() > start_page
        {
            let rel = (start_page - ext.file_page) as u32;
            let (l, r) = ext.split_at_page(rel);
            self.extents[left_idx] = l;
            self.extents.insert(left_idx + 1, r);
        }

        let right_idx = self.extents.partition_point(|e| e.end_page() <= end_page);
        if let Some(&ext) = self.extents.get(right_idx)
            && ext.file_page < end_page
            && ext.end_page() > end_page
        {
            let rel = (end_page - ext.file_page) as u32;
            let (l, r) = ext.split_at_page(rel);
            self.extents[right_idx] = l;
            self.extents.insert(right_idx + 1, r);
        }

        let lo = self.extents.partition_point(|e| e.end_page() <= start_page);
        let hi = self.extents.partition_point(|e| e.file_page < end_page);
        if lo <= hi { lo..hi } else { lo..lo }
    }

    /// Insert a non-overlapping [`FileExtent`], coalescing with adjacent neighbors if compatible.
    pub(crate) fn insert(&mut self, ext: FileExtent) {
        debug_assert!(ext.page_count > 0);
        self.cached_pages += ext.page_count as u64;

        let pos = self
            .extents
            .partition_point(|e| e.file_page < ext.file_page);
        debug_assert!(pos == 0 || self.extents[pos - 1].end_page() <= ext.file_page);
        debug_assert!(pos == self.extents.len() || ext.end_page() <= self.extents[pos].file_page);

        let merge_left = pos > 0 && self.extents[pos - 1].can_coalesce_with(ext);
        let merge_right = pos < self.extents.len() && ext.can_coalesce_with(self.extents[pos]);

        match (merge_left, merge_right) {
            (true, true) => {
                let right = self.extents.remove(pos);
                let left = &mut self.extents[pos - 1];
                left.page_count += ext.page_count + right.page_count;
                left.slice.page_count = left.page_count;
            }
            (true, false) => {
                let left = &mut self.extents[pos - 1];
                left.page_count += ext.page_count;
                left.slice.page_count = left.page_count;
            }
            (false, true) => {
                let right = &mut self.extents[pos];
                right.file_page = ext.file_page;
                right.slice.start_page = ext.slice.start_page;
                right.page_count += ext.page_count;
                right.slice.page_count = right.page_count;
            }
            (false, false) => {
                self.extents.insert(pos, ext);
            }
        }
    }

    /// Insert ONLY the subranges of `ext` that are not already cached, returning any
    /// discarded overlapping sub-slices so the caller can release them with zero locks held.
    ///
    /// Used after lock-free lazy [`FileBacking::page_in`] so a concurrent write or
    /// sibling page-in is never overwritten.
    pub(crate) fn insert_missing_only(&mut self, ext: FileExtent) -> Vec<ExtentSlice> {
        let mut discarded = Vec::new();
        let mut to_insert = Vec::new();
        let mut cursor = ext.file_page;
        let ext_end = ext.end_page();

        let mut idx = self.extents.partition_point(|e| e.end_page() <= cursor);
        while cursor < ext_end && idx < self.extents.len() {
            let existing = self.extents[idx];
            if existing.file_page >= ext_end {
                break;
            }
            if existing.file_page > cursor {
                let gap_pages = (existing.file_page - cursor) as u32;
                let rel = (cursor - ext.file_page) as u32;
                let sub = ext
                    .slice
                    .subrange(rel, gap_pages)
                    .expect("gap subrange in bounds");
                to_insert.push(FileExtent::new(cursor, sub, ext.cow_on_write));
                cursor = existing.file_page;
            }
            let ov_end = existing.end_page().min(ext_end);
            if ov_end > cursor {
                let ov_pages = (ov_end - cursor) as u32;
                let rel = (cursor - ext.file_page) as u32;
                let sub = ext
                    .slice
                    .subrange(rel, ov_pages)
                    .expect("overlap subrange in bounds");
                discarded.push(sub);
                cursor = ov_end;
            }
            idx += 1;
        }
        if cursor < ext_end {
            let rem_pages = (ext_end - cursor) as u32;
            let rel = (cursor - ext.file_page) as u32;
            let sub = ext
                .slice
                .subrange(rel, rem_pages)
                .expect("tail subrange in bounds");
            to_insert.push(FileExtent::new(cursor, sub, ext.cow_on_write));
        }

        for item in to_insert {
            self.insert(item);
        }
        discarded
    }

    /// Replace `[new_ext.file_page, new_ext.end_page())` with `new_ext`, returning all
    /// displaced [`ExtentSlice`]s so the caller can release them with zero locks held.
    pub(crate) fn replace_range(&mut self, new_ext: FileExtent) -> Vec<ExtentSlice> {
        let range = self.split_boundaries(new_ext.file_page, new_ext.end_page());
        let mut displaced = Vec::with_capacity(range.len());
        for old in self.extents.drain(range) {
            self.cached_pages = self.cached_pages.saturating_sub(old.page_count as u64);
            displaced.push(old.slice);
        }
        self.insert(new_ext);
        displaced
    }

    /// Drop all cached subranges at or beyond `first_drop_page`, splitting any extent
    /// straddling `first_drop_page`, and returning removed [`ExtentSlice`]s for release.
    pub(crate) fn truncate_from(&mut self, first_drop_page: u64) -> Vec<ExtentSlice> {
        let idx = self
            .extents
            .partition_point(|e| e.end_page() <= first_drop_page);
        if idx >= self.extents.len() {
            return Vec::new();
        }
        if self.extents[idx].file_page < first_drop_page
            && self.extents[idx].end_page() > first_drop_page
        {
            let ext = self.extents[idx];
            let rel = (first_drop_page - ext.file_page) as u32;
            let (l, r) = ext.split_at_page(rel);
            self.extents[idx] = l;
            self.extents.insert(idx + 1, r);
        }
        let drop_start = self
            .extents
            .partition_point(|e| e.file_page < first_drop_page);
        let mut removed = Vec::with_capacity(self.extents.len().saturating_sub(drop_start));
        for ext in self.extents.drain(drop_start..) {
            self.cached_pages = self.cached_pages.saturating_sub(ext.page_count as u64);
            removed.push(ext.slice);
        }
        removed
    }

    /// Mark every cached extent as `cow_on_write = true` (snapshot write-protect / clone)
    /// and coalesce any newly compatible neighbors.
    pub(crate) fn mark_all_cow(&mut self) {
        for ext in &mut self.extents {
            ext.cow_on_write = true;
        }
        let mut i = 0usize;
        while i + 1 < self.extents.len() {
            if self.extents[i].can_coalesce_with(self.extents[i + 1]) {
                let next_pages = self.extents[i + 1].page_count;
                self.extents[i].page_count += next_pages;
                self.extents[i].slice.page_count = self.extents[i].page_count;
                self.extents.remove(i + 1);
            } else {
                i += 1;
            }
        }
    }

    /// Drain all cached extents (used on `FileContent` teardown / `Drop`).
    pub(crate) fn drain_all(&mut self) -> Vec<ExtentSlice> {
        self.cached_pages = 0;
        core::mem::take(&mut self.extents)
            .into_iter()
            .map(|e| e.slice)
            .collect()
    }
}

/// Reverse map tracking every VMA that maps a `FileContent`.
///
/// Uses `SortedPrunedVec` (sorted by `(file_page_start, as_handle, vma_handle)` with
/// `max_span_pages` pruning), selected by `benches/rmap_lookup.rs` (see `BENCHMARKS.md`).
#[derive(Clone, Debug, Default)]
pub(crate) struct ReverseMap {
    entries: Vec<RmapEntry>,
    max_span_pages: u64,
}

impl ReverseMap {
    pub(crate) fn new() -> Self {
        Self {
            entries: Vec::new(),
            max_span_pages: 0,
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Insert a new mapping entry into the sorted reverse map.
    pub(crate) fn insert(&mut self, entry: RmapEntry) {
        let key = entry.key();
        let pos = self.entries.partition_point(|e| e.key() < key);
        debug_assert!(
            self.entries.get(pos).is_none_or(|e| e.key() != key),
            "duplicate rmap entry inserted for {:?}",
            key
        );
        self.entries.insert(pos, entry);
        self.max_span_pages = self.max_span_pages.max(entry.span_pages());
    }

    /// Remove the mapping identified by `(old_file_page_start, as_handle, vma_handle)`.
    pub(crate) fn remove(
        &mut self,
        old_file_page_start: u64,
        as_handle: Handle<AddressSpace>,
        vma_handle: Handle<Mapping>,
    ) -> bool {
        let key = (old_file_page_start, as_handle, vma_handle);
        let pos = match self.entries.binary_search_by_key(&key, RmapEntry::key) {
            Ok(p) => p,
            Err(_) => {
                // Defensive fallback in case caller did not supply exact old start.
                match self
                    .entries
                    .iter()
                    .position(|e| e.as_handle == as_handle && e.vma_handle == vma_handle)
                {
                    Some(p) => p,
                    None => return false,
                }
            }
        };
        let removed = self.entries.remove(pos);
        if removed.span_pages() == self.max_span_pages {
            self.recompute_max_span();
        }
        true
    }

    /// Update an existing mapping entry (e.g., after VMA trim or split).
    pub(crate) fn update(&mut self, old_file_page_start: u64, new_entry: RmapEntry) -> bool {
        let removed = self.remove(
            old_file_page_start,
            new_entry.as_handle,
            new_entry.vma_handle,
        );
        self.insert(new_entry);
        removed
    }

    /// Collect all entries whose file page interval overlaps `[q_start, q_end)`.
    pub(crate) fn overlapping(&self, q_start: u64, q_end: u64) -> Vec<RmapEntry> {
        if self.entries.is_empty() || q_start >= q_end {
            return Vec::new();
        }
        let hi = self.entries.partition_point(|e| e.file_page_start < q_end);
        let lo_bound = q_start.saturating_sub(self.max_span_pages);
        let lo = self.entries[..hi].partition_point(|e| e.file_page_start < lo_bound);
        let mut out = Vec::new();
        for &e in &self.entries[lo..hi] {
            if e.file_page_end > q_start {
                out.push(e);
            }
        }
        out
    }

    /// Collect all `MAP_SHARED` entries currently registered on this file.
    pub(crate) fn shared_entries(&self) -> Vec<RmapEntry> {
        self.entries
            .iter()
            .copied()
            .filter(|e| e.is_shared)
            .collect()
    }

    fn recompute_max_span(&mut self) {
        self.max_span_pages = self
            .entries
            .iter()
            .map(RmapEntry::span_pages)
            .max()
            .unwrap_or(0);
    }
}

/// Temporary reverse-map pin held across `Platform::unmap` during `munmap`, `MAP_FIXED`,
/// `brk` shrink, and `destroy_address_space` so concurrent `truncate_file`, copy-up,
/// `write_protect_file_content`, `clone_file_content`, and `destroy_file_content` never
/// observe an unmapped window while hardware PTEs or resident copies are still live.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct PendingRmapUnpin {
    pub file_content: Handle<FileContent>,
    pub file_page_start: u64,
    pub as_handle: Handle<AddressSpace>,
    pub token_handle: Handle<Mapping>,
}

/// Mutable state of one `FileContent` guarded by `LockLevel::FileContent` (Level 50).
pub(crate) struct FileContentState {
    pub size: u64,
    /// Upper byte bound of the immutable lazy [`FileBacking`] still valid after any
    /// `truncate_file` shrink (`min` over all historical sizes). Bytes at or beyond this
    /// offset must read as zero even if the file is later extended back past them.
    pub backing_valid_bytes: u64,
    /// Monotonic counter incremented on every `truncate_file` shrink (`new_size < old_size`).
    /// Mirrored atomically in `MmManager::fc_trunc_seq` so `fork_cow` can detect
    /// `truncate(shrink)` + `truncate(regrow)` ABA windows cleanly.
    pub truncate_shrink_seq: u64,
    /// Bounded history of `(truncate_shrink_seq, keep_pages)` pairs for exact ABA filtering.
    pub shrink_history: VecDeque<(u64, u64)>,
    /// Tombstone set under `fc_lock` write by `destroy_file_content` before releasing `fc_lock`
    /// so concurrent callers that already cloned `Arc<FileContentSlot>` never mutate a dead file.
    pub destroyed: bool,
    /// Set by `release_file_content` while mapped: the last rmap removal destroys the row.
    pub orphaned: bool,
    pub extents: FileExtentMap,
    pub rmap: ReverseMap,
}

impl FileContentState {
    pub(crate) fn new(size: u64, backing_valid_bytes: u64) -> Self {
        Self {
            size,
            backing_valid_bytes,
            truncate_shrink_seq: 0,
            shrink_history: VecDeque::new(),
            destroyed: false,
            orphaned: false,
            extents: FileExtentMap::new(),
            rmap: ReverseMap::new(),
        }
    }

    /// Record a shrink to `keep_pages` and return the new `truncate_shrink_seq`.
    pub(crate) fn record_shrink(&mut self, keep_pages: u64) -> u64 {
        self.truncate_shrink_seq = self.truncate_shrink_seq.wrapping_add(1);
        if self.shrink_history.len() == MAX_SHRINK_HISTORY {
            self.shrink_history.pop_front();
        }
        self.shrink_history
            .push_back((self.truncate_shrink_seq, keep_pages));
        self.truncate_shrink_seq
    }

    /// Compute the minimum `valid_file_pages` boundary observed across the half-open interval
    /// `(sampled_seq, self.truncate_shrink_seq]` (and current `self.size`).
    ///
    /// Any CoW-broken `MAP_PRIVATE` page `>= result` may have been truncated away since
    /// `sampled_seq` (even if the file later grew back) and must NOT be installed into a
    /// forked child.
    pub(crate) fn min_valid_pages_since(&self, sampled_seq: u64) -> u64 {
        let cur_valid = valid_file_pages(self.size);
        if sampled_seq == self.truncate_shrink_seq {
            return cur_valid;
        }
        let Some(&(oldest_seq, _)) = self.shrink_history.front() else {
            return 0;
        };
        // If any shrink after `sampled_seq` was evicted from the bounded history, fall back to 0.
        if oldest_seq > sampled_seq.wrapping_add(1) {
            return 0;
        }
        let mut min_pages = cur_valid;
        for &(seq, keep_pages) in &self.shrink_history {
            if seq > sampled_seq {
                min_pages = min_pages.min(keep_pages);
            }
        }
        min_pages
    }
}

/// Per-`FileContent` side slot paired with a live row in `Table<FileContent>`.
///
/// Lock invariant (verified via `try_read`/`try_write`):
/// - `state` is accessed ONLY while holding the row's `fc_lock` (`LockLevel::FileContent = 50`).
/// - `backing` is immutable after creation so it can be cloned and invoked strictly with
///   ZERO kernel locks held.
pub(crate) struct FileContentSlot {
    pub generation: u32,
    pub backing: Option<Arc<dyn FileBacking>>,
    /// Sticky dirtiness flag set on any byte/size mutation or writable `MAP_SHARED`
    /// installation/copy-up; survives `write_protect_file_content` so backing overlays
    /// never evict and discard a file dirtied via `MAP_SHARED`.
    pub dirty: AtomicBool,
    pub state: RwLock<FileContentState>,
}

impl FileContentSlot {
    pub(crate) fn new(
        generation: u32,
        size: u64,
        backing_valid_bytes: u64,
        backing: Option<Arc<dyn FileBacking>>,
        initial_dirty: bool,
    ) -> Self {
        Self {
            generation,
            backing,
            dirty: AtomicBool::new(initial_dirty),
            state: RwLock::new(FileContentState::new(size, backing_valid_bytes)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_kernel_frames::ExtentId;

    fn ext(file_page: u64, extent_id: u64, start_page: u32, count: u32, cow: bool) -> FileExtent {
        FileExtent::new(
            file_page,
            ExtentSlice::new(ExtentId(extent_id), start_page, count),
            cow,
        )
    }

    #[test]
    fn file_extent_map_coalesce_split_replace_missing_and_truncate() {
        let mut map = FileExtentMap::new();
        map.insert(ext(0, 1, 0, 4, true));
        map.insert(ext(4, 1, 4, 4, true));
        assert_eq!(map.extents().len(), 1);
        assert_eq!(map.cached_pages(), 8);

        // Replace middle 2 pages [3, 5) with writable extent 2 -> splits into 3 entries.
        let displaced = map.replace_range(ext(3, 2, 0, 2, false));
        assert_eq!(displaced, vec![ExtentSlice::new(ExtentId(1), 3, 2)]);
        assert_eq!(map.extents().len(), 3);
        assert_eq!(map.cached_pages(), 8);
        assert_eq!(
            map.find_page_slice(2),
            Some((ExtentSlice::new(ExtentId(1), 2, 1), true))
        );
        assert_eq!(
            map.find_page_slice(3),
            Some((ExtentSlice::new(ExtentId(2), 0, 1), false))
        );
        assert_eq!(
            map.find_page_slice(5),
            Some((ExtentSlice::new(ExtentId(1), 5, 1), true))
        );

        // insert_missing_only over [6, 12): [6, 8) already cached (discarded), [8, 12) inserted!
        let discarded = map.insert_missing_only(ext(6, 3, 0, 6, true));
        assert_eq!(discarded, vec![ExtentSlice::new(ExtentId(3), 0, 2)]);
        assert_eq!(map.cached_pages(), 12);
        assert_eq!(
            map.find_page_slice(8),
            Some((ExtentSlice::new(ExtentId(3), 2, 1), true))
        );

        // Truncate from page 4 -> drops [4, 5) of ext 2, [5, 8) of ext 1, [8, 12) of ext 3.
        let truncated = map.truncate_from(4);
        assert_eq!(
            truncated,
            vec![
                ExtentSlice::new(ExtentId(2), 1, 1),
                ExtentSlice::new(ExtentId(1), 5, 3),
                ExtentSlice::new(ExtentId(3), 2, 4),
            ]
        );
        assert_eq!(map.cached_pages(), 4);
        assert_eq!(map.find(4), None);
        assert_eq!(
            map.find_page_slice(3).unwrap().0,
            ExtentSlice::new(ExtentId(2), 0, 1)
        );
    }

    #[test]
    fn reverse_map_insert_update_remove_and_overlap_queries() {
        let mut rmap = ReverseMap::new();
        let as1 = Handle::from_raw_parts(1, 1);
        let as2 = Handle::from_raw_parts(2, 1);
        let v1 = Handle::from_raw_parts(10, 1);
        let v2 = Handle::from_raw_parts(20, 1);
        let v3 = Handle::from_raw_parts(30, 1);

        let e1 = RmapEntry::new(as1, v1, 0x1000_0000, 4 * PAGE_SIZE_U64, 0, true);
        let e2 = RmapEntry::new(
            as2,
            v2,
            0x2000_0000,
            6 * PAGE_SIZE_U64,
            2 * PAGE_SIZE_U64,
            true,
        );
        let e3 = RmapEntry::new(
            as1,
            v3,
            0x3000_0000,
            2 * PAGE_SIZE_U64,
            10 * PAGE_SIZE_U64,
            false,
        );
        rmap.insert(e2);
        rmap.insert(e3);
        rmap.insert(e1);
        assert_eq!(rmap.len(), 3);

        // Page 3 overlaps e1 [0..4) and e2 [2..8), not e3 [10..12).
        let ov = rmap.overlapping(3, 4);
        assert_eq!(ov.len(), 2);
        assert_eq!(
            e1.overlap_guest_range(3, 4),
            Some((0x1000_3000, 0x1000_4000))
        );
        assert_eq!(
            e2.overlap_guest_range(3, 4),
            Some((0x2000_1000, 0x2000_2000))
        );

        // Truncate from page 8 overlaps only e3 [10..12).
        let trunc = rmap.overlapping(8, u64::MAX);
        assert_eq!(trunc, vec![e3]);

        // Update e2 (left trim from file page 2 -> 4, len 4 pages).
        let e2_trimmed = RmapEntry::new(
            as2,
            v2,
            0x2000_2000,
            4 * PAGE_SIZE_U64,
            4 * PAGE_SIZE_U64,
            true,
        );
        assert!(rmap.update(2, e2_trimmed));
        assert_eq!(rmap.overlapping(3, 4), vec![e1]);
        assert_eq!(rmap.overlapping(4, 5), vec![e2_trimmed]);

        assert!(rmap.remove(0, as1, v1));
        assert!(rmap.remove(4, as2, v2));
        assert!(rmap.remove(10, as1, v3));
        assert!(rmap.is_empty());
    }

    #[test]
    fn shrink_history_detects_truncate_regrow_aba_and_eviction() {
        let mut st = FileContentState::new(8 * PAGE_SIZE_U64, 0);
        assert_eq!(st.min_valid_pages_since(0), 8);

        // Shrink to 2 pages, then regrow to 8 pages: sampled_seq 0 must see min=2!
        let s1 = st.record_shrink(2);
        assert_eq!(s1, 1);
        st.size = 8 * PAGE_SIZE_U64;
        assert_eq!(st.min_valid_pages_since(0), 2);
        assert_eq!(st.min_valid_pages_since(1), 8);

        // Second shrink to 0, then regrow to 6 pages: sampled_seq 0 and 1 both see min=0!
        let s2 = st.record_shrink(0);
        assert_eq!(s2, 2);
        st.size = 6 * PAGE_SIZE_U64;
        assert_eq!(st.min_valid_pages_since(0), 0);
        assert_eq!(st.min_valid_pages_since(1), 0);
        assert_eq!(st.min_valid_pages_since(2), 6);

        // Evict history past MAX_SHRINK_HISTORY (64): sampled_seq 2 must fall back to 0!
        for _ in 0..(MAX_SHRINK_HISTORY + 2) {
            st.record_shrink(5);
        }
        assert_eq!(st.min_valid_pages_since(2), 0);
        // Recent sampled_seq still returns exact minimum (5).
        let latest = st.truncate_shrink_seq;
        assert_eq!(st.min_valid_pages_since(latest - 1), 5);
        assert_eq!(st.min_valid_pages_since(latest), 6);
    }
}
