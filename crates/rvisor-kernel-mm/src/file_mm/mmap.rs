//! File-backed `mmap` (`MAP_SHARED` and `MAP_PRIVATE`) and bulk resident
//! prefaulting (`prefault_file_range`) on [`MmManager`].

use core::sync::atomic::Ordering;
use std::sync::Arc;

use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_FIXED_NOREPLACE, MAP_PRIVATE, MAP_SHARED, MAP_STACK,
};
use rvisor_kernel_core::kind::{AddressSpace, FileContent};
use rvisor_kernel_core::{GuestRange, Platform, Prot};
use rvisor_kernel_frames::ExtentSlice;
use rvisor_kernel_table::{Handle, RegisteredThread, held_lock_count};

use crate::active::ActiveRun;
use crate::error::MmError;
use crate::file_content::{RmapEntry, valid_file_pages};
use crate::space::{MmManager, PAGE_SIZE_U64};
use crate::types::{MappingFlags, VmaOrigin, align_down, prot_from_abi};
use crate::vma::{validate_and_align_len, validate_user_range};

impl<P: Platform> MmManager<P> {
    // =========================================================================
    // File-backed mmap (MAP_SHARED and MAP_PRIVATE)
    // =========================================================================

    /// Linux file-backed `mmap(2)` accepting kernel [`Prot`], UAPI `MAP_*` `flags`,
    /// a [`FileContent`] handle, and page-aligned `file_offset`.
    ///
    /// - Validates `file_offset & 4095 == 0`, no offset overflow, Rule H2 reserved holes,
    ///   and trampoline immutability.
    /// - Supports `MAP_SHARED`, `MAP_PRIVATE`, `MAP_FIXED`, `MAP_FIXED_NOREPLACE`, and
    ///   hint / top-down VA placement.
    /// - Registers the mapping in `file_content`'s reverse map under
    ///   `AddressSpaceMapping (40)` -> `FileContent (50)` and cleanly removes superseded
    ///   rmap entries on `MAP_FIXED` replacement.
    #[allow(clippy::too_many_arguments)]
    pub fn mmap_file(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
        flags: u32,
        file_content: Handle<FileContent>,
        file_offset: u64,
    ) -> Result<u64, MmError> {
        self.mmap_file_ext(
            thread,
            as_handle,
            addr,
            len,
            prot,
            flags,
            file_content,
            file_offset,
            MappingFlags::default(),
        )
    }

    /// [`Self::mmap_file`] recording `extra` VMA flags (e.g. [`MappingFlags::NO_MAYWRITE`]).
    #[allow(clippy::too_many_arguments)]
    pub fn mmap_file_ext(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
        flags: u32,
        file_content: Handle<FileContent>,
        file_offset: u64,
        extra: MappingFlags,
    ) -> Result<u64, MmError> {
        self.mmap_file_ext_with_origin(
            thread,
            as_handle,
            addr,
            len,
            prot,
            flags,
            file_content,
            file_offset,
            extra,
            None,
        )
    }

    /// [`Self::mmap_file_ext`] attaching optional `/proc/<pid>/maps` [`VmaOrigin`] metadata.
    #[allow(clippy::too_many_arguments)]
    pub fn mmap_file_ext_with_origin(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
        flags: u32,
        file_content: Handle<FileContent>,
        file_offset: u64,
        extra: MappingFlags,
        origin: Option<Arc<VmaOrigin>>,
    ) -> Result<u64, MmError> {
        if extra.contains(MappingFlags::NO_MAYWRITE) && prot.write() && flags & MAP_SHARED != 0 {
            return Err(MmError::PermissionDenied);
        }
        let aligned_len = validate_and_align_len(&self.layout, len)?;

        if !file_offset.is_multiple_of(self.layout.page_size) {
            return Err(MmError::InvalidArgument);
        }
        if file_offset.checked_add(aligned_len).is_none() {
            return Err(MmError::InvalidArgument);
        }

        let is_private = (flags & MAP_PRIVATE) != 0;
        let is_shared = (flags & MAP_SHARED) != 0;
        if is_private == is_shared {
            return Err(MmError::InvalidArgument);
        }
        if (flags & MAP_ANONYMOUS) != 0 {
            return Err(MmError::InvalidArgument);
        }
        let allowed_flags = MAP_PRIVATE | MAP_SHARED | MAP_FIXED | MAP_FIXED_NOREPLACE | MAP_STACK;
        if (flags & !allowed_flags) != 0 {
            return Err(MmError::InvalidArgument);
        }

        // Validate FileContent handle up front before acquiring address-space locks.
        let fc_slot = self.get_fc_slot(file_content)?;

        let is_fixed_noreplace = (flags & MAP_FIXED_NOREPLACE) != 0;
        let is_fixed = (flags & MAP_FIXED) != 0;

        let mut vma_flags = MappingFlags::FILE.union(extra);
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
                let vma_h = self.insert_file_vma_locked(
                    thread,
                    &mut map_w,
                    &slot,
                    start,
                    end,
                    prot,
                    vma_flags,
                    file_content,
                    file_offset,
                    origin,
                )?;
                if let Err(e) = self.rmap_insert_under_mapping_lock(
                    file_content,
                    &fc_slot,
                    RmapEntry::new(
                        as_handle,
                        vma_h,
                        start,
                        end - start,
                        file_offset,
                        is_shared,
                        prot,
                    ),
                ) {
                    self.remove_single_vma_locked(thread, &mut map_w, &slot, vma_h);
                    return Err(e);
                }
                map_w.write(&self.mapping_meta).mapping_seq =
                    map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);
                return Ok(start);
            }

            // MAP_FIXED: check immutable overlaps and verify FileContent is still live before unmapping.
            let has_overlap = {
                let idx = slot
                    .vma_index
                    .try_read()
                    .expect("mapping_lock guarantees exclusivity");
                if idx.overlaps_immutable(start, end) {
                    return Err(MmError::ImmutableMapping);
                }
                idx.overlaps_any(start, end)
            };
            if !self.fc_table.is_live(file_content) {
                return Err(MmError::InvalidFileContent);
            }
            let (had_overlap, pending_unpins) = if has_overlap {
                self.unmap_vmas_locked(thread, as_handle, &mut map_w, &slot, start, end)?
            } else {
                (false, Vec::new())
            };
            let vma_h = match self.insert_file_vma_locked(
                thread,
                &mut map_w,
                &slot,
                start,
                end,
                prot,
                vma_flags,
                file_content,
                file_offset,
                origin,
            ) {
                Ok(h) => h,
                Err(e) => {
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
            };
            if let Err(e) = self.rmap_insert_under_mapping_lock(
                file_content,
                &fc_slot,
                RmapEntry::new(
                    as_handle,
                    vma_h,
                    start,
                    end - start,
                    file_offset,
                    is_shared,
                    prot,
                ),
            ) {
                self.remove_single_vma_locked(thread, &mut map_w, &slot, vma_h);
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
                let unmap_res = self.unmap_active_range_locked(active_w, &slot, start, end);
                self.release_pending_rmap_unpins(thread, &pending_unpins);
                let released = unmap_res?;
                self.release_slices(released);
            }
            return Ok(start);
        }

        // Non-fixed file mmap: try page-aligned hint if valid & free, else top-down gap.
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
        let vma_h = self.insert_file_vma_locked(
            thread,
            &mut map_w,
            &slot,
            chosen_start,
            chosen_end,
            prot,
            vma_flags,
            file_content,
            file_offset,
            origin,
        )?;
        if let Err(e) = self.rmap_insert_under_mapping_lock(
            file_content,
            &fc_slot,
            RmapEntry::new(
                as_handle,
                vma_h,
                chosen_start,
                aligned_len,
                file_offset,
                is_shared,
                prot,
            ),
        ) {
            self.remove_single_vma_locked(thread, &mut map_w, &slot, vma_h);
            return Err(e);
        }

        let meta = map_w.write(&self.mapping_meta);
        if !used_hint {
            meta.mmap_cursor = chosen_start;
        }
        meta.mapping_seq = meta.mapping_seq.wrapping_add(1);
        Ok(chosen_start)
    }

    /// Convenience wrapper over [`Self::mmap_file`] accepting raw Linux `PROT_*` bits.
    #[allow(clippy::too_many_arguments)]
    pub fn mmap_file_abi(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot_bits: u32,
        flags: u32,
        file_content: Handle<FileContent>,
        file_offset: u64,
    ) -> Result<u64, MmError> {
        let prot = prot_from_abi(prot_bits)?;
        self.mmap_file(
            thread,
            as_handle,
            addr,
            len,
            prot,
            flags,
            file_content,
            file_offset,
        )
    }

    /// Bulk-install guest page-table mappings for already-resident [`FileContent`]
    /// extents overlapping `[start_va, start_va + len)` in `as_handle`.
    ///
    /// - Installs one `Platform::map` per contiguous resident extent sub-run that is
    ///   not yet backed in `as_handle`'s `ActiveState`.
    /// - Respects VMA protections and copy-on-write invariants:
    ///   - `MAP_PRIVATE` VMAs are installed read-only (`vma.prot & !Prot::WRITE`) so
    ///     subsequent writes still fault and copy-on-write without mutating `FileContent`.
    ///   - `MAP_SHARED` VMAs backed by `cow_on_write` extents are installed read-only
    ///     so subsequent writes still trigger copy-up and dirty tracking.
    ///   - VMAs whose effective install protection is `Prot::NONE` (including write-only
    ///     writable VMAs) are skipped so writes fault normally.
    /// - Never triggers lazy `FileBacking::page_in` for non-resident gaps; missing pages
    ///   continue to demand-fault on first guest access.
    ///
    /// Returns the number of 4 KiB pages newly installed into `Platform`.
    pub fn prefault_file_range(
        &self,
        as_handle: Handle<AddressSpace>,
        start_va: u64,
        len: u64,
    ) -> Result<u64, MmError> {
        debug_assert_eq!(
            held_lock_count(),
            0,
            "prefault_file_range must be invoked with zero kernel locks held"
        );
        if len == 0 {
            return Ok(0);
        }
        if !start_va.is_multiple_of(PAGE_SIZE_U64) || !len.is_multiple_of(PAGE_SIZE_U64) {
            return Err(MmError::InvalidArgument);
        }
        let end_va = start_va.checked_add(len).ok_or(MmError::InvalidArgument)?;
        let slot = self.get_slot(as_handle)?;

        let mut total_installed = 0u64;
        let mut cursor = start_va;

        while cursor < end_va {
            let map_r = self
                .mapping_lock
                .read(&self.as_table, as_handle)
                .ok_or(MmError::InvalidAddressSpace)?;

            let next_vma = {
                let idx = slot
                    .vma_index
                    .try_read()
                    .expect("mapping_lock guarantees reader safety");
                let entries = idx.entries();
                let pos = entries.partition_point(|e| e.end <= cursor);
                entries.get(pos).copied().filter(|e| e.start < end_va)
            };
            let Some(vma) = next_vma else {
                break;
            };

            let ov_start = cursor.max(vma.start);
            let ov_end = end_va.min(vma.end);
            cursor = ov_end;

            if !vma.is_file_backed() || vma.prot == Prot::NONE {
                continue;
            }
            let ro_prot = Prot(vma.prot.0 & !Prot::WRITE.0);
            if vma.flags.is_private() && ro_prot == Prot::NONE {
                continue;
            }

            let fc = vma.file_content;
            let Ok(fc_slot) = self.get_fc_slot(fc) else {
                continue;
            };

            // Lock hierarchy: AddressSpaceMapping (40, read) -> FileContent (50, read)
            // -> AddressSpaceActive (100, write), then DROP Level 40 before Platform::map!
            let Some(fc_r) = self.fc_lock.read(&self.fc_table, fc) else {
                continue;
            };
            let mut active_w = self
                .active_lock
                .write(&self.as_table, as_handle)
                .ok_or(MmError::InvalidAddressSpace)?;
            drop(map_r);

            let vma_fp_start = vma.file_offset_at(ov_start) / PAGE_SIZE_U64;
            let vma_fp_end = vma.file_offset_at(ov_end) / PAGE_SIZE_U64;

            let resident_extents: Vec<(u64, ExtentSlice, bool)> = {
                let st = fc_slot
                    .state
                    .try_read()
                    .expect("fc_lock guarantees reader safety");
                if st.destroyed {
                    Vec::new()
                } else {
                    let eof_pages = valid_file_pages(st.size);
                    let clamped_fp_end = vma_fp_end.min(eof_pages);
                    if vma_fp_start >= clamped_fp_end {
                        Vec::new()
                    } else {
                        let exts = st.extents.extents();
                        let lo = exts.partition_point(|e| e.end_page() <= vma_fp_start);
                        let mut out = Vec::new();
                        for ext in &exts[lo..] {
                            if ext.file_page >= clamped_fp_end {
                                break;
                            }
                            let s = ext.file_page.max(vma_fp_start);
                            let e = ext.end_page().min(clamped_fp_end);
                            if s < e {
                                let rel = (s - ext.file_page) as u32;
                                let cnt = (e - s) as u32;
                                if let Ok(sub) = ext.slice.subrange(rel, cnt) {
                                    out.push((s, sub, ext.cow_on_write));
                                }
                            }
                        }
                        out
                    }
                }
            };

            if resident_extents.is_empty() {
                drop(active_w);
                drop(fc_r);
                continue;
            }

            let unbacked_gaps = {
                let active = slot
                    .active
                    .try_read()
                    .expect("active_lock guarantees exclusivity");
                active.unbacked_gaps(ov_start, ov_end)
            };

            if unbacked_gaps.is_empty() {
                drop(active_w);
                drop(fc_r);
                continue;
            }

            let mut ei = 0usize;
            let mut gi = 0usize;
            let mut newly_installed_in_vma = 0u64;
            let mut map_err: Option<MmError> = None;

            while ei < resident_extents.len() && gi < unbacked_gaps.len() {
                let (ext_fp, ext_slice, cow_on_write) = resident_extents[ei];
                let ext_va_start = ov_start + (ext_fp - vma_fp_start) * PAGE_SIZE_U64;
                let ext_va_end = ext_va_start + (ext_slice.page_count as u64) * PAGE_SIZE_U64;

                let (gap_va_start, gap_pages) = unbacked_gaps[gi];
                let gap_va_end = gap_va_start + (gap_pages as u64) * PAGE_SIZE_U64;

                let run_va_start = ext_va_start.max(gap_va_start);
                let run_va_end = ext_va_end.min(gap_va_end);

                if run_va_start < run_va_end {
                    let target_prot =
                        if vma.flags.is_private() || (vma.prot.write() && cow_on_write) {
                            ro_prot
                        } else {
                            vma.prot
                        };
                    if target_prot != Prot::NONE {
                        let rel_pages = ((run_va_start - ext_va_start) / PAGE_SIZE_U64) as u32;
                        let run_pages = ((run_va_end - run_va_start) / PAGE_SIZE_U64) as u32;
                        let sub_slice = ext_slice
                            .subrange(rel_pages, run_pages)
                            .expect("prefault intersection subrange in bounds");
                        let run_file_page = ext_fp + u64::from(rel_pages);

                        match self.pool.share_range(sub_slice) {
                            Ok(mapped_slice) => {
                                let extent_run = match self.pool.extent_run(mapped_slice) {
                                    Ok(r) => r,
                                    Err(e) => {
                                        let _ = self.pool.release_range(mapped_slice);
                                        map_err = Some(MmError::from(e));
                                        break;
                                    }
                                };
                                if target_prot.write() {
                                    fc_slot.dirty.store(true, Ordering::Release);
                                    let _ = self.pool.mark_slice_dirty(mapped_slice);
                                }
                                let guest_range = GuestRange::new(
                                    run_va_start,
                                    (run_pages as u64) * PAGE_SIZE_U64,
                                );
                                if let Err(e) = self.platform.map_extent(
                                    slot.platform_space,
                                    guest_range,
                                    extent_run,
                                    target_prot,
                                ) {
                                    let _ = self.pool.release_range(mapped_slice);
                                    map_err = Some(MmError::from(e));
                                    break;
                                }
                                let mut active = slot
                                    .active
                                    .try_write()
                                    .expect("active_lock guarantees exclusivity");
                                active.insert(ActiveRun::new_file(
                                    run_va_start,
                                    mapped_slice,
                                    vma.prot,
                                    Some(target_prot),
                                    vma.flags,
                                    fc,
                                    run_file_page,
                                    false,
                                ));
                                newly_installed_in_vma += u64::from(run_pages);
                            }
                            Err(e) => {
                                map_err = Some(MmError::from(e));
                                break;
                            }
                        }
                    }
                }

                if ext_va_end <= gap_va_end {
                    ei += 1;
                } else {
                    gi += 1;
                }
            }

            if newly_installed_in_vma > 0 {
                let (backed, installed) = {
                    let active = slot
                        .active
                        .try_read()
                        .expect("active_lock guarantees exclusivity");
                    (active.backed_pages(), active.installed_pages())
                };
                self.bump_active_meta(&mut active_w, backed, installed);
                total_installed += newly_installed_in_vma;
            }
            drop(active_w);
            drop(fc_r);

            if let Some(err) = map_err {
                return Err(err);
            }
        }

        Ok(total_installed)
    }
}
