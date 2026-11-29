#![forbid(unsafe_code)]

//! Active resident/installed page-run map guarded by `LockLevel::AddressSpaceActive`.
//!
//! Each [`ActiveRun`] represents a contiguous range of guest virtual pages backed by
//! a matching [`ExtentSlice`] held in [`rvisor_kernel_frames::ExtentPool`], along with
//! the VMA's permitted [`Prot`], the hardware/platform protection currently installed
//! (`installed_prot: Option<Prot>`), and the VMA's [`MappingFlags`].
//!
//! Keeping `installed_prot: Option<Prot>` distinguishes:
//! - `None`: backed by a resident `ExtentSlice` in `ExtentPool` but not yet mapped into
//!   `Platform` (needs `Platform::map` on first guest access; no `Platform::unmap` on teardown).
//! - `Some(Prot::NONE)`: actively mapped in `Platform` with `PROT_NONE` (needs `Platform::protect`
//!   on re-enable and `Platform::unmap` on teardown).
//! - `Some(p)`: actively mapped in `Platform` with protection `p` (used to disambiguate imprecise
//!   `Access::UNKNOWN` faults from `ptrace`!).

use core::ops::Range;

use rvisor_kernel_core::kind::FileContent;
use rvisor_kernel_core::{GuestRange, Prot};
use rvisor_kernel_frames::{ExtentSlice, PAGE_SIZE};
use rvisor_kernel_table::Handle;

use crate::types::MappingFlags;

const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;

/// Contiguous run of resident guest virtual pages sharing uniform backing contiguity,
/// VMA permissions, installed platform protection, mapping flags, and file backing tag.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct ActiveRun {
    /// Page-aligned guest virtual start address.
    pub start_va: u64,
    /// Number of 4 KiB pages (`> 0`, always equals `slice.page_count`).
    pub page_count: u32,
    /// Owned reference into `ExtentPool` covering these exact `page_count` pages.
    pub slice: ExtentSlice,
    /// Permitted VMA protections (`Prot`), kept synchronized by `mprotect`.
    pub vma_prot: Prot,
    /// Protection currently installed in `Platform`, or `None` if not yet mapped in `Platform`.
    pub installed_prot: Option<Prot>,
    /// Mapping flags (`PRIVATE`, `SHARED`, `FILE`, `IMMUTABLE`, etc.).
    pub flags: MappingFlags,
    /// Owning `FileContent` handle (`Handle::INVALID` for non-file mappings).
    pub file_content: Handle<FileContent>,
    /// Starting 4 KiB file page index backing `start_va` (`0` for non-file mappings).
    pub file_page: u64,
    /// `true` if this run belongs to a `MAP_PRIVATE` file VMA that has already broken
    /// copy-on-write into a private anonymous extent (immune to file-cache `replace_extent`
    /// invalidation, still invalidated by `truncate` past EOF).
    pub is_cow_private: bool,
}

impl ActiveRun {
    #[inline]
    pub(crate) fn new(
        start_va: u64,
        slice: ExtentSlice,
        vma_prot: Prot,
        installed_prot: Option<Prot>,
        flags: MappingFlags,
    ) -> Self {
        Self::new_file(
            start_va,
            slice,
            vma_prot,
            installed_prot,
            flags,
            Handle::INVALID,
            0,
            false,
        )
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_file(
        start_va: u64,
        slice: ExtentSlice,
        vma_prot: Prot,
        installed_prot: Option<Prot>,
        flags: MappingFlags,
        file_content: Handle<FileContent>,
        file_page: u64,
        is_cow_private: bool,
    ) -> Self {
        debug_assert!(start_va.is_multiple_of(PAGE_SIZE_U64));
        debug_assert!(slice.page_count > 0);
        Self {
            start_va,
            page_count: slice.page_count,
            slice,
            vma_prot,
            installed_prot,
            flags,
            file_content,
            file_page,
            is_cow_private,
        }
    }

    #[inline]
    pub(crate) const fn byte_len(self) -> u64 {
        (self.page_count as u64) * PAGE_SIZE_U64
    }

    #[inline]
    pub(crate) const fn end_va(self) -> u64 {
        self.start_va + self.byte_len()
    }

    #[inline]
    pub(crate) const fn guest_range(self) -> GuestRange {
        GuestRange::new(self.start_va, self.byte_len())
    }

    /// Return the 1-page [`ExtentSlice`] corresponding to page-aligned `page_va` inside `self`.
    #[inline]
    pub(crate) fn slice_for_page(self, page_va: u64) -> ExtentSlice {
        debug_assert!(page_va >= self.start_va && page_va < self.end_va());
        debug_assert!(page_va.is_multiple_of(PAGE_SIZE_U64));
        let rel_page = ((page_va - self.start_va) / PAGE_SIZE_U64) as u32;
        self.slice
            .subrange(rel_page, 1)
            .expect("ActiveRun page_va in bounds")
    }

    /// Split `self` at `rel_page` (`0 < rel_page < self.page_count`) into `(left, right)`.
    #[inline]
    pub(crate) fn split_at_page(self, rel_page: u32) -> (Self, Self) {
        debug_assert!(rel_page > 0 && rel_page < self.page_count);
        let (left_slice, right_slice) = self
            .slice
            .split_at(rel_page)
            .expect("ActiveRun split_at_page in bounds");
        let mid_va = self.start_va + (rel_page as u64) * PAGE_SIZE_U64;
        let right_file_page = if self.file_content.is_valid() {
            self.file_page + (rel_page as u64)
        } else {
            0
        };
        let left = Self {
            start_va: self.start_va,
            page_count: rel_page,
            slice: left_slice,
            vma_prot: self.vma_prot,
            installed_prot: self.installed_prot,
            flags: self.flags,
            file_content: self.file_content,
            file_page: self.file_page,
            is_cow_private: self.is_cow_private,
        };
        let right = Self {
            start_va: mid_va,
            page_count: self.page_count - rel_page,
            slice: right_slice,
            vma_prot: self.vma_prot,
            installed_prot: self.installed_prot,
            flags: self.flags,
            file_content: self.file_content,
            file_page: right_file_page,
            is_cow_private: self.is_cow_private,
        };
        (left, right)
    }

    /// Returns `true` if `self` and immediately following `next` can be coalesced into one run.
    #[inline]
    pub(crate) fn can_coalesce_with(self, next: Self) -> bool {
        self.end_va() == next.start_va
            && self.slice.extent == next.slice.extent
            && self.slice.start_page.checked_add(self.slice.page_count)
                == Some(next.slice.start_page)
            && self.page_count.checked_add(next.page_count).is_some()
            && self.vma_prot == next.vma_prot
            && self.installed_prot == next.installed_prot
            && self.flags == next.flags
            && self.file_content == next.file_content
            && self.is_cow_private == next.is_cow_private
            && (!self.file_content.is_valid()
                || self.file_page.checked_add(self.page_count as u64) == Some(next.file_page))
    }
}

/// Sorted, disjoint, coalesced map of active [`ActiveRun`]s for one `AddressSpace`.
///
/// Always protected by `LockLevel::AddressSpaceActive`:
/// - Held **shared** during non-faulting resident `copy_in`/`copy_out`/`zero_user`.
/// - Held **exclusive** during fault installation, CoW breaks, `munmap`, `mprotect`, and `fork_cow`.
#[derive(Clone, Debug, Default)]
pub(crate) struct ActiveState {
    runs: Vec<ActiveRun>,
    backed_pages: u64,
    installed_pages: u64,
}

impl ActiveState {
    pub(crate) fn new() -> Self {
        Self {
            runs: Vec::new(),
            backed_pages: 0,
            installed_pages: 0,
        }
    }

    #[inline]
    pub(crate) fn runs(&self) -> &[ActiveRun] {
        &self.runs
    }

    #[inline]
    pub(crate) fn runs_mut(&mut self) -> &mut [ActiveRun] {
        &mut self.runs
    }

    #[inline]
    pub(crate) fn backed_pages(&self) -> u64 {
        self.backed_pages
    }

    #[inline]
    pub(crate) fn installed_pages(&self) -> u64 {
        self.installed_pages
    }

    /// O(log K) lookup of the [`ActiveRun`] covering `addr`.
    #[inline]
    pub(crate) fn find(&self, addr: u64) -> Option<ActiveRun> {
        let idx = self.runs.partition_point(|r| r.end_va() <= addr);
        let run = *self.runs.get(idx)?;
        if addr >= run.start_va {
            Some(run)
        } else {
            None
        }
    }

    /// Largest unbacked `[start, end)` inside `[lo, hi)` containing unbacked `addr`.
    #[inline]
    pub(crate) fn unbacked_span(&self, addr: u64, lo: u64, hi: u64) -> (u64, u64) {
        let idx = self.runs.partition_point(|r| r.end_va() <= addr);
        debug_assert!(self.runs.get(idx).is_none_or(|r| r.start_va > addr));
        let start = idx
            .checked_sub(1)
            .map_or(lo, |i| lo.max(self.runs[i].end_va()));
        let end = self.runs.get(idx).map_or(hi, |r| hi.min(r.start_va));
        (start, end)
    }

    /// Pages of contiguous backing ending exactly at `addr`, counted up to `cap`.
    pub(crate) fn backed_pages_below(&self, addr: u64, cap: u64) -> u64 {
        let mut idx = self.runs.partition_point(|r| r.end_va() <= addr);
        let (mut cursor, mut pages) = (addr, 0);
        while idx > 0 && pages < cap && self.runs[idx - 1].end_va() == cursor {
            idx -= 1;
            pages += u64::from(self.runs[idx].page_count);
            cursor = self.runs[idx].start_va;
        }
        pages
    }

    /// Pages of contiguous backing starting exactly at `addr`, counted up to `cap`.
    pub(crate) fn backed_pages_above(&self, addr: u64, cap: u64) -> u64 {
        let mut idx = self.runs.partition_point(|r| r.start_va < addr);
        let (mut cursor, mut pages) = (addr, 0);
        while pages < cap
            && let Some(run) = self.runs.get(idx)
            && run.start_va == cursor
        {
            pages += u64::from(run.page_count);
            cursor = run.end_va();
            idx += 1;
        }
        pages
    }

    /// Return the slice index range of all runs overlapping `[start_va, end_va)`.
    #[inline]
    pub(crate) fn overlapping_range(&self, start_va: u64, end_va: u64) -> Range<usize> {
        if start_va >= end_va {
            return 0..0;
        }
        let lo = self.runs.partition_point(|r| r.end_va() <= start_va);
        let hi = self.runs.partition_point(|r| r.start_va < end_va);
        if lo <= hi { lo..hi } else { lo..lo }
    }

    /// Insert a non-overlapping [`ActiveRun`], automatically coalescing with adjacent neighbors.
    pub(crate) fn insert(&mut self, run: ActiveRun) {
        debug_assert!(run.page_count > 0);
        let pages = run.page_count as u64;
        self.backed_pages += pages;
        if run.installed_prot.is_some() {
            self.installed_pages += pages;
        }

        let pos = self.runs.partition_point(|r| r.start_va < run.start_va);
        debug_assert!(pos == 0 || self.runs[pos - 1].end_va() <= run.start_va);
        debug_assert!(pos == self.runs.len() || run.end_va() <= self.runs[pos].start_va);

        let merge_left = pos > 0 && self.runs[pos - 1].can_coalesce_with(run);
        let merge_right = pos < self.runs.len() && run.can_coalesce_with(self.runs[pos]);

        match (merge_left, merge_right) {
            (true, true) => {
                let right = self.runs.remove(pos);
                let left = &mut self.runs[pos - 1];
                left.page_count += run.page_count + right.page_count;
                left.slice.page_count = left.page_count;
            }
            (true, false) => {
                let left = &mut self.runs[pos - 1];
                left.page_count += run.page_count;
                left.slice.page_count = left.page_count;
            }
            (false, true) => {
                let right = &mut self.runs[pos];
                right.start_va = run.start_va;
                right.slice.start_page = run.slice.start_page;
                right.file_page = run.file_page;
                right.page_count += run.page_count;
                right.slice.page_count = right.page_count;
            }
            (false, false) => {
                self.runs.insert(pos, run);
            }
        }
    }

    /// Split any boundary runs straddling `start_va` or `end_va` so that the returned
    /// index range covers ONLY runs wholly contained inside `[start_va, end_va)`.
    pub(crate) fn split_boundaries(&mut self, start_va: u64, end_va: u64) -> Range<usize> {
        debug_assert!(start_va.is_multiple_of(PAGE_SIZE_U64));
        debug_assert!(end_va.is_multiple_of(PAGE_SIZE_U64));
        if start_va >= end_va {
            return 0..0;
        }

        // Split run straddling `start_va`, if any.
        let left_idx = self.runs.partition_point(|r| r.end_va() <= start_va);
        if let Some(&run) = self.runs.get(left_idx)
            && run.start_va < start_va
            && run.end_va() > start_va
        {
            let rel = ((start_va - run.start_va) / PAGE_SIZE_U64) as u32;
            let (l, r) = run.split_at_page(rel);
            self.runs[left_idx] = l;
            self.runs.insert(left_idx + 1, r);
        }

        // Split run straddling `end_va`, if any.
        let right_idx = self.runs.partition_point(|r| r.end_va() <= end_va);
        if let Some(&run) = self.runs.get(right_idx)
            && run.start_va < end_va
            && run.end_va() > end_va
        {
            let rel = ((end_va - run.start_va) / PAGE_SIZE_U64) as u32;
            let (l, r) = run.split_at_page(rel);
            self.runs[right_idx] = l;
            self.runs.insert(right_idx + 1, r);
        }

        let lo = self.runs.partition_point(|r| r.end_va() <= start_va);
        let hi = self.runs.partition_point(|r| r.start_va < end_va);
        if lo <= hi { lo..hi } else { lo..lo }
    }

    /// Remove and return all sub-runs strictly within `[start_va, end_va)` (splitting
    /// boundary runs cleanly so surrounding pages stay intact).
    pub(crate) fn extract_range(&mut self, start_va: u64, end_va: u64) -> Vec<ActiveRun> {
        let range = self.split_boundaries(start_va, end_va);
        let removed: Vec<ActiveRun> = self.runs.drain(range).collect();
        for run in &removed {
            let pages = run.page_count as u64;
            self.backed_pages = self.backed_pages.saturating_sub(pages);
            if run.installed_prot.is_some() {
                self.installed_pages = self.installed_pages.saturating_sub(pages);
            }
        }
        removed
    }

    /// Remove and return all sub-runs strictly within `[start_va, end_va)` that satisfy
    /// `pred`, leaving non-matching runs in place and preserving exact page accounting.
    pub(crate) fn extract_range_matching<F>(
        &mut self,
        start_va: u64,
        end_va: u64,
        pred: F,
    ) -> Vec<ActiveRun>
    where
        F: Fn(&ActiveRun) -> bool,
    {
        let range = self.split_boundaries(start_va, end_va);
        if range.is_empty() {
            return Vec::new();
        }
        let mut removed = Vec::new();
        let mut kept = Vec::with_capacity(range.len());
        for run in self.runs.drain(range.clone()) {
            if pred(&run) {
                let pages = run.page_count as u64;
                self.backed_pages = self.backed_pages.saturating_sub(pages);
                if run.installed_prot.is_some() {
                    self.installed_pages = self.installed_pages.saturating_sub(pages);
                }
                removed.push(run);
            } else {
                kept.push(run);
            }
        }
        let kept_len = kept.len();
        if kept_len > 0 {
            self.runs.splice(range.start..range.start, kept);
            self.coalesce_around(range.start..range.start + kept_len);
        }
        removed
    }

    /// Replace `[new_run.start_va, new_run.end_va())` with `new_run`, returning any
    /// displaced sub-runs so the caller can release their `ExtentSlice` references.
    pub(crate) fn replace_range(&mut self, new_run: ActiveRun) -> Vec<ActiveRun> {
        let displaced = self.extract_range(new_run.start_va, new_run.end_va());
        self.insert(new_run);
        displaced
    }

    /// Update the `installed_prot` of the single page `page_va` (which must already be backed),
    /// splitting and coalescing runs as needed and keeping `installed_pages` exact.
    pub(crate) fn set_page_installed_prot(&mut self, page_va: u64, new_prot: Option<Prot>) {
        let end_va = page_va + PAGE_SIZE_U64;
        let range = self.split_boundaries(page_va, end_va);
        debug_assert_eq!(range.len(), 1, "expected backed page at {page_va:#x}");
        let idx = range.start;
        let run = &mut self.runs[idx];
        let was_installed = run.installed_prot.is_some();
        let now_installed = new_prot.is_some();
        run.installed_prot = new_prot;
        match (was_installed, now_installed) {
            (false, true) => self.installed_pages += 1,
            (true, false) => self.installed_pages = self.installed_pages.saturating_sub(1),
            _ => {}
        }
        self.coalesce_around(idx..idx + 1);
    }

    /// Recompute `installed_pages` after bulk protection updates (e.g. `mprotect` / `fork_cow`)
    /// and coalesce any now-mergeable adjacent runs in or bordering `range`.
    pub(crate) fn finish_bulk_update(&mut self, range: Range<usize>) {
        self.coalesce_around(range);
        self.installed_pages = self
            .runs
            .iter()
            .filter(|r| r.installed_prot.is_some())
            .map(|r| r.page_count as u64)
            .sum();
    }

    /// Coalesce adjacent runs touching or inside `range`.
    pub(crate) fn coalesce_around(&mut self, range: Range<usize>) {
        if self.runs.len() < 2 {
            return;
        }
        let start = range.start.saturating_sub(1);
        let mut i = start;
        let mut end = (range.end + 1).min(self.runs.len());
        while i + 1 < end {
            if self.runs[i].can_coalesce_with(self.runs[i + 1]) {
                let next_pages = self.runs[i + 1].page_count;
                self.runs[i].page_count += next_pages;
                self.runs[i].slice.page_count = self.runs[i].page_count;
                self.runs.remove(i + 1);
                end -= 1;
            } else {
                i += 1;
            }
        }
    }

    /// Drain all runs (used during address-space teardown).
    pub(crate) fn drain_all(&mut self) -> Vec<ActiveRun> {
        self.backed_pages = 0;
        self.installed_pages = 0;
        core::mem::take(&mut self.runs)
    }

    /// Collect all unbacked gaps inside `[start_va, end_va)` as `(gap_start_va, page_count)` pairs
    /// (used by `fork_cow` to materialize demand-zero `MAP_SHARED` ranges before sharing).
    pub(crate) fn unbacked_gaps(&self, start_va: u64, end_va: u64) -> Vec<(u64, u32)> {
        let mut gaps = Vec::new();
        let mut cursor = start_va;
        let range = self.overlapping_range(start_va, end_va);
        for run in &self.runs[range] {
            if run.start_va > cursor {
                let pages = ((run.start_va - cursor) / PAGE_SIZE_U64) as u32;
                if pages > 0 {
                    gaps.push((cursor, pages));
                }
            }
            cursor = cursor.max(run.end_va());
        }
        if cursor < end_va {
            let pages = ((end_va - cursor) / PAGE_SIZE_U64) as u32;
            if pages > 0 {
                gaps.push((cursor, pages));
            }
        }
        gaps
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_kernel_frames::ExtentId;

    fn run(start_page: u64, count: u32, ext: u64, ext_page: u32, inst: Option<Prot>) -> ActiveRun {
        ActiveRun::new(
            start_page * PAGE_SIZE_U64,
            ExtentSlice::new(ExtentId(ext), ext_page, count),
            Prot::READ.union(Prot::WRITE),
            inst,
            MappingFlags::PRIVATE.union(MappingFlags::ANONYMOUS),
        )
    }

    #[test]
    fn split_extract_coalesce_and_accounting() {
        let mut st = ActiveState::new();
        st.insert(run(0x10, 8, 1, 0, Some(Prot::READ)));
        assert_eq!(st.backed_pages(), 8);
        assert_eq!(st.installed_pages(), 8);

        // Extract middle 2 pages [0x13, 0x15)
        let mid = st.extract_range(0x13 * PAGE_SIZE_U64, 0x15 * PAGE_SIZE_U64);
        assert_eq!(mid.len(), 1);
        assert_eq!(mid[0].slice, ExtentSlice::new(ExtentId(1), 3, 2));
        assert_eq!(st.runs().len(), 2);
        assert_eq!(st.backed_pages(), 6);
        assert_eq!(st.installed_pages(), 6);

        // Re-insert identical middle run -> coalesces back to 1 run!
        st.insert(mid[0]);
        assert_eq!(st.runs().len(), 1);
        assert_eq!(st.runs()[0].page_count, 8);
        assert_eq!(st.backed_pages(), 8);
        assert_eq!(st.installed_pages(), 8);

        // Upgrade single interior page 0x14 to RW -> splits into 3 runs.
        st.set_page_installed_prot(0x14 * PAGE_SIZE_U64, Some(Prot::READ.union(Prot::WRITE)));
        assert_eq!(st.runs().len(), 3);
        assert_eq!(
            st.find(0x14 * PAGE_SIZE_U64).unwrap().installed_prot,
            Some(Prot::READ.union(Prot::WRITE))
        );
        // Restore it to READ -> coalesces back to 1 run!
        st.set_page_installed_prot(0x14 * PAGE_SIZE_U64, Some(Prot::READ));
        assert_eq!(st.runs().len(), 1);
    }
}
