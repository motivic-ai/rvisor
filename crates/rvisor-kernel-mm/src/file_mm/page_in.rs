//! Lazy `FileBacking` page-in, sparse zero-run population, and `MAP_SHARED`
//! extent copy-up helpers on [`MmManager`].

use core::sync::atomic::Ordering;

use rvisor_kernel_core::kind::{AddressSpace, FileContent};
use rvisor_kernel_core::{Access, GuestRange, Platform, Prot};
use rvisor_kernel_frames::PAGE_SIZE;
use rvisor_kernel_table::{Handle, held_lock_count};

use crate::active::ActiveRun;
use crate::error::{FaultError, FaultResolution, MmError};
use crate::file_content::{FileContentSlot, FileExtent, PageInOutcome, valid_file_pages};
use crate::space::{
    MmManager, PAGE_SIZE_U64, SpaceSlot, ZERO_PAGE, prot_allows_read, ro_prot_needs_write,
};

pub(super) enum BackingPopulateResult {
    /// Backing supplied an extent (or another thread populated `file_page` concurrently)
    /// and it is now cached in `FileContent`.
    Populated,
    /// Backing confirmed `[file_page_start, file_page_start + page_count)` is a contiguous
    /// zero-filled run containing the requested `file_page` (`page_count >= 1`).
    ZeroRun {
        file_page_start: u64,
        page_count: u32,
        direct_private: bool,
    },
}

impl<P: Platform> MmManager<P> {
    /// Invoke `FileBacking::page_in` strictly with ZERO kernel locks held, then cache
    /// only the still-missing in-bounds subranges under `LockLevel::FileContent (50)`.
    ///
    /// Returns [`BackingPopulateResult::Populated`] if the backing supplied an extent
    /// (or another thread populated `file_page` concurrently), or
    /// [`BackingPopulateResult::ZeroRun`] if the backing reported a contiguous zero run.
    pub(super) fn populate_backing_page_unlocked(
        &self,
        fc: Handle<FileContent>,
        fc_slot: &FileContentSlot,
        file_page: u64,
    ) -> Result<BackingPopulateResult, MmError> {
        debug_assert_eq!(
            held_lock_count(),
            0,
            "FileBacking::page_in MUST be invoked with zero kernel locks held"
        );
        let Some(backing) = fc_slot.backing.as_ref() else {
            return Ok(BackingPopulateResult::ZeroRun {
                file_page_start: file_page,
                page_count: 1,
                direct_private: false,
            });
        };
        let loaded = match backing.page_in(file_page, &self.pool)? {
            PageInOutcome::Loaded(ext) => ext,
            PageInOutcome::ZeroRun {
                file_page_start,
                page_count,
                direct_private,
            } => {
                let Some(zero_end) = file_page_start.checked_add(u64::from(page_count)) else {
                    return Err(MmError::BackingIo);
                };
                if page_count == 0 || file_page < file_page_start || file_page >= zero_end {
                    return Err(MmError::BackingIo);
                }
                return Ok(BackingPopulateResult::ZeroRun {
                    file_page_start,
                    page_count,
                    direct_private,
                });
            }
        };
        let Some(loaded_end) = loaded
            .file_page_start
            .checked_add(loaded.slice.page_count as u64)
        else {
            let _ = self.pool.release_range(loaded.slice);
            return Err(MmError::BackingIo);
        };
        if loaded.slice.page_count == 0
            || file_page < loaded.file_page_start
            || file_page >= loaded_end
        {
            let _ = self.pool.release_range(loaded.slice);
            return Err(MmError::BackingIo);
        }

        let (result, discarded) = {
            let Some(mut fc_w) = self.fc_lock.write(&self.fc_table, fc) else {
                let _ = self.pool.release_range(loaded.slice);
                return Err(MmError::InvalidFileContent);
            };
            let (res, disc, size, cached_pages, commit) = {
                let mut st = fc_slot
                    .state
                    .try_write()
                    .expect("fc_lock guarantees exclusivity");
                if st.destroyed {
                    (
                        Err(MmError::InvalidFileContent),
                        vec![loaded.slice],
                        0,
                        0,
                        false,
                    )
                } else {
                    let max_backing_pages = valid_file_pages(st.backing_valid_bytes);
                    let max_pages = max_backing_pages.min(valid_file_pages(st.size));
                    let mut disc = Vec::new();
                    if loaded.file_page_start >= max_pages {
                        // File was truncated below this page while page_in ran!
                        disc.push(loaded.slice);
                        (
                            Ok(BackingPopulateResult::ZeroRun {
                                file_page_start: file_page,
                                page_count: 1,
                                direct_private: false,
                            }),
                            disc,
                            st.size,
                            st.extents.cached_pages(),
                            true,
                        )
                    } else {
                        let clipped_slice = if loaded_end > max_pages {
                            let keep = (max_pages - loaded.file_page_start) as u32;
                            let (l, r) = loaded
                                .slice
                                .split_at(keep)
                                .expect("clipped split in bounds");
                            disc.push(r);
                            l
                        } else {
                            loaded.slice
                        };
                        let clipped_end =
                            loaded.file_page_start + (clipped_slice.page_count as u64);
                        let cow = loaded.cow_on_write || self.pool.is_shared(clipped_slice);
                        let mut partial_err: Option<MmError> = None;

                        // If `backing_valid_bytes` ends mid-page inside `clipped_slice`, zero
                        // the tail of that partial page (copying up just that single page if `cow`)
                        // so truncated pre-shrink backing bytes can never resurface.
                        let partial_off = (st.backing_valid_bytes % PAGE_SIZE_U64) as usize;
                        let partial_page = st.backing_valid_bytes / PAGE_SIZE_U64;
                        if partial_off != 0
                            && partial_page >= loaded.file_page_start
                            && partial_page < clipped_end
                        {
                            let prefix_pages = (partial_page - loaded.file_page_start) as u32;
                            let (prefix_opt, tail_slice) = if prefix_pages > 0 {
                                let (l, r) = clipped_slice
                                    .split_at(prefix_pages)
                                    .expect("partial split in bounds");
                                (Some(l), r)
                            } else {
                                (None, clipped_slice)
                            };
                            if let Some(prefix) = prefix_opt {
                                disc.extend(st.extents.insert_missing_only(FileExtent::new(
                                    loaded.file_page_start,
                                    prefix,
                                    cow,
                                )));
                            }
                            // `tail_slice` is exactly 1 page (`partial_page == max_backing_pages - 1`).
                            if st.extents.find(partial_page).is_none() {
                                if cow {
                                    match self.pool.alloc_extent(1) {
                                        Ok(fresh) => {
                                            if self
                                                .pool
                                                .copy_extent(
                                                    tail_slice.extent,
                                                    tail_slice.byte_offset(),
                                                    fresh.extent,
                                                    0,
                                                    partial_off,
                                                )
                                                .is_ok()
                                            {
                                                st.extents.insert(FileExtent::new(
                                                    partial_page,
                                                    fresh,
                                                    cow,
                                                ));
                                            } else {
                                                disc.push(fresh);
                                                partial_err = Some(MmError::BackingIo);
                                            }
                                            disc.push(tail_slice);
                                        }
                                        Err(e) => {
                                            disc.push(tail_slice);
                                            partial_err = Some(MmError::from(e));
                                        }
                                    }
                                } else if self
                                    .pool
                                    .copy_to_guest(
                                        tail_slice.extent,
                                        tail_slice.byte_offset() + (partial_off as u64),
                                        &ZERO_PAGE[..PAGE_SIZE - partial_off],
                                    )
                                    .is_ok()
                                {
                                    st.extents.insert(FileExtent::new(
                                        partial_page,
                                        tail_slice,
                                        false,
                                    ));
                                } else {
                                    disc.push(tail_slice);
                                    partial_err = Some(MmError::BackingIo);
                                }
                            } else {
                                disc.push(tail_slice);
                            }
                        } else {
                            disc.extend(st.extents.insert_missing_only(FileExtent::new(
                                loaded.file_page_start,
                                clipped_slice,
                                cow,
                            )));
                        }
                        let res = match partial_err {
                            Some(err) => Err(err),
                            None if file_page < clipped_end => Ok(BackingPopulateResult::Populated),
                            None => Ok(BackingPopulateResult::ZeroRun {
                                file_page_start: file_page,
                                page_count: 1,
                                direct_private: false,
                            }),
                        };
                        (res, disc, st.size, st.extents.cached_pages(), true)
                    }
                }
            };
            if commit {
                self.commit_fc_meta(&mut fc_w, fc, size, cached_pages);
            }
            (res, disc)
        };

        self.release_slices(discarded);
        result
    }

    /// Directly allocate and map a contiguous private zero run in `ActiveState` without
    /// populating `FileContent`, avoiding interleaved 1-page `FileContent` + `alloc_cow_copy`
    /// allocations that prevent Linux `vma_merge`.
    ///
    /// Called with ZERO kernel locks held. Acquires locks in strict order
    /// `AddressSpaceMapping (40) -> FileContent (50) -> AddressSpaceActive (100)` and drops
    /// `40` and `50` before `ExtentPool::alloc_extent` and `Platform::map_extent`.
    ///
    /// Returns `Ok(None)` if the VMA, `FileContent`, or `ActiveState` changed while unlocked
    /// so the caller should retry its fault loop.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn map_direct_private_zero_run(
        &self,
        as_handle: Handle<AddressSpace>,
        slot: &SpaceSlot,
        addr: u64,
        page_va: u64,
        access: Access,
        fc: Handle<FileContent>,
        fc_slot: &FileContentSlot,
        file_page: u64,
        zero_start: u64,
        zero_count: u32,
    ) -> Result<Option<FaultResolution>, FaultError> {
        debug_assert_eq!(held_lock_count(), 0);
        debug_assert!(zero_count >= 1);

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
            return Ok(None);
        };
        if !vma.is_file_backed()
            || !vma.flags.is_private()
            || vma.file_content != fc
            || vma.file_offset_at(page_va) / PAGE_SIZE_U64 != file_page
        {
            return Ok(None);
        }
        if vma.prot == Prot::NONE
            || (access == Access::READ && !prot_allows_read(vma.prot))
            || (access == Access::WRITE && !vma.prot.write())
            || (access == Access::EXEC && !vma.prot.exec())
        {
            return Err(FaultError::access_error(addr));
        }

        let fc_r = self
            .fc_lock
            .read(&self.fc_table, fc)
            .ok_or_else(|| FaultError::bus_error(addr))?;

        let (fc_gap_lo, fc_gap_hi) = {
            let st = fc_slot
                .state
                .try_read()
                .expect("fc_lock guarantees reader safety");
            if st.destroyed {
                return Err(FaultError::bus_error(addr));
            }
            let valid_pages = valid_file_pages(st.size);
            if file_page >= valid_pages {
                return Err(FaultError::bus_error(addr));
            }
            if st.extents.find(file_page).is_some() {
                // Another thread populated `file_page` into `FileContent` while unlocked.
                return Ok(None);
            }
            let zero_end = zero_start
                .saturating_add(u64::from(zero_count))
                .min(valid_pages);
            st.extents.uncached_span(file_page, zero_start, zero_end)
        };

        let mut active_w = self
            .active_lock
            .write(&self.as_table, as_handle)
            .ok_or(FaultError::InvalidAddressSpace)?;
        // Drop AddressSpaceMapping (40) and FileContent (50) BEFORE ExtentPool / Platform calls.
        drop(map_r);
        drop(fc_r);

        let already_mapped = {
            let active = slot
                .active
                .try_read()
                .expect("active_lock guarantees exclusivity");
            active.find(page_va).is_some()
        };
        if already_mapped {
            return Ok(None);
        }

        let (run_start_va, run_pages) = if zero_count <= 1 {
            (page_va, 1u32)
        } else {
            let (win_va, win_pages) = self.fault_around_window(slot, &vma, page_va);
            let win_end_va = win_va.saturating_add(u64::from(win_pages) * PAGE_SIZE_U64);
            let vma_below = (page_va - vma.start) / PAGE_SIZE_U64;
            let vma_above = (vma.end - page_va) / PAGE_SIZE_U64;
            let max_below = (file_page - fc_gap_lo).min(vma_below);
            let max_above = (fc_gap_hi - file_page).min(vma_above);
            let gap_lo_va = page_va - max_below * PAGE_SIZE_U64;
            let gap_hi_va = page_va + max_above * PAGE_SIZE_U64;
            let run_start_va = win_va.max(gap_lo_va);
            let run_end_va = win_end_va.min(gap_hi_va);
            let run_pages = ((run_end_va - run_start_va) / PAGE_SIZE_U64) as u32;
            debug_assert!(run_pages >= 1);
            (run_start_va, run_pages)
        };

        let new_slice = self.pool.alloc_extent(run_pages)?;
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
        let run_range = GuestRange::new(run_start_va, u64::from(run_pages) * PAGE_SIZE_U64);
        if let Err(e) =
            self.platform
                .map_extent(slot.platform_space, run_range, extent_run, vma.prot)
        {
            let _ = self.pool.release_range(new_slice);
            return Err(FaultError::from(e));
        }
        let run_file_page = vma.file_offset_at(run_start_va) / PAGE_SIZE_U64;
        let (backed, installed) = {
            let mut active = slot
                .active
                .try_write()
                .expect("active_lock guarantees exclusivity");
            active.insert(ActiveRun::new_file(
                run_start_va,
                new_slice,
                vma.prot,
                Some(vma.prot),
                vma.flags,
                fc,
                run_file_page,
                true,
            ));
            (active.backed_pages(), active.installed_pages())
        };
        self.bump_active_meta(&mut active_w, backed, installed);
        drop(active_w);

        let ro_prot = Prot(vma.prot.0 & !Prot::WRITE.0);
        let is_write_cow =
            vma.prot.write() && (access == Access::WRITE || ro_prot_needs_write(ro_prot, access));
        Ok(Some(if is_write_cow {
            FaultResolution::CowBroken {
                page_va,
                installed_prot: vma.prot,
            }
        } else {
            FaultResolution::Mapped {
                page_va,
                installed_prot: vma.prot,
            }
        }))
    }

    /// Allocate a contiguous zeroed extent (clamped to `file_fault_around_pages` and file size)
    /// with zero locks held and install only the still-missing subranges into `fc`.
    pub(super) fn populate_zero_file_run_unlocked(
        &self,
        fc: Handle<FileContent>,
        fc_slot: &FileContentSlot,
        file_page: u64,
        zero_start: u64,
        zero_count: u32,
        fault_addr: u64,
    ) -> Result<(), FaultError> {
        debug_assert_eq!(held_lock_count(), 0);
        let max_run = u64::from(self.file_fault_around_pages.max(1));
        let zero_end = zero_start.saturating_add(u64::from(zero_count.max(1)));
        let win_lo = (file_page / max_run) * max_run;
        let win_hi = win_lo.saturating_add(max_run);
        let run_start = zero_start.max(win_lo).min(file_page);
        let run_end = zero_end.min(win_hi).max(file_page.saturating_add(1));
        let run_pages = (run_end - run_start) as u32;

        let zero_slice = self.pool.alloc_extent(run_pages)?;

        let (result, discarded) = {
            let Some(mut fc_w) = self.fc_lock.write(&self.fc_table, fc) else {
                let _ = self.pool.release_range(zero_slice);
                return Err(FaultError::bus_error(fault_addr));
            };
            let (res, disc, size, cached_pages, commit) = {
                let mut st = fc_slot
                    .state
                    .try_write()
                    .expect("fc_lock guarantees exclusivity");
                if st.destroyed {
                    (
                        Err(FaultError::bus_error(fault_addr)),
                        vec![zero_slice],
                        0,
                        0,
                        false,
                    )
                } else {
                    let valid_pages = valid_file_pages(st.size);
                    if file_page >= valid_pages {
                        (
                            Err(FaultError::bus_error(fault_addr)),
                            vec![zero_slice],
                            st.size,
                            st.extents.cached_pages(),
                            true,
                        )
                    } else {
                        let mut disc = Vec::new();
                        let clipped_slice = if run_end > valid_pages {
                            let keep = (valid_pages - run_start) as u32;
                            let (l, r) = zero_slice
                                .split_at(keep)
                                .expect("zero run clipped split in bounds");
                            disc.push(r);
                            l
                        } else {
                            zero_slice
                        };
                        disc.extend(st.extents.insert_missing_only(FileExtent::new(
                            run_start,
                            clipped_slice,
                            false,
                        )));
                        (Ok(()), disc, st.size, st.extents.cached_pages(), true)
                    }
                }
            };
            if commit {
                self.commit_fc_meta(&mut fc_w, fc, size, cached_pages);
            }
            (res, disc)
        };

        self.release_slices(discarded);
        result
    }

    /// Copy up a single `cow_on_write` file page at `file_page` under `LockLevel::FileContent (50)`
    /// (write), replacing `[file_page, file_page + 1)` in `fc`'s extent cache with a fresh
    /// writable extent and synchronously invalidating EVERY clean/shared mapping in `rmap`
    /// (`50 -> 100`) BEFORE returning.
    ///
    /// Returns `Ok(true)` if this call performed the copy-up, or `Ok(false)` if another thread
    /// had already copied up the page.
    pub(super) fn copy_up_file_page_unlocked(
        &self,
        fc: Handle<FileContent>,
        fc_slot: &FileContentSlot,
        file_page: u64,
        fault_addr: u64,
    ) -> Result<bool, FaultError> {
        debug_assert_eq!(held_lock_count(), 0);

        let (res, slices_to_release) = {
            let mut fc_w = self
                .fc_lock
                .write(&self.fc_table, fc)
                .ok_or_else(|| FaultError::bus_error(fault_addr))?;

            let (file_size, page_opt) = {
                let st = fc_slot
                    .state
                    .try_read()
                    .expect("fc_lock guarantees exclusivity");
                if st.destroyed {
                    return Err(FaultError::bus_error(fault_addr));
                }
                (st.size, st.extents.find_page_slice(file_page))
            };

            if file_page >= valid_file_pages(file_size) {
                return Err(FaultError::bus_error(fault_addr));
            }
            let Some((old_slice, true)) = page_opt else {
                return Ok(false);
            };

            let new_slice = self.pool.duplicate_slice(old_slice)?;
            let (mut displaced, overlapping_rmap, cached_pages) = {
                let mut st = fc_slot
                    .state
                    .try_write()
                    .expect("fc_lock guarantees exclusivity");
                let disp = st
                    .extents
                    .replace_range(FileExtent::new(file_page, new_slice, false));
                let ov = st.rmap.overlapping(file_page, file_page + 1);
                (disp, ov, st.extents.cached_pages())
            };
            fc_slot.dirty.store(true, Ordering::Release);
            self.commit_fc_meta(&mut fc_w, fc, file_size, cached_pages);

            let (as_displaced, inv_err) = self.invalidate_rmap_entries_locked(
                fc,
                &overlapping_rmap,
                file_page,
                file_page + 1,
                false,
            );
            displaced.extend(as_displaced);
            let res = match inv_err {
                None => Ok(true),
                Some(e) => Err(match e {
                    MmError::Platform(pe) => FaultError::Platform(pe),
                    MmError::OutOfMemory => FaultError::OutOfMemory,
                    MmError::Frame(fe) => FaultError::Frame(fe),
                    _ => FaultError::bus_error(fault_addr),
                }),
            };
            (res, displaced)
        };

        self.release_slices(slices_to_release);
        res
    }
}
