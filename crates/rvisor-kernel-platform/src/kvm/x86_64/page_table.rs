//! Page-table arena and 4-level x86-64 guest page-table helpers (`PML4 -> PDPT -> PD -> PT`).

use core::ffi::c_long;
use core::sync::atomic::{AtomicU64, Ordering};
use std::os::fd::RawFd;

use rvisor_kernel_arch::x86_64::PAGE_SIZE;
use rvisor_kernel_core::{PlatformError, Prot};

use super::super::sys::{
    EFAULT, KVM_SET_USER_MEMORY_REGION, KvmUserspaceMemoryRegion, alloc_anon_ram,
    errno_to_platform_error, kvm_ioctl, unmap_ram,
};
use super::memslots::SlotCountAcc;
use super::sys_ram::{
    KERNEL_PML4_INDEX, PAGE_SIZE_USIZE, SYS_RAM_FIRST_VCPU_PAGE, SYS_RAM_GPA, SYS_RAM_PAGES,
};

/// Page-table arena GPA window: `[2 MiB, 1 GiB)`, allocated in 16 MiB slabs.
const PT_ARENA_GPA_START: u64 = 0x0020_0000;
const PT_ARENA_GPA_LIMIT: u64 = 0x4000_0000;
const PT_SLAB_SIZE: usize = 16 * 1024 * 1024;

// 4-level x86-64 PTE / 2 MiB huge PDE flags.
pub(super) const HUGE_PAGE_SIZE: u64 = 2 * 1024 * 1024;
pub(super) const HUGE_PAGE_PAGES: u64 = HUGE_PAGE_SIZE / PAGE_SIZE;
pub(super) const PTE_PRESENT: u64 = 1 << 0;
pub(super) const PTE_WRITABLE: u64 = 1 << 1;
pub(super) const PTE_USER: u64 = 1 << 2;
pub(super) const PTE_ACCESSED: u64 = 1 << 5;
pub(super) const PTE_DIRTY: u64 = 1 << 6;
/// Hardware-managed Accessed/Dirty bits ignored when checking whether a leaf
/// PTE or 2 MiB huge PDE actually changed protection.
pub(super) const PTE_HW_AD_MASK: u64 = PTE_ACCESSED | PTE_DIRTY;
/// Hardware Page Size bit in a PDE: maps a 2 MiB leaf page directly without a PT level.
pub(super) const PDE_PS: u64 = 1 << 7;
/// Software-available bit 9: page has a backing GPA installed even when `PTE_PRESENT == 0`
/// (e.g. `Prot::NONE`), so subsequent `Platform::protect` can restore access permissions.
pub(super) const PTE_SW_MAPPED: u64 = 1 << 9;
/// Software-available bit 10: underlying backing region allows write mappings.
pub(super) const PTE_SW_BACKING_WRITABLE: u64 = 1 << 10;
pub(super) const PTE_NX: u64 = 1 << 63;
pub(super) const PTE_ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;
/// Physical-address bits `[51:21]` of a 2 MiB leaf PDE (bits `[20:13]` are reserved 0;
/// bit 12 is PAT = 0).
pub(super) const PDE_HUGE_ADDR_MASK: u64 = 0x000f_ffff_ffe0_0000;
/// Hardware and software leaf attributes preserved when splitting a 2 MiB PDE into 512 4 KiB PTEs.
const LEAF_PRESERVE_MASK: u64 = PTE_PRESENT
    | PTE_WRITABLE
    | PTE_USER
    | PTE_ACCESSED
    | PTE_DIRTY
    | PTE_SW_MAPPED
    | PTE_SW_BACKING_WRITABLE
    | PTE_NX;

#[derive(Copy, Clone)]
pub(super) struct PtPage {
    pub(super) gpa: u64,
    pub(super) host_base: usize,
}

struct PtSlab {
    slot_id: u32,
    gpa_base: u64,
    host_base: usize,
    len: usize,
    next_offset: usize,
}

pub(super) struct PageTableArena {
    slabs: Vec<PtSlab>,
    free_list: Vec<PtPage>,
    next_slab_gpa: u64,
}

impl PageTableArena {
    pub(super) fn new(vm_fd: RawFd, slot_id: u32) -> Result<Self, PlatformError> {
        let mut arena = Self {
            slabs: Vec::new(),
            free_list: Vec::new(),
            next_slab_gpa: PT_ARENA_GPA_START,
        };
        arena.add_slab(vm_fd, slot_id)?;
        Ok(arena)
    }

    fn add_slab(&mut self, vm_fd: RawFd, slot_id: u32) -> Result<(), PlatformError> {
        let gpa_base = self.next_slab_gpa;
        let gpa_end = gpa_base
            .checked_add(PT_SLAB_SIZE as u64)
            .ok_or(PlatformError::OutOfMemory)?;
        if gpa_end > PT_ARENA_GPA_LIMIT {
            return Err(PlatformError::OutOfMemory);
        }

        let host_base = alloc_anon_ram(PT_SLAB_SIZE)?;
        let mem = KvmUserspaceMemoryRegion {
            slot: slot_id,
            flags: 0,
            guest_phys_addr: gpa_base,
            memory_size: PT_SLAB_SIZE as u64,
            userspace_addr: host_base as u64,
        };
        if let Err(err) = kvm_ioctl(
            vm_fd,
            KVM_SET_USER_MEMORY_REGION,
            (&raw const mem) as c_long,
        ) {
            unmap_ram(host_base, PT_SLAB_SIZE);
            return Err(errno_to_platform_error(err));
        }

        self.next_slab_gpa = gpa_end;
        self.slabs.push(PtSlab {
            slot_id,
            gpa_base,
            host_base,
            len: PT_SLAB_SIZE,
            next_offset: 0,
        });
        Ok(())
    }

    pub(super) fn alloc_page<F, G>(
        &mut self,
        vm_fd: RawFd,
        alloc_slot: F,
        free_slot: G,
    ) -> Result<PtPage, PlatformError>
    where
        F: FnOnce() -> Result<u32, PlatformError>,
        G: FnOnce(u32),
    {
        if let Some(page) = self.free_list.pop() {
            // SAFETY: `page.host_base` is a 4 KiB page owned by an active arena slab.
            unsafe {
                core::ptr::write_bytes(page.host_base as *mut u8, 0, PAGE_SIZE_USIZE);
            }
            return Ok(page);
        }

        if let Some(slab) = self.slabs.last_mut()
            && slab.next_offset + PAGE_SIZE_USIZE <= slab.len
        {
            let off = slab.next_offset;
            slab.next_offset += PAGE_SIZE_USIZE;
            return Ok(PtPage {
                gpa: slab.gpa_base + off as u64,
                host_base: slab.host_base + off,
            });
        }

        let new_slot = alloc_slot()?;
        if let Err(err) = self.add_slab(vm_fd, new_slot) {
            free_slot(new_slot);
            return Err(err);
        }
        let slab = self.slabs.last_mut().expect("slab just pushed");
        let off = slab.next_offset;
        slab.next_offset += PAGE_SIZE_USIZE;
        Ok(PtPage {
            gpa: slab.gpa_base + off as u64,
            host_base: slab.host_base + off,
        })
    }

    pub(super) fn free_page(&mut self, page: PtPage) {
        self.free_list.push(page);
    }

    pub(super) fn gpa_to_host(&self, gpa: u64) -> Option<usize> {
        for slab in &self.slabs {
            if gpa >= slab.gpa_base && gpa < slab.gpa_base + slab.len as u64 {
                return Some(slab.host_base + (gpa - slab.gpa_base) as usize);
            }
        }
        None
    }

    fn contains_host_page(&self, table_host: usize) -> bool {
        table_host.is_multiple_of(PAGE_SIZE_USIZE)
            && self.slabs.iter().any(|slab| {
                table_host >= slab.host_base
                    && table_host.saturating_add(PAGE_SIZE_USIZE) <= slab.host_base + slab.len
            })
    }

    /// Borrow PTE slot `idx` (`0..512`) inside a 4 KiB page-table page owned by
    /// this arena, tying the returned reference's lifetime to `&self`.
    #[inline]
    fn pte_at(&self, table_host: usize, idx: usize) -> &AtomicU64 {
        debug_assert!(idx < 512);
        debug_assert!(self.contains_host_page(table_host));
        // SAFETY: `table_host` is a 4 KiB-aligned page-table page inside one of
        // `self.slabs`, live for at least `&self`, holding 512 naturally-aligned `AtomicU64`s.
        unsafe { &*((table_host as *const AtomicU64).add(idx)) }
    }

    #[inline]
    pub(super) fn pte_load(&self, table_host: usize, idx: usize, order: Ordering) -> u64 {
        self.pte_at(table_host, idx).load(order)
    }

    #[inline]
    pub(super) fn pte_store(&self, table_host: usize, idx: usize, val: u64, order: Ordering) {
        self.pte_at(table_host, idx).store(val, order);
    }

    #[inline]
    pub(super) fn pte_swap(&self, table_host: usize, idx: usize, val: u64, order: Ordering) -> u64 {
        self.pte_at(table_host, idx).swap(val, order)
    }

    pub(super) fn unmap_all_with_vm(&mut self, vm_fd: RawFd) {
        for slab in self.slabs.drain(..) {
            let clear = KvmUserspaceMemoryRegion {
                slot: slab.slot_id,
                flags: 0,
                guest_phys_addr: slab.gpa_base,
                memory_size: 0,
                userspace_addr: 0,
            };
            let _ = kvm_ioctl(
                vm_fd,
                KVM_SET_USER_MEMORY_REGION,
                (&raw const clear) as c_long,
            );
            unmap_ram(slab.host_base, slab.len);
        }
        self.free_list.clear();
    }
}

/// Build the shared supervisor-only kernel subtree mapped at `PML4[256]`
/// (`KERNEL_VA_BASE = 0xffff_8000_0000_0000`, covering all 2 MiB of Slot 0).
pub(super) fn build_kernel_pt_subtree(
    arena: &mut PageTableArena,
    vm_fd: RawFd,
) -> Result<u64, PlatformError> {
    let dummy_slot = || Err(PlatformError::OutOfMemory);
    let noop_free = |_| {};
    let pdpt = arena.alloc_page(vm_fd, dummy_slot, noop_free)?;
    let pd = arena.alloc_page(vm_fd, dummy_slot, noop_free)?;
    let pt = arena.alloc_page(vm_fd, dummy_slot, noop_free)?;

    // Page 0: IDT (supervisor RO, NX)
    arena.pte_store(
        pt.host_base,
        0,
        SYS_RAM_GPA | PTE_PRESENT | PTE_ACCESSED | PTE_NX,
        Ordering::Release,
    );
    // Page 1: Ring-0 stubs (supervisor RX, non-writable)
    arena.pte_store(
        pt.host_base,
        1,
        (SYS_RAM_GPA + PAGE_SIZE) | PTE_PRESENT | PTE_ACCESSED,
        Ordering::Release,
    );
    // Pages 2..512: per-vCPU GDT + TSS + Ring-0 stack (supervisor RW, NX)
    for page_idx in SYS_RAM_FIRST_VCPU_PAGE..SYS_RAM_PAGES {
        let gpa = SYS_RAM_GPA + (page_idx as u64) * PAGE_SIZE;
        arena.pte_store(
            pt.host_base,
            page_idx,
            gpa | PTE_PRESENT | PTE_WRITABLE | PTE_ACCESSED | PTE_DIRTY | PTE_NX,
            Ordering::Release,
        );
    }

    // Supervisor-only intermediate entries (U/S = 0, NX = 0 so leaf controls NX).
    arena.pte_store(
        pd.host_base,
        0,
        pt.gpa | PTE_PRESENT | PTE_WRITABLE | PTE_ACCESSED,
        Ordering::Release,
    );
    arena.pte_store(
        pdpt.host_base,
        0,
        pd.gpa | PTE_PRESENT | PTE_WRITABLE | PTE_ACCESSED,
        Ordering::Release,
    );

    Ok(pdpt.gpa)
}

#[inline]
pub(super) const fn build_leaf_pte(gpa: u64, prot: Prot, backing_writable: bool) -> u64 {
    let mut entry = (gpa & PTE_ADDR_MASK) | PTE_SW_MAPPED;
    if backing_writable {
        entry |= PTE_SW_BACKING_WRITABLE;
    }
    if prot.0 != 0 {
        entry |= PTE_PRESENT | PTE_USER;
        if prot.write() {
            entry |= PTE_WRITABLE;
        }
        if !prot.exec() {
            entry |= PTE_NX;
        }
    }
    entry
}

#[inline]
pub(super) const fn build_huge_pde(gpa: u64, prot: Prot, backing_writable: bool) -> u64 {
    debug_assert!(gpa & (HUGE_PAGE_SIZE - 1) == 0);
    build_leaf_pte(gpa & PDE_HUGE_ADDR_MASK, prot, backing_writable) | PDE_PS
}

#[inline]
pub(super) const fn is_huge_pde(pde: u64) -> bool {
    (pde & PDE_PS) != 0
}

/// Walk `PML4 -> PDPT -> PD` allocating missing intermediate tables.
pub(super) fn ensure_pd_for_va<F, G>(
    arena: &mut PageTableArena,
    vm_fd: RawFd,
    pml4_host: usize,
    va: u64,
    alloc_slot: &mut F,
    free_slot: &mut G,
) -> Result<usize, PlatformError>
where
    F: FnMut() -> Result<u32, PlatformError>,
    G: FnMut(u32),
{
    let indices = [((va >> 39) & 0x1ff) as usize, ((va >> 30) & 0x1ff) as usize];
    let mut table_host = pml4_host;
    for idx in indices {
        let entry = arena.pte_load(table_host, idx, Ordering::Acquire);
        if (entry & PTE_PRESENT) != 0 {
            let child_gpa = entry & PTE_ADDR_MASK;
            table_host = arena
                .gpa_to_host(child_gpa)
                .ok_or(PlatformError::Backend(EFAULT))?;
        } else {
            let child = arena.alloc_page(vm_fd, &mut *alloc_slot, &mut *free_slot)?;
            let new_entry = child.gpa | PTE_PRESENT | PTE_WRITABLE | PTE_USER;
            arena.pte_store(table_host, idx, new_entry, Ordering::Release);
            table_host = child.host_base;
        }
    }
    Ok(table_host)
}

/// Walk `PML4 -> PDPT -> PD` without allocating missing intermediate tables.
pub(super) fn find_pd_for_va(arena: &PageTableArena, pml4_host: usize, va: u64) -> Option<usize> {
    let indices = [((va >> 39) & 0x1ff) as usize, ((va >> 30) & 0x1ff) as usize];
    let mut table_host = pml4_host;
    for idx in indices {
        let entry = arena.pte_load(table_host, idx, Ordering::Acquire);
        if (entry & PTE_PRESENT) == 0 {
            return None;
        }
        table_host = arena.gpa_to_host(entry & PTE_ADDR_MASK)?;
    }
    Some(table_host)
}

/// Allocate and populate a 4 KiB PT page containing 512 equivalent 4 KiB leaf PTEs
/// derived from the 2 MiB leaf PDE `pde`, WITHOUT yet publishing it to `PD[pd_idx]`.
///
/// Callers apply their target sub-range update to the returned [`PtPage`] and then
/// publish `pt.gpa | PTE_PRESENT | PTE_WRITABLE | PTE_USER` into `PD[pd_idx]` with
/// `Ordering::Release`. When `(pde & PTE_PRESENT) != 0`, callers MUST hold a
/// [`super::vcpu::SpaceQuiesceGuard`] before publishing so no vCPU can observe a live
/// `PS: 1 -> 0` transition and incur an x86-64 TLB multihit.
pub(super) fn prepare_split_huge_pde<F, G>(
    arena: &mut PageTableArena,
    vm_fd: RawFd,
    pde: u64,
    alloc_slot: &mut F,
    free_slot: &mut G,
) -> Result<PtPage, PlatformError>
where
    F: FnMut() -> Result<u32, PlatformError>,
    G: FnMut(u32),
{
    debug_assert!(is_huge_pde(pde));
    let pt = arena.alloc_page(vm_fd, &mut *alloc_slot, &mut *free_slot)?;
    let base_gpa = pde & PDE_HUGE_ADDR_MASK;
    let leaf_flags = pde & LEAF_PRESERVE_MASK;
    for i in 0..512usize {
        let page_gpa = base_gpa + (i as u64) * PAGE_SIZE;
        arena.pte_store(pt.host_base, i, page_gpa | leaf_flags, Ordering::Relaxed);
    }
    Ok(pt)
}

/// Record every mapped leaf PTE GPA inside a displaced 4 KiB PT page into `slot_acc`.
pub(super) fn retire_pt_entries(
    arena: &PageTableArena,
    pt_host: usize,
    slot_acc: &mut SlotCountAcc<'_>,
) {
    for pt_i in 0..512usize {
        let pte = arena.pte_load(pt_host, pt_i, Ordering::Relaxed);
        if (pte & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
            slot_acc.record_gpa(pte & PTE_ADDR_MASK);
        }
    }
}

/// Recycle all user page-table pages under `PML4[0..256]` plus the PML4 itself,
/// recording every mapped leaf PTE / 2 MiB leaf PDE GPA into `slot_acc` so backing
/// memslots can drop their page refcounts and be reclaimed once released from
/// [`crate::host::BackingRegistry`]. Leaves the shared supervisor kernel subtree
/// at `PML4[256]` untouched.
pub(super) fn free_user_page_tables(
    arena: &mut PageTableArena,
    pml4: PtPage,
    slot_acc: &mut SlotCountAcc<'_>,
) {
    for pml4_i in 0..KERNEL_PML4_INDEX {
        let pml4e = arena.pte_load(pml4.host_base, pml4_i, Ordering::Relaxed);
        if (pml4e & PTE_PRESENT) == 0 {
            continue;
        }
        let pdpt_gpa = pml4e & PTE_ADDR_MASK;
        let Some(pdpt_host) = arena.gpa_to_host(pdpt_gpa) else {
            continue;
        };
        for pdpt_i in 0..512 {
            let pdpte = arena.pte_load(pdpt_host, pdpt_i, Ordering::Relaxed);
            if (pdpte & PTE_PRESENT) == 0 {
                continue;
            }
            let pd_gpa = pdpte & PTE_ADDR_MASK;
            let Some(pd_host) = arena.gpa_to_host(pd_gpa) else {
                continue;
            };
            for pd_i in 0..512 {
                let pde = arena.pte_load(pd_host, pd_i, Ordering::Relaxed);
                if is_huge_pde(pde) {
                    if (pde & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                        slot_acc.record_gpa_pages(pde & PDE_HUGE_ADDR_MASK, HUGE_PAGE_PAGES);
                    }
                    continue;
                }
                if (pde & PTE_PRESENT) == 0 {
                    continue;
                }
                let pt_gpa = pde & PTE_ADDR_MASK;
                if let Some(pt_host) = arena.gpa_to_host(pt_gpa) {
                    retire_pt_entries(arena, pt_host, slot_acc);
                    arena.free_page(PtPage {
                        gpa: pt_gpa,
                        host_base: pt_host,
                    });
                }
            }
            arena.free_page(PtPage {
                gpa: pd_gpa,
                host_base: pd_host,
            });
        }
        arena.free_page(PtPage {
            gpa: pdpt_gpa,
            host_base: pdpt_host,
        });
    }
    arena.free_page(pml4);
}

/// Snapshot of user guest page-table structure for a single [`rvisor_kernel_core::SpaceId`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct KvmPageTableStats {
    /// Number of installed 2 MiB leaf PDEs (`PDE_PS`, present or `Prot::NONE`).
    pub huge_pdes: usize,
    /// Number of installed 4 KiB leaf PTEs (present or `Prot::NONE`).
    pub small_ptes: usize,
    /// Total 4 KiB guest page-table pages owned by this space (`PML4` + `PDPT` + `PD` + `PT`).
    pub pt_pages: usize,
}

pub(super) fn collect_user_pt_stats(arena: &PageTableArena, pml4: PtPage) -> KvmPageTableStats {
    let mut stats = KvmPageTableStats {
        huge_pdes: 0,
        small_ptes: 0,
        pt_pages: 1, // PML4
    };
    for pml4_i in 0..KERNEL_PML4_INDEX {
        let pml4e = arena.pte_load(pml4.host_base, pml4_i, Ordering::Acquire);
        if (pml4e & PTE_PRESENT) == 0 {
            continue;
        }
        let Some(pdpt_host) = arena.gpa_to_host(pml4e & PTE_ADDR_MASK) else {
            continue;
        };
        stats.pt_pages += 1;
        for pdpt_i in 0..512 {
            let pdpte = arena.pte_load(pdpt_host, pdpt_i, Ordering::Acquire);
            if (pdpte & PTE_PRESENT) == 0 {
                continue;
            }
            let Some(pd_host) = arena.gpa_to_host(pdpte & PTE_ADDR_MASK) else {
                continue;
            };
            stats.pt_pages += 1;
            for pd_i in 0..512 {
                let pde = arena.pte_load(pd_host, pd_i, Ordering::Acquire);
                if is_huge_pde(pde) {
                    if (pde & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                        stats.huge_pdes += 1;
                    }
                    continue;
                }
                if (pde & PTE_PRESENT) == 0 {
                    continue;
                }
                if let Some(pt_host) = arena.gpa_to_host(pde & PTE_ADDR_MASK) {
                    stats.pt_pages += 1;
                    for pt_i in 0..512 {
                        let pte = arena.pte_load(pt_host, pt_i, Ordering::Acquire);
                        if (pte & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                            stats.small_ptes += 1;
                        }
                    }
                }
            }
        }
    }
    stats
}

#[cfg(test)]
#[path = "page_table_test.rs"]
mod tests;
