//! Program break (`brk`), anonymous `mmap`, placement, and `munmap`.

use super::{MmManager, SpaceSlot};
use crate::device::{DeviceInstall, DeviceRun};
use crate::error::MmError;
use crate::types::{MappingFlags, MappingKind, VmaOrigin, align_down, align_up, prot_from_abi};
use crate::vma::{validate_and_align_len, validate_user_range};
use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_FIXED_NOREPLACE, MAP_PRIVATE, MAP_SHARED, MAP_STACK,
};
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_core::{GuestRange, Platform, Prot};
use rvisor_kernel_table::{Handle, RegisteredThread, RowWriteGuard};
use std::sync::Arc;

impl<P: Platform> MmManager<P> {
    // =========================================================================
    // Program break (brk)
    // =========================================================================

    /// Initialize the program break (`brk_start` and `brk_current`) for an address space
    /// (typically called by the ELF loader right after mapping `PT_LOAD` segments).
    pub fn init_brk(&self, as_handle: Handle<AddressSpace>, brk_start: u64) -> Result<(), MmError> {
        let _ = validate_user_range(&self.layout, brk_start, self.layout.page_size)?;
        let mut map_w = self
            .mapping_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let meta = map_w.write(&self.mapping_meta);
        meta.brk_start = brk_start;
        meta.brk_current = brk_start;
        meta.brk_mapped_end = brk_start;
        meta.mapping_seq = meta.mapping_seq.wrapping_add(1);
        Ok(())
    }

    /// Return the initial program break base (`brk_start`) installed by [`Self::init_brk`].
    pub fn brk_start(&self, as_handle: Handle<AddressSpace>) -> Result<u64, MmError> {
        let map_r = self
            .mapping_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        Ok(map_r.read(&self.mapping_meta).brk_start)
    }

    /// Return the current program break value (`brk(0)`).
    pub fn current_brk(&self, as_handle: Handle<AddressSpace>) -> Result<u64, MmError> {
        let map_r = self
            .mapping_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        Ok(map_r.read(&self.mapping_meta).brk_current)
    }

    /// Linux `brk(2)`: adjust the program break to `new_brk`.
    ///
    /// Follows Linux failure semantics: returns the **unchanged** current program break
    /// (`Ok(old_brk)`) on invalid/below-start/overflow/Rule-H2-violating/overlapping/OOM
    /// requests rather than returning a negative errno.
    pub fn brk(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        new_brk: u64,
    ) -> Result<u64, MmError> {
        let slot = self.get_slot(as_handle)?;
        let mut map_w = self
            .mapping_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;

        let (brk_start, brk_current, old_mapped_end) = {
            let meta = map_w.read(&self.mapping_meta);
            (meta.brk_start, meta.brk_current, meta.brk_mapped_end)
        };

        if brk_start == 0
            || new_brk == 0
            || new_brk == brk_current
            || new_brk < brk_start
            || !self.layout.user_mappable.contains(new_brk)
            || self.layout.overlaps_reserved(new_brk, 1)
        {
            return Ok(brk_current);
        }

        let Some(new_mapped_end) = align_up(new_brk, self.layout.page_size) else {
            return Ok(brk_current);
        };

        // Enforce Rule H2 across the entire [brk_start, new_mapped_end) span.
        if new_mapped_end > brk_start {
            let total_len = new_mapped_end - brk_start;
            if self.layout.overlaps_reserved(brk_start, total_len)
                || !self.layout.is_user_mappable(brk_start, total_len)
            {
                return Ok(brk_current);
            }
        }

        // Case 1: Within the same mapped page — just move exact byte break.
        if new_mapped_end == old_mapped_end {
            let meta = map_w.write(&self.mapping_meta);
            meta.brk_current = new_brk;
            return Ok(new_brk);
        }

        // Case 2: Growing the break.
        if new_mapped_end > old_mapped_end {
            let brk_prot = Prot::READ.union(Prot::WRITE);
            let brk_flags = MappingFlags::PRIVATE
                .union(MappingFlags::ANONYMOUS)
                .union(MappingFlags::BRK);

            let (has_overlap, extendable_idx) = {
                let idx = slot
                    .vma_index
                    .try_read()
                    .expect("mapping_lock guarantees exclusivity");
                if idx.overlaps_any(old_mapped_end, new_mapped_end) {
                    (true, None)
                } else {
                    let ext = idx.index_ending_at(old_mapped_end).filter(|&i| {
                        let e = idx.entries()[i];
                        e.kind == MappingKind::Brk && e.prot == brk_prot && e.flags == brk_flags
                    });
                    (false, ext)
                }
            };

            if has_overlap {
                return Ok(brk_current);
            }

            if let Some(ext_i) = extendable_idx {
                let handle = {
                    let mut idx = slot
                        .vma_index
                        .try_write()
                        .expect("mapping_lock guarantees exclusivity");
                    idx.set_end(ext_i, new_mapped_end)
                };
                *self.mapping_row.write(
                    &mut map_w,
                    &self.mapping_owner,
                    &self.mapping_table,
                    handle.0,
                ) = handle.1;
            } else if self
                .insert_vma_locked(
                    thread,
                    &mut map_w,
                    &slot,
                    old_mapped_end,
                    new_mapped_end,
                    brk_prot,
                    MappingKind::Brk,
                    brk_flags,
                    0,
                    None,
                )
                .is_err()
            {
                // OOM inserting VMA row -> Linux brk returns unchanged current break.
                return Ok(brk_current);
            }

            let meta = map_w.write(&self.mapping_meta);
            meta.brk_current = new_brk;
            meta.brk_mapped_end = new_mapped_end;
            meta.mapping_seq = meta.mapping_seq.wrapping_add(1);
            return Ok(new_brk);
        }

        // Case 3: Shrinking the break — unmap [new_mapped_end, old_mapped_end).
        let (_, pending_unpins) = match self.unmap_vmas_locked(
            thread,
            as_handle,
            &mut map_w,
            &slot,
            new_mapped_end,
            old_mapped_end,
        ) {
            Ok(res) => res,
            Err(_) => return Ok(brk_current),
        };
        {
            let meta = map_w.write(&self.mapping_meta);
            meta.brk_current = new_brk;
            meta.brk_mapped_end = new_mapped_end;
            meta.mapping_seq = meta.mapping_seq.wrapping_add(1);
        }

        // Acquire AddressSpaceActive exclusive before dropping AddressSpaceMapping.
        let Some(active_w) = self.active_lock.write(&self.as_table, as_handle) else {
            drop(map_w);
            self.release_pending_rmap_unpins(thread, &pending_unpins);
            return Err(MmError::InvalidAddressSpace);
        };
        drop(map_w);

        let unmap_res =
            self.unmap_active_range_locked(active_w, &slot, new_mapped_end, old_mapped_end);
        self.release_pending_rmap_unpins(thread, &pending_unpins);
        let released_slices = unmap_res?;
        self.release_slices(released_slices);
        Ok(new_brk)
    }

    // =========================================================================
    // Anonymous mmap / munmap / mprotect
    // =========================================================================

    /// Linux anonymous `mmap(2)` accepting kernel [`Prot`] and UAPI `MAP_*` `flags`.
    pub fn mmap_anonymous(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
        flags: u32,
    ) -> Result<u64, MmError> {
        self.mmap_placed(thread, as_handle, addr, len, prot, flags, None, None)
    }

    /// [`Self::mmap_anonymous`] attaching optional `/proc/<pid>/maps` [`VmaOrigin`] metadata
    /// (for example `/dev/zero`).
    #[allow(clippy::too_many_arguments)]
    pub fn mmap_anonymous_with_origin(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
        flags: u32,
        origin: Option<Arc<VmaOrigin>>,
    ) -> Result<u64, MmError> {
        self.mmap_placed(thread, as_handle, addr, len, prot, flags, None, origin)
    }

    /// Anonymous placement of a new VMA; with `device`, a [`MappingKind::Device`] VMA whose
    /// mapping is installed before the address space can change again.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn mmap_placed(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
        flags: u32,
        device: Option<DeviceInstall>,
        origin: Option<Arc<VmaOrigin>>,
    ) -> Result<u64, MmError> {
        let (kind, extra, file_offset) = match &device {
            Some(d) => (MappingKind::Device, d.flags, d.map.offset),
            None => (MappingKind::Anonymous, MappingFlags::ANONYMOUS, 0),
        };
        let aligned_len = validate_and_align_len(&self.layout, len)?;

        // Validate sharing mode: exactly one of MAP_PRIVATE or MAP_SHARED.
        let is_private = (flags & MAP_PRIVATE) != 0;
        let is_shared = (flags & MAP_SHARED) != 0;
        if is_private == is_shared {
            return Err(MmError::InvalidArgument);
        }
        if (flags & MAP_ANONYMOUS) == 0 {
            return Err(MmError::Unsupported);
        }
        let allowed_flags =
            MAP_PRIVATE | MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED | MAP_FIXED_NOREPLACE | MAP_STACK;
        if (flags & !allowed_flags) != 0 {
            return Err(MmError::InvalidArgument);
        }

        let is_fixed_noreplace = (flags & MAP_FIXED_NOREPLACE) != 0;
        let is_fixed = (flags & MAP_FIXED) != 0;

        let mut vma_flags = extra;
        if is_private {
            vma_flags = vma_flags.union(MappingFlags::PRIVATE);
        } else {
            vma_flags = vma_flags.union(MappingFlags::SHARED);
        }
        if (flags & MAP_STACK) != 0 {
            vma_flags = vma_flags.union(MappingFlags::STACK);
        }

        let slot = self.get_slot(as_handle)?;
        let mut map_w = self
            .mapping_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;

        if is_fixed || is_fixed_noreplace {
            let range = validate_user_range(&self.layout, addr, aligned_len)?;
            let start = range.start;
            let end = start + range.len;

            if is_fixed_noreplace {
                let overlaps = slot
                    .vma_index
                    .try_read()
                    .expect("mapping_lock guarantees exclusivity")
                    .overlaps_any(start, end);
                if overlaps {
                    return Err(MmError::Exists);
                }
                self.insert_vma_locked(
                    thread,
                    &mut map_w,
                    &slot,
                    start,
                    end,
                    prot,
                    kind,
                    vma_flags,
                    file_offset,
                    origin,
                )?;
                map_w.write(&self.mapping_meta).mapping_seq =
                    map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);
                let res = self
                    .finish_placement(thread, as_handle, &slot, map_w, start, end, prot, device);
                return res.map(|()| start);
            }

            // MAP_FIXED: atomically replace any overlapping user VMAs, never touching immutable ones.
            let (had_overlap, pending_unpins) = {
                let overlaps = slot
                    .vma_index
                    .try_read()
                    .expect("mapping_lock guarantees exclusivity")
                    .overlaps_any(start, end);
                if overlaps {
                    self.unmap_vmas_locked(thread, as_handle, &mut map_w, &slot, start, end)?
                } else {
                    (false, Vec::new())
                }
            };
            if let Err(e) = self.insert_vma_locked(
                thread,
                &mut map_w,
                &slot,
                start,
                end,
                prot,
                kind,
                vma_flags,
                file_offset,
                origin,
            ) {
                if had_overlap {
                    self.finish_fixed_unmap_on_error(
                        thread,
                        as_handle,
                        &slot,
                        map_w,
                        start,
                        end,
                        pending_unpins,
                    );
                }
                return Err(e);
            }
            map_w.write(&self.mapping_meta).mapping_seq =
                map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);

            if had_overlap {
                let Some(active_w) = self.active_lock.write(&self.as_table, as_handle) else {
                    drop(map_w);
                    self.release_pending_rmap_unpins(thread, &pending_unpins);
                    return Err(MmError::InvalidAddressSpace);
                };
                drop(map_w);
                let is_device = device.is_some();
                let install = device.map(|d| DeviceRun::new(start, end, prot, d.map));
                let ranges = [(start, end)];
                let unmap_res = self.unmap_and_install_locked(active_w, &slot, &ranges, install);
                self.release_pending_rmap_unpins(thread, &pending_unpins);
                let released = unmap_res.map_err(|e| {
                    self.undo_device_vma(thread, as_handle, is_device, start, end, e)
                })?;
                self.release_slices(released);
                return Ok(start);
            }
            let res =
                self.finish_placement(thread, as_handle, &slot, map_w, start, end, prot, device);
            return res.map(|()| start);
        }

        // Non-fixed anonymous mmap: try page-aligned hint first if valid & free, else top-down.
        let mut used_hint = false;
        let chosen_start = {
            let idx = slot
                .vma_index
                .try_read()
                .expect("mapping_lock guarantees exclusivity");
            let mut found = None;
            if addr != 0 {
                let hint = align_down(addr, self.layout.page_size);
                if let Some(hint_end) = hint.checked_add(aligned_len)
                    && self.layout.is_user_mappable(hint, aligned_len)
                    && !self.layout.overlaps_reserved(hint, aligned_len)
                    && !idx.overlaps_any(hint, hint_end)
                {
                    found = Some(hint);
                    used_hint = true;
                }
            }
            if found.is_none() {
                let cursor = map_w.read(&self.mapping_meta).mmap_cursor;
                let floor = self.layout.user_mappable.start;
                found = idx
                    .find_top_down_gap(cursor, floor, aligned_len)
                    .or_else(|| {
                        if cursor < self.layout.default_mmap_top {
                            idx.find_top_down_gap(self.layout.default_mmap_top, floor, aligned_len)
                        } else {
                            None
                        }
                    });
            }
            found.ok_or(MmError::OutOfMemory)?
        };

        let chosen_end = chosen_start + aligned_len;
        self.insert_vma_locked(
            thread,
            &mut map_w,
            &slot,
            chosen_start,
            chosen_end,
            prot,
            kind,
            vma_flags,
            file_offset,
            origin,
        )?;
        let meta = map_w.write(&self.mapping_meta);
        if !used_hint {
            meta.mmap_cursor = chosen_start;
        }
        meta.mapping_seq = meta.mapping_seq.wrapping_add(1);
        let (start, end) = (chosen_start, chosen_end);
        self.finish_placement(thread, as_handle, &slot, map_w, start, end, prot, device)?;
        Ok(chosen_start)
    }

    /// Install `device` over `[start, end)` under `AddressSpaceActive`, taken before `map_w`
    /// (which placed its VMA) is released, so no other mapping change comes in between.
    #[allow(clippy::too_many_arguments)]
    fn finish_placement(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        slot: &SpaceSlot,
        map_w: RowWriteGuard<'_, AddressSpace>,
        start: u64,
        end: u64,
        prot: Prot,
        device: Option<DeviceInstall>,
    ) -> Result<(), MmError> {
        let Some(device) = device else {
            return Ok(());
        };
        let Some(active_w) = self.active_lock.write(&self.as_table, as_handle) else {
            // The space is being freed: its hold must not drop under the mapping lock.
            drop(map_w);
            return Err(MmError::InvalidAddressSpace);
        };
        drop(map_w);
        let install = Some(DeviceRun::new(start, end, prot, device.map));
        let released = self
            .unmap_and_install_locked(active_w, slot, &[], install)
            .map_err(|e| self.undo_device_vma(thread, as_handle, true, start, end, e))?;
        self.release_slices(released);
        Ok(())
    }

    /// A device VMA whose mapping the platform refused is taken out again, but only if it
    /// is still there and uninstalled: another thread may have mapped the range since.
    fn undo_device_vma(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        is_device: bool,
        start: u64,
        end: u64,
        err: MmError,
    ) -> MmError {
        if !is_device {
            return err;
        }
        let Ok(slot) = self.get_slot(as_handle) else {
            return err;
        };
        let Some(mut map_w) = self.mapping_lock.write(&self.as_table, as_handle) else {
            return err;
        };
        let ours = slot
            .vma_index
            .try_read()
            .expect("mapping_lock guarantees exclusivity")
            .lookup(start)
            .is_some_and(|v| v.kind == MappingKind::Device && v.start == start && v.end == end);
        let Some(active_w) = self.active_lock.write(&self.as_table, as_handle) else {
            return err;
        };
        let installed = !slot
            .devices
            .try_read()
            .expect("active_lock guarantees exclusivity")
            .overlapping(start, end)
            .is_empty();
        if !ours || installed {
            return err;
        }
        // A device VMA has no extents or rmap entries: only the row and the platform range go.
        if let Ok((true, _)) =
            self.unmap_vmas_locked(thread, as_handle, &mut map_w, &slot, start, end)
        {
            map_w.write(&self.mapping_meta).mapping_seq =
                map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);
        }
        drop(map_w);
        // The driver may have replaced the range before refusing (platform `AGENTS.md` (3)).
        let _ = self
            .platform
            .unmap(slot.platform_space, GuestRange::new(start, end - start));
        drop(active_w);
        err
    }

    /// Convenience wrapper over [`Self::mmap_anonymous`] accepting raw Linux `PROT_*` bits.
    pub fn mmap_anonymous_abi(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot_bits: u32,
        flags: u32,
    ) -> Result<u64, MmError> {
        let prot = prot_from_abi(prot_bits)?;
        self.mmap_anonymous(thread, as_handle, addr, len, prot, flags)
    }

    /// Linux `munmap(2)`: unmap `[addr, align_up(addr + len))`, trimming or splitting
    /// overlapping VMAs, releasing `AddressSpaceMapping` before `Platform::unmap`, and
    /// freeing reclaimed extent subranges in `ExtentPool` with zero locks held.
    pub fn munmap(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
    ) -> Result<(), MmError> {
        let range = validate_user_range(&self.layout, addr, len)?;
        let start = range.start;
        let end = start + range.len;

        let slot = self.get_slot(as_handle)?;
        let mut map_w = self
            .mapping_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;

        let (changed, pending_unpins) =
            self.unmap_vmas_locked(thread, as_handle, &mut map_w, &slot, start, end)?;
        if !changed {
            debug_assert!(pending_unpins.is_empty());
            return Ok(());
        }
        map_w.write(&self.mapping_meta).mapping_seq =
            map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);

        // Acquire AddressSpaceActive exclusive, then drop AddressSpaceMapping BEFORE Platform::unmap.
        let Some(active_w) = self.active_lock.write(&self.as_table, as_handle) else {
            drop(map_w);
            self.release_pending_rmap_unpins(thread, &pending_unpins);
            return Err(MmError::InvalidAddressSpace);
        };
        drop(map_w);

        let unmap_res = self.unmap_active_range_locked(active_w, &slot, start, end);
        self.release_pending_rmap_unpins(thread, &pending_unpins);
        let released = unmap_res?;
        self.release_slices(released);
        Ok(())
    }
}
