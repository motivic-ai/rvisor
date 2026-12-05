//! `mprotect`, `madvise`, and safe installed-protection helpers.

use super::{MmManager, PAGE_SIZE_U64, SpaceSlot, ZERO_PAGE};
use crate::active::ActiveRun;
use crate::error::MmError;
use crate::pinned::split_run_by_pinned;
use crate::types::{Madvise, MappingFlags, MappingKind, prot_from_abi};
use crate::vma::{VmaEntry, validate_user_range};
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_core::{GuestRange, Platform, Prot};
use rvisor_kernel_frames::ExtentSlice;
use rvisor_kernel_table::{Handle, RegisteredThread};

impl<P: Platform> MmManager<P> {
    /// Linux `mprotect(2)`: change permissions across `[addr, align_up(addr + len))`,
    /// splitting boundary VMAs as needed, updating installed platform protections after
    /// releasing `AddressSpaceMapping`, and NEVER granting `Prot::WRITE` onto a shared
    /// copy-on-write extent.
    pub fn mprotect(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        new_prot: Prot,
    ) -> Result<(), MmError> {
        if !addr.is_multiple_of(self.layout.page_size) {
            return Err(MmError::InvalidArgument);
        }
        if len == 0 {
            if self.layout.overlaps_reserved(addr, 1) || !self.layout.user_mappable.contains(addr) {
                return Err(MmError::RuleH2Violation);
            }
            return Ok(());
        }

        let range = validate_user_range(&self.layout, addr, len)?;
        let start = range.start;
        let end = start + range.len;

        let slot = self.get_slot(as_handle)?;
        let mut map_w = self
            .mapping_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;

        let defer_rmap_downgrade =
            self.protect_vmas_locked(thread, as_handle, &mut map_w, &slot, start, end, new_prot)?;
        map_w.write(&self.mapping_meta).mapping_seq =
            map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);

        // Acquire AddressSpaceActive exclusive, then drop AddressSpaceMapping BEFORE Platform::protect.
        let mut active_w = self
            .active_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        drop(map_w);

        // Split ActiveRun boundaries and compute safe platform protection changes without holding `slot.active`
        // across `Platform::protect`.
        let (idx_range, updates) = {
            let mut active = slot
                .active
                .try_write()
                .expect("active_lock guarantees exclusivity");
            let range = active.split_boundaries(start, end);
            let mut ops: Vec<(usize, GuestRange, ExtentSlice, Prot)> = Vec::new();
            for i in range.clone() {
                let run = active.runs()[i];
                if let Some(cur_inst) = run.installed_prot {
                    let safe_prot =
                        self.safe_mprotect_installed_prot(&slot, new_prot, cur_inst, run);
                    if safe_prot != cur_inst {
                        ops.push((i, run.guest_range(), run.slice, safe_prot));
                    }
                }
            }
            (range, ops)
        };

        // Apply Platform::protect with AddressSpaceMapping already released. A refusal
        // stops here; what the platform confirmed before it is still committed below.
        let mut refused = None;
        let mut confirmed = 0;
        for &(_, guest_range, slice, safe_prot) in &updates {
            if safe_prot.write() {
                let _ = self.pool.mark_slice_dirty(slice);
            }
            if let Err(err) = self
                .platform
                .protect(slot.platform_space, guest_range, safe_prot)
            {
                refused = Some(err);
                break;
            }
            confirmed += 1;
        }
        let device_ranges = slot
            .devices
            .try_read()
            .expect("active_lock guarantees exclusivity")
            .overlapping(start, end);
        let has_device_updates = !device_ranges.is_empty();
        if refused.is_none() {
            refused = device_ranges.into_iter().find_map(|range| {
                self.platform
                    .protect(slot.platform_space, range, new_prot)
                    .err()
            });
        }
        if has_device_updates && refused.is_none() {
            slot.devices
                .try_write()
                .expect("active_lock guarantees exclusivity")
                .set_prot(start, end, new_prot);
        }

        // Commit updated vma_prot and installed_prot into ActiveState.
        let (backed, installed) = {
            let mut active = slot
                .active
                .try_write()
                .expect("active_lock guarantees exclusivity");
            for (i, _, _, safe_prot) in updates.into_iter().take(confirmed) {
                active.runs_mut()[i].installed_prot = Some(safe_prot);
            }
            for i in idx_range.clone() {
                active.runs_mut()[i].vma_prot = new_prot;
            }
            active.finish_bulk_update(idx_range);
            (active.backed_pages(), active.installed_pages())
        };

        let meta = active_w.write(&self.active_meta);
        meta.backed_pages = backed;
        meta.installed_pages = installed;
        meta.active_seq = meta.active_seq.wrapping_add(1);
        drop(active_w);

        if refused.is_none()
            && defer_rmap_downgrade
            && let Some(_map_r) = self.mapping_lock.read(&self.as_table, as_handle)
        {
            // Barrier against any in-flight `mprotect` that already lock-coupled
            // `map_w -> active_w` and is still running `Platform::protect`. Lock order
            // stays strictly `AddressSpaceMapping (40) -> AddressSpaceActive (100)`,
            // drop `100`, then `40 -> FileContent (50)`.
            let Some(active_r) = self.active_lock.read(&self.as_table, as_handle) else {
                return Ok(());
            };
            drop(active_r);
            // Re-scan every file-backed VMA currently overlapping `[start, end)` so any
            // VMA split while `Platform::protect` was in flight also clears `Prot::EXEC`,
            // while skipping VMAs concurrently re-upgraded to `Prot::EXEC`.
            let to_update: Vec<VmaEntry> = {
                let idx = slot
                    .vma_index
                    .try_read()
                    .expect("mapping_lock guarantees reader safety");
                idx.entries()[idx.overlapping_range(start, end)]
                    .iter()
                    .filter(|v| v.is_file_backed() && !v.prot.exec())
                    .copied()
                    .collect()
            };
            for vma in to_update {
                self.rmap_update_prot_under_mapping_lock(vma.file_content, as_handle, vma);
            }
        }
        refused.map_or(Ok(()), |err| Err(MmError::from(err)))
    }

    /// Convenience wrapper over [`Self::mprotect`] accepting raw Linux `PROT_*` bits.
    pub fn mprotect_abi(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot_bits: u32,
    ) -> Result<(), MmError> {
        let prot = prot_from_abi(prot_bits)?;
        self.mprotect(thread, as_handle, addr, len, prot)
    }

    /// Linux `madvise(2)` over `[addr, align_up(addr + len))`. Every op returns `NotMapped`
    /// (`ENOMEM`) if the range has a hole, after doing its work on the mapped parts.
    /// `DontNeed` drops pages that refault correctly (anonymous, brk, `FileContent`) and
    /// leaves ELF and private-extent pages alone. `Free` is anonymous-only.
    /// `DontFork` / `DoFork` split boundary VMAs and toggle [`MappingFlags::DONTFORK`].
    pub fn madvise(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        op: Madvise,
    ) -> Result<(), MmError> {
        if !addr.is_multiple_of(self.layout.page_size) {
            return Err(MmError::InvalidArgument);
        }
        if len == 0 {
            return Ok(());
        }
        let range = validate_user_range(&self.layout, addr, len)?;
        let start = range.start;
        let end = start + range.len;

        let slot = self.get_slot(as_handle)?;
        let mut map_w = self
            .mapping_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;

        if matches!(op, Madvise::DontFork | Madvise::DoFork) {
            let dontfork = op == Madvise::DontFork;
            let covered: u64 = {
                let idx = slot
                    .vma_index
                    .try_read()
                    .expect("mapping_lock guarantees exclusivity");
                if idx.overlaps_immutable(start, end) {
                    return Err(MmError::InvalidArgument);
                }
                idx.entries()[idx.overlapping_range(start, end)]
                    .iter()
                    .map(|v| v.end.min(end) - v.start.max(start))
                    .sum()
            };
            if covered > 0 {
                self.split_vma_at_boundary(thread, as_handle, &mut map_w, &slot, start)?;
                self.split_vma_at_boundary(thread, as_handle, &mut map_w, &slot, end)?;
                let targets: Vec<VmaEntry> = {
                    let mut idx = slot
                        .vma_index
                        .try_write()
                        .expect("mapping_lock guarantees exclusivity");
                    idx.set_dontfork_in_range(start, end, dontfork)
                };
                for entry in targets {
                    *self.mapping_row.write(
                        &mut map_w,
                        &self.mapping_owner,
                        &self.mapping_table,
                        entry.handle,
                    ) = entry.to_row();
                }
                map_w.write(&self.mapping_meta).mapping_seq =
                    map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);

                let mut active_w = self
                    .active_lock
                    .write(&self.as_table, as_handle)
                    .ok_or(MmError::InvalidAddressSpace)?;
                drop(map_w);
                {
                    let mut active = slot
                        .active
                        .try_write()
                        .expect("active_lock guarantees exclusivity");
                    let idx_range = active.split_boundaries(start, end);
                    for i in idx_range.clone() {
                        let run = &mut active.runs_mut()[i];
                        run.flags = if dontfork {
                            run.flags.union(MappingFlags::DONTFORK)
                        } else {
                            run.flags.without(MappingFlags::DONTFORK)
                        };
                    }
                    active.finish_bulk_update(idx_range);
                }
                active_w.write(&self.active_meta).active_seq =
                    active_w.read(&self.active_meta).active_seq.wrapping_add(1);
                drop(active_w);
            } else {
                drop(map_w);
            }
            if covered < end - start {
                return Err(MmError::NotMapped);
            }
            return Ok(());
        }
        if op == Madvise::Hugepage {
            let (covered, anon_ranges) = {
                let idx = slot
                    .vma_index
                    .try_read()
                    .expect("mapping_lock guarantees exclusivity");
                let vmas = &idx.entries()[idx.overlapping_range(start, end)];
                let covered: u64 = vmas
                    .iter()
                    .map(|v| v.end.min(end) - v.start.max(start))
                    .sum();
                let anon_ranges: Vec<(u64, u64)> = vmas
                    .iter()
                    .filter(|v| matches!(v.kind, MappingKind::Anonymous | MappingKind::Brk))
                    .map(|v| (v.start.max(start), v.end.min(end)))
                    .filter(|&(s, e)| {
                        e.saturating_sub(s) >= rvisor_kernel_frames::HUGEPAGE_BYTES as u64
                    })
                    .collect();
                (covered, anon_ranges)
            };
            let mut slices_to_advise: Vec<ExtentSlice> = Vec::new();
            if !anon_ranges.is_empty() {
                let _active_r = self
                    .active_lock
                    .read(&self.as_table, as_handle)
                    .ok_or(MmError::InvalidAddressSpace)?;
                drop(map_w);
                let active = slot
                    .active
                    .try_read()
                    .expect("active_lock protects active runs");
                for &(s, e) in &anon_ranges {
                    let r = active.overlapping_range(s, e);
                    for &run in &active.runs()[r] {
                        let ov_start = run.start_va.max(s);
                        let ov_end = run.end_va().min(e);
                        if ov_end <= ov_start {
                            continue;
                        }
                        let cnt = ((ov_end - ov_start) / PAGE_SIZE_U64) as u32;
                        if cnt < rvisor_kernel_frames::HUGEPAGE_PAGES {
                            continue;
                        }
                        let rel = ((ov_start - run.start_va) / PAGE_SIZE_U64) as u32;
                        if let Ok(sub) = run.slice.subrange(rel, cnt) {
                            slices_to_advise.push(sub);
                        }
                    }
                }
            } else {
                drop(map_w);
            }
            for slice in slices_to_advise {
                let _ = self.pool.advise_hugepage_slice(slice);
            }
            if covered < end - start {
                return Err(MmError::NotMapped);
            }
            return Ok(());
        }
        let (covered, discard) = {
            let idx = slot
                .vma_index
                .try_read()
                .expect("mapping_lock guarantees exclusivity");
            let vmas = &idx.entries()[idx.overlapping_range(start, end)];
            if op != Madvise::Check && idx.overlaps_immutable(start, end) {
                return Err(MmError::InvalidArgument);
            }
            let anon = |k| matches!(k, MappingKind::Anonymous | MappingKind::Brk);
            if op == Madvise::Free && vmas.iter().any(|v| !anon(v.kind)) {
                return Err(MmError::InvalidArgument);
            }
            let covered: u64 = vmas
                .iter()
                .map(|v| v.end.min(end) - v.start.max(start))
                .sum();
            let discard: Vec<(u64, u64)> = vmas
                .iter()
                .filter(|v| op != Madvise::Check && (anon(v.kind) || v.kind == MappingKind::File))
                .map(|v| (v.start.max(start), v.end.min(end)))
                .collect();
            (covered, discard)
        };
        if !discard.is_empty() {
            let active_w = self
                .active_lock
                .write(&self.as_table, as_handle)
                .ok_or(MmError::InvalidAddressSpace)?;
            drop(map_w);
            let pinned_slices = slot
                .pinned
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .snapshot_slices();
            if pinned_slices.is_empty() {
                let released = self.unmap_active_ranges_locked(active_w, &slot, &discard)?;
                self.release_slices(released);
            } else {
                // Never discard or relocate pinned backing extents: zero pinned pages
                // in-place for MADV_DONTNEED and leave them untouched for MADV_FREE.
                let mut unpinned_discard: Vec<(u64, u64)> = Vec::new();
                let mut pinned_to_zero: Vec<ExtentSlice> = Vec::new();
                {
                    let active = slot
                        .active
                        .try_read()
                        .expect("active_lock guarantees exclusivity");
                    for &(s, e) in &discard {
                        let r = active.overlapping_range(s, e);
                        for &run in &active.runs()[r] {
                            let ov_start = run.start_va.max(s);
                            let ov_end = run.end_va().min(e);
                            if ov_start >= ov_end {
                                continue;
                            }
                            let rel = ((ov_start - run.start_va) / PAGE_SIZE_U64) as u32;
                            let cnt = ((ov_end - ov_start) / PAGE_SIZE_U64) as u32;
                            let clipped = ActiveRun::new_file(
                                ov_start,
                                run.slice.subrange(rel, cnt)?,
                                run.vma_prot,
                                run.installed_prot,
                                run.flags,
                                run.file_content,
                                if run.file_content.is_valid() {
                                    run.file_page + u64::from(rel)
                                } else {
                                    0
                                },
                                run.is_cow_private,
                            );
                            for (sub, is_pinned) in split_run_by_pinned(clipped, &pinned_slices) {
                                if is_pinned {
                                    if op == Madvise::DontNeed {
                                        pinned_to_zero.push(sub.slice);
                                    }
                                } else {
                                    unpinned_discard.push((sub.start_va, sub.end_va()));
                                }
                            }
                        }
                    }
                }
                for slice in pinned_to_zero {
                    for p in 0..slice.page_count {
                        let off = slice.byte_offset() + u64::from(p) * PAGE_SIZE_U64;
                        let _ = self.pool.copy_to_guest(slice.extent, off, &ZERO_PAGE);
                    }
                    let _ = self.pool.mark_slice_dirty(slice);
                }
                if !unpinned_discard.is_empty() {
                    let released =
                        self.unmap_active_ranges_locked(active_w, &slot, &unpinned_discard)?;
                    self.release_slices(released);
                } else {
                    drop(active_w);
                }
            }
        }
        if covered < end - start {
            return Err(MmError::NotMapped);
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn safe_installed_prot(
        &self,
        slot: &SpaceSlot,
        vma_prot: Prot,
        flags: MappingFlags,
        slice: ExtentSlice,
    ) -> Prot {
        if vma_prot.write() && flags.is_private() && self.is_slice_externally_shared(slot, slice) {
            Prot(vma_prot.0 & !Prot::WRITE.0)
        } else {
            vma_prot
        }
    }

    #[inline]
    fn safe_mprotect_installed_prot(
        &self,
        slot: &SpaceSlot,
        new_prot: Prot,
        cur_inst: Prot,
        run: ActiveRun,
    ) -> Prot {
        if run.file_content.is_valid() && !run.is_cow_private {
            if run.flags.is_private() {
                // Clean MAP_PRIVATE file page must never gain WRITE without a CoW break.
                Prot(new_prot.0 & !Prot::WRITE.0)
            } else if run.flags.is_shared() && new_prot.write() && !cur_inst.write() {
                // Do not bypass cow_on_write on a write-protected MAP_SHARED file page;
                // let the next write trap through handle_fault under LockLevel::FileContent.
                Prot(new_prot.0 & !Prot::WRITE.0)
            } else {
                new_prot
            }
        } else {
            self.safe_installed_prot(slot, new_prot, run.flags, run.slice)
        }
    }
}
