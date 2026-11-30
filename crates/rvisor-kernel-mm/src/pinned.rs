#![forbid(unsafe_code)]

//! Guest backing-extent pinning (`MmManager::pin_backing`) and pinned-range
//! copy-on-write safety.
//!
//! Host device drivers (such as NVIDIA `NV01_MEMORY_SYSTEM_OS_DESCRIPTOR`) may
//! pin a guest virtual range so the broker can map its underlying [`ExtentRun`]
//! for DMA. While a pin is active:
//! - The pinned range is backed by a single contiguous [`ExtentSlice`] in
//!   [`ExtentPool`] with an extra reference held by [`PinHold`], so `munmap` or
//!   address-space teardown never reclaims the frames until the pin drops.
//! - `handle_fault`, `copy_out`, and `mprotect` distinguish local pin refcounts
//!   from cross-process CoW sharing (`is_slice_externally_shared`) so guest or
//!   warden writes NEVER relocate a pinned page off its pinned extent.
//! - `fork_cow` eagerly copies any pinned `MAP_PRIVATE` subrange into a fresh
//!   extent for the child and NEVER write-protects or shares the parent's
//!   pinned extent.
//! - `madvise(MADV_DONTNEED / MADV_FREE)` never discards or relocates a pinned
//!   extent (`DontNeed` zeroes pinned pages in place; `Free` leaves them).
//!
//! Lock ordering: `SpaceSlot::pinned` is a leaf `Mutex` — never acquire any
//! `MmManager`, `ExtentPool`, or `Platform` lock while holding it. `PinHold::drop`
//! acquires zero `MmManager` locks and is safe even after the `AddressSpace`
//! has been destroyed.

use core::any::Any;
use core::fmt;
use std::sync::{Arc, Mutex};

use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_core::{ExtentRun, GuestRange, Platform};
use rvisor_kernel_frames::{ExtentPool, ExtentSlice};
use rvisor_kernel_table::Handle;

use crate::active::ActiveRun;
use crate::error::MmError;
use crate::space::{MmManager, PAGE_SIZE_U64, SpaceSlot};
use crate::types::MappingKind;

/// A pinned, contiguous guest backing extent returned by [`MmManager::pin_backing`].
///
/// Dropping `hold` releases the pin entry and its [`ExtentPool`] reference with
/// zero `MmManager` locks held.
pub struct PinnedGuestBacking {
    pub extent: ExtentRun,
    pub space_id: u64,
    pub hold: Box<dyn Any + Send + Sync>,
}

impl fmt::Debug for PinnedGuestBacking {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinnedGuestBacking")
            .field("extent", &self.extent)
            .field("space_id", &self.space_id)
            .finish_non_exhaustive()
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct PinEntry {
    id: u64,
    start_va: u64,
    end_va: u64,
    slice: ExtentSlice,
}

/// Per-address-space registry of active guest backing pins.
///
/// Stored behind `Arc<Mutex<PinnedRanges>>` in [`SpaceSlot`] and cloned into
/// each [`PinHold`] so dropping a hold never touches `MmManager` locks.
#[derive(Debug, Default)]
pub(crate) struct PinnedRanges {
    next_id: u64,
    entries: Vec<PinEntry>,
}

impl PinnedRanges {
    pub(crate) fn insert(&mut self, start_va: u64, end_va: u64, slice: ExtentSlice) -> u64 {
        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        self.entries.push(PinEntry {
            id,
            start_va,
            end_va,
            slice,
        });
        id
    }

    pub(crate) fn remove(&mut self, id: u64) {
        if let Some(pos) = self.entries.iter().position(|e| e.id == id) {
            self.entries.swap_remove(pos);
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Return all pinned [`ExtentSlice`]s in the same extent whose page range
    /// overlaps `slice`.
    pub(crate) fn overlapping_slices(&self, slice: ExtentSlice) -> Vec<ExtentSlice> {
        let end = slice.start_page.saturating_add(slice.page_count);
        self.entries
            .iter()
            .filter(|e| {
                e.slice.extent == slice.extent
                    && e.slice.start_page < end
                    && e.slice.start_page.saturating_add(e.slice.page_count) > slice.start_page
            })
            .map(|e| e.slice)
            .collect()
    }

    /// Returns `true` if any active pin overlaps `slice`'s `(extent, pages)`.
    pub(crate) fn has_overlap_with_slice(&self, slice: ExtentSlice) -> bool {
        let end = slice.start_page.saturating_add(slice.page_count);
        self.entries.iter().any(|e| {
            e.slice.extent == slice.extent
                && e.slice.start_page < end
                && e.slice.start_page.saturating_add(e.slice.page_count) > slice.start_page
        })
    }

    /// Snapshot all currently pinned [`ExtentSlice`]s so the leaf mutex can be
    /// dropped before iterating runs or calling `ExtentPool` / `Platform`.
    pub(crate) fn snapshot_slices(&self) -> Vec<ExtentSlice> {
        self.entries.iter().map(|e| e.slice).collect()
    }
}

/// Drop guard keeping a pinned [`ExtentSlice`] alive in [`ExtentPool`] and
/// registered in [`SpaceSlot::pinned`].
struct PinHold {
    id: u64,
    slice: ExtentSlice,
    pinned: Arc<Mutex<PinnedRanges>>,
    pool: Arc<ExtentPool>,
}

impl Drop for PinHold {
    fn drop(&mut self) {
        // Release the ExtentPool refcount first so concurrent writers immediately
        // see the lower refcount; then remove the tracking entry under the leaf
        // mutex with zero MmManager locks held.
        let _ = self.pool.release_range(self.slice);
        self.pinned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(self.id);
    }
}

/// Partition `run` into contiguous `(sub_run, is_pinned)` pieces according to
/// whether each page's `(extent, page)` overlaps any slice in `pinned_slices`.
pub(crate) fn split_run_by_pinned(
    run: ActiveRun,
    pinned_slices: &[ExtentSlice],
) -> Vec<(ActiveRun, bool)> {
    if pinned_slices.is_empty() {
        return vec![(run, false)];
    }

    let run_start = run.slice.start_page;
    let run_end = run_start.saturating_add(run.slice.page_count);
    let mut intervals: Vec<(u32, u32)> = Vec::new();
    for ps in pinned_slices {
        if ps.extent != run.slice.extent {
            continue;
        }
        let ps_start = ps.start_page;
        let ps_end = ps_start.saturating_add(ps.page_count);
        let lo = ps_start.max(run_start);
        let hi = ps_end.min(run_end);
        if lo < hi {
            intervals.push((lo - run_start, hi - run_start));
        }
    }
    if intervals.is_empty() {
        return vec![(run, false)];
    }

    intervals.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(intervals.len());
    for (lo, hi) in intervals {
        if let Some(last) = merged.last_mut()
            && lo <= last.1
        {
            last.1 = last.1.max(hi);
        } else {
            merged.push((lo, hi));
        }
    }

    let mut out = Vec::with_capacity(merged.len() * 2 + 1);
    let mut cur = run;
    let mut cursor = 0u32;
    for (lo, hi) in merged {
        if lo > cursor {
            let (left, rest) = cur.split_at_page(lo - cursor);
            out.push((left, false));
            cur = rest;
            cursor = lo;
        }
        let span = hi - cursor;
        if span == cur.page_count {
            out.push((cur, true));
            return out;
        }
        let (pinned_piece, rest) = cur.split_at_page(span);
        out.push((pinned_piece, true));
        cur = rest;
        cursor = hi;
    }
    if cursor < run.page_count {
        out.push((cur, false));
    }
    out
}

impl<P: Platform> MmManager<P> {
    /// Returns `true` if any page in `slice` is shared with a holder *other* than
    /// this address space's own active [`PinnedRanges`] (e.g., a forked child or
    /// sibling mapping), meaning a `MAP_PRIVATE` write must break CoW.
    ///
    /// Fast path: when `pool.is_shared(slice)` is `false` (`refcount <= 1`),
    /// returns `false` without locking `slot.pinned`.
    #[inline]
    pub(crate) fn is_slice_externally_shared(&self, slot: &SpaceSlot, slice: ExtentSlice) -> bool {
        if !self.pool.is_shared(slice) {
            return false;
        }
        let overlapping = {
            let pinned = slot.pinned.lock().unwrap_or_else(|e| e.into_inner());
            if pinned.is_empty() {
                return true;
            }
            pinned.overlapping_slices(slice)
        };
        if overlapping.is_empty() {
            return true;
        }
        for rel in 0..slice.page_count {
            let abs_page = slice.start_page + rel;
            let local_pins = overlapping
                .iter()
                .filter(|p| {
                    abs_page >= p.start_page && abs_page < p.start_page.saturating_add(p.page_count)
                })
                .count() as u32;
            if self.pool.page_refcount(slice.extent, abs_page) > 1u32.saturating_add(local_pins) {
                return true;
            }
        }
        false
    }

    /// Returns `true` if `as_handle` currently has any active pinned backing extents.
    ///
    /// Mirrors [`Self::has_device_mappings`]: snapshots/clones of an address space
    /// with active host DMA pins must be refused or quiesced first.
    pub fn has_pinned_ranges(&self, as_handle: Handle<AddressSpace>) -> Result<bool, MmError> {
        let slot = self.get_slot(as_handle)?;
        let pinned = slot.pinned.lock().unwrap_or_else(|e| e.into_inner());
        Ok(!pinned.is_empty())
    }

    /// Materialize and pin `[addr, addr + len)` as a single contiguous backing
    /// [`ExtentRun`] in `as_handle`.
    ///
    /// Guarantees:
    /// - Validates page alignment, non-zero length, non-overflow, and that a
    ///   single non-`Device`, non-`File`, non-immutable VMA covers `[addr, addr + len)`
    ///   with `PROT_READ` (and `PROT_WRITE` when `write == true`).
    /// - Materializes unbacked pages, coalesces fragmented/partial runs into one
    ///   contiguous [`ExtentSlice`], and immediately breaks any cross-process CoW
    ///   sharing on `MAP_PRIVATE` pages before returning.
    /// - Installs the range in `Platform` with the VMA's permissions.
    /// - Holds an extra [`ExtentPool`] reference and registers the pinned slice in
    ///   `SpaceSlot::pinned` until the returned [`PinnedGuestBacking::hold`] drops.
    pub fn pin_backing(
        &self,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        write: bool,
    ) -> Result<PinnedGuestBacking, MmError> {
        if len == 0
            || !addr.is_multiple_of(self.layout.page_size)
            || !len.is_multiple_of(self.layout.page_size)
        {
            return Err(MmError::InvalidArgument);
        }
        let end = addr.checked_add(len).ok_or(MmError::InvalidArgument)?;
        let pages = u32::try_from(len / self.layout.page_size).map_err(|_| MmError::OutOfMemory)?;

        let slot = self.get_slot(as_handle)?;

        // Step 1: Validate VMA under AddressSpaceMapping (read, Level 40), then
        // hand off to AddressSpaceActive (write, Level 100) before dropping Level 40.
        let (vma, mut active_w) = {
            let map_r = self
                .mapping_lock
                .read(&self.as_table, as_handle)
                .ok_or(MmError::InvalidAddressSpace)?;
            let vma = slot
                .vma_index
                .try_read()
                .expect("mapping_lock guarantees reader safety")
                .lookup(addr)
                .ok_or(MmError::NotMapped)?;
            if vma.end < end {
                return Err(MmError::NotMapped);
            }
            if vma.flags.is_immutable()
                || vma.is_file_backed()
                || matches!(
                    vma.kind,
                    MappingKind::Device | MappingKind::File | MappingKind::Trampoline
                )
            {
                return Err(MmError::InvalidArgument);
            }
            if !crate::space::prot_allows_read(vma.prot) || (write && !vma.prot.write()) {
                return Err(MmError::PermissionDenied);
            }
            let active_w = self
                .active_lock
                .write(&self.as_table, as_handle)
                .ok_or(MmError::InvalidAddressSpace)?;
            drop(map_r);
            (vma, active_w)
        };

        // Step 2: Materialize / coalesce / break CoW into one contiguous ExtentSlice
        // under AddressSpaceActive exclusive (mapping_lock already released).
        let overlapping: Vec<ActiveRun> = {
            let active = slot
                .active
                .try_read()
                .expect("active_lock guarantees exclusivity");
            let r = active.overlapping_range(addr, end);
            active.runs()[r].to_vec()
        };

        let mut replaced_slices: Vec<ExtentSlice> = Vec::new();
        let target_slice = if overlapping.is_empty() {
            // Case 1: Completely unbacked -> allocate one contiguous extent and map it.
            let new_slice = self.pool.alloc_extent(pages)?;
            let extent_run = match self.pool.extent_run(new_slice) {
                Ok(r) => r,
                Err(e) => {
                    let _ = self.pool.release_range(new_slice);
                    return Err(MmError::from(e));
                }
            };
            if vma.prot.write() {
                let _ = self.pool.mark_slice_dirty(new_slice);
            }
            if let Err(e) = self.platform.map_extent(
                slot.platform_space,
                GuestRange::new(addr, len),
                extent_run,
                vma.prot,
            ) {
                let _ = self.pool.release_range(new_slice);
                return Err(MmError::from(e));
            }
            let (backed, installed) = {
                let mut active = slot
                    .active
                    .try_write()
                    .expect("active_lock guarantees exclusivity");
                active.insert(ActiveRun::new(
                    addr,
                    new_slice,
                    vma.prot,
                    Some(vma.prot),
                    vma.flags,
                ));
                (active.backed_pages(), active.installed_pages())
            };
            self.bump_active_meta(&mut active_w, backed, installed);
            new_slice
        } else if overlapping.len() == 1
            && overlapping[0].start_va <= addr
            && overlapping[0].end_va() >= end
        {
            // Case 2: Already covered by a single contiguous ActiveRun.
            let run = overlapping[0];
            if run.file_content.is_valid() {
                return Err(MmError::InvalidArgument);
            }
            let rel_start = ((addr - run.start_va) / PAGE_SIZE_U64) as u32;
            let sub = run.slice.subrange(rel_start, pages)?;

            let needs_cow_break =
                vma.flags.is_private() && self.is_slice_externally_shared(&slot, sub);
            if needs_cow_break {
                let has_pin_overlap = slot
                    .pinned
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .has_overlap_with_slice(sub);
                if has_pin_overlap {
                    return Err(MmError::Busy);
                }
                let new_slice = self.pool.duplicate_slice(sub)?;
                let extent_run = match self.pool.extent_run(new_slice) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = self.pool.release_range(new_slice);
                        return Err(MmError::from(e));
                    }
                };
                if vma.prot.write() {
                    let _ = self.pool.mark_slice_dirty(new_slice);
                }
                if let Err(e) = self.platform.map_extent(
                    slot.platform_space,
                    GuestRange::new(addr, len),
                    extent_run,
                    vma.prot,
                ) {
                    let _ = self.pool.release_range(new_slice);
                    return Err(MmError::from(e));
                }
                let (backed, installed, displaced) = {
                    let mut active = slot
                        .active
                        .try_write()
                        .expect("active_lock guarantees exclusivity");
                    let displaced = active.replace_range(ActiveRun::new(
                        addr,
                        new_slice,
                        vma.prot,
                        Some(vma.prot),
                        vma.flags,
                    ));
                    (active.backed_pages(), active.installed_pages(), displaced)
                };
                for d in displaced {
                    replaced_slices.push(d.slice);
                }
                self.bump_active_meta(&mut active_w, backed, installed);
                new_slice
            } else {
                // Already exclusive (or MAP_SHARED): ensure installed with vma.prot.
                if run.installed_prot != Some(vma.prot) {
                    if vma.prot.write() {
                        let _ = self.pool.mark_slice_dirty(sub);
                    }
                    let guest_range = GuestRange::new(addr, len);
                    if run.installed_prot.is_none() {
                        let extent_run = self.pool.extent_run(sub)?;
                        self.platform.map_extent(
                            slot.platform_space,
                            guest_range,
                            extent_run,
                            vma.prot,
                        )?;
                    } else {
                        self.platform
                            .protect(slot.platform_space, guest_range, vma.prot)?;
                    }
                    let (backed, installed) = {
                        let mut active = slot
                            .active
                            .try_write()
                            .expect("active_lock guarantees exclusivity");
                        let idx_range = active.split_boundaries(addr, end);
                        for i in idx_range.clone() {
                            active.runs_mut()[i].installed_prot = Some(vma.prot);
                        }
                        active.finish_bulk_update(idx_range);
                        (active.backed_pages(), active.installed_pages())
                    };
                    self.bump_active_meta(&mut active_w, backed, installed);
                }
                sub
            }
        } else {
            // Case 3: Partially backed or split across multiple ActiveRuns.
            // Refuse to relocate any sub-run that is already pinned by another active pin!
            {
                let pinned = slot.pinned.lock().unwrap_or_else(|e| e.into_inner());
                if !pinned.is_empty() {
                    for run in &overlapping {
                        if run.file_content.is_valid() {
                            return Err(MmError::InvalidArgument);
                        }
                        let ov_start = run.start_va.max(addr);
                        let ov_end = run.end_va().min(end);
                        let rel = ((ov_start - run.start_va) / PAGE_SIZE_U64) as u32;
                        let cnt = ((ov_end - ov_start) / PAGE_SIZE_U64) as u32;
                        let ov_slice = run.slice.subrange(rel, cnt)?;
                        if pinned.has_overlap_with_slice(ov_slice) {
                            return Err(MmError::Busy);
                        }
                    }
                }
            }
            for run in &overlapping {
                if run.file_content.is_valid() {
                    return Err(MmError::InvalidArgument);
                }
                if vma.flags.is_shared() {
                    let ov_start = run.start_va.max(addr);
                    let ov_end = run.end_va().min(end);
                    let rel = ((ov_start - run.start_va) / PAGE_SIZE_U64) as u32;
                    let cnt = ((ov_end - ov_start) / PAGE_SIZE_U64) as u32;
                    let ov_slice = run.slice.subrange(rel, cnt)?;
                    if self.is_slice_externally_shared(&slot, ov_slice) {
                        return Err(MmError::Busy);
                    }
                }
            }

            let new_slice = self.pool.alloc_extent(pages)?;
            for run in &overlapping {
                let ov_start = run.start_va.max(addr);
                let ov_end = run.end_va().min(end);
                let copy_len = (ov_end - ov_start) as usize;
                let src_off = run.slice.byte_offset() + (ov_start - run.start_va);
                let dst_off = ov_start - addr;
                if self
                    .pool
                    .copy_extent(
                        run.slice.extent,
                        src_off,
                        new_slice.extent,
                        dst_off,
                        copy_len,
                    )
                    .is_err()
                {
                    let _ = self.pool.release_range(new_slice);
                    return Err(MmError::Fault {
                        addr: ov_start,
                        copied: 0,
                    });
                }
            }

            let extent_run = match self.pool.extent_run(new_slice) {
                Ok(r) => r,
                Err(e) => {
                    let _ = self.pool.release_range(new_slice);
                    return Err(MmError::from(e));
                }
            };
            if vma.prot.write() {
                let _ = self.pool.mark_slice_dirty(new_slice);
            }
            if let Err(e) = self.platform.map_extent(
                slot.platform_space,
                GuestRange::new(addr, len),
                extent_run,
                vma.prot,
            ) {
                let _ = self.pool.release_range(new_slice);
                return Err(MmError::from(e));
            }
            let (backed, installed, displaced) = {
                let mut active = slot
                    .active
                    .try_write()
                    .expect("active_lock guarantees exclusivity");
                let displaced = active.replace_range(ActiveRun::new(
                    addr,
                    new_slice,
                    vma.prot,
                    Some(vma.prot),
                    vma.flags,
                ));
                (active.backed_pages(), active.installed_pages(), displaced)
            };
            for d in displaced {
                replaced_slices.push(d.slice);
            }
            self.bump_active_meta(&mut active_w, backed, installed);
            new_slice
        };

        // Step 3: Take extra refcount for PinHold and register in `slot.pinned`
        // while still holding `active_w` so no concurrent `fork_cow` can interleave.
        let pinned_slice = match self.pool.share_range(target_slice) {
            Ok(s) => s,
            Err(e) => {
                drop(active_w);
                self.release_slices(replaced_slices);
                return Err(MmError::from(e));
            }
        };
        let extent = match self.pool.extent_run(pinned_slice) {
            Ok(r) => r,
            Err(e) => {
                drop(active_w);
                let _ = self.pool.release_range(pinned_slice);
                self.release_slices(replaced_slices);
                return Err(MmError::from(e));
            }
        };
        let pin_id = slot
            .pinned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(addr, end, pinned_slice);

        // Release active_w BEFORE dropping replaced slices.
        drop(active_w);
        self.release_slices(replaced_slices);

        let hold = PinHold {
            id: pin_id,
            slice: pinned_slice,
            pinned: Arc::clone(&slot.pinned),
            pool: Arc::clone(&self.pool),
        };
        Ok(PinnedGuestBacking {
            extent,
            space_id: slot.platform_space.0,
            hold: Box::new(hold),
        })
    }
}
