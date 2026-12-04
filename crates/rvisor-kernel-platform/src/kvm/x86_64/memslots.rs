//! Guest backing memslots, GPA allocator, slot reclamation, and reverse-map helpers.

use core::ffi::c_long;
use core::sync::atomic::{AtomicBool, Ordering};
use std::collections::HashMap;
use std::os::fd::RawFd;
use std::sync::{Arc, RwLock};

use rvisor_kernel_arch::x86_64::PAGE_SIZE;
use rvisor_kernel_core::{PlatformError, RegionId};

use crate::host::{BackingEntry, BackingRegistry, OwnedFd as HostOwnedFd};

use super::super::sys::{
    KVM_MEM_LOG_DIRTY_PAGES, KVM_MEM_READONLY, KVM_SET_USER_MEMORY_REGION,
    KvmUserspaceMemoryRegion, MAP_FAILED, MAP_PRIVATE, MAP_SHARED, PROT_READ, PROT_WRITE,
    errno_to_platform_error, kvm_ioctl, last_errno, mmap, unmap_ram,
};
use super::KvmPlatform;
use super::page_table::HUGE_PAGE_SIZE;
use super::sys_ram::{SYS_RAM_GPA, SYS_RAM_SLOT_ID};

/// Guest backing memslots begin at 4 GiB, strictly above the x86 MMIO/APIC hole.
const BACKING_GPA_START: u64 = 0x1_0000_0000;

pub(super) struct BackingSlot {
    pub(super) slot_id: u32,
    pub(super) region: RegionId,
    pub(super) gpa_base: u64,
    /// `KvmPlatform`-owned VMA (`MAP_SHARED` for `SharedMemfd`, `MAP_PRIVATE | PROT_READ`
    /// for `PrivateFile`), independent of `LinuxHost`'s mapping so `Host::release_region()`
    /// can never leave KVM pointing at an unmapped/reused host VMA.
    pub(super) owned_hva: usize,
    pub(super) len: usize,
    pub(super) writable: bool,
    pub(super) dirty_logged: bool,
    /// Number of currently installed guest leaf PTEs (`PTE_PRESENT | PTE_SW_MAPPED`)
    /// pointing into this backing slot. Decremented only AFTER any required TLB
    /// shootdown finishes so reclaimed slots can never alias live guest TLBs.
    pub(super) mapped_pages: u64,
    /// Keep the underlying backing file descriptor alive for the memslot's lifetime.
    pub(super) _fd_guard: Option<Arc<HostOwnedFd>>,
}

/// Parameters for [`MemSlots::ensure_backing_and_pin`].
pub(super) struct PinBackingRequest<'a> {
    pub(super) vm_fd: RawFd,
    pub(super) registry: &'a BackingRegistry,
    pub(super) region: RegionId,
    pub(super) entry: BackingEntry,
    pub(super) fd_guard: Option<Arc<HostOwnedFd>>,
    pub(super) aligned_len: usize,
    pub(super) writable: bool,
    pub(super) dirty_tracking: bool,
    pub(super) add_pages: u64,
}

pub(super) struct MemSlots {
    pub(super) slots: Vec<BackingSlot>,
    pub(super) region_to_slot: HashMap<RegionId, usize>,
    /// Reverse index from KVM `slot_id` to `slots` index for O(1) dirty-ring translation.
    pub(super) slot_id_to_idx: HashMap<u32, usize>,
    pub(super) free_slot_ids: Vec<u32>,
    /// Reclaimed `dirty_logged` slot IDs held back until dirty rings are drained so
    /// a recycled `slot_id` can never misattribute a pre-reclaim dirty-ring entry.
    pub(super) deferred_free_slot_ids: Vec<u32>,
    /// Fast lock-free mirror of `!deferred_free_slot_ids.is_empty()` shared with
    /// `KvmPlatform::take_dirty_ring` so clean passes avoid locking `memslots`.
    has_deferred_slot_ids: Arc<AtomicBool>,
    /// Sorted, coalesced free GPA ranges `[start, start + len)` from reclaimed slots.
    pub(super) free_gpa_ranges: Vec<(u64, u64)>,
    next_slot_id: u32,
    next_backing_gpa: u64,
    max_memslots: u32,
    has_readonly_mem: bool,
    use_dirty_ring: bool,
}

impl MemSlots {
    pub(super) fn new(
        max_memslots: u32,
        has_readonly_mem: bool,
        use_dirty_ring: bool,
        has_deferred_slot_ids: Arc<AtomicBool>,
    ) -> Self {
        Self {
            slots: Vec::new(),
            region_to_slot: HashMap::new(),
            slot_id_to_idx: HashMap::new(),
            free_slot_ids: Vec::new(),
            deferred_free_slot_ids: Vec::new(),
            has_deferred_slot_ids,
            free_gpa_ranges: Vec::new(),
            // Slot 0 = System RAM, Slot 1 = initial PT arena slab.
            next_slot_id: 2,
            next_backing_gpa: BACKING_GPA_START,
            max_memslots,
            has_readonly_mem,
            use_dirty_ring,
        }
    }

    pub(super) fn region_for_dirty_slot(
        &self,
        slot_id: u32,
        registry: &BackingRegistry,
    ) -> Option<RegionId> {
        let &idx = self.slot_id_to_idx.get(&slot_id)?;
        let slot = &self.slots[idx];
        if !slot.dirty_logged {
            return None;
        }
        if slot.mapped_pages == 0 && registry.get(slot.region).is_none() {
            return None;
        }
        Some(slot.region)
    }

    pub(super) fn take_deferred_slot_ids(&mut self) -> Vec<u32> {
        let taken = core::mem::take(&mut self.deferred_free_slot_ids);
        self.has_deferred_slot_ids.store(false, Ordering::Release);
        taken
    }

    pub(super) fn restore_deferred_slot_ids(&mut self, mut ids: Vec<u32>) {
        if !ids.is_empty() {
            self.deferred_free_slot_ids.append(&mut ids);
            self.has_deferred_slot_ids.store(true, Ordering::Release);
        }
    }

    pub(super) fn recycle_slot_ids(&mut self, mut ids: Vec<u32>) {
        self.free_slot_ids.append(&mut ids);
    }

    pub(super) fn flush_deferred_slot_ids(&mut self) {
        self.free_slot_ids.append(&mut self.deferred_free_slot_ids);
        self.has_deferred_slot_ids.store(false, Ordering::Release);
    }

    pub(super) fn alloc_slot_id(&mut self) -> Result<u32, PlatformError> {
        if let Some(recycled) = self.free_slot_ids.pop() {
            return Ok(recycled);
        }
        if self.next_slot_id >= self.max_memslots {
            return Err(PlatformError::OutOfMemory);
        }
        let id = self.next_slot_id;
        self.next_slot_id += 1;
        Ok(id)
    }

    pub(super) fn free_slot_id(&mut self, slot_id: u32) {
        self.free_slot_ids.push(slot_id);
    }

    fn alloc_gpa(&mut self, len: u64) -> Result<u64, PlatformError> {
        // Align backings of 2 MiB or larger to a 2 MiB GPA boundary so aligned
        // guest mappings can install 2 MiB leaf PDEs (`PDE_PS`) even after
        // smaller 4 KiB backings have already been registered.
        let align = if len >= HUGE_PAGE_SIZE {
            HUGE_PAGE_SIZE
        } else {
            PAGE_SIZE
        };
        for i in 0..self.free_gpa_ranges.len() {
            let (start, rlen) = self.free_gpa_ranges[i];
            let Some(aligned) = start.checked_next_multiple_of(align) else {
                continue;
            };
            let lead = aligned - start;
            if rlen >= lead && rlen - lead >= len {
                let trail_start = aligned + len;
                let trail_len = rlen - lead - len;
                self.free_gpa_ranges.remove(i);
                if lead > 0 {
                    self.free_gpa(start, lead);
                }
                if trail_len > 0 {
                    self.free_gpa(trail_start, trail_len);
                }
                return Ok(aligned);
            }
        }
        let aligned = self
            .next_backing_gpa
            .checked_next_multiple_of(align)
            .ok_or(PlatformError::OutOfMemory)?;
        let next_gpa = aligned.checked_add(len).ok_or(PlatformError::OutOfMemory)?;
        let lead = aligned - self.next_backing_gpa;
        self.next_backing_gpa = next_gpa;
        if lead > 0 {
            self.free_gpa(aligned - lead, lead);
        }
        Ok(aligned)
    }

    fn free_gpa(&mut self, start: u64, len: u64) {
        if len == 0 {
            return;
        }
        let pos = self.free_gpa_ranges.partition_point(|&(s, _)| s < start);
        self.free_gpa_ranges.insert(pos, (start, len));

        // Coalesce with following range if contiguous.
        if pos + 1 < self.free_gpa_ranges.len() {
            let (cur_s, cur_l) = self.free_gpa_ranges[pos];
            let (nxt_s, nxt_l) = self.free_gpa_ranges[pos + 1];
            if cur_s.checked_add(cur_l) == Some(nxt_s) {
                self.free_gpa_ranges[pos] = (cur_s, cur_l + nxt_l);
                self.free_gpa_ranges.remove(pos + 1);
            }
        }
        // Coalesce with preceding range if contiguous.
        if pos > 0 {
            let (prev_s, prev_l) = self.free_gpa_ranges[pos - 1];
            let (cur_s, cur_l) = self.free_gpa_ranges[pos];
            if prev_s.checked_add(prev_l) == Some(cur_s) {
                self.free_gpa_ranges[pos - 1] = (prev_s, prev_l + cur_l);
                self.free_gpa_ranges.remove(pos);
            }
        }
    }

    fn unregister_slot_in_kvm(vm_fd: RawFd, slot: &BackingSlot) -> Result<(), PlatformError> {
        let clear = KvmUserspaceMemoryRegion {
            slot: slot.slot_id,
            flags: 0,
            guest_phys_addr: slot.gpa_base,
            memory_size: 0,
            userspace_addr: 0,
        };
        kvm_ioctl(
            vm_fd,
            KVM_SET_USER_MEMORY_REGION,
            (&raw const clear) as c_long,
        )
        .map_err(errno_to_platform_error)?;
        Ok(())
    }

    /// Reclaim any backing memslot that has zero installed guest PTEs AND has
    /// already been unregistered from [`BackingRegistry`] (`Host::release_region`
    /// or `unregister_source`), preventing unbounded memslot/GPA growth and
    /// stale dirty-log queries.
    ///
    /// If KVM refuses to delete a slot, the slot is retained untouched (its HVA is
    /// not unmapped and neither its `slot_id` nor its GPA range is recycled) so KVM
    /// never retains a dangling HVA and a later reclamation pass can retry.
    fn reclaim_released_slots(&mut self, vm_fd: RawFd, registry: &BackingRegistry) {
        self.reclaim_released_slots_with(
            registry,
            |slot| Self::unregister_slot_in_kvm(vm_fd, slot),
            unmap_ram,
        );
    }

    pub(super) fn reclaim_released_slots_with<U, M>(
        &mut self,
        registry: &BackingRegistry,
        mut unregister: U,
        mut unmap: M,
    ) where
        U: FnMut(&BackingSlot) -> Result<(), PlatformError>,
        M: FnMut(usize, usize),
    {
        let mut removed_any = false;
        let mut i = 0usize;
        while i < self.slots.len() {
            let can_reclaim =
                self.slots[i].mapped_pages == 0 && registry.get(self.slots[i].region).is_none();
            if can_reclaim {
                if unregister(&self.slots[i]).is_err() {
                    i += 1;
                    continue;
                }
                let slot = self.slots.remove(i);
                unmap(slot.owned_hva, slot.len);
                if self.use_dirty_ring && slot.dirty_logged {
                    self.deferred_free_slot_ids.push(slot.slot_id);
                    self.has_deferred_slot_ids.store(true, Ordering::Release);
                } else {
                    self.free_slot_ids.push(slot.slot_id);
                }
                self.free_gpa(slot.gpa_base, slot.len as u64);
                drop(slot._fd_guard);
                removed_any = true;
            } else {
                i += 1;
            }
        }
        if removed_any {
            self.region_to_slot.clear();
            self.slot_id_to_idx.clear();
            for (idx, slot) in self.slots.iter().enumerate() {
                self.region_to_slot.insert(slot.region, idx);
                self.slot_id_to_idx.insert(slot.slot_id, idx);
            }
        }
    }

    pub(super) fn release_page_counts(
        &mut self,
        vm_fd: RawFd,
        registry: &BackingRegistry,
        counts: &HashMap<u32, u64>,
    ) {
        for (&slot_id, &count) in counts {
            if let Some(&idx) = self.slot_id_to_idx.get(&slot_id) {
                self.slots[idx].mapped_pages = self.slots[idx].mapped_pages.saturating_sub(count);
            }
        }
        self.reclaim_released_slots(vm_fd, registry);
    }

    pub(super) fn ensure_backing_and_pin(
        &mut self,
        req: PinBackingRequest<'_>,
    ) -> Result<(u32, u64, bool), PlatformError> {
        let PinBackingRequest {
            vm_fd,
            registry,
            region,
            entry,
            fd_guard,
            aligned_len,
            writable,
            dirty_tracking,
            add_pages,
        } = req;

        if let Some(&idx) = self.region_to_slot.get(&region) {
            let slot = &mut self.slots[idx];
            slot.mapped_pages = slot.mapped_pages.saturating_add(add_pages);
            return Ok((slot.slot_id, slot.gpa_base, slot.writable));
        }

        // Reclaim any unmapped, host-released slots before consuming a new memslot/GPA.
        self.reclaim_released_slots(vm_fd, registry);

        let file_off =
            i64::try_from(entry.fd_offset).map_err(|_| PlatformError::InvalidArgument)?;
        let (mmap_prot, mmap_flags) = if writable {
            (PROT_READ | PROT_WRITE, MAP_SHARED)
        } else {
            (PROT_READ, MAP_PRIVATE)
        };

        // Always create a `KvmPlatform`-owned VMA from `entry.fd` so `Host::release_region()`
        // unmapping `entry.base` can never leave a KVM memslot referencing a dangling HVA.
        // SAFETY: `entry.fd` is an open backing fd guarded by `fd_guard`, `aligned_len > 0`
        // is page-aligned, and `file_off` is page-aligned and non-negative.
        let ptr = unsafe {
            mmap(
                core::ptr::null_mut(),
                aligned_len,
                mmap_prot,
                mmap_flags,
                entry.fd,
                file_off,
            )
        };
        if ptr == MAP_FAILED {
            return Err(errno_to_platform_error(last_errno()));
        }
        let owned_hva = ptr as usize;

        let slot_id = match self.alloc_slot_id() {
            Ok(id) => id,
            Err(e) => {
                unmap_ram(owned_hva, aligned_len);
                return Err(e);
            }
        };

        let gpa_base = match self.alloc_gpa(aligned_len as u64) {
            Ok(gpa) => gpa,
            Err(e) => {
                self.free_slot_ids.push(slot_id);
                unmap_ram(owned_hva, aligned_len);
                return Err(e);
            }
        };

        let dirty_logged = writable && dirty_tracking;
        let mut flags = 0u32;
        if !writable && self.has_readonly_mem {
            flags |= KVM_MEM_READONLY;
        }
        if dirty_logged {
            flags |= KVM_MEM_LOG_DIRTY_PAGES;
        }

        let mem = KvmUserspaceMemoryRegion {
            slot: slot_id,
            flags,
            guest_phys_addr: gpa_base,
            memory_size: aligned_len as u64,
            userspace_addr: owned_hva as u64,
        };
        if let Err(err) = kvm_ioctl(
            vm_fd,
            KVM_SET_USER_MEMORY_REGION,
            (&raw const mem) as c_long,
        ) {
            self.free_gpa(gpa_base, aligned_len as u64);
            self.free_slot_ids.push(slot_id);
            unmap_ram(owned_hva, aligned_len);
            return Err(errno_to_platform_error(err));
        }

        let idx = self.slots.len();
        self.slots.push(BackingSlot {
            slot_id,
            region,
            gpa_base,
            owned_hva,
            len: aligned_len,
            writable,
            dirty_logged,
            mapped_pages: add_pages,
            _fd_guard: fd_guard,
        });
        self.region_to_slot.insert(region, idx);
        self.slot_id_to_idx.insert(slot_id, idx);
        Ok((slot_id, gpa_base, writable))
    }

    pub(super) fn unmap_all_with_vm(&mut self, vm_fd: RawFd) {
        for slot in self.slots.drain(..) {
            if Self::unregister_slot_in_kvm(vm_fd, &slot).is_ok() {
                unmap_ram(slot.owned_hva, slot.len);
            }
            drop(slot._fd_guard);
        }
        self.region_to_slot.clear();
        self.slot_id_to_idx.clear();
        self.free_slot_ids.clear();
        self.deferred_free_slot_ids.clear();
        self.has_deferred_slot_ids.store(false, Ordering::Release);
        self.free_gpa_ranges.clear();
    }
}

/// Accumulates removed leaf PTE counts per KVM backing `slot_id` with a single-entry
/// range cache so bulk unmaps/remaps avoid repeated `memslots.read()` lock acquisitions.
pub(super) struct SlotCountAcc<'a> {
    memslots: &'a RwLock<MemSlots>,
    cached: Option<(u64, u64, u32)>,
    pub(super) counts: HashMap<u32, u64>,
}

impl<'a> SlotCountAcc<'a> {
    pub(super) fn new(memslots: &'a RwLock<MemSlots>) -> Self {
        Self {
            memslots,
            cached: None,
            counts: HashMap::new(),
        }
    }

    pub(super) fn record_gpa(&mut self, gpa: u64) {
        self.record_gpa_pages(gpa, 1);
    }

    pub(super) fn record_gpa_pages(&mut self, gpa: u64, pages: u64) {
        if let Some((start, end, sid)) = self.cached
            && gpa >= start
            && gpa < end
        {
            *self.counts.entry(sid).or_insert(0) += pages;
            return;
        }
        let ms = self
            .memslots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(slot) = ms
            .slots
            .iter()
            .find(|s| gpa >= s.gpa_base && gpa < s.gpa_base + s.len as u64)
        {
            self.cached = Some((slot.gpa_base, slot.gpa_base + slot.len as u64, slot.slot_id));
            *self.counts.entry(slot.slot_id).or_insert(0) += pages;
        }
    }
}

/// RAII guard for deferred slot IDs snapshotted at the start of `take_dirty_ring()`.
///
/// While held, the slot IDs are neither in `deferred_free_slot_ids` nor in
/// `free_slot_ids`, so no allocation can reuse them during the ring harvest.
/// Calling [`recycle`](Self::recycle) moves them into `free_slot_ids` once all
/// live vCPU rings have been harvested and reset; dropping without calling
/// `recycle` (on early return, reset error, or panic) restores them to
/// `deferred_free_slot_ids` so slot IDs are never leaked.
pub(super) struct DeferredSlotGuard<'a> {
    platform: &'a KvmPlatform,
    ids: Vec<u32>,
}

impl<'a> DeferredSlotGuard<'a> {
    pub(super) fn take(platform: &'a KvmPlatform) -> Self {
        let ids = if platform.has_deferred_slot_ids.load(Ordering::Acquire) {
            let mut ms = platform
                .memslots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ms.take_deferred_slot_ids()
        } else {
            Vec::new()
        };
        Self { platform, ids }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub(super) fn recycle(mut self) {
        if !self.ids.is_empty() {
            let ids = core::mem::take(&mut self.ids);
            let mut ms = self
                .platform
                .memslots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ms.recycle_slot_ids(ids);
        }
    }
}

impl Drop for DeferredSlotGuard<'_> {
    fn drop(&mut self) {
        if !self.ids.is_empty() {
            let ids = core::mem::take(&mut self.ids);
            let mut ms = self
                .platform
                .memslots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ms.restore_deferred_slot_ids(ids);
        }
    }
}

pub(super) fn unregister_sys_ram_slot(vm_raw: RawFd) {
    let clear_sys = KvmUserspaceMemoryRegion {
        slot: SYS_RAM_SLOT_ID,
        flags: 0,
        guest_phys_addr: SYS_RAM_GPA,
        memory_size: 0,
        userspace_addr: 0,
    };
    let _ = kvm_ioctl(
        vm_raw,
        KVM_SET_USER_MEMORY_REGION,
        (&raw const clear_sys) as c_long,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_memslots(max_memslots: u32) -> MemSlots {
        MemSlots::new(max_memslots, true, true, Arc::new(AtomicBool::new(false)))
    }

    #[test]
    fn alloc_gpa_aligns_2m_and_splits_lead_gap() {
        let mut ms = test_memslots(16);

        let small = ms.alloc_gpa(PAGE_SIZE).expect("first 4 KiB alloc");
        assert_eq!(small, BACKING_GPA_START);

        let huge = ms.alloc_gpa(HUGE_PAGE_SIZE).expect("2 MiB alloc");
        assert_eq!(huge, BACKING_GPA_START + HUGE_PAGE_SIZE);
        assert_eq!(
            ms.free_gpa_ranges,
            vec![(BACKING_GPA_START + PAGE_SIZE, HUGE_PAGE_SIZE - PAGE_SIZE)]
        );

        // Next 4 KiB allocation reuses the lead gap left by the 2 MiB alignment.
        let reused = ms.alloc_gpa(PAGE_SIZE).expect("reuse lead gap");
        assert_eq!(reused, BACKING_GPA_START + PAGE_SIZE);
        assert_eq!(
            ms.free_gpa_ranges,
            vec![(
                BACKING_GPA_START + 2 * PAGE_SIZE,
                HUGE_PAGE_SIZE - 2 * PAGE_SIZE
            )]
        );
    }

    #[test]
    fn free_gpa_coalesces_both_sides_and_splits_aligned_middle() {
        let mut ms = test_memslots(16);
        let a = BACKING_GPA_START;
        let b = a + PAGE_SIZE;
        let c = b + 2 * PAGE_SIZE;

        ms.free_gpa(a, PAGE_SIZE);
        ms.free_gpa(c, PAGE_SIZE);
        assert_eq!(ms.free_gpa_ranges, vec![(a, PAGE_SIZE), (c, PAGE_SIZE)]);

        // Freeing the middle bridges both neighbors into a single contiguous range.
        ms.free_gpa(b, 2 * PAGE_SIZE);
        assert_eq!(ms.free_gpa_ranges, vec![(a, 4 * PAGE_SIZE)]);

        // Freeing zero length is a no-op.
        ms.free_gpa(a, 0);
        assert_eq!(ms.free_gpa_ranges, vec![(a, 4 * PAGE_SIZE)]);
    }

    #[test]
    fn slot_id_exhaustion_and_recycling() {
        // Slots 0 and 1 are reserved (System RAM and initial PT slab).
        let mut ms = test_memslots(4);
        assert_eq!(ms.alloc_slot_id(), Ok(2));
        assert_eq!(ms.alloc_slot_id(), Ok(3));
        assert_eq!(ms.alloc_slot_id(), Err(PlatformError::OutOfMemory));

        ms.free_slot_id(2);
        assert_eq!(ms.alloc_slot_id(), Ok(2));
        assert_eq!(ms.alloc_slot_id(), Err(PlatformError::OutOfMemory));
    }
}
