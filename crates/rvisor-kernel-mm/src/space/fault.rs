//! Guest page-fault resolution and CoW page allocation.

use super::{MmManager, SpaceSlot, prot_allows_read, prot_satisfies_access, ro_prot_needs_write};
use crate::active::ActiveRun;
use crate::error::{FaultError, FaultResolution};
use crate::types::{MappingFlags, MappingKind, align_down};
use crate::vma::VmaEntry;
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_core::{Access, GuestRange, Platform, Prot};
use rvisor_kernel_frames::ExtentSlice;
use rvisor_kernel_table::Handle;

impl<P: Platform> MmManager<P> {
    // =========================================================================
    // Page-fault resolution (including imprecise Access::UNKNOWN from ptrace)
    // =========================================================================

    /// Resolve a guest page fault `Exit::Fault { addr, access }`.
    ///
    /// Lock ordering:
    /// 1. Acquires `AddressSpaceMapping` (shared, Level 40) to locate the VMA and
    ///    validate `access` against `vma.prot`.
    /// 2. Acquires `AddressSpaceActive` (exclusive, Level 100) while holding
    ///    `AddressSpaceMapping`.
    /// 3. **Releases `AddressSpaceMapping` BEFORE calling `Platform::map` /
    ///    `Platform::protect`!**
    /// 4. Disambiguates imprecise `Access::UNKNOWN` faults (from `ptrace`) using
    ///    each page's currently installed `Prot`:
    ///    - Unmapped shared writable private page -> maps `Prot::READ` (or `READ|EXEC`),
    ///      never breaking sharing on a read!
    ///    - Already mapped readable without `WRITE` on a writable VMA -> infers a write
    ///      fault, breaks CoW into a private extent (leaving the original shared extent
    ///      untouched), upgrades to full `vma.prot`, and releases the old reference after
    ///      dropping locks.
    ///    - Already mapped with full `vma.prot` (or violating `vma.prot`) -> returns
    ///      `Err(FaultError::SigSegv { code: SEGV_ACCERR, addr })`.
    pub fn handle_fault(
        &self,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        access: Access,
    ) -> Result<FaultResolution, FaultError> {
        let slot = self
            .get_slot(as_handle)
            .map_err(|_| FaultError::InvalidAddressSpace)?;
        if let Some(err) = self.platform.refusal(slot.platform_space) {
            return Err(FaultError::Platform(err));
        }
        let page_va = align_down(addr, self.layout.page_size);
        let page_range = GuestRange::new(page_va, self.layout.page_size);

        // Step 1: Acquire AddressSpaceMapping (read, Level 40), look up VMA and validate permissions.
        let (vma, mut active_w) = {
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

            if vma.prot == Prot::NONE {
                return Err(FaultError::access_error(addr));
            }
            if access == Access::READ && !prot_allows_read(vma.prot) {
                return Err(FaultError::access_error(addr));
            }
            if access == Access::WRITE && !vma.prot.write() {
                return Err(FaultError::access_error(addr));
            }
            if access == Access::EXEC && !vma.prot.exec() {
                return Err(FaultError::access_error(addr));
            }

            if vma.is_file_backed() {
                return self.handle_file_fault(as_handle, &slot, addr, page_va, access, map_r, vma);
            }
            // Installed whole at mmap: a fault there is the device backing nothing (or a
            // warden copy, which never reads device memory as guest RAM).
            if vma.kind == MappingKind::Device {
                // An imprecise fault on a read-only device page is taken to be a write, so a
                // driver-side bus error there reaches the guest as SIGSEGV, not Linux's SIGBUS,
                // until the backend reports the host signal (asked of the platform on #365).
                if access.is_imprecise() && !vma.prot.write() {
                    return Err(FaultError::access_error(addr));
                }
                return Err(FaultError::bus_error(addr));
            }

            // Step 2: Acquire AddressSpaceActive (exclusive, Level 100) strictly AFTER Level 40.
            let active_w = self
                .active_lock
                .write(&self.as_table, as_handle)
                .ok_or(FaultError::InvalidAddressSpace)?;

            // Step 3: Release AddressSpaceMapping BEFORE any ExtentPool allocation or Platform call!
            drop(map_r);
            (vma, active_w)
        };

        let existing = {
            let active = slot
                .active
                .try_read()
                .expect("active_lock guarantees exclusivity");
            active
                .find(page_va)
                .map(|r| (r.slice_for_page(page_va), r.installed_prot))
        };

        let mut slice_to_release: Option<ExtentSlice> = None;

        let resolution = match existing {
            // Case 1: Demand-zero page — not yet backed in ActiveState. Back and install
            // the whole unbacked fault-around window in one `Platform::map`; untouched
            // pages stay host zero-fill (uncommitted) until the guest touches them.
            None => {
                let (run_va, run_pages) = self.fault_around_window(&slot, &vma, page_va);
                let new_slice = self.pool.alloc_extent(run_pages)?;
                let extent_run = match self.pool.extent_run(new_slice) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = self.pool.release_range(new_slice);
                        return Err(FaultError::from(e));
                    }
                };
                let map_prot = vma.prot;
                if map_prot.write() {
                    let _ = self.pool.mark_slice_dirty(new_slice);
                }
                let run_range =
                    GuestRange::new(run_va, u64::from(run_pages) * self.layout.page_size);
                if let Err(e) =
                    self.platform
                        .map_extent(slot.platform_space, run_range, extent_run, map_prot)
                {
                    let _ = self.pool.release_range(new_slice);
                    return Err(FaultError::from(e));
                }
                let (backed, installed) = {
                    let mut active = slot
                        .active
                        .try_write()
                        .expect("active_lock guarantees exclusivity");
                    active.insert(ActiveRun::new(
                        run_va,
                        new_slice,
                        vma.prot,
                        Some(map_prot),
                        vma.flags,
                    ));
                    (active.backed_pages(), active.installed_pages())
                };
                self.bump_active_meta(&mut active_w, backed, installed);
                FaultResolution::Mapped {
                    page_va,
                    installed_prot: map_prot,
                }
            }

            // Case 2: Backed by an existing ExtentSlice, NOT yet mapped into Platform.
            Some((page_slice, None)) => {
                let shared_private =
                    vma.flags.is_private() && self.is_slice_externally_shared(&slot, page_slice);
                if shared_private && vma.prot.write() {
                    let ro_prot = Prot(vma.prot.0 & !Prot::WRITE.0);
                    // Break CoW immediately if explicit WRITE fault or `ro_prot` cannot satisfy `access`.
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
                        let (backed, installed, old) = self.commit_cow_page(
                            &slot,
                            page_va,
                            new_slice,
                            vma.prot,
                            Some(vma.prot),
                            vma.flags,
                        );
                        self.bump_active_meta(&mut active_w, backed, installed);
                        slice_to_release = old;
                        FaultResolution::CowBroken {
                            page_va,
                            installed_prot: vma.prot,
                        }
                    } else {
                        // Read or imprecise Access::UNKNOWN fault on shared writable VMA:
                        // map WITHOUT WRITE so reads never break sharing!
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
                        self.bump_active_meta(&mut active_w, backed, installed);
                        FaultResolution::Mapped {
                            page_va,
                            installed_prot: ro_prot,
                        }
                    }
                } else {
                    // Unshared, non-writable, or MAP_SHARED: map directly with full VMA prot.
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
                    self.bump_active_meta(&mut active_w, backed, installed);
                    FaultResolution::Mapped {
                        page_va,
                        installed_prot: vma.prot,
                    }
                }
            }

            // Case 3: ALREADY mapped in Platform with `cur_prot`.
            Some((page_slice, Some(cur_prot))) => {
                let ro_prot = Prot(vma.prot.0 & !Prot::WRITE.0);
                let wants_write = vma.prot.write()
                    && !cur_prot.write()
                    && (access == Access::WRITE
                        || access.is_imprecise()
                        || ro_prot_needs_write(ro_prot, access));

                if wants_write {
                    // Infer (or confirm) write fault!
                    if vma.flags.is_private() && self.is_slice_externally_shared(&slot, page_slice)
                    {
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
                        let (backed, installed, old) = self.commit_cow_page(
                            &slot,
                            page_va,
                            new_slice,
                            vma.prot,
                            Some(vma.prot),
                            vma.flags,
                        );
                        self.bump_active_meta(&mut active_w, backed, installed);
                        slice_to_release = old;
                        FaultResolution::CowBroken {
                            page_va,
                            installed_prot: vma.prot,
                        }
                    } else {
                        // Already unshared (refcount == 1) or MAP_SHARED: upgrade in place!
                        // Mark dirty BEFORE granting WRITE so snapshot delta passes on
                        // platforms without hardware dirty logs (e.g. PtracePlatform)
                        // never miss in-place guest writes after write-protection!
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
                        self.bump_active_meta(&mut active_w, backed, installed);
                        FaultResolution::Upgraded {
                            page_va,
                            installed_prot: vma.prot,
                        }
                    }
                } else {
                    let safe_prot =
                        self.safe_installed_prot(&slot, vma.prot, vma.flags, page_slice);
                    if !cur_prot.contains(safe_prot) {
                        // Upgrade missing non-write permissions (e.g. PROT_NONE -> READ, READ -> READ|EXEC,
                        // or PROT_NONE -> READ|WRITE on an unshared writable VMA).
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
                        self.bump_active_meta(&mut active_w, backed, installed);
                        FaultResolution::Upgraded {
                            page_va,
                            installed_prot: safe_prot,
                        }
                    } else if !access.is_imprecise() && prot_satisfies_access(cur_prot, access) {
                        // Stale precise fault already satisfied (e.g. concurrent vCPU mapped it).
                        FaultResolution::AlreadyMapped {
                            page_va,
                            installed_prot: cur_prot,
                        }
                    } else {
                        // Page already has maximum permitted protections -> forbidden guest access!
                        return Err(FaultError::access_error(addr));
                    }
                }
            }
        };

        // Release old CoW extent reference with ZERO locks held.
        drop(active_w);
        if let Some(old_slice) = slice_to_release {
            let _ = self.pool.release_range(old_slice);
        }
        Ok(resolution)
    }

    /// Unbacked run `(start_va, pages)` to back for a demand-zero fault at unbacked
    /// `page_va`, clipped to the VMA and to neighbouring backed runs. A fault right at
    /// the edge of contiguous backing extends it by that backing's length (sequential
    /// growth, up to `fault_around_max_pages`); any other fault takes the aligned
    /// `fault_around_pages` window. Caller holds `active_lock` exclusively.
    pub(crate) fn fault_around_window(
        &self,
        slot: &SpaceSlot,
        vma: &VmaEntry,
        page_va: u64,
    ) -> (u64, u32) {
        let page = self.layout.page_size;
        let active = slot
            .active
            .try_read()
            .expect("active_lock guarantees exclusivity");
        let max = u64::from(self.fault_around_max_pages);
        let grow = |pages: u64| pages.clamp(u64::from(self.fault_around_pages), max) * page;
        let below = active.backed_pages_below(page_va, max);
        let above = active.backed_pages_above(page_va + page, max);
        let (lo, hi) = if below > 0 {
            (page_va, page_va.saturating_add(grow(below)))
        } else if above > 0 {
            let end = page_va + page;
            (end.saturating_sub(grow(above)), end)
        } else {
            let window = u64::from(self.fault_around_pages) * page;
            let lo = page_va - page_va % window;
            (lo, lo.saturating_add(window))
        };
        let (start, end) = active.unbacked_span(page_va, lo.max(vma.start), hi.min(vma.end));
        (start, ((end - start) / page) as u32)
    }

    pub(crate) fn alloc_cow_copy(
        &self,
        page_slice: ExtentSlice,
    ) -> Result<(ExtentSlice, rvisor_kernel_core::ExtentRun), FaultError> {
        let new_slice = self.pool.duplicate_slice(page_slice)?;
        match self.pool.extent_run(new_slice) {
            Ok(run) => Ok((new_slice, run)),
            Err(e) => {
                let _ = self.pool.release_range(new_slice);
                Err(FaultError::from(e))
            }
        }
    }

    fn commit_cow_page(
        &self,
        slot: &SpaceSlot,
        page_va: u64,
        new_slice: ExtentSlice,
        vma_prot: Prot,
        installed_prot: Option<Prot>,
        flags: MappingFlags,
    ) -> (u64, u64, Option<ExtentSlice>) {
        let mut active = slot
            .active
            .try_write()
            .expect("active_lock guarantees exclusivity");
        let displaced = active.replace_range(ActiveRun::new(
            page_va,
            new_slice,
            vma_prot,
            installed_prot,
            flags,
        ));
        debug_assert!(displaced.len() <= 1);
        let old = displaced.into_iter().next().map(|r| r.slice);
        (active.backed_pages(), active.installed_pages(), old)
    }
}
