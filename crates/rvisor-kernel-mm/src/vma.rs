#![forbid(unsafe_code)]

//! Derived sorted-vector VMA index and Rule H2 layout validation.
//!
//! Selected as `SortedVec` over `BTreeMap` and intrusive `TableListScan` based on
//! `--release` measurements across `N = 16..1024` VMAs (see `BENCHMARKS.md`).
//! Canonical persistent VMA rows live in `Table<Mapping>`; [`VmaIndex`] mirrors
//! them under `LockLevel::AddressSpaceMapping` and provides O(log N) lookups plus
//! O(1) neighbor handles for maintaining the persistent intrusive list.

use core::ops::Range;
use std::sync::Arc;

use rvisor_kernel_arch::AddressSpaceLayout;
use rvisor_kernel_core::kind::{FileContent, Mapping};
use rvisor_kernel_core::{GuestRange, Prot};
use rvisor_kernel_table::Handle;

use crate::error::MmError;
use crate::types::{
    MappingFlags, MappingKind, MappingRow, NamedVmaInfo, VmaInfo, VmaOrigin, align_up,
};

/// Compact VMA index entry mirroring a canonical [`MappingRow`] in `Table<Mapping>`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct VmaEntry {
    pub start: u64,
    pub end: u64,
    pub handle: Handle<Mapping>,
    pub file_content: Handle<FileContent>,
    pub file_offset: u64,
    pub prot: Prot,
    pub kind: MappingKind,
    pub flags: MappingFlags,
}

impl VmaEntry {
    #[cfg(test)]
    #[inline]
    pub(crate) const fn new(
        start: u64,
        end: u64,
        handle: Handle<Mapping>,
        prot: Prot,
        kind: MappingKind,
        flags: MappingFlags,
    ) -> Self {
        Self {
            start,
            end,
            handle,
            file_content: Handle::INVALID,
            file_offset: 0,
            prot,
            kind,
            flags,
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(crate) const fn new_file(
        start: u64,
        end: u64,
        handle: Handle<Mapping>,
        prot: Prot,
        kind: MappingKind,
        flags: MappingFlags,
        file_content: Handle<FileContent>,
        file_offset: u64,
    ) -> Self {
        Self {
            start,
            end,
            handle,
            file_content,
            file_offset,
            prot,
            kind,
            flags,
        }
    }

    #[inline]
    pub(crate) const fn len(self) -> u64 {
        self.end - self.start
    }

    #[inline]
    pub(crate) const fn is_file_backed(self) -> bool {
        self.file_content.is_valid()
    }

    #[inline]
    pub(crate) const fn file_offset_at(self, va: u64) -> u64 {
        if self.file_content.is_valid() {
            self.file_offset + (va - self.start)
        } else {
            0
        }
    }

    /// Return a trimmed/split sub-VMA covering `[new_start, new_end)` with `new_handle`,
    /// automatically advancing `file_offset` by `new_start - self.start` for file/device/ELF VMAs.
    #[inline]
    pub(crate) const fn trimmed(
        self,
        new_start: u64,
        new_end: u64,
        new_handle: Handle<Mapping>,
    ) -> Self {
        let has_offset = self.file_content.is_valid()
            || matches!(self.kind, MappingKind::Device | MappingKind::ElfLoad);
        let new_file_offset = if has_offset {
            self.file_offset + (new_start - self.start)
        } else {
            0
        };
        Self {
            start: new_start,
            end: new_end,
            handle: new_handle,
            file_content: self.file_content,
            file_offset: new_file_offset,
            prot: self.prot,
            kind: self.kind,
            flags: self.flags,
        }
    }

    #[inline]
    pub(crate) const fn to_row(self) -> MappingRow {
        if self.file_content.is_valid() {
            MappingRow::new_file(
                self.start,
                self.len(),
                self.prot,
                self.flags,
                self.file_content,
                self.file_offset,
            )
        } else if self.file_offset != 0 {
            MappingRow::new_with_offset(
                self.start,
                self.len(),
                self.prot,
                self.kind,
                self.flags,
                self.file_offset,
            )
        } else {
            MappingRow::new(self.start, self.len(), self.prot, self.kind, self.flags)
        }
    }

    #[inline]
    pub(crate) const fn to_info(self) -> VmaInfo {
        VmaInfo {
            start: self.start,
            end: self.end,
            prot: self.prot,
            kind: self.kind,
            flags: self.flags,
            file_content: self.file_content,
            file_offset: self.file_offset,
        }
    }
}

/// Per-address-space sorted, disjoint VMA index guarded by `LockLevel::AddressSpaceMapping`.
#[derive(Clone, Debug, Default)]
pub(crate) struct VmaIndex {
    entries: Vec<VmaEntry>,
    origins: Vec<Option<Arc<VmaOrigin>>>,
}

impl VmaIndex {
    pub(crate) fn new() -> Self {
        Self {
            entries: Vec::new(),
            origins: Vec::new(),
        }
    }

    #[inline]
    pub(crate) fn entries(&self) -> &[VmaEntry] {
        &self.entries
    }

    #[inline]
    pub(crate) fn origin_at(&self, idx: usize) -> Option<&Arc<VmaOrigin>> {
        self.origins[idx].as_ref()
    }

    #[inline]
    pub(crate) fn entries_with_origins(
        &self,
    ) -> impl Iterator<Item = (VmaEntry, Option<&Arc<VmaOrigin>>)> {
        debug_assert_eq!(self.entries.len(), self.origins.len());
        self.entries
            .iter()
            .copied()
            .zip(self.origins.iter().map(Option::as_ref))
    }

    /// O(log N) lookup of the VMA containing `addr`.
    #[inline]
    pub(crate) fn lookup(&self, addr: u64) -> Option<VmaEntry> {
        let idx = self.entries.partition_point(|e| e.end <= addr);
        let entry = *self.entries.get(idx)?;
        if addr >= entry.start {
            Some(entry)
        } else {
            None
        }
    }

    /// Return the index of the VMA whose `end == addr`, if any (used for `brk` extension).
    #[inline]
    pub(crate) fn index_ending_at(&self, addr: u64) -> Option<usize> {
        let idx = self.entries.partition_point(|e| e.end < addr);
        let entry = self.entries.get(idx)?;
        if entry.end == addr { Some(idx) } else { None }
    }

    /// Return the slice index range of all VMAs overlapping `[start, end)`.
    #[inline]
    pub(crate) fn overlapping_range(&self, start: u64, end: u64) -> Range<usize> {
        if start >= end {
            return 0..0;
        }
        let lo = self.entries.partition_point(|e| e.end <= start);
        let hi = self.entries.partition_point(|e| e.start < end);
        if lo <= hi { lo..hi } else { lo..lo }
    }

    /// Returns `true` if any existing VMA overlaps `[start, end)`.
    #[inline]
    pub(crate) fn overlaps_any(&self, start: u64, end: u64) -> bool {
        !self.overlapping_range(start, end).is_empty()
    }

    /// Returns `true` if any overlapping VMA in `[start, end)` carries [`MappingFlags::IMMUTABLE`].
    #[inline]
    pub(crate) fn overlaps_immutable(&self, start: u64, end: u64) -> bool {
        let range = self.overlapping_range(start, end);
        self.entries[range].iter().any(|e| e.flags.is_immutable())
    }

    /// Returns `true` if `[start, end)` is completely covered by contiguous VMAs with no holes.
    pub(crate) fn is_fully_covered(&self, start: u64, end: u64) -> bool {
        if start >= end {
            return true;
        }
        let mut idx = self.entries.partition_point(|e| e.end <= start);
        let mut cursor = start;
        while idx < self.entries.len() && cursor < end {
            let e = self.entries[idx];
            if e.start > cursor {
                return false;
            }
            cursor = e.end;
            idx += 1;
        }
        cursor >= end
    }

    /// Returns the sorted insertion position for a non-overlapping VMA starting at `start`.
    #[inline]
    pub(crate) fn insert_pos(&self, start: u64) -> usize {
        self.entries.partition_point(|e| e.start < start)
    }

    /// Insert a non-overlapping VMA entry at sorted position `pos`.
    pub(crate) fn insert_at(
        &mut self,
        pos: usize,
        entry: VmaEntry,
        origin: Option<Arc<VmaOrigin>>,
    ) {
        debug_assert!(entry.start < entry.end);
        debug_assert!(pos == 0 || self.entries[pos - 1].end <= entry.start);
        debug_assert!(pos == self.entries.len() || entry.end <= self.entries[pos].start);
        debug_assert_eq!(self.entries.len(), self.origins.len());
        self.entries.insert(pos, entry);
        self.origins.insert(pos, origin);
    }

    /// Remove a single entry at `pos`.
    pub(crate) fn remove_at(&mut self, pos: usize) {
        debug_assert_eq!(self.entries.len(), self.origins.len());
        self.entries.remove(pos);
        self.origins.remove(pos);
    }

    /// Replace entry at `pos` with a left/right split sharing the original's origin.
    pub(crate) fn replace_with_split(&mut self, pos: usize, left: VmaEntry, right: VmaEntry) {
        debug_assert_eq!(self.entries.len(), self.origins.len());
        let shared_origin = self.origins[pos].clone();
        self.entries[pos] = left;
        self.entries.insert(pos + 1, right);
        self.origins.insert(pos + 1, shared_origin);
    }

    /// Replace `range` of entries with `(entry, origin)` pairs.
    pub(crate) fn splice_range(
        &mut self,
        range: Range<usize>,
        replacement: Vec<(VmaEntry, Option<Arc<VmaOrigin>>)>,
    ) {
        debug_assert_eq!(self.entries.len(), self.origins.len());
        let mut new_entries = Vec::with_capacity(replacement.len());
        let mut new_origins = Vec::with_capacity(replacement.len());
        for (e, o) in replacement {
            new_entries.push(e);
            new_origins.push(o);
        }
        self.entries.splice(range.clone(), new_entries);
        self.origins.splice(range, new_origins);
    }

    /// Extend the end address of the entry at `pos` (used for `brk`).
    pub(crate) fn set_end(&mut self, pos: usize, new_end: u64) -> (Handle<Mapping>, MappingRow) {
        let e = &mut self.entries[pos];
        e.end = new_end;
        (e.handle, e.to_row())
    }

    /// Update `prot` on every entry strictly within `[start, end)`.
    pub(crate) fn set_prot_in_range(
        &mut self,
        start: u64,
        end: u64,
        new_prot: Prot,
    ) -> Vec<VmaEntry> {
        let r = self.overlapping_range(start, end);
        let mut out = Vec::with_capacity(r.len());
        for entry in &mut self.entries[r] {
            debug_assert!(entry.start >= start && entry.end <= end);
            entry.prot = new_prot;
            out.push(*entry);
        }
        out
    }

    /// Set or clear [`MappingFlags::DONTFORK`] on every entry strictly within `[start, end)`.
    pub(crate) fn set_dontfork_in_range(
        &mut self,
        start: u64,
        end: u64,
        dontfork: bool,
    ) -> Vec<VmaEntry> {
        let r = self.overlapping_range(start, end);
        let mut out = Vec::with_capacity(r.len());
        for entry in &mut self.entries[r] {
            debug_assert!(entry.start >= start && entry.end <= end);
            entry.flags = if dontfork {
                entry.flags.union(MappingFlags::DONTFORK)
            } else {
                entry.flags.without(MappingFlags::DONTFORK)
            };
            out.push(*entry);
        }
        out
    }

    /// Attach `origin` to the VMA matching exact `[start, end)` (snapshot restore),
    /// recording any additive `offset_bias` needed when the restored backing starts at a
    /// smaller offset than `saved_file_offset` (e.g. a lazy private snapshot backing at 0).
    pub(crate) fn set_origin_exact(
        &mut self,
        start: u64,
        end: u64,
        saved_file_offset: u64,
        origin: Arc<VmaOrigin>,
    ) -> bool {
        let pos = self.entries.partition_point(|e| e.start < start);
        if let Some(e) = self.entries.get(pos)
            && e.start == start
            && e.end == end
        {
            let bias = saved_file_offset.saturating_sub(e.file_offset);
            let origin = if bias != 0 && origin.offset_bias != bias {
                let mut adjusted = (*origin).clone();
                adjusted.offset_bias = bias;
                Arc::new(adjusted)
            } else {
                origin
            };
            self.origins[pos] = Some(origin);
            return true;
        }
        false
    }

    /// Find the highest free gap of at least `len` bytes inside `[floor, ceiling)`.
    pub(crate) fn find_top_down_gap(&self, ceiling: u64, floor: u64, len: u64) -> Option<u64> {
        if len == 0 {
            return None;
        }
        let min_end = floor.checked_add(len)?;
        if ceiling < min_end {
            return None;
        }

        let mut idx = self.entries.partition_point(|e| e.start < ceiling);
        let mut candidate_end = ceiling;
        while idx > 0 {
            idx -= 1;
            let e = self.entries[idx];
            if e.end <= candidate_end && candidate_end - e.end >= len {
                return Some(candidate_end - len);
            }
            candidate_end = candidate_end.min(e.start);
            if candidate_end < min_end {
                return None;
            }
        }

        if candidate_end >= min_end {
            Some(candidate_end - len)
        } else {
            None
        }
    }

    /// Snapshot all VMAs in ascending virtual-address order.
    pub(crate) fn to_infos(&self) -> Vec<VmaInfo> {
        self.entries.iter().map(|e| e.to_info()).collect()
    }

    /// Snapshot all VMAs together with their optional origins in ascending virtual-address order.
    pub(crate) fn to_named_infos(&self) -> Vec<NamedVmaInfo> {
        debug_assert_eq!(self.entries.len(), self.origins.len());
        self.entries
            .iter()
            .zip(self.origins.iter())
            .map(|(e, o)| NamedVmaInfo {
                vma: e.to_info(),
                origin: o.clone(),
            })
            .collect()
    }

    /// Drain all entries (used during address-space teardown).
    pub(crate) fn drain_all(&mut self) -> Vec<VmaEntry> {
        self.origins.clear();
        core::mem::take(&mut self.entries)
    }
}

/// Validate a non-empty, page-aligned guest length and round it up to `layout.page_size`.
#[inline]
pub(crate) fn validate_and_align_len(
    layout: &AddressSpaceLayout,
    len: u64,
) -> Result<u64, MmError> {
    if len == 0 {
        return Err(MmError::InvalidArgument);
    }
    align_up(len, layout.page_size).ok_or(MmError::OutOfMemory)
}

/// Validate that `[addr, align_up(len))` is page-aligned at `addr`, non-empty,
/// does not overflow, lies strictly inside `layout.user_mappable`, and does not
/// overlap `low_reserved`, `vdso_reserved`, or `stub_reserved` (Rule H2).
pub(crate) fn validate_user_range(
    layout: &AddressSpaceLayout,
    addr: u64,
    len: u64,
) -> Result<GuestRange, MmError> {
    if len == 0 || !addr.is_multiple_of(layout.page_size) {
        return Err(MmError::InvalidArgument);
    }
    let aligned_len = align_up(len, layout.page_size).ok_or(MmError::RuleH2Violation)?;
    let Some(_end) = addr.checked_add(aligned_len) else {
        return Err(MmError::RuleH2Violation);
    };
    if layout.overlaps_reserved(addr, aligned_len) || !layout.is_user_mappable(addr, aligned_len) {
        return Err(MmError::RuleH2Violation);
    }
    Ok(GuestRange::new(addr, aligned_len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_kernel_arch::arm64::ARM64_LAYOUT;

    fn make_entry(start: u64, len: u64, idx: u32) -> VmaEntry {
        VmaEntry::new(
            start,
            start + len,
            Handle::from_raw_parts(idx, 1),
            Prot::READ.union(Prot::WRITE),
            MappingKind::Anonymous,
            MappingFlags::PRIVATE.union(MappingFlags::ANONYMOUS),
        )
    }

    #[test]
    fn vma_index_lookup_coverage_and_top_down_gaps() {
        let mut idx = VmaIndex::new();
        let e1 = make_entry(0x10_0000, 0x4000, 1);
        let e2 = make_entry(0x10_4000, 0x2000, 2);
        let e3 = make_entry(0x11_0000, 0x4000, 3);
        for e in [e3, e1, e2] {
            let p = idx.insert_pos(e.start);
            idx.insert_at(p, e, None);
        }

        assert_eq!(idx.lookup(0x10_0000), Some(e1));
        assert_eq!(idx.lookup(0x10_3FFF), Some(e1));
        assert_eq!(idx.lookup(0x10_4000), Some(e2));
        assert_eq!(idx.lookup(0x10_6000), None);
        assert_eq!(idx.lookup(0x11_0000), Some(e3));

        assert!(idx.is_fully_covered(0x10_0000, 0x10_6000));
        assert!(!idx.is_fully_covered(0x10_0000, 0x10_7000));
        assert!(!idx.is_fully_covered(0x10_5000, 0x11_1000));

        // Top-down gap below 0x11_2000 (straddling e3!) of 0x4000 bytes must land at [0x10_C000, 0x11_0000).
        assert_eq!(
            idx.find_top_down_gap(0x11_2000, 0x1_0000, 0x4000),
            Some(0x10_C000)
        );
        // Request larger than [0x10_6000, 0x11_0000) (0xA000 bytes) skips down below e1.
        assert_eq!(
            idx.find_top_down_gap(0x11_0000, 0x1_0000, 0xB000),
            Some(0x0F_5000)
        );
    }

    #[test]
    fn rule_h2_rejects_all_reserved_holes_and_overflow() {
        let l = ARM64_LAYOUT;
        assert_eq!(
            validate_user_range(&l, 0, 4096),
            Err(MmError::RuleH2Violation)
        );
        assert_eq!(
            validate_user_range(&l, l.low_reserved.end - 4096, 8192),
            Err(MmError::RuleH2Violation)
        );
        assert_eq!(
            validate_user_range(&l, l.sigreturn_trampoline_page, 4096),
            Err(MmError::RuleH2Violation)
        );
        assert_eq!(
            validate_user_range(&l, l.vdso_reserved.start - 4096, 8192),
            Err(MmError::RuleH2Violation)
        );
        assert_eq!(
            validate_user_range(&l, l.stub_reserved.start, 4096),
            Err(MmError::RuleH2Violation)
        );
        assert_eq!(
            validate_user_range(&l, u64::MAX - 4095, 8192),
            Err(MmError::RuleH2Violation)
        );
        assert_eq!(
            validate_user_range(&l, l.user_mappable.start + 1, 4096),
            Err(MmError::InvalidArgument)
        );
        assert_eq!(
            validate_user_range(&l, l.user_mappable.start, 4096),
            Ok(GuestRange::new(l.user_mappable.start, 4096))
        );
    }

    #[test]
    fn elf_load_trimmed_advances_file_offset_and_restore_bias() {
        let h1 = Handle::from_raw_parts(1, 1);
        let h2 = Handle::from_raw_parts(2, 1);
        let h3 = Handle::from_raw_parts(3, 1);
        let entry = VmaEntry::new_file(
            0x40_0000,
            0x40_3000,
            h1,
            Prot::READ.union(Prot::EXEC),
            MappingKind::ElfLoad,
            MappingFlags::PRIVATE,
            Handle::INVALID,
            0x2000,
        );
        let mid = entry.trimmed(0x40_1000, 0x40_2000, h2);
        let right = entry.trimmed(0x40_2000, 0x40_3000, h3);
        assert_eq!(mid.file_offset, 0x3000);
        assert_eq!(right.file_offset, 0x4000);

        // Device mappings also advance file_offset when split.
        let dev = VmaEntry::new_file(
            0x50_0000,
            0x50_3000,
            h1,
            Prot::READ.union(Prot::WRITE),
            MappingKind::Device,
            MappingFlags::SHARED.union(MappingFlags::DEVICE),
            Handle::INVALID,
            0x5000,
        );
        assert_eq!(dev.trimmed(0x50_1000, 0x50_2000, h2).file_offset, 0x6000);

        // Anonymous mappings keep file_offset == 0 when split.
        let anon = make_entry(0x60_0000, 0x3000, 4);
        assert_eq!(anon.trimmed(0x60_1000, 0x60_2000, h2).file_offset, 0);

        // Restoring an origin with a non-zero saved_file_offset onto a 0-offset lazy backing
        // records offset_bias without mutating the backing's file_offset.
        let mut idx = VmaIndex::new();
        let restored_lazy = VmaEntry::new_file(
            0x70_0000,
            0x70_3000,
            h1,
            Prot::READ,
            MappingKind::File,
            MappingFlags::PRIVATE,
            Handle::from_raw_parts(7, 1),
            0,
        );
        idx.insert_at(0, restored_lazy, None);
        let orig = Arc::new(VmaOrigin::path_only("/tmp/file.bin"));
        assert!(idx.set_origin_exact(0x70_0000, 0x70_3000, 0x4000, orig));
        assert_eq!(idx.entries()[0].file_offset, 0);
        assert_eq!(idx.origin_at(0).unwrap().offset_bias, 0x4000);
    }
}
