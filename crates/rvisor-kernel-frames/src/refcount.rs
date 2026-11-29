//! Range-based page reference counting at 4 KiB granularity.
//!
//! Uses a sorted, coalesced range map with an inline single-run fast path
//! (`RangeMapVec`), selected after `--release` benchmarking against a `BTreeMap`
//! range map, 64-page chunked sparse per-frame arrays, and a per-frame `HashMap`
//! (see `BENCHMARKS.md`).
//!
//! Invariants maintained across every operation:
//! - Runs are strictly ordered by `start`, non-overlapping, and non-empty (`len > 0`).
//! - Every stored run has `refs >= 1` (zero-refcount pages are never stored).
//! - Adjacent runs (`a.end() == b.start`) never share the same `refs` value (always coalesced).
//! - `live_pages` equals the exact sum of `run.len` across all stored runs.
//! - Validation runs completely before any mutation, so failed operations leave
//!   the map completely unchanged.

use core::mem::size_of;

use crate::error::FrameError;

/// Contiguous half-open page range `[start, start + len)` within an extent.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct PageRange {
    pub start: u32,
    pub len: u32,
}

impl PageRange {
    #[inline]
    pub const fn new(start: u32, len: u32) -> Self {
        Self { start, len }
    }

    #[inline]
    pub const fn end(self) -> Option<u32> {
        self.start.checked_add(self.len)
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.len == 0
    }
}

/// Contiguous run of pages sharing an identical non-zero reference count.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RefRun {
    pub start: u32,
    pub len: u32,
    pub refs: u32,
}

impl RefRun {
    #[inline]
    pub const fn end(self) -> u32 {
        self.start + self.len
    }
}

/// Inline-optimized list of newly freed page subranges returned by [`RangeRefCounts::dec_range`].
///
/// The overwhelming majority of unmaps free either zero ranges or a single contiguous
/// range; storing up to one [`PageRange`] inline avoids a heap allocation on every release.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum FreedRanges {
    #[default]
    Empty,
    One(PageRange),
    Many(Vec<PageRange>),
}

impl FreedRanges {
    #[inline]
    pub fn as_slice(&self) -> &[PageRange] {
        match self {
            Self::Empty => &[],
            Self::One(r) => core::slice::from_ref(r),
            Self::Many(v) => v.as_slice(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    #[inline]
    pub fn iter(&self) -> core::slice::Iter<'_, PageRange> {
        self.as_slice().iter()
    }

    #[inline]
    fn push_coalesced(&mut self, range: PageRange) {
        if range.is_empty() {
            return;
        }
        match self {
            Self::Empty => *self = Self::One(range),
            Self::One(existing) => {
                if existing.start + existing.len == range.start {
                    existing.len += range.len;
                } else {
                    *self = Self::Many(vec![*existing, range]);
                }
            }
            Self::Many(v) => {
                if let Some(last) = v.last_mut()
                    && last.start + last.len == range.start
                {
                    last.len += range.len;
                } else {
                    v.push(range);
                }
            }
        }
    }
}

impl core::ops::Deref for FreedRanges {
    type Target = [PageRange];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl<'a> IntoIterator for &'a FreedRanges {
    type Item = &'a PageRange;
    type IntoIter = core::slice::Iter<'a, PageRange>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.as_slice().iter()
    }
}

/// Outcome of decrementing references across a page range.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DecOutcome {
    /// Total number of pages whose reference count dropped from `1` to `0`.
    pub freed_pages: u32,
    /// Disjoint, sorted subranges whose reference count dropped from `1` to `0`.
    pub freed_ranges: FreedRanges,
    /// Remaining live (referenced) pages across the entire extent after the decrement.
    pub remaining_live: u32,
}

#[derive(Clone, Debug)]
enum Storage {
    Empty,
    Single(RefRun),
    Multi(Vec<RefRun>),
}

/// Range-based reference counter for an extent of `page_count` 4 KiB pages.
#[derive(Clone, Debug)]
pub struct RangeRefCounts {
    capacity_pages: u32,
    live_pages: u32,
    storage: Storage,
}

/// Inline stack buffer for the common case where an edit touches at most 4 runs
/// (producing at most 6 runs after left/right splits), avoiding a heap allocation.
enum TempRuns {
    Inline { buf: [RefRun; 8], len: usize },
    Heap(Vec<RefRun>),
}

impl TempRuns {
    #[inline]
    fn with_capacity(cap: usize) -> Self {
        if cap <= 8 {
            Self::Inline {
                buf: [RefRun {
                    start: 0,
                    len: 0,
                    refs: 0,
                }; 8],
                len: 0,
            }
        } else {
            Self::Heap(Vec::with_capacity(cap))
        }
    }

    #[inline]
    fn push_coalesced(&mut self, run: RefRun) {
        match self {
            Self::Inline { buf, len } => {
                if *len > 0 {
                    let last = &mut buf[*len - 1];
                    if last.end() == run.start && last.refs == run.refs {
                        last.len += run.len;
                        return;
                    }
                }
                if *len < buf.len() {
                    buf[*len] = run;
                    *len += 1;
                } else {
                    let mut v = Vec::with_capacity(16);
                    v.extend_from_slice(&buf[..*len]);
                    v.push(run);
                    *self = Self::Heap(v);
                }
            }
            Self::Heap(v) => {
                if let Some(last) = v.last_mut()
                    && last.end() == run.start
                    && last.refs == run.refs
                {
                    last.len += run.len;
                    return;
                }
                v.push(run);
            }
        }
    }

    #[inline]
    fn as_slice(&self) -> &[RefRun] {
        match self {
            Self::Inline { buf, len } => &buf[..*len],
            Self::Heap(v) => v.as_slice(),
        }
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [RefRun] {
        match self {
            Self::Inline { buf, len } => &mut buf[..*len],
            Self::Heap(v) => v.as_mut_slice(),
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }
}

impl RangeRefCounts {
    /// Creates a new range reference counter for `page_count` pages, all initially at refcount `1`.
    pub fn new(page_count: u32) -> Self {
        if page_count == 0 {
            Self {
                capacity_pages: 0,
                live_pages: 0,
                storage: Storage::Empty,
            }
        } else {
            Self {
                capacity_pages: page_count,
                live_pages: page_count,
                storage: Storage::Single(RefRun {
                    start: 0,
                    len: page_count,
                    refs: 1,
                }),
            }
        }
    }

    /// Total page span of the owning extent.
    #[inline]
    pub const fn capacity_pages(&self) -> u32 {
        self.capacity_pages
    }

    /// Number of currently live (refcount >= 1) pages in this extent.
    #[inline]
    pub const fn live_pages(&self) -> u32 {
        self.live_pages
    }

    /// Returns `true` if no pages remain referenced.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.live_pages == 0
    }

    /// Number of coalesced runs currently stored.
    #[inline]
    pub fn run_count(&self) -> usize {
        match &self.storage {
            Storage::Empty => 0,
            Storage::Single(_) => 1,
            Storage::Multi(v) => v.len(),
        }
    }

    /// Exact inline + heap memory footprint in bytes (used for diagnostics and benchmarks).
    pub fn memory_bytes(&self) -> usize {
        size_of::<Self>()
            + match &self.storage {
                Storage::Empty | Storage::Single(_) => 0,
                Storage::Multi(v) => v.capacity() * size_of::<RefRun>(),
            }
    }

    /// Returns the reference count of a single page (`0` if unreferenced or out of bounds).
    #[inline]
    pub fn page_refcount(&self, page: u32) -> u32 {
        if page >= self.capacity_pages {
            return 0;
        }
        match &self.storage {
            Storage::Empty => 0,
            Storage::Single(r) => {
                if page >= r.start && page < r.end() {
                    r.refs
                } else {
                    0
                }
            }
            Storage::Multi(runs) => {
                let idx = runs.partition_point(|r| r.end() <= page);
                if let Some(r) = runs.get(idx)
                    && page >= r.start
                    && page < r.end()
                {
                    r.refs
                } else {
                    0
                }
            }
        }
    }

    /// Returns `true` if every page in `[start, start + len)` is within bounds and has `refs >= 1`.
    #[inline]
    pub fn is_range_resident(&self, start: u32, len: u32) -> bool {
        let Some(end) = start.checked_add(len) else {
            return false;
        };
        if end > self.capacity_pages {
            return false;
        }
        if len == 0 {
            return true;
        }
        match &self.storage {
            Storage::Empty => false,
            Storage::Single(r) => r.start <= start && end <= r.end(),
            Storage::Multi(runs) => {
                let mut idx = runs.partition_point(|r| r.end() <= start);
                let mut cursor = start;
                while idx < runs.len() && cursor < end {
                    let r = runs[idx];
                    if r.start > cursor {
                        return false;
                    }
                    cursor = r.end();
                    idx += 1;
                }
                cursor >= end
            }
        }
    }

    /// Returns `true` if any page in `[start, start + len)` currently has `refs > 1`.
    #[inline]
    pub fn is_range_shared(&self, start: u32, len: u32) -> bool {
        let Some(end) = start.checked_add(len) else {
            return false;
        };
        if len == 0 || start >= self.capacity_pages {
            return false;
        }
        let clamped_end = end.min(self.capacity_pages);
        match &self.storage {
            Storage::Empty => false,
            Storage::Single(r) => r.refs > 1 && r.start < clamped_end && start < r.end(),
            Storage::Multi(runs) => {
                let mut idx = runs.partition_point(|r| r.end() <= start);
                while idx < runs.len() && runs[idx].start < clamped_end {
                    if runs[idx].refs > 1 {
                        return true;
                    }
                    idx += 1;
                }
                false
            }
        }
    }

    /// Increments the reference count by 1 for every page in `[start, start + len)`.
    ///
    /// Fails atomically (leaving state untouched) if the range is out of bounds,
    /// contains any non-resident page (`refs == 0`), or would overflow `u32::MAX`.
    pub fn inc_range(&mut self, start: u32, len: u32) -> Result<(), FrameError> {
        let end = self.validate_bounds(start, len)?;
        if len == 0 {
            return Ok(());
        }

        // Fast path: whole-run match on inline Single storage (e.g. fork of an unfragmented extent).
        if let Storage::Single(r) = &mut self.storage {
            if r.start > start || end > r.end() {
                return Err(FrameError::NotResident);
            }
            let new_refs = r.refs.checked_add(1).ok_or(FrameError::RefcountOverflow)?;
            if r.start == start && r.len == len {
                r.refs = new_refs;
                return Ok(());
            }
            // Split the single run directly into 2 or 3 runs.
            let orig = *r;
            let mut v = Vec::with_capacity(4);
            if orig.start < start {
                v.push(RefRun {
                    start: orig.start,
                    len: start - orig.start,
                    refs: orig.refs,
                });
            }
            v.push(RefRun {
                start,
                len,
                refs: new_refs,
            });
            if end < orig.end() {
                v.push(RefRun {
                    start: end,
                    len: orig.end() - end,
                    refs: orig.refs,
                });
            }
            self.storage = Storage::Multi(v);
            return Ok(());
        }

        match &mut self.storage {
            Storage::Empty => Err(FrameError::NotResident),
            Storage::Single(_) => unreachable!(),
            Storage::Multi(runs) => {
                // Validate residency and overflow across all overlapping runs BEFORE mutating.
                let (idx, end_idx) = Self::validate_overlapping(runs, start, end, true)?;
                Self::apply_delta_multi(runs, idx, end_idx, start, end, 1, None);
                self.normalize();
                Ok(())
            }
        }
    }

    /// Decrements the reference count by 1 for every page in `[start, start + len)`.
    ///
    /// Fails atomically (leaving state untouched) if the range is out of bounds
    /// or contains any non-resident page (`refs == 0`).
    ///
    /// Returns the newly-freed subranges (pages transitioning `1 -> 0`) and counts.
    pub fn dec_range(&mut self, start: u32, len: u32) -> Result<DecOutcome, FrameError> {
        let end = self.validate_bounds(start, len)?;
        if len == 0 {
            return Ok(DecOutcome {
                freed_pages: 0,
                freed_ranges: FreedRanges::Empty,
                remaining_live: self.live_pages,
            });
        }

        // Fast paths on inline Single storage (zero heap allocation for whole-run or prefix/suffix trim).
        if let Storage::Single(r) = &mut self.storage {
            if r.start > start || end > r.end() {
                return Err(FrameError::NotResident);
            }
            let orig = *r;
            let new_refs = orig.refs - 1;

            // Exact whole-run decrement.
            if orig.start == start && orig.len == len {
                if new_refs == 0 {
                    self.storage = Storage::Empty;
                    self.live_pages = 0;
                    return Ok(DecOutcome {
                        freed_pages: len,
                        freed_ranges: FreedRanges::One(PageRange::new(start, len)),
                        remaining_live: 0,
                    });
                }
                r.refs = new_refs;
                return Ok(DecOutcome {
                    freed_pages: 0,
                    freed_ranges: FreedRanges::Empty,
                    remaining_live: self.live_pages,
                });
            }

            // Prefix or suffix trim when refs == 1 (stays Single with zero heap allocation).
            if new_refs == 0 {
                if start == orig.start {
                    r.start = end;
                    r.len = orig.end() - end;
                    self.live_pages -= len;
                    return Ok(DecOutcome {
                        freed_pages: len,
                        freed_ranges: FreedRanges::One(PageRange::new(start, len)),
                        remaining_live: self.live_pages,
                    });
                }
                if end == orig.end() {
                    r.len = start - orig.start;
                    self.live_pages -= len;
                    return Ok(DecOutcome {
                        freed_pages: len,
                        freed_ranges: FreedRanges::One(PageRange::new(start, len)),
                        remaining_live: self.live_pages,
                    });
                }
                // Interior hole splits 1 run into 2 runs.
                let v = vec![
                    RefRun {
                        start: orig.start,
                        len: start - orig.start,
                        refs: 1,
                    },
                    RefRun {
                        start: end,
                        len: orig.end() - end,
                        refs: 1,
                    },
                ];
                self.storage = Storage::Multi(v);
                self.live_pages -= len;
                return Ok(DecOutcome {
                    freed_pages: len,
                    freed_ranges: FreedRanges::One(PageRange::new(start, len)),
                    remaining_live: self.live_pages,
                });
            }

            // Partial decrement with new_refs >= 1 splits Single into 2 or 3 runs.
            let mut v = Vec::with_capacity(4);
            if orig.start < start {
                v.push(RefRun {
                    start: orig.start,
                    len: start - orig.start,
                    refs: orig.refs,
                });
            }
            v.push(RefRun {
                start,
                len,
                refs: new_refs,
            });
            if end < orig.end() {
                v.push(RefRun {
                    start: end,
                    len: orig.end() - end,
                    refs: orig.refs,
                });
            }
            self.storage = Storage::Multi(v);
            return Ok(DecOutcome {
                freed_pages: 0,
                freed_ranges: FreedRanges::Empty,
                remaining_live: self.live_pages,
            });
        }

        match &mut self.storage {
            Storage::Empty => Err(FrameError::NotResident),
            Storage::Single(_) => unreachable!(),
            Storage::Multi(runs) => {
                let (idx, end_idx) = Self::validate_overlapping(runs, start, end, false)?;
                let mut freed_ranges = FreedRanges::Empty;
                let freed_pages = Self::apply_delta_multi(
                    runs,
                    idx,
                    end_idx,
                    start,
                    end,
                    -1,
                    Some(&mut freed_ranges),
                );
                self.live_pages -= freed_pages;
                self.normalize();
                Ok(DecOutcome {
                    freed_pages,
                    freed_ranges,
                    remaining_live: self.live_pages,
                })
            }
        }
    }

    /// Iterates over all live runs in ascending page order.
    pub fn runs(&self) -> &[RefRun] {
        match &self.storage {
            Storage::Empty => &[],
            Storage::Single(r) => core::slice::from_ref(r),
            Storage::Multi(v) => v.as_slice(),
        }
    }

    #[inline]
    fn validate_bounds(&self, start: u32, len: u32) -> Result<u32, FrameError> {
        let end = start.checked_add(len).ok_or(FrameError::OutOfBounds)?;
        if end > self.capacity_pages {
            return Err(FrameError::OutOfBounds);
        }
        Ok(end)
    }

    /// Validates that `[start, end)` is completely covered by runs in `runs` (no gaps),
    /// and if `check_inc_overflow` is true, checks no overlapping run is at `u32::MAX`.
    /// Returns `(first_overlapping_idx, one_past_last_overlapping_idx)`.
    fn validate_overlapping(
        runs: &[RefRun],
        start: u32,
        end: u32,
        check_inc_overflow: bool,
    ) -> Result<(usize, usize), FrameError> {
        let idx = runs.partition_point(|r| r.end() <= start);
        let mut cursor = start;
        let mut cur = idx;
        while cur < runs.len() && cursor < end {
            let r = runs[cur];
            if r.start > cursor {
                return Err(FrameError::NotResident);
            }
            if check_inc_overflow && r.refs == u32::MAX {
                return Err(FrameError::RefcountOverflow);
            }
            cursor = r.end();
            cur += 1;
        }
        if cursor < end {
            return Err(FrameError::NotResident);
        }
        Ok((idx, cur))
    }

    fn apply_delta_multi(
        runs: &mut Vec<RefRun>,
        idx: usize,
        end_idx: usize,
        start: u32,
        end: u32,
        delta: i32,
        mut freed_out: Option<&mut FreedRanges>,
    ) -> u32 {
        // Fast path: exact match on a single run (no splits, no temp buffer).
        if end_idx == idx + 1 && runs[idx].start == start && runs[idx].end() == end {
            let new_refs = (runs[idx].refs as i64 + delta as i64) as u32;
            if new_refs == 0 {
                let len = runs[idx].len;
                runs.remove(idx);
                if let Some(out) = freed_out {
                    out.push_coalesced(PageRange::new(start, len));
                }
                return len;
            }
            runs[idx].refs = new_refs;
            // Coalesce with right neighbor first, then left neighbor.
            if idx + 1 < runs.len()
                && runs[idx].end() == runs[idx + 1].start
                && runs[idx].refs == runs[idx + 1].refs
            {
                runs[idx].len += runs[idx + 1].len;
                runs.remove(idx + 1);
            }
            if idx > 0
                && runs[idx - 1].end() == runs[idx].start
                && runs[idx - 1].refs == runs[idx].refs
            {
                runs[idx - 1].len += runs[idx].len;
                runs.remove(idx);
            }
            return 0;
        }

        let mut replacement = TempRuns::with_capacity((end_idx - idx) + 2);
        let mut freed = 0u32;

        for run in &runs[idx..end_idx] {
            let r_start = run.start;
            let r_end = run.end();
            if r_start < start {
                replacement.push_coalesced(RefRun {
                    start: r_start,
                    len: start - r_start,
                    refs: run.refs,
                });
            }
            let ov_start = r_start.max(start);
            let ov_end = r_end.min(end);
            let ov_len = ov_end - ov_start;
            let new_refs = (run.refs as i64 + delta as i64) as u32;
            if new_refs == 0 {
                freed += ov_len;
                if let Some(out) = freed_out.as_deref_mut() {
                    out.push_coalesced(PageRange::new(ov_start, ov_len));
                }
            } else {
                replacement.push_coalesced(RefRun {
                    start: ov_start,
                    len: ov_len,
                    refs: new_refs,
                });
            }
            if r_end > end {
                replacement.push_coalesced(RefRun {
                    start: end,
                    len: r_end - end,
                    refs: run.refs,
                });
            }
        }

        // Coalesce left boundary if replacement's first run touches runs[idx - 1] with same refs.
        let splice_start = if idx > 0 && !replacement.is_empty() {
            let first = replacement.as_slice()[0];
            if runs[idx - 1].end() == first.start && runs[idx - 1].refs == first.refs {
                let first_mut = &mut replacement.as_mut_slice()[0];
                first_mut.start = runs[idx - 1].start;
                first_mut.len += runs[idx - 1].len;
                idx - 1
            } else {
                idx
            }
        } else {
            idx
        };

        // Coalesce right boundary if replacement's last run touches runs[end_idx] with same refs.
        let splice_end = if end_idx < runs.len() && !replacement.is_empty() {
            let last = *replacement.as_slice().last().unwrap();
            if last.end() == runs[end_idx].start && last.refs == runs[end_idx].refs {
                let slice = replacement.as_mut_slice();
                slice.last_mut().unwrap().len += runs[end_idx].len;
                end_idx + 1
            } else {
                end_idx
            }
        } else {
            end_idx
        };

        runs.splice(
            splice_start..splice_end,
            replacement.as_slice().iter().copied(),
        );
        freed
    }

    #[inline]
    fn normalize(&mut self) {
        if let Storage::Multi(v) = &mut self.storage {
            if v.is_empty() {
                self.storage = Storage::Empty;
            } else if v.len() == 1 {
                let r = v[0];
                self.storage = Storage::Single(r);
            } else if v.capacity() > 32 && v.len() * 4 <= v.capacity() {
                v.shrink_to(v.len() * 2);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_invariants(rc: &RangeRefCounts, model: &[u32]) {
        assert_eq!(rc.capacity_pages() as usize, model.len());
        let expected_live = model.iter().filter(|&&c| c > 0).count() as u32;
        assert_eq!(rc.live_pages(), expected_live);
        assert_eq!(rc.is_empty(), expected_live == 0);

        let runs = rc.runs();
        for w in runs.windows(2) {
            assert!(w[0].len > 0 && w[1].len > 0);
            assert!(w[0].refs > 0 && w[1].refs > 0);
            assert!(w[0].end() <= w[1].start, "overlapping or unsorted runs");
            if w[0].end() == w[1].start {
                assert_ne!(
                    w[0].refs, w[1].refs,
                    "adjacent runs with identical refcount were not coalesced"
                );
            }
        }
        if let Some(first) = runs.first() {
            assert!(first.len > 0 && first.refs > 0);
        }

        for (p, &expected) in model.iter().enumerate() {
            assert_eq!(rc.page_refcount(p as u32), expected, "mismatch at page {p}");
        }
    }

    #[test]
    fn differential_model_fuzz_random_splits_merges_and_errors() {
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next_u32 = || -> u32 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 16) as u32
        };

        for &pages in &[1u32, 2, 7, 16, 64, 128] {
            let mut rc = RangeRefCounts::new(pages);
            let mut model = vec![1u32; pages as usize];
            assert_invariants(&rc, &model);

            for _ in 0..800 {
                let op = next_u32() % 5;
                let start = next_u32() % (pages + 2);
                let len = next_u32() % (pages + 2);
                let end_ok = start.checked_add(len).is_some_and(|e| e <= pages);

                match op {
                    0 | 1 => {
                        // inc_range
                        let res = rc.inc_range(start, len);
                        if !end_ok {
                            assert_eq!(res, Err(FrameError::OutOfBounds));
                        } else {
                            let all_live = model[start as usize..(start + len) as usize]
                                .iter()
                                .all(|&c| c > 0);
                            if !all_live {
                                assert_eq!(res, Err(FrameError::NotResident));
                            } else {
                                assert_eq!(res, Ok(()));
                                for c in &mut model[start as usize..(start + len) as usize] {
                                    *c += 1;
                                }
                            }
                        }
                    }
                    2 | 3 => {
                        // dec_range
                        let res = rc.dec_range(start, len);
                        if !end_ok {
                            assert_eq!(res, Err(FrameError::OutOfBounds));
                        } else {
                            let all_live = model[start as usize..(start + len) as usize]
                                .iter()
                                .all(|&c| c > 0);
                            if !all_live {
                                assert_eq!(res, Err(FrameError::NotResident));
                            } else {
                                let outcome = res.unwrap();
                                let mut expected_freed = 0u32;
                                let mut expected_ranges: Vec<PageRange> = Vec::new();
                                for p in start..(start + len) {
                                    model[p as usize] -= 1;
                                    if model[p as usize] == 0 {
                                        expected_freed += 1;
                                        if let Some(last) = expected_ranges.last_mut()
                                            && last.start + last.len == p
                                        {
                                            last.len += 1;
                                        } else {
                                            expected_ranges.push(PageRange::new(p, 1));
                                        }
                                    }
                                }
                                assert_eq!(outcome.freed_pages, expected_freed);
                                assert_eq!(
                                    outcome.freed_ranges.as_slice(),
                                    expected_ranges.as_slice()
                                );
                            }
                        }
                    }
                    _ => {
                        // query residency and sharing
                        let expected_res = end_ok
                            && model[start as usize..(start + len) as usize]
                                .iter()
                                .all(|&c| c > 0);
                        assert_eq!(rc.is_range_resident(start, len), expected_res);

                        let expected_shared = start.checked_add(len).is_some()
                            && start < pages
                            && model[start as usize..(start + len).min(pages) as usize]
                                .iter()
                                .any(|&c| c > 1);
                        assert_eq!(rc.is_range_shared(start, len), expected_shared);
                    }
                }
                assert_invariants(&rc, &model);
            }

            // Release all remaining live references until completely empty.
            for p in 0..pages {
                while model[p as usize] > 0 {
                    let outcome = rc.dec_range(p, 1).unwrap();
                    model[p as usize] -= 1;
                    assert_eq!(outcome.freed_pages, u32::from(model[p as usize] == 0));
                }
            }
            assert!(rc.is_empty());
            assert_eq!(rc.run_count(), 0);
            assert_invariants(&rc, &model);
        }
    }

    #[test]
    fn refcount_overflow_and_atomic_rollback() {
        let mut rc = RangeRefCounts {
            capacity_pages: 4,
            live_pages: 4,
            storage: Storage::Multi(vec![
                RefRun {
                    start: 0,
                    len: 2,
                    refs: 1,
                },
                RefRun {
                    start: 2,
                    len: 2,
                    refs: u32::MAX,
                },
            ]),
        };

        // Must fail atomically without incrementing pages 0..2.
        assert_eq!(rc.inc_range(0, 4), Err(FrameError::RefcountOverflow));
        assert_eq!(rc.page_refcount(0), 1);
        assert_eq!(rc.page_refcount(1), 1);
        assert_eq!(rc.page_refcount(2), u32::MAX);
        assert_eq!(rc.page_refcount(3), u32::MAX);
    }

    #[test]
    fn partial_unmap_16_mib_collapses_back_to_single_inline_run() {
        let mut rc = RangeRefCounts::new(4096);
        rc.inc_range(0, 4096).unwrap();
        assert_eq!(rc.run_count(), 1);

        // Both holders release all pages except page 2048.
        let o1 = rc.dec_range(0, 2048).unwrap();
        let o2 = rc.dec_range(2049, 2047).unwrap();
        assert_eq!(o1.freed_pages, 0);
        assert_eq!(o2.freed_pages, 0);
        assert_eq!(rc.live_pages(), 4096);

        let o3 = rc.dec_range(0, 2048).unwrap();
        let o4 = rc.dec_range(2049, 2047).unwrap();
        assert_eq!(o3.freed_pages, 2048);
        assert_eq!(o3.freed_ranges.as_slice(), &[PageRange::new(0, 2048)]);
        assert_eq!(o4.freed_pages, 2047);
        assert_eq!(o4.freed_ranges.as_slice(), &[PageRange::new(2049, 2047)]);

        assert_eq!(rc.live_pages(), 1);
        assert_eq!(rc.run_count(), 1);
        assert_eq!(rc.memory_bytes(), size_of::<RangeRefCounts>());
        assert_eq!(rc.page_refcount(2048), 2);
        assert_eq!(rc.page_refcount(2047), 0);
        assert_eq!(rc.page_refcount(2049), 0);
    }
}
