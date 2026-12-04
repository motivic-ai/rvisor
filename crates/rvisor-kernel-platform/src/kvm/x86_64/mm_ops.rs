//! Guest address-space memory-management operations (`map`, `protect`, `unmap`).

use core::sync::atomic::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use rvisor_kernel_arch::x86_64::{PAGE_SIZE, X86_64_LAYOUT};
use rvisor_kernel_core::{GuestRange, MapSource, PlatformError, Prot, SpaceId};

use crate::host::RegionKind;

use super::super::sys::EFAULT;
use super::KvmPlatform;
use super::memslots::{PinBackingRequest, SlotCountAcc};
use super::page_table::{
    HUGE_PAGE_PAGES, HUGE_PAGE_SIZE, PDE_HUGE_ADDR_MASK, PTE_ADDR_MASK, PTE_HW_AD_MASK,
    PTE_PRESENT, PTE_SW_BACKING_WRITABLE, PTE_SW_MAPPED, PTE_USER, PTE_WRITABLE, PtPage,
    build_huge_pde, build_leaf_pte, ensure_pd_for_va, find_pd_for_va, is_huge_pde,
    prepare_split_huge_pde, retire_pt_entries,
};
use super::sys_ram::PAGE_SIZE_USIZE;
use super::vcpu::{SpaceQuiesceGuard, SpaceTable};

fn validate_guest_range(at: GuestRange) -> Result<(), PlatformError> {
    if at.len == 0 || !at.is_page_aligned(PAGE_SIZE) || at.end().is_none() {
        return Err(PlatformError::InvalidAddress);
    }
    let in_user = X86_64_LAYOUT.is_user_mappable(at.start, at.len);
    let is_fixed_page = at.len == PAGE_SIZE
        && (at.start == X86_64_LAYOUT.sigreturn_trampoline_page
            || at.start == crate::vdso::x86_64::X86_64_VVAR_PAGE
            || at.start == crate::vdso::x86_64::X86_64_VDSO_PAGE);
    if !in_user && !is_fixed_page {
        return Err(PlatformError::InvalidAddress);
    }
    Ok(())
}

impl KvmPlatform {
    pub(super) fn map_impl(
        &self,
        space: SpaceId,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        validate_guest_range(at)?;

        let run = match src {
            MapSource::Extents(r) => r,
            MapSource::Device(_) => return Err(PlatformError::Unsupported),
        };
        if run.len != at.len || !run.offset.is_multiple_of(PAGE_SIZE) {
            return Err(PlatformError::InvalidArgument);
        }
        let run_end = run
            .offset
            .checked_add(run.len)
            .ok_or(PlatformError::InvalidArgument)?;

        let (entry, fd_guard) = self
            .registry
            .get_with_guard(run.region)
            .ok_or(PlatformError::InvalidArgument)?;
        if entry.fd < 0 || entry.len == 0 || !entry.fd_offset.is_multiple_of(PAGE_SIZE) {
            return Err(PlatformError::InvalidArgument);
        }

        let (writable, aligned_len) = match entry.kind {
            RegionKind::SharedMemfd => {
                if !entry.len.is_multiple_of(PAGE_SIZE_USIZE) {
                    return Err(PlatformError::InvalidArgument);
                }
                (true, entry.len)
            }
            RegionKind::PrivateFile => {
                let padded = entry
                    .len
                    .checked_next_multiple_of(PAGE_SIZE_USIZE)
                    .ok_or(PlatformError::InvalidArgument)?;
                (false, padded)
            }
            RegionKind::PrivateAnon => return Err(PlatformError::InvalidArgument),
        };

        if run_end > aligned_len as u64 {
            return Err(PlatformError::InvalidArgument);
        }
        entry
            .fd_offset
            .checked_add(aligned_len as u64)
            .and_then(|end| i64::try_from(end).ok())
            .ok_or(PlatformError::InvalidArgument)?;
        if prot.write() && !writable {
            return Err(PlatformError::InvalidArgument);
        }

        // Register the whole backing region once as a single `KvmPlatform`-owned memslot
        // and pin `total_pages` so it cannot be reclaimed while we populate PTEs.
        let total_pages = at.len / PAGE_SIZE;
        let (new_slot_id, slot_gpa_base, backing_writable) = {
            let mut ms = self
                .memslots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let dirty_on = self.dirty_tracking.load(Ordering::Acquire);
            ms.ensure_backing_and_pin(PinBackingRequest {
                vm_fd: self.vm.as_raw_fd(),
                registry: &self.registry,
                region: run.region,
                entry,
                fd_guard,
                aligned_len,
                writable,
                dirty_tracking: dirty_on,
                add_pages: total_pages,
            })?
        };

        let vm_raw = self.vm.as_raw_fd();
        let (map_res, installed_pages, shootdown_gen, mut release_counts, retired_pts) = {
            let mut st = self
                .space_table
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let SpaceTable { spaces, arena, .. } = &mut *st;
            if let Some(aspace) = spaces.get(&space) {
                let pml4_host = aspace.pml4.host_base;
                let handle = Arc::clone(&aspace.handle);

                let mut alloc_slot = || {
                    self.memslots
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .alloc_slot_id()
                };
                let mut free_slot = |slot_id| {
                    self.memslots
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .free_slot_id(slot_id);
                };

                let mut slot_acc = SlotCountAcc::new(&self.memslots);
                let mut retired_pts = Vec::new();
                let mut quiesce_guard: Option<SpaceQuiesceGuard> = None;
                let mut overwrote_present = false;
                let mut installed = 0u64;
                let mut off = 0u64;
                let mut res = Ok(());

                while off < at.len {
                    let va = at.start + off;
                    let pd_host = match ensure_pd_for_va(
                        arena,
                        vm_raw,
                        pml4_host,
                        va,
                        &mut alloc_slot,
                        &mut free_slot,
                    ) {
                        Ok(h) => h,
                        Err(e) => {
                            res = Err(e);
                            break;
                        }
                    };
                    let pd_idx = ((va >> 21) & 0x1ff) as usize;
                    let remaining = at.len - off;
                    let gpa = slot_gpa_base + run.offset + off;

                    // Fast path: install a 2 MiB leaf PDE (`PDE_PS`) directly when VA, GPA,
                    // and remaining length are 2 MiB aligned.
                    if va.is_multiple_of(HUGE_PAGE_SIZE)
                        && remaining >= HUGE_PAGE_SIZE
                        && gpa.is_multiple_of(HUGE_PAGE_SIZE)
                    {
                        let new_pde = build_huge_pde(gpa, prot, backing_writable);
                        let cur_pde = arena.pte_load(pd_host, pd_idx, Ordering::Acquire);
                        if !is_huge_pde(cur_pde)
                            && (cur_pde & PTE_PRESENT) != 0
                            && (new_pde & PTE_PRESENT) != 0
                        {
                            // Live `4 KiB -> 2 MiB` (`PS: 0 -> 1`) promotion: quiesce active
                            // vCPUs first to avoid x86-64 TLB multihit.
                            quiesce_guard.get_or_insert_with(|| {
                                SpaceQuiesceGuard::acquire(self, space, &handle)
                            });
                        }
                        let prev = arena.pte_swap(pd_host, pd_idx, new_pde, Ordering::AcqRel);
                        if is_huge_pde(prev) {
                            if (prev & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                                slot_acc
                                    .record_gpa_pages(prev & PDE_HUGE_ADDR_MASK, HUGE_PAGE_PAGES);
                            }
                            if (prev & PTE_PRESENT) != 0 {
                                overwrote_present = true;
                            }
                        } else if (prev & PTE_PRESENT) != 0 {
                            // Replacing an existing 4 KiB PT page: force TLB shootdown before
                            // returning `old_pt` to the arena free list so no vCPU keeps a
                            // stale paging-structure cache entry pointing at it.
                            overwrote_present = true;
                            let old_pt_gpa = prev & PTE_ADDR_MASK;
                            if let Some(old_pt_host) = arena.gpa_to_host(old_pt_gpa) {
                                retire_pt_entries(arena, old_pt_host, &mut slot_acc);
                                retired_pts.push(PtPage {
                                    gpa: old_pt_gpa,
                                    host_base: old_pt_host,
                                });
                            }
                        }
                        installed += HUGE_PAGE_PAGES;
                        off += HUGE_PAGE_SIZE;
                        continue;
                    }

                    // 4 KiB leaf path: ensure a PT page exists at `(pd_host, pd_idx)`,
                    // splitting an existing 2 MiB leaf PDE first when needed.
                    let pde = arena.pte_load(pd_host, pd_idx, Ordering::Acquire);
                    let mut pending_split_pt: Option<PtPage> = None;
                    let pt_host = if is_huge_pde(pde) {
                        if (pde & PTE_PRESENT) != 0 {
                            // Live `2 MiB -> 4 KiB` (`PS: 1 -> 0`) split: quiesce active vCPUs
                            // before replacing the huge PDE to avoid x86-64 TLB multihit.
                            quiesce_guard.get_or_insert_with(|| {
                                SpaceQuiesceGuard::acquire(self, space, &handle)
                            });
                            overwrote_present = true;
                        }
                        match prepare_split_huge_pde(
                            arena,
                            vm_raw,
                            pde,
                            &mut alloc_slot,
                            &mut free_slot,
                        ) {
                            Ok(pt) => {
                                pending_split_pt = Some(pt);
                                pt.host_base
                            }
                            Err(e) => {
                                res = Err(e);
                                break;
                            }
                        }
                    } else if (pde & PTE_PRESENT) != 0 {
                        match arena.gpa_to_host(pde & PTE_ADDR_MASK) {
                            Some(h) => h,
                            None => {
                                res = Err(PlatformError::Backend(EFAULT));
                                break;
                            }
                        }
                    } else {
                        match arena.alloc_page(vm_raw, alloc_slot, free_slot) {
                            Ok(child) => {
                                let new_entry = child.gpa | PTE_PRESENT | PTE_WRITABLE | PTE_USER;
                                arena.pte_store(pd_host, pd_idx, new_entry, Ordering::Release);
                                child.host_base
                            }
                            Err(e) => {
                                res = Err(e);
                                break;
                            }
                        }
                    };

                    let pt_start_idx = ((va >> 12) & 0x1ff) as usize;
                    let remaining_pages = (remaining / PAGE_SIZE) as usize;
                    let batch = remaining_pages.min(512 - pt_start_idx);

                    for i in 0..batch {
                        let page_off = off + (i as u64) * PAGE_SIZE;
                        let page_gpa = slot_gpa_base + run.offset + page_off;
                        let new_pte = build_leaf_pte(page_gpa, prot, backing_writable);
                        let prev =
                            arena.pte_swap(pt_host, pt_start_idx + i, new_pte, Ordering::AcqRel);
                        if (prev & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                            slot_acc.record_gpa(prev & PTE_ADDR_MASK);
                        }
                        if (prev & PTE_PRESENT) != 0 {
                            overwrote_present = true;
                        }
                    }
                    if let Some(pt) = pending_split_pt {
                        let pd_entry = pt.gpa | PTE_PRESENT | PTE_WRITABLE | PTE_USER;
                        arena.pte_store(pd_host, pd_idx, pd_entry, Ordering::Release);
                    }
                    installed += batch as u64;
                    off += (batch as u64) * PAGE_SIZE;
                }

                // Always bump `tlb_gen` when any present PTE/PDE was overwritten or any PT page
                // was replaced — even if a later iteration failed with `OutOfMemory` — so no
                // vCPU keeps stale TLBs or paging-structure caches. Drop any `SpaceQuiesceGuard`
                // strictly after all mutations finish so its `Drop` advances `tlb_gen` before
                // releasing parked vCPUs.
                let shootdown_gen = if overwrote_present {
                    Some(handle.tlb_gen.fetch_add(1, Ordering::SeqCst) + 1)
                } else {
                    None
                };
                drop(quiesce_guard);

                (res, installed, shootdown_gen, slot_acc.counts, retired_pts)
            } else {
                // `uninstalled = total_pages.saturating_sub(0)` below releases the
                // `total_pages` pinned by `ensure_backing_and_pin`; return an empty
                // map here so `mapped_pages` is never decremented twice.
                (
                    Err(PlatformError::InvalidArgument),
                    0u64,
                    None,
                    HashMap::new(),
                    Vec::new(),
                )
            }
        };

        if let Some(new_gen) = shootdown_gen {
            self.shootdown_space(space, new_gen);
        }

        if !retired_pts.is_empty() {
            let mut st = self
                .space_table
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for pt in retired_pts {
                st.arena.free_page(pt);
            }
        }

        let uninstalled = total_pages.saturating_sub(installed_pages);
        if uninstalled > 0 {
            *release_counts.entry(new_slot_id).or_insert(0) += uninstalled;
        }
        if !release_counts.is_empty() {
            let mut ms = self
                .memslots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ms.release_page_counts(self.vm.as_raw_fd(), &self.registry, &release_counts);
        }

        map_res
    }

    pub(super) fn protect_impl(
        &self,
        space: SpaceId,
        at: GuestRange,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        validate_guest_range(at)?;

        let vm_raw = self.vm.as_raw_fd();
        let (res, new_gen) = {
            let mut st = self
                .space_table
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let SpaceTable { spaces, arena, .. } = &mut *st;
            let aspace = spaces.get(&space).ok_or(PlatformError::InvalidArgument)?;
            let pml4_host = aspace.pml4.host_base;
            let handle = Arc::clone(&aspace.handle);

            // Pass 1: validate read-only backing invariants before modifying any entry.
            if prot.write() {
                let mut off = 0u64;
                while off < at.len {
                    let va = at.start + off;
                    let remaining = at.len - off;
                    let step_to_2m = remaining.min(HUGE_PAGE_SIZE - (va & (HUGE_PAGE_SIZE - 1)));
                    if let Some(pd_host) = find_pd_for_va(arena, pml4_host, va) {
                        let pd_idx = ((va >> 21) & 0x1ff) as usize;
                        let pde = arena.pte_load(pd_host, pd_idx, Ordering::Acquire);
                        if is_huge_pde(pde) {
                            if (pde & (PTE_PRESENT | PTE_SW_MAPPED)) != 0
                                && (pde & PTE_SW_BACKING_WRITABLE) == 0
                            {
                                return Err(PlatformError::InvalidArgument);
                            }
                        } else if (pde & PTE_PRESENT) != 0
                            && let Some(pt_host) = arena.gpa_to_host(pde & PTE_ADDR_MASK)
                        {
                            let pt_start_idx = ((va >> 12) & 0x1ff) as usize;
                            let batch = (step_to_2m / PAGE_SIZE) as usize;
                            for i in 0..batch {
                                let cur =
                                    arena.pte_load(pt_host, pt_start_idx + i, Ordering::Acquire);
                                if (cur & (PTE_PRESENT | PTE_SW_MAPPED)) != 0
                                    && (cur & PTE_SW_BACKING_WRITABLE) == 0
                                {
                                    return Err(PlatformError::InvalidArgument);
                                }
                            }
                        }
                    }
                    off += step_to_2m;
                }
            }

            let mut alloc_slot = || {
                self.memslots
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .alloc_slot_id()
            };
            let mut free_slot = |slot_id| {
                self.memslots
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .free_slot_id(slot_id);
            };

            let mut quiesce_guard: Option<SpaceQuiesceGuard> = None;
            let mut needs_shootdown = false;
            let mut off = 0u64;
            let mut res = Ok(());
            while off < at.len {
                let va = at.start + off;
                let remaining = at.len - off;
                let step_to_2m = remaining.min(HUGE_PAGE_SIZE - (va & (HUGE_PAGE_SIZE - 1)));
                if let Some(pd_host) = find_pd_for_va(arena, pml4_host, va) {
                    let pd_idx = ((va >> 21) & 0x1ff) as usize;
                    let pde = arena.pte_load(pd_host, pd_idx, Ordering::Acquire);
                    if is_huge_pde(pde) {
                        if (pde & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                            let gpa = pde & PDE_HUGE_ADDR_MASK;
                            let backing_writable = (pde & PTE_SW_BACKING_WRITABLE) != 0;
                            let updated_huge = build_huge_pde(gpa, prot, backing_writable);
                            if (pde & !PTE_HW_AD_MASK) == updated_huge {
                                // Already has the exact requested protection (full or sub-2 MiB):
                                // skip splitting, skip quiescing, and skip TLB shootdown.
                            } else if va.is_multiple_of(HUGE_PAGE_SIZE)
                                && remaining >= HUGE_PAGE_SIZE
                            {
                                // Full 2 MiB update: modify the single leaf PDE in place.
                                arena.pte_store(pd_host, pd_idx, updated_huge, Ordering::Release);
                                if (pde & PTE_PRESENT) != 0 {
                                    needs_shootdown = true;
                                }
                            } else {
                                // Partial sub-2 MiB protect: quiesce active vCPUs if splitting
                                // a present 2 MiB PDE, populate the finished 4 KiB PT, then publish.
                                if (pde & PTE_PRESENT) != 0 {
                                    quiesce_guard.get_or_insert_with(|| {
                                        SpaceQuiesceGuard::acquire(self, space, &handle)
                                    });
                                }
                                let pt = match prepare_split_huge_pde(
                                    arena,
                                    vm_raw,
                                    pde,
                                    &mut alloc_slot,
                                    &mut free_slot,
                                ) {
                                    Ok(pt) => pt,
                                    Err(e) => {
                                        res = Err(e);
                                        break;
                                    }
                                };
                                let pt_start_idx = ((va >> 12) & 0x1ff) as usize;
                                let batch = (step_to_2m / PAGE_SIZE) as usize;
                                for i in 0..batch {
                                    let cur = arena.pte_load(
                                        pt.host_base,
                                        pt_start_idx + i,
                                        Ordering::Relaxed,
                                    );
                                    if (cur & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                                        let page_gpa = cur & PTE_ADDR_MASK;
                                        let page_writable = (cur & PTE_SW_BACKING_WRITABLE) != 0;
                                        let updated = build_leaf_pte(page_gpa, prot, page_writable);
                                        arena.pte_store(
                                            pt.host_base,
                                            pt_start_idx + i,
                                            updated,
                                            Ordering::Relaxed,
                                        );
                                    }
                                }
                                let pd_entry = pt.gpa | PTE_PRESENT | PTE_WRITABLE | PTE_USER;
                                arena.pte_store(pd_host, pd_idx, pd_entry, Ordering::Release);
                                if (pde & PTE_PRESENT) != 0 {
                                    needs_shootdown = true;
                                }
                            }
                        }
                    } else if (pde & PTE_PRESENT) != 0
                        && let Some(pt_host) = arena.gpa_to_host(pde & PTE_ADDR_MASK)
                    {
                        let pt_start_idx = ((va >> 12) & 0x1ff) as usize;
                        let batch = (step_to_2m / PAGE_SIZE) as usize;
                        for i in 0..batch {
                            let cur = arena.pte_load(pt_host, pt_start_idx + i, Ordering::Acquire);
                            if (cur & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                                let gpa = cur & PTE_ADDR_MASK;
                                let backing_writable = (cur & PTE_SW_BACKING_WRITABLE) != 0;
                                let updated = build_leaf_pte(gpa, prot, backing_writable);
                                if (cur & !PTE_HW_AD_MASK) != updated {
                                    arena.pte_store(
                                        pt_host,
                                        pt_start_idx + i,
                                        updated,
                                        Ordering::Release,
                                    );
                                    if (cur & PTE_PRESENT) != 0 {
                                        needs_shootdown = true;
                                    }
                                }
                            }
                        }
                    }
                }
                off += step_to_2m;
            }

            let new_gen = if needs_shootdown {
                Some(handle.tlb_gen.fetch_add(1, Ordering::SeqCst) + 1)
            } else {
                None
            };
            drop(quiesce_guard);
            (res, new_gen)
        };

        if let Some(new_gen) = new_gen {
            self.shootdown_space(space, new_gen);
        }
        res
    }

    pub(super) fn unmap_impl(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        validate_guest_range(at)?;

        let vm_raw = self.vm.as_raw_fd();
        let (res, new_gen, counts, retired_pts) = {
            let mut st = self
                .space_table
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let SpaceTable { spaces, arena, .. } = &mut *st;
            let aspace = spaces.get(&space).ok_or(PlatformError::InvalidArgument)?;
            let pml4_host = aspace.pml4.host_base;
            let handle = Arc::clone(&aspace.handle);

            let mut alloc_slot = || {
                self.memslots
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .alloc_slot_id()
            };
            let mut free_slot = |slot_id| {
                self.memslots
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .free_slot_id(slot_id);
            };

            let mut slot_acc = SlotCountAcc::new(&self.memslots);
            let mut retired_pts = Vec::new();
            let mut quiesce_guard: Option<SpaceQuiesceGuard> = None;
            let mut needs_shootdown = false;
            let mut off = 0u64;
            let mut res = Ok(());

            while off < at.len {
                let va = at.start + off;
                let remaining = at.len - off;
                let step_to_2m = remaining.min(HUGE_PAGE_SIZE - (va & (HUGE_PAGE_SIZE - 1)));
                if let Some(pd_host) = find_pd_for_va(arena, pml4_host, va) {
                    let pd_idx = ((va >> 21) & 0x1ff) as usize;
                    let pde = arena.pte_load(pd_host, pd_idx, Ordering::Acquire);
                    if is_huge_pde(pde) {
                        if (pde & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                            if va.is_multiple_of(HUGE_PAGE_SIZE) && remaining >= HUGE_PAGE_SIZE {
                                let prev = arena.pte_swap(pd_host, pd_idx, 0, Ordering::AcqRel);
                                if (prev & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                                    slot_acc.record_gpa_pages(
                                        prev & PDE_HUGE_ADDR_MASK,
                                        HUGE_PAGE_PAGES,
                                    );
                                    if (prev & PTE_PRESENT) != 0 {
                                        needs_shootdown = true;
                                    }
                                }
                            } else {
                                if (pde & PTE_PRESENT) != 0 {
                                    quiesce_guard.get_or_insert_with(|| {
                                        SpaceQuiesceGuard::acquire(self, space, &handle)
                                    });
                                }
                                let pt = match prepare_split_huge_pde(
                                    arena,
                                    vm_raw,
                                    pde,
                                    &mut alloc_slot,
                                    &mut free_slot,
                                ) {
                                    Ok(pt) => pt,
                                    Err(e) => {
                                        res = Err(e);
                                        break;
                                    }
                                };
                                let pt_start_idx = ((va >> 12) & 0x1ff) as usize;
                                let batch = (step_to_2m / PAGE_SIZE) as usize;
                                for i in 0..batch {
                                    let prev = arena.pte_swap(
                                        pt.host_base,
                                        pt_start_idx + i,
                                        0,
                                        Ordering::Relaxed,
                                    );
                                    if (prev & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                                        slot_acc.record_gpa(prev & PTE_ADDR_MASK);
                                    }
                                }
                                let pd_entry = pt.gpa | PTE_PRESENT | PTE_WRITABLE | PTE_USER;
                                arena.pte_store(pd_host, pd_idx, pd_entry, Ordering::Release);
                                if (pde & PTE_PRESENT) != 0 {
                                    needs_shootdown = true;
                                }
                            }
                        }
                    } else if (pde & PTE_PRESENT) != 0 {
                        if va.is_multiple_of(HUGE_PAGE_SIZE) && remaining >= HUGE_PAGE_SIZE {
                            // Full 2 MiB unmap of a 4 KiB PT page: clear the PDE, account
                            // all mapped leaf PTEs, and retire the PT page after shootdown.
                            let prev = arena.pte_swap(pd_host, pd_idx, 0, Ordering::AcqRel);
                            let old_pt_gpa = prev & PTE_ADDR_MASK;
                            if let Some(old_pt_host) = arena.gpa_to_host(old_pt_gpa) {
                                retire_pt_entries(arena, old_pt_host, &mut slot_acc);
                                retired_pts.push(PtPage {
                                    gpa: old_pt_gpa,
                                    host_base: old_pt_host,
                                });
                            }
                        } else if let Some(pt_host) = arena.gpa_to_host(pde & PTE_ADDR_MASK) {
                            let pt_start_idx = ((va >> 12) & 0x1ff) as usize;
                            let batch = (step_to_2m / PAGE_SIZE) as usize;
                            for i in 0..batch {
                                let prev =
                                    arena.pte_swap(pt_host, pt_start_idx + i, 0, Ordering::AcqRel);
                                if (prev & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                                    slot_acc.record_gpa(prev & PTE_ADDR_MASK);
                                    if (prev & PTE_PRESENT) != 0 {
                                        needs_shootdown = true;
                                    }
                                }
                            }
                        }
                    }
                }
                off += step_to_2m;
            }

            // Always shoot down before freeing `retired_pts` so no CPU can hold a stale
            // PDE paging-structure cache entry pointing to a recycled PT page.
            let new_gen = if needs_shootdown || !retired_pts.is_empty() {
                Some(handle.tlb_gen.fetch_add(1, Ordering::SeqCst) + 1)
            } else {
                None
            };
            drop(quiesce_guard);
            (res, new_gen, slot_acc.counts, retired_pts)
        };

        if let Some(new_gen) = new_gen {
            self.shootdown_space(space, new_gen);
        }

        if !retired_pts.is_empty() {
            let mut st = self
                .space_table
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for pt in retired_pts {
                st.arena.free_page(pt);
            }
        }

        if !counts.is_empty() {
            let mut ms = self
                .memslots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ms.release_page_counts(self.vm.as_raw_fd(), &self.registry, &counts);
        }
        res
    }
}
