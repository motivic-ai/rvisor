//! File-backed page-fault resolution (`SIGBUS`, `MAP_SHARED`, `MAP_PRIVATE` CoW,
//! fault-around, and `ptrace` imprecise-access handling) on [`MmManager`].

use core::sync::atomic::Ordering;

use rvisor_kernel_core::kind::{AddressSpace, FileContent};
use rvisor_kernel_core::{Access, GuestRange, Platform, Prot};
use rvisor_kernel_frames::{ExtentSlice, PAGE_SIZE};
use rvisor_kernel_table::{Handle, RowReadGuard, held_lock_count};

use crate::active::ActiveRun;
use crate::error::{FaultError, FaultResolution, MmError};
use crate::file_content::{FileExtent, valid_file_pages};
use crate::space::{
    MmManager, PAGE_SIZE_U64, SpaceSlot, ZERO_PAGE, prot_allows_read, prot_satisfies_access,
    ro_prot_needs_write,
};
use crate::types::MappingFlags;
use crate::vma::VmaEntry;

use super::page_in::BackingPopulateResult;

impl<P: Platform> MmManager<P> {
    // =========================================================================
    // File-backed page-fault resolution (SIGBUS / MAP_SHARED / MAP_PRIVATE / ptrace)
    // =========================================================================

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle_file_fault(
        &self,
        as_handle: Handle<AddressSpace>,
        slot: &SpaceSlot,
        addr: u64,
        page_va: u64,
        access: Access,
        initial_map_r: RowReadGuard<'_, AddressSpace>,
        initial_vma: VmaEntry,
    ) -> Result<FaultResolution, FaultError> {
        let page_range = GuestRange::new(page_va, self.layout.page_size);
        let mut did_cow_up = false;
        let mut first_attempt = Some((initial_map_r, initial_vma));

        loop {
            let (map_r, vma) = match first_attempt.take() {
                Some(pair) => pair,
                None => {
                    let map_r = self
                        .mapping_lock
                        .read(&self.as_table, as_handle)
                        .ok_or(FaultError::InvalidAddressSpace)?;
                    let Some(vma) = slot
                        .vma_index
                        .try_read()
                        .expect("mapping_lock guarantees reader safety")
                        .lookup(addr)
                    else {
                        return Err(FaultError::map_error(addr));
                    };
                    if vma.prot == Prot::NONE
                        || (access == Access::READ && !prot_allows_read(vma.prot))
                        || (access == Access::WRITE && !vma.prot.write())
                        || (access == Access::EXEC && !vma.prot.exec())
                    {
                        return Err(FaultError::access_error(addr));
                    }
                    if !vma.is_file_backed() {
                        drop(map_r);
                        return self.handle_fault(as_handle, addr, access);
                    }
                    (map_r, vma)
                }
            };

            let fc = vma.file_content;
            let file_page = vma.file_offset_at(page_va) / PAGE_SIZE_U64;
            let fc_slot = self
                .get_fc_slot(fc)
                .map_err(|_| FaultError::bus_error(addr))?;

            // Acquire FileContent (50, read) strictly AFTER AddressSpaceMapping (40, read).
            let fc_r = self
                .fc_lock
                .read(&self.fc_table, fc)
                .ok_or_else(|| FaultError::bus_error(addr))?;

            let (file_size, backing_valid_bytes, fc_ext_opt) = {
                let st = fc_slot
                    .state
                    .try_read()
                    .expect("fc_lock guarantees reader safety");
                if st.destroyed {
                    return Err(FaultError::bus_error(addr));
                }
                (st.size, st.backing_valid_bytes, st.extents.find(file_page))
            };

            // Linux SIGBUS check: page completely beyond align_up(file_size, PAGE_SIZE).
            if file_page >= valid_file_pages(file_size) {
                return Err(FaultError::bus_error(addr));
            }

            // Acquire AddressSpaceActive (100, write) strictly AFTER Level 40 & Level 50,
            // then IMMEDIATELY drop AddressSpaceMapping (40) BEFORE any Platform call!
            let mut active_w = self
                .active_lock
                .write(&self.as_table, as_handle)
                .ok_or(FaultError::InvalidAddressSpace)?;
            drop(map_r);

            let existing = {
                let active = slot
                    .active
                    .try_read()
                    .expect("active_lock guarantees exclusivity");
                active.find(page_va).map(|r| {
                    (
                        r.slice_for_page(page_va),
                        r.installed_prot,
                        r.is_cow_private,
                    )
                })
            };

            // Fast path 1: Already-CoW-broken MAP_PRIVATE page (e.g., inherited across fork_cow
            // or previously broken on a sparse hole) — resolve without touching FileContent cache!
            if let Some((cur_slice, installed_opt, true)) = existing {
                drop(fc_r);
                let mut slice_to_release: Option<ExtentSlice> = None;
                let res = self.resolve_cow_private_file_page(
                    slot,
                    &mut active_w,
                    vma,
                    addr,
                    page_va,
                    page_range,
                    access,
                    cur_slice,
                    installed_opt,
                    &mut slice_to_release,
                )?;
                drop(active_w);
                if let Some(old) = slice_to_release {
                    let _ = self.pool.release_range(old);
                }
                return Ok(res);
            }

            // Fast path 2: Page is missing from FileContent cache (hole or lazy backing).
            let Some(fc_ext) = fc_ext_opt else {
                let has_valid_backing =
                    fc_slot.backing.is_some() && file_page < valid_file_pages(backing_valid_bytes);
                let ro_prot = Prot(vma.prot.0 & !Prot::WRITE.0);
                // Direct explicit WRITE on a MAP_PRIVATE sparse hole with no valid lazy backing:
                // allocate a private zero page directly without populating FileContent's cache.
                if vma.flags.is_private()
                    && !has_valid_backing
                    && vma.prot.write()
                    && (access == Access::WRITE || ro_prot_needs_write(ro_prot, access))
                {
                    let new_slice = self.pool.alloc_extent(1)?;
                    let extent_run = match self.pool.extent_run(new_slice) {
                        Ok(r) => r,
                        Err(e) => {
                            let _ = self.pool.release_range(new_slice);
                            return Err(FaultError::from(e));
                        }
                    };
                    if vma.prot.write() {
                        let _ = self.pool.mark_slice_dirty(new_slice);
                    }
                    if let Err(e) = self.platform.map_extent(
                        slot.platform_space,
                        page_range,
                        extent_run,
                        vma.prot,
                    ) {
                        let _ = self.pool.release_range(new_slice);
                        return Err(FaultError::from(e));
                    }
                    let (backed, installed, old) = self.commit_file_active_page(
                        slot,
                        page_va,
                        new_slice,
                        vma.prot,
                        Some(vma.prot),
                        vma.flags,
                        fc,
                        file_page,
                        true,
                    );
                    self.bump_active_meta(&mut active_w, backed, installed);
                    drop(active_w);
                    drop(fc_r);
                    if let Some(s) = old {
                        let _ = self.pool.release_range(s);
                    }
                    return Ok(FaultResolution::CowBroken {
                        page_va,
                        installed_prot: vma.prot,
                    });
                }

                // Drop ALL locks before lazy backing page-in or zero-page cache population!
                drop(active_w);
                drop(fc_r);
                debug_assert_eq!(
                    held_lock_count(),
                    0,
                    "must hold zero locks before populating missing file page"
                );

                if has_valid_backing {
                    match self
                        .populate_backing_page_unlocked(fc, &fc_slot, file_page)
                        .map_err(|e| match e {
                            MmError::OutOfMemory => FaultError::OutOfMemory,
                            MmError::Frame(fe) => FaultError::from(fe),
                            _ => FaultError::bus_error(addr),
                        })? {
                        BackingPopulateResult::Populated => {}
                        BackingPopulateResult::ZeroRun {
                            file_page_start,
                            page_count,
                            direct_private,
                        } => {
                            let wants_write = vma.prot.write()
                                && (access == Access::WRITE
                                    || ro_prot_needs_write(ro_prot, access));
                            if vma.flags.is_private() && direct_private {
                                if let Some(res) = self.map_direct_private_zero_run(
                                    as_handle,
                                    slot,
                                    addr,
                                    page_va,
                                    access,
                                    fc,
                                    &fc_slot,
                                    file_page,
                                    file_page_start,
                                    page_count,
                                )? {
                                    return Ok(res);
                                }
                            } else if vma.flags.is_private() && wants_write {
                                if let Some(res) = self.map_direct_private_zero_run(
                                    as_handle, slot, addr, page_va, access, fc, &fc_slot,
                                    file_page, file_page, 1,
                                )? {
                                    return Ok(res);
                                }
                            } else {
                                self.populate_zero_file_run_unlocked(
                                    fc,
                                    &fc_slot,
                                    file_page,
                                    file_page_start,
                                    page_count,
                                    addr,
                                )?;
                            }
                        }
                    }
                } else {
                    self.populate_zero_file_run_unlocked(
                        fc, &fc_slot, file_page, file_page, 1, addr,
                    )?;
                }
                continue;
            };

            // Page IS resident in FileContent's cache (`fc_ext`).
            // Hold `fc_r (50)` + `active_w (100)` with `AddressSpaceMapping (40)` dropped.
            // Always drop `fc_r` right after acquiring/copying the backing slice so `FileContent`
            // is never held across `Platform::map`.
            let fc_slice = fc_ext.slice_for_page(file_page);
            let cow_on_write = fc_ext.cow_on_write;
            if vma.flags.is_private() {
                // MAP_PRIVATE clean page.
                let ro_prot = Prot(vma.prot.0 & !Prot::WRITE.0);
                let wants_write = match existing {
                    Some((_, Some(cur_prot), false)) => {
                        vma.prot.write()
                            && !cur_prot.write()
                            && (access == Access::WRITE
                                || access.is_imprecise()
                                || ro_prot_needs_write(ro_prot, access))
                    }
                    _ => {
                        vma.prot.write()
                            && (access == Access::WRITE || ro_prot_needs_write(ro_prot, access))
                    }
                };

                if wants_write {
                    // Break CoW into a private extent without mutating FileContent!
                    let (new_slice, new_run) = self.alloc_cow_copy(fc_slice)?;
                    drop(fc_r);
                    // Ensure partial EOF tail is zeroed on the private copy per Linux semantics.
                    let eof_page = file_size / PAGE_SIZE_U64;
                    let eof_off = (file_size % PAGE_SIZE_U64) as usize;
                    if file_page == eof_page && eof_off != 0 {
                        let _ = self.pool.copy_to_guest(
                            new_slice.extent,
                            eof_off as u64,
                            &ZERO_PAGE[..PAGE_SIZE - eof_off],
                        );
                    }
                    if let Err(e) =
                        self.platform
                            .map_extent(slot.platform_space, page_range, new_run, vma.prot)
                    {
                        let _ = self.pool.release_range(new_slice);
                        return Err(FaultError::from(e));
                    }
                    let (backed, installed, old) = self.commit_file_active_page(
                        slot,
                        page_va,
                        new_slice,
                        vma.prot,
                        Some(vma.prot),
                        vma.flags,
                        fc,
                        file_page,
                        true,
                    );
                    self.bump_active_meta(&mut active_w, backed, installed);
                    drop(active_w);
                    if let Some(s) = old {
                        let _ = self.pool.release_range(s);
                    }
                    return Ok(FaultResolution::CowBroken {
                        page_va,
                        installed_prot: vma.prot,
                    });
                }

                // Read/exec fault (or first imprecise Access::UNKNOWN) on MAP_PRIVATE: map RO!
                if let Some((cur_slice, Some(cur_prot), false)) = existing
                    && cur_slice == fc_slice
                {
                    drop(fc_r);
                    if !cur_prot.contains(ro_prot) {
                        self.platform
                            .protect(slot.platform_space, page_range, ro_prot)?;
                        let (backed, installed) = {
                            let mut active = slot
                                .active
                                .try_write()
                                .expect("active_lock guarantees exclusivity");
                            active.set_page_installed_prot(page_va, Some(ro_prot));
                            (active.backed_pages(), active.installed_pages())
                        };
                        self.bump_active_meta(&mut active_w, backed, installed);
                        return Ok(FaultResolution::Upgraded {
                            page_va,
                            installed_prot: ro_prot,
                        });
                    } else if !access.is_imprecise() && prot_satisfies_access(cur_prot, access) {
                        return Ok(FaultResolution::AlreadyMapped {
                            page_va,
                            installed_prot: cur_prot,
                        });
                    } else {
                        return Err(FaultError::access_error(addr));
                    }
                }

                if existing.is_none() {
                    let (run_start_va, run_file_page, sub_slice) = self
                        .compute_file_fault_around_window(
                            slot, vma, page_va, file_page, file_size, fc_ext,
                        );
                    let mapped_slice = self.pool.share_range(sub_slice)?;
                    drop(fc_r);
                    let extent_run = match self.pool.extent_run(mapped_slice) {
                        Ok(r) => r,
                        Err(e) => {
                            let _ = self.pool.release_range(mapped_slice);
                            return Err(FaultError::from(e));
                        }
                    };
                    let run_range = GuestRange::new(
                        run_start_va,
                        (mapped_slice.page_count as u64) * PAGE_SIZE_U64,
                    );
                    if let Err(e) = self.platform.map_extent(
                        slot.platform_space,
                        run_range,
                        extent_run,
                        ro_prot,
                    ) {
                        let _ = self.pool.release_range(mapped_slice);
                        return Err(FaultError::from(e));
                    }
                    let (backed, installed) = {
                        let mut active = slot
                            .active
                            .try_write()
                            .expect("active_lock guarantees exclusivity");
                        active.insert(ActiveRun::new_file(
                            run_start_va,
                            mapped_slice,
                            vma.prot,
                            Some(ro_prot),
                            vma.flags,
                            fc,
                            run_file_page,
                            false,
                        ));
                        (active.backed_pages(), active.installed_pages())
                    };
                    self.bump_active_meta(&mut active_w, backed, installed);
                    drop(active_w);
                    return Ok(FaultResolution::Mapped {
                        page_va,
                        installed_prot: ro_prot,
                    });
                }

                let mapped_slice = self.pool.share_range(fc_slice)?;
                drop(fc_r);
                let extent_run = match self.pool.extent_run(mapped_slice) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = self.pool.release_range(mapped_slice);
                        return Err(FaultError::from(e));
                    }
                };
                if let Err(e) =
                    self.platform
                        .map_extent(slot.platform_space, page_range, extent_run, ro_prot)
                {
                    let _ = self.pool.release_range(mapped_slice);
                    return Err(FaultError::from(e));
                }
                let (backed, installed, old) = self.commit_file_active_page(
                    slot,
                    page_va,
                    mapped_slice,
                    vma.prot,
                    Some(ro_prot),
                    vma.flags,
                    fc,
                    file_page,
                    false,
                );
                self.bump_active_meta(&mut active_w, backed, installed);
                drop(active_w);
                if let Some(s) = old {
                    let _ = self.pool.release_range(s);
                }
                return Ok(FaultResolution::Mapped {
                    page_va,
                    installed_prot: ro_prot,
                });
            }

            // MAP_SHARED file page.
            let ro_prot = Prot(vma.prot.0 & !Prot::WRITE.0);
            let wants_write = match existing {
                Some((_, Some(cur_prot), _)) => {
                    vma.prot.write()
                        && !cur_prot.write()
                        && (access == Access::WRITE
                            || access.is_imprecise()
                            || ro_prot_needs_write(ro_prot, access))
                }
                _ => {
                    vma.prot.write()
                        && (access == Access::WRITE || ro_prot_needs_write(ro_prot, access))
                }
            };

            if wants_write && cow_on_write {
                // Drop active_w (100) and fc_r (50) -> perform copy-up under fc_lock (50) write
                // with synchronous rmap invalidation (`50 -> 100`), then retry from top!
                drop(active_w);
                drop(fc_r);
                debug_assert_eq!(
                    held_lock_count(),
                    0,
                    "must hold zero locks before MAP_SHARED copy-up escalation"
                );
                if self.copy_up_file_page_unlocked(fc, &fc_slot, file_page, addr)? {
                    did_cow_up = true;
                }
                continue;
            }

            let target_prot = if vma.prot.write() && cow_on_write {
                ro_prot
            } else {
                vma.prot
            };

            if let Some((cur_slice, Some(cur_prot), false)) = existing
                && cur_slice == fc_slice
            {
                drop(fc_r);
                if !cur_prot.contains(target_prot) {
                    if target_prot.write() {
                        fc_slot.dirty.store(true, Ordering::Release);
                        let _ = self.pool.mark_slice_dirty(fc_slice);
                    }
                    self.platform
                        .protect(slot.platform_space, page_range, target_prot)?;
                    let (backed, installed) = {
                        let mut active = slot
                            .active
                            .try_write()
                            .expect("active_lock guarantees exclusivity");
                        active.set_page_installed_prot(page_va, Some(target_prot));
                        (active.backed_pages(), active.installed_pages())
                    };
                    self.bump_active_meta(&mut active_w, backed, installed);
                    return Ok(if did_cow_up {
                        FaultResolution::CowBroken {
                            page_va,
                            installed_prot: target_prot,
                        }
                    } else {
                        FaultResolution::Upgraded {
                            page_va,
                            installed_prot: target_prot,
                        }
                    });
                } else if !access.is_imprecise() && prot_satisfies_access(cur_prot, access) {
                    return Ok(FaultResolution::AlreadyMapped {
                        page_va,
                        installed_prot: cur_prot,
                    });
                } else {
                    return Err(FaultError::access_error(addr));
                }
            }

            if !wants_write && !target_prot.write() && existing.is_none() {
                let (run_start_va, run_file_page, sub_slice) = self
                    .compute_file_fault_around_window(
                        slot, vma, page_va, file_page, file_size, fc_ext,
                    );
                let mapped_slice = self.pool.share_range(sub_slice)?;
                drop(fc_r);
                let extent_run = match self.pool.extent_run(mapped_slice) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = self.pool.release_range(mapped_slice);
                        return Err(FaultError::from(e));
                    }
                };
                let run_range = GuestRange::new(
                    run_start_va,
                    (mapped_slice.page_count as u64) * PAGE_SIZE_U64,
                );
                if let Err(e) = self.platform.map_extent(
                    slot.platform_space,
                    run_range,
                    extent_run,
                    target_prot,
                ) {
                    let _ = self.pool.release_range(mapped_slice);
                    return Err(FaultError::from(e));
                }
                let (backed, installed) = {
                    let mut active = slot
                        .active
                        .try_write()
                        .expect("active_lock guarantees exclusivity");
                    active.insert(ActiveRun::new_file(
                        run_start_va,
                        mapped_slice,
                        vma.prot,
                        Some(target_prot),
                        vma.flags,
                        fc,
                        run_file_page,
                        false,
                    ));
                    (active.backed_pages(), active.installed_pages())
                };
                self.bump_active_meta(&mut active_w, backed, installed);
                drop(active_w);
                return Ok(FaultResolution::Mapped {
                    page_va,
                    installed_prot: target_prot,
                });
            }

            let mapped_slice = self.pool.share_range(fc_slice)?;
            drop(fc_r);
            let extent_run = match self.pool.extent_run(mapped_slice) {
                Ok(r) => r,
                Err(e) => {
                    let _ = self.pool.release_range(mapped_slice);
                    return Err(FaultError::from(e));
                }
            };
            if target_prot.write() {
                fc_slot.dirty.store(true, Ordering::Release);
                let _ = self.pool.mark_slice_dirty(mapped_slice);
            }
            if let Err(e) =
                self.platform
                    .map_extent(slot.platform_space, page_range, extent_run, target_prot)
            {
                let _ = self.pool.release_range(mapped_slice);
                return Err(FaultError::from(e));
            }
            let (backed, installed, old) = self.commit_file_active_page(
                slot,
                page_va,
                mapped_slice,
                vma.prot,
                Some(target_prot),
                vma.flags,
                fc,
                file_page,
                false,
            );
            self.bump_active_meta(&mut active_w, backed, installed);
            drop(active_w);
            if let Some(s) = old {
                let _ = self.pool.release_range(s);
            }
            return Ok(if did_cow_up {
                FaultResolution::CowBroken {
                    page_va,
                    installed_prot: target_prot,
                }
            } else {
                FaultResolution::Mapped {
                    page_va,
                    installed_prot: target_prot,
                }
            });
        }
    }

    /// Compute the resident contiguous file fault-around window `(run_start_va, run_file_page, sub_slice)`
    /// containing unbacked `page_va`, clamped to:
    /// 1. `[vma.start, vma.end)`
    /// 2. `file_page < valid_file_pages(file_size)` (preserving `SIGBUS` past EOF)
    /// 3. The single already-resident contiguous [`FileExtent`] containing `file_page`
    ///    (never invoking `FileBacking::page_in` and always mapping in one `Platform::map`)
    /// 4. The unoccupied gap in `ActiveState` (never overwriting any existing run or CoW page)
    /// 5. An aligned `self.file_fault_around_pages` window around `page_va`.
    ///
    /// Caller holds `active_lock` exclusively and has verified `page_va` is not in `ActiveState`.
    fn compute_file_fault_around_window(
        &self,
        slot: &SpaceSlot,
        vma: VmaEntry,
        page_va: u64,
        file_page: u64,
        file_size: u64,
        fc_ext: FileExtent,
    ) -> (u64, u64, ExtentSlice) {
        if self.file_fault_around_pages <= 1 {
            return (page_va, file_page, fc_ext.slice_for_page(file_page));
        }

        let valid_pages = valid_file_pages(file_size);
        let fc_valid_end = fc_ext.end_page().min(valid_pages);
        let ext_below = file_page - fc_ext.file_page;
        let ext_above = fc_valid_end - file_page;
        let vma_below = (page_va - vma.start) / PAGE_SIZE_U64;
        let vma_above = (vma.end - page_va) / PAGE_SIZE_U64;

        let lo_va = page_va - ext_below.min(vma_below) * PAGE_SIZE_U64;
        let hi_va = page_va + ext_above.min(vma_above) * PAGE_SIZE_U64;

        let (gap_lo, gap_hi) = {
            let active = slot
                .active
                .try_read()
                .expect("active_lock guarantees exclusivity");
            active.unbacked_span(page_va, lo_va, hi_va)
        };

        let window_bytes = u64::from(self.file_fault_around_pages) * PAGE_SIZE_U64;
        let win_lo = (page_va / window_bytes) * window_bytes;
        let win_hi = win_lo.saturating_add(window_bytes);
        let run_start_va = gap_lo.max(win_lo);
        let run_end_va = gap_hi.min(win_hi);
        let run_pages = ((run_end_va - run_start_va) / PAGE_SIZE_U64) as u32;
        debug_assert!(run_pages >= 1 && run_pages <= self.file_fault_around_pages);

        let run_file_page = vma.file_offset_at(run_start_va) / PAGE_SIZE_U64;
        let rel_start = (run_file_page - fc_ext.file_page) as u32;
        let sub_slice = fc_ext
            .slice
            .subrange(rel_start, run_pages)
            .expect("fault-around run clamped within fc_ext");
        (run_start_va, run_file_page, sub_slice)
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_cow_private_file_page(
        &self,
        slot: &SpaceSlot,
        active_w: &mut rvisor_kernel_table::RowWriteGuard<'_, AddressSpace>,
        vma: VmaEntry,
        addr: u64,
        page_va: u64,
        page_range: GuestRange,
        access: Access,
        page_slice: ExtentSlice,
        installed_opt: Option<Prot>,
        slice_to_release: &mut Option<ExtentSlice>,
    ) -> Result<FaultResolution, FaultError> {
        let fc = vma.file_content;
        let file_page = vma.file_offset_at(page_va) / PAGE_SIZE_U64;
        match installed_opt {
            None => {
                let shared = self.pool.is_shared(page_slice);
                if shared && vma.prot.write() {
                    let ro_prot = Prot(vma.prot.0 & !Prot::WRITE.0);
                    if access == Access::WRITE || ro_prot_needs_write(ro_prot, access) {
                        let (new_slice, new_run) = self.alloc_cow_copy(page_slice)?;
                        if let Err(e) = self.platform.map_extent(
                            slot.platform_space,
                            page_range,
                            new_run,
                            vma.prot,
                        ) {
                            let _ = self.pool.release_range(new_slice);
                            return Err(FaultError::from(e));
                        }
                        let (backed, installed, old) = self.commit_file_active_page(
                            slot,
                            page_va,
                            new_slice,
                            vma.prot,
                            Some(vma.prot),
                            vma.flags,
                            fc,
                            file_page,
                            true,
                        );
                        self.bump_active_meta(active_w, backed, installed);
                        *slice_to_release = old;
                        Ok(FaultResolution::CowBroken {
                            page_va,
                            installed_prot: vma.prot,
                        })
                    } else {
                        let extent_run = self.pool.extent_run(page_slice)?;
                        self.platform.map_extent(
                            slot.platform_space,
                            page_range,
                            extent_run,
                            ro_prot,
                        )?;
                        let (backed, installed) = {
                            let mut active = slot
                                .active
                                .try_write()
                                .expect("active_lock guarantees exclusivity");
                            active.set_page_installed_prot(page_va, Some(ro_prot));
                            (active.backed_pages(), active.installed_pages())
                        };
                        self.bump_active_meta(active_w, backed, installed);
                        Ok(FaultResolution::Mapped {
                            page_va,
                            installed_prot: ro_prot,
                        })
                    }
                } else {
                    let extent_run = self.pool.extent_run(page_slice)?;
                    if vma.prot.write() {
                        let _ = self.pool.mark_slice_dirty(page_slice);
                    }
                    self.platform.map_extent(
                        slot.platform_space,
                        page_range,
                        extent_run,
                        vma.prot,
                    )?;
                    let (backed, installed) = {
                        let mut active = slot
                            .active
                            .try_write()
                            .expect("active_lock guarantees exclusivity");
                        active.set_page_installed_prot(page_va, Some(vma.prot));
                        (active.backed_pages(), active.installed_pages())
                    };
                    self.bump_active_meta(active_w, backed, installed);
                    Ok(FaultResolution::Mapped {
                        page_va,
                        installed_prot: vma.prot,
                    })
                }
            }
            Some(cur_prot) => {
                let ro_prot = Prot(vma.prot.0 & !Prot::WRITE.0);
                let wants_write = vma.prot.write()
                    && !cur_prot.write()
                    && (access == Access::WRITE
                        || access.is_imprecise()
                        || ro_prot_needs_write(ro_prot, access));
                if wants_write {
                    if self.pool.is_shared(page_slice) {
                        let (new_slice, new_run) = self.alloc_cow_copy(page_slice)?;
                        if let Err(e) = self.platform.map_extent(
                            slot.platform_space,
                            page_range,
                            new_run,
                            vma.prot,
                        ) {
                            let _ = self.pool.release_range(new_slice);
                            return Err(FaultError::from(e));
                        }
                        let (backed, installed, old) = self.commit_file_active_page(
                            slot,
                            page_va,
                            new_slice,
                            vma.prot,
                            Some(vma.prot),
                            vma.flags,
                            fc,
                            file_page,
                            true,
                        );
                        self.bump_active_meta(active_w, backed, installed);
                        *slice_to_release = old;
                        Ok(FaultResolution::CowBroken {
                            page_va,
                            installed_prot: vma.prot,
                        })
                    } else {
                        let _ = self.pool.mark_slice_dirty(page_slice);
                        self.platform
                            .protect(slot.platform_space, page_range, vma.prot)?;
                        let (backed, installed) = {
                            let mut active = slot
                                .active
                                .try_write()
                                .expect("active_lock guarantees exclusivity");
                            active.set_page_installed_prot(page_va, Some(vma.prot));
                            (active.backed_pages(), active.installed_pages())
                        };
                        self.bump_active_meta(active_w, backed, installed);
                        Ok(FaultResolution::Upgraded {
                            page_va,
                            installed_prot: vma.prot,
                        })
                    }
                } else {
                    let safe_prot = self.safe_installed_prot(slot, vma.prot, vma.flags, page_slice);
                    if !cur_prot.contains(safe_prot) {
                        if safe_prot.write() {
                            let _ = self.pool.mark_slice_dirty(page_slice);
                        }
                        self.platform
                            .protect(slot.platform_space, page_range, safe_prot)?;
                        let (backed, installed) = {
                            let mut active = slot
                                .active
                                .try_write()
                                .expect("active_lock guarantees exclusivity");
                            active.set_page_installed_prot(page_va, Some(safe_prot));
                            (active.backed_pages(), active.installed_pages())
                        };
                        self.bump_active_meta(active_w, backed, installed);
                        Ok(FaultResolution::Upgraded {
                            page_va,
                            installed_prot: safe_prot,
                        })
                    } else if !access.is_imprecise() && prot_satisfies_access(cur_prot, access) {
                        Ok(FaultResolution::AlreadyMapped {
                            page_va,
                            installed_prot: cur_prot,
                        })
                    } else {
                        Err(FaultError::access_error(addr))
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_file_active_page(
        &self,
        slot: &SpaceSlot,
        page_va: u64,
        new_slice: ExtentSlice,
        vma_prot: Prot,
        installed_prot: Option<Prot>,
        flags: MappingFlags,
        file_content: Handle<FileContent>,
        file_page: u64,
        is_cow_private: bool,
    ) -> (u64, u64, Option<ExtentSlice>) {
        let mut active = slot
            .active
            .try_write()
            .expect("active_lock guarantees exclusivity");
        let displaced = active.replace_range(ActiveRun::new_file(
            page_va,
            new_slice,
            vma_prot,
            installed_prot,
            flags,
            file_content,
            file_page,
            is_cow_private,
        ));
        debug_assert!(displaced.len() <= 1);
        let old = displaced.into_iter().next().map(|r| r.slice);
        (active.backed_pages(), active.installed_pages(), old)
    }
}
