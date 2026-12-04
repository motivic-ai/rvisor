//! Native KVM dirty-page tracking (per-vCPU dirty ring and legacy `KVM_GET_DIRTY_LOG` bitmap).

use core::ffi::c_long;
use core::sync::atomic::Ordering;

use rvisor_kernel_core::{DirtyFrames, DirtyRange, PlatformError, RegionId};

use super::super::sys::{
    KVM_GET_DIRTY_LOG, KVM_MEM_LOG_DIRTY_PAGES, KVM_SET_USER_MEMORY_REGION, KvmDirtyLog,
    KvmUserspaceMemoryRegion, errno_to_platform_error, kvm_ioctl, reset_dirty_rings,
};
use super::memslots::{DeferredSlotGuard, MemSlots};
use super::sys_ram::PAGE_SIZE_USIZE;
use super::vcpu::Vcpu;
use super::{KvmDirtyMode, KvmPlatform};

pub(super) fn append_coalesced_dirty_ranges(
    region: RegionId,
    num_pages: usize,
    bitmap: &[u64],
    out: &mut Vec<DirtyRange>,
) {
    let mut run_start: Option<u64> = None;
    let mut run_count: u64 = 0;

    for (word_idx, &word_val) in bitmap.iter().enumerate() {
        if word_val == 0 {
            if let Some(start) = run_start.take() {
                out.push(DirtyRange {
                    region,
                    page_offset: start,
                    page_count: run_count,
                });
                run_count = 0;
            }
            continue;
        }
        let base_page = word_idx * 64;
        if base_page >= num_pages {
            break;
        }
        let limit = (num_pages - base_page).min(64);
        let mut bits = word_val;
        if limit < 64 {
            bits &= (1u64 << limit) - 1;
        }
        while bits != 0 {
            let bit = bits.trailing_zeros() as usize;
            let page = (base_page + bit) as u64;
            bits &= bits - 1;

            match run_start {
                Some(start) if start + run_count == page => {
                    run_count += 1;
                }
                Some(start) => {
                    out.push(DirtyRange {
                        region,
                        page_offset: start,
                        page_count: run_count,
                    });
                    run_start = Some(page);
                    run_count = 1;
                }
                None => {
                    run_start = Some(page);
                    run_count = 1;
                }
            }
        }
    }

    if let Some(start) = run_start {
        out.push(DirtyRange {
            region,
            page_offset: start,
            page_count: run_count,
        });
    }
}

pub(super) fn coalesce_dirty_pages(mut pages: Vec<(RegionId, u64)>) -> Vec<DirtyRange> {
    if pages.is_empty() {
        return Vec::new();
    }
    pages.sort_unstable_by_key(|&(region, page)| (region.0, page));
    pages.dedup();
    let mut ranges = Vec::new();
    let mut cur_region = pages[0].0;
    let mut cur_start = pages[0].1;
    let mut cur_count = 1u64;
    for &(region, page) in &pages[1..] {
        if region == cur_region && page == cur_start + cur_count {
            cur_count += 1;
        } else {
            ranges.push(DirtyRange {
                region: cur_region,
                page_offset: cur_start,
                page_count: cur_count,
            });
            cur_region = region;
            cur_start = page;
            cur_count = 1;
        }
    }
    ranges.push(DirtyRange {
        region: cur_region,
        page_offset: cur_start,
        page_count: cur_count,
    });
    ranges
}

impl KvmPlatform {
    /// Drain a single vCPU's dirty ring into `self.pending_dirty` (translating
    /// `(slot_id, page_offset)` -> `(RegionId, page_offset)` under `memslots.read()`)
    /// and reset dirty rings in KVM.
    ///
    /// When `force_reset` is `true` (used on `KVM_EXIT_DIRTY_RING_FULL`), calls
    /// `KVM_RESET_DIRTY_RINGS` even if another thread (`take_dirty`) already marked
    /// this ring's entries `RESET` and has not yet issued the VM reset ioctl.
    pub(super) fn drain_vcpu_dirty_ring(
        &self,
        vcpu: &Vcpu,
        force_reset: bool,
    ) -> Result<(), PlatformError> {
        let Some(ref ring) = vcpu.dirty_ring else {
            return Ok(());
        };
        let mut local = Vec::new();
        let (harvested, epoch) = {
            let ms = self
                .memslots
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let tracking = self.dirty_tracking.load(Ordering::Acquire);
            let epoch = self.dirty_epoch.load(Ordering::Acquire);
            let n = ring.harvest(|slot_id, offset| {
                if tracking && let Some(region) = ms.region_for_dirty_slot(slot_id, &self.registry)
                {
                    local.push((region, offset));
                }
            });
            (n, epoch)
        };
        if !local.is_empty() {
            let mut pending = self
                .pending_dirty
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Re-check both `dirty_tracking` and `dirty_epoch` under `pending_dirty.lock()`
            // so a concurrent `set_dirty_tracking(false)` (even followed immediately by
            // `set_dirty_tracking(true)`) can never receive stale entries from an older window.
            if self.dirty_tracking.load(Ordering::Acquire)
                && self.dirty_epoch.load(Ordering::Acquire) == epoch
            {
                pending.extend(local);
            }
        }
        if (harvested > 0 || force_reset)
            && let Err(err) = reset_dirty_rings(self.vm.as_raw_fd())
        {
            self.dirty_ring_unknown.store(true, Ordering::Release);
            return Err(errno_to_platform_error(err));
        }
        Ok(())
    }

    /// Drain and discard all live vCPUs' dirty rings and clear `pending_dirty`
    /// (called after `set_dirty_tracking(false)` turns off `KVM_MEM_LOG_DIRTY_PAGES`).
    fn discard_all_dirty_rings(&self) {
        if self.dirty_mode != KvmDirtyMode::DirtyRing {
            return;
        }
        // Taken, not read: a failure recorded after this point must survive this call.
        let unknown = self.dirty_ring_unknown.swap(false, Ordering::AcqRel);
        let mut harvested = 0usize;
        {
            let vt = self
                .vcpu_table
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for vcpu in vt.vcpus.values() {
                if let Some(ref ring) = vcpu.dirty_ring {
                    harvested += ring.harvest(|_, _| {});
                }
            }
        }
        if (harvested > 0 || unknown) && reset_dirty_rings(self.vm.as_raw_fd()).is_err() {
            self.dirty_ring_unknown.store(true, Ordering::Release);
        }
        let mut pending = self
            .pending_dirty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.clear();
    }

    pub(super) fn set_dirty_tracking_impl(&self, enabled: bool) -> Result<(), PlatformError> {
        // Serialize enable/disable transitions (outermost lock: `dirty_tracking_lock` ->
        // `vcpu_table` -> `memslots` -> `vcpu.dirty_ring` -> `pending_dirty`) so a
        // concurrent `set_dirty_tracking(true)` cannot race between dropping `memslots`
        // and `discard_all_dirty_rings()` / `flush_deferred_slot_ids()`.
        let _tracking_guard = self
            .dirty_tracking_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut ms = self
            .memslots
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.dirty_tracking.load(Ordering::Relaxed) == enabled
            && ms
                .slots
                .iter()
                .all(|s| !s.writable || s.dirty_logged == enabled)
        {
            return Ok(());
        }

        let vm_raw = self.vm.as_raw_fd();
        let mut flipped_indices: Vec<usize> = Vec::new();
        for idx in 0..ms.slots.len() {
            if !ms.slots[idx].writable || ms.slots[idx].dirty_logged == enabled {
                continue;
            }
            let flags = if enabled { KVM_MEM_LOG_DIRTY_PAGES } else { 0 };
            let mem = KvmUserspaceMemoryRegion {
                slot: ms.slots[idx].slot_id,
                flags,
                guest_phys_addr: ms.slots[idx].gpa_base,
                memory_size: ms.slots[idx].len as u64,
                userspace_addr: ms.slots[idx].owned_hva as u64,
            };
            if let Err(err) = kvm_ioctl(
                vm_raw,
                KVM_SET_USER_MEMORY_REGION,
                (&raw const mem) as c_long,
            ) {
                // Best-effort rollback of any slots flipped during this call so
                // per-slot `dirty_logged` stays synchronized with `self.dirty_tracking`.
                let revert_flags = if enabled { 0 } else { KVM_MEM_LOG_DIRTY_PAGES };
                for prev_idx in flipped_indices {
                    let prev = &mut ms.slots[prev_idx];
                    let revert_mem = KvmUserspaceMemoryRegion {
                        slot: prev.slot_id,
                        flags: revert_flags,
                        guest_phys_addr: prev.gpa_base,
                        memory_size: prev.len as u64,
                        userspace_addr: prev.owned_hva as u64,
                    };
                    if kvm_ioctl(
                        vm_raw,
                        KVM_SET_USER_MEMORY_REGION,
                        (&raw const revert_mem) as c_long,
                    )
                    .is_ok()
                    {
                        prev.dirty_logged = !enabled;
                    }
                }
                return Err(errno_to_platform_error(err));
            }
            ms.slots[idx].dirty_logged = enabled;
            flipped_indices.push(idx);
        }

        if !enabled {
            self.dirty_epoch.fetch_add(1, Ordering::AcqRel);
        }
        self.dirty_tracking.store(enabled, Ordering::Release);
        drop(ms);

        // When disabling dirty tracking in dirty-ring mode, drain and reset all
        // vCPU rings and clear the pending dirty buffer so stale entries never
        // leak into a subsequent `set_dirty_tracking(true)`.
        if !enabled && self.dirty_mode == KvmDirtyMode::DirtyRing {
            self.discard_all_dirty_rings();
            let mut ms = self
                .memslots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ms.flush_deferred_slot_ids();
        }
        Ok(())
    }

    pub(super) fn take_dirty_impl(&self) -> Option<DirtyFrames> {
        if !self.dirty_tracking.load(Ordering::Acquire) {
            return None;
        }
        if self.dirty_mode == KvmDirtyMode::DirtyRing {
            return self.take_dirty_ring();
        }
        let ms = self
            .memslots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.dirty_tracking.load(Ordering::Acquire) {
            return None;
        }

        let vm_raw = self.vm.as_raw_fd();
        let mut ranges = Vec::new();
        for slot in &ms.slots {
            if !slot.dirty_logged {
                continue;
            }
            // Skip slots that are completely unmapped AND already released by the host.
            if slot.mapped_pages == 0 && self.registry.get(slot.region).is_none() {
                continue;
            }
            let num_pages = slot.len / PAGE_SIZE_USIZE;
            if num_pages == 0 {
                continue;
            }
            let words = num_pages.div_ceil(64);
            let mut bitmap = vec![0u64; words];
            let log = KvmDirtyLog {
                slot: slot.slot_id,
                padding1: 0,
                dirty_bitmap: bitmap.as_mut_ptr().cast::<u8>(),
            };
            match kvm_ioctl(vm_raw, KVM_GET_DIRTY_LOG, (&raw const log) as c_long) {
                Ok(_) => {
                    append_coalesced_dirty_ranges(slot.region, num_pages, &bitmap, &mut ranges);
                }
                Err(_) => {
                    // Conservative fallback: never silently report a dirty-logged slot
                    // clean on ioctl failure, which would silently corrupt snapshots.
                    ranges.push(DirtyRange {
                        region: slot.region,
                        page_offset: 0,
                        page_count: num_pages as u64,
                    });
                }
            }
        }
        Some(DirtyFrames { ranges })
    }

    fn all_dirty_logged_ranges(&self, ms: &MemSlots) -> Vec<DirtyRange> {
        let mut ranges = Vec::new();
        for slot in &ms.slots {
            if !slot.dirty_logged {
                continue;
            }
            if slot.mapped_pages == 0 && self.registry.get(slot.region).is_none() {
                continue;
            }
            let num_pages = slot.len / PAGE_SIZE_USIZE;
            if num_pages == 0 {
                continue;
            }
            ranges.push(DirtyRange {
                region: slot.region,
                page_offset: 0,
                page_count: num_pages as u64,
            });
        }
        ranges
    }

    fn take_dirty_ring(&self) -> Option<DirtyFrames> {
        // After a failed reset the rings may hold harvested entries whose pages are
        // still writable: harvest and reset again before reporting everything dirty.
        let unknown = self.dirty_ring_unknown.swap(false, Ordering::AcqRel);

        // Snapshot already-deferred slot IDs BEFORE harvesting vCPU rings (no
        // other locks held, respecting `vcpu_table -> memslots -> dirty_ring`).
        let deferred_guard = DeferredSlotGuard::take(self);

        // Fast path for clean passes: check if any vCPU ring has a dirty entry
        // without acquiring `memslots` or issuing any KVM ioctl.
        let mut need_harvest = unknown || !deferred_guard.is_empty();
        if !need_harvest {
            let vt = self
                .vcpu_table
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for vcpu in vt.vcpus.values() {
                if let Some(ref ring) = vcpu.dirty_ring
                    && ring.has_dirty()
                {
                    need_harvest = true;
                    break;
                }
            }
        }

        let mut dirty_pages = Vec::new();
        let mut total_harvested = 0usize;
        let mut all_dirty = None;

        if need_harvest {
            let vt = self
                .vcpu_table
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let ms = self
                .memslots
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !self.dirty_tracking.load(Ordering::Acquire) {
                if unknown {
                    self.dirty_ring_unknown.store(true, Ordering::Release);
                }
                return None;
            }
            for vcpu in vt.vcpus.values() {
                if let Some(ref ring) = vcpu.dirty_ring {
                    total_harvested += ring.harvest(|slot_id, offset| {
                        if let Some(region) = ms.region_for_dirty_slot(slot_id, &self.registry) {
                            dirty_pages.push((region, offset));
                        }
                    });
                }
            }
            if unknown {
                all_dirty = Some(self.all_dirty_logged_ranges(&ms));
            }
        } else if !self.dirty_tracking.load(Ordering::Acquire) {
            return None;
        }

        let reset_ok = if total_harvested > 0 || unknown {
            match reset_dirty_rings(self.vm.as_raw_fd()) {
                Ok(_) => true,
                Err(_) => {
                    self.dirty_ring_unknown.store(true, Ordering::Release);
                    false
                }
            }
        } else {
            true
        };

        // Recycle deferred slot IDs only AFTER all live vCPU rings have been
        // harvested and reset (with no other locks held). Any vCPU destroyed
        // since the snapshot already drained its ring before leaving `vcpu_table`,
        // and acquiring `memslots.write()` synchronizes past any concurrent
        // `drain_vcpu_dirty_ring()` holding `memslots.read()`.
        if reset_ok {
            deferred_guard.recycle();
        } else {
            drop(deferred_guard);
        }

        {
            let mut pending = self
                .pending_dirty
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !pending.is_empty() {
                dirty_pages.append(&mut pending);
            }
        }

        let ranges = match all_dirty {
            Some(mut all) => {
                // A slot mapped after `all` was taken is only in the harvested entries.
                dirty_pages.retain(|(region, _)| !all.iter().any(|r| r.region == *region));
                all.extend(coalesce_dirty_pages(dirty_pages));
                all
            }
            None => coalesce_dirty_pages(dirty_pages),
        };
        Some(DirtyFrames { ranges })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_coalesced_dirty_ranges_handles_tail_mask_cross_word_and_zero_splits() {
        let r = RegionId(7);

        // 67 pages: word 0 covers 0..64, word 1 covers 64..67 (bits 3..63 are out-of-range tail).
        // Set bit 63 in word 0, bits 0..2 and out-of-range bits 3, 63 in word 1.
        let bitmap = [1u64 << 63, 0b1011 | (1u64 << 63)];
        let mut out = Vec::new();
        append_coalesced_dirty_ranges(r, 67, &bitmap, &mut out);
        assert_eq!(
            out,
            vec![DirtyRange {
                region: r,
                page_offset: 63,
                page_count: 3, // pages 63, 64, 65 (bit 2 is 0; bits 3 and 63 masked out)
            }]
        );

        // Zero-word split: bits in word 0, zero word 1, bits in word 2.
        let bitmap2 = [
            (1u64 << 0) | (1u64 << 1) | (1u64 << 63),
            0,
            (1u64 << 0) | (1u64 << 2),
        ];
        let mut out2 = Vec::new();
        append_coalesced_dirty_ranges(r, 192, &bitmap2, &mut out2);
        assert_eq!(
            out2,
            vec![
                DirtyRange {
                    region: r,
                    page_offset: 0,
                    page_count: 2,
                },
                DirtyRange {
                    region: r,
                    page_offset: 63,
                    page_count: 1,
                },
                DirtyRange {
                    region: r,
                    page_offset: 128,
                    page_count: 1,
                },
                DirtyRange {
                    region: r,
                    page_offset: 130,
                    page_count: 1,
                },
            ]
        );
    }

    #[test]
    fn coalesce_dirty_pages_sorts_dedups_and_splits_regions() {
        assert!(coalesce_dirty_pages(Vec::new()).is_empty());

        let pages = vec![
            (RegionId(2), 10),
            (RegionId(1), 5),
            (RegionId(1), 3),
            (RegionId(1), 4),
            (RegionId(1), 4), // duplicate
            (RegionId(2), 11),
            (RegionId(2), 10), // duplicate
            (RegionId(1), 10), // same offset as RegionId(2), must stay separate
            (RegionId(3), 12), // adjacent offset to RegionId(2)'s 11, different region
        ];
        assert_eq!(
            coalesce_dirty_pages(pages),
            vec![
                DirtyRange {
                    region: RegionId(1),
                    page_offset: 3,
                    page_count: 3,
                },
                DirtyRange {
                    region: RegionId(1),
                    page_offset: 10,
                    page_count: 1,
                },
                DirtyRange {
                    region: RegionId(2),
                    page_offset: 10,
                    page_count: 2,
                },
                DirtyRange {
                    region: RegionId(3),
                    page_offset: 12,
                    page_count: 1,
                },
            ]
        );
    }
}
