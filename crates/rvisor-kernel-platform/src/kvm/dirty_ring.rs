//! Instruction-set-neutral per-vCPU KVM dirty ring harvesting.
//!
//! Manages the memory-mapped `KvmDirtyGfn` ring buffer for a single vCPU and
//! harvests dirty guest page entries while coordinating `DIRTY -> RESET`
//! transitions with KVM.

#![cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]

use core::sync::atomic::{AtomicU32, Ordering};
use std::os::fd::RawFd;
use std::sync::Mutex;

use super::sys::{
    EINVAL, KVM_DIRTY_GFN_F_DIRTY, KVM_DIRTY_GFN_F_MASK, KVM_DIRTY_GFN_F_RESET,
    KVM_DIRTY_LOG_PAGE_OFFSET, KvmDirtyGfn, MAP_FAILED, MAP_SHARED, PROT_READ, PROT_WRITE,
    last_errno, mmap, unmap_ram,
};

/// Preferred per-vCPU dirty ring size: 64 KiB (4096 `KvmDirtyGfn` entries).
pub(super) const DIRTY_RING_PREFERRED_BYTES: usize = 64 * 1024;

pub(super) struct VcpuDirtyRing {
    base: usize,
    size: usize,
    entries: usize,
    /// Serializes harvesting this vCPU's dirty ring (`fetch_index` + `DIRTY -> RESET`
    /// transitions) across `run()`'s `KVM_EXIT_DIRTY_RING_FULL`, `destroy_vcpu()`,
    /// `set_dirty_tracking(false)`, and `take_dirty()`.
    fetch_index: Mutex<usize>,
}

impl Drop for VcpuDirtyRing {
    fn drop(&mut self) {
        unmap_ram(self.base, self.size);
    }
}

impl VcpuDirtyRing {
    pub(super) fn map(vcpu_fd: RawFd, bytes: usize) -> Result<Self, i32> {
        let entry_size = core::mem::size_of::<KvmDirtyGfn>();
        if bytes == 0
            || !bytes.is_multiple_of(entry_size)
            || !(bytes / entry_size).is_power_of_two()
        {
            return Err(EINVAL);
        }
        let entries = bytes / entry_size;
        let ring_offset = (KVM_DIRTY_LOG_PAGE_OFFSET * crate::sys::host_page_size()) as i64;
        // SAFETY: `bytes` is a validated non-zero power-of-two multiple of `KvmDirtyGfn`;
        // `mmap` returns `MAP_FAILED` if `vcpu_fd` or `ring_offset` is invalid.
        let ring_ptr = unsafe {
            mmap(
                core::ptr::null_mut(),
                bytes,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                vcpu_fd,
                ring_offset,
            )
        };
        if ring_ptr == MAP_FAILED {
            return Err(last_errno());
        }
        Ok(Self {
            base: ring_ptr as usize,
            size: bytes,
            entries,
            fetch_index: Mutex::new(0),
        })
    }

    /// Return `true` if the next entry at `fetch_index` is currently marked `DIRTY`.
    pub(super) fn has_dirty(&self) -> bool {
        let idx = *self
            .fetch_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: `self.base` points to `self.entries` contiguous `KvmDirtyGfn` structs
        // mapped for `&self`'s lifetime, and `idx < self.entries`. Access `flags` via
        // `AtomicU32::from_ptr` without forming `&KvmDirtyGfn` or `&mut KvmDirtyGfn`
        // into kernel-mutated mmap memory.
        let flags = unsafe {
            let entry = (self.base as *mut KvmDirtyGfn).add(idx);
            AtomicU32::from_ptr(core::ptr::addr_of_mut!((*entry).flags)).load(Ordering::Acquire)
        };
        (flags & KVM_DIRTY_GFN_F_MASK) == KVM_DIRTY_GFN_F_DIRTY
    }

    /// Harvest all `DIRTY` entries from this vCPU's ring in sequential order, marking
    /// each `KVM_DIRTY_GFN_F_RESET` and invoking `on_entry(slot_id, page_offset)`.
    /// Returns the number of harvested entries.
    pub(super) fn harvest<F: FnMut(u32, u64)>(&self, mut on_entry: F) -> usize {
        let mut idx = self
            .fetch_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mask = self.entries - 1;
        let ring_ptr = self.base as *mut KvmDirtyGfn;
        let mut harvested = 0usize;
        loop {
            // SAFETY: `self.base` points to `self.entries` (a power of 2) `KvmDirtyGfn`
            // entries mapped for `&self`'s lifetime, and `*idx < self.entries`. Access
            // `flags` atomically via `AtomicU32::from_ptr`, and read `slot`/`offset`
            // via `read_volatile` only after the `Acquire` load observes `DIRTY`,
            // without ever creating `&KvmDirtyGfn` or `&mut KvmDirtyGfn`.
            let (slot_id, offset) = unsafe {
                let entry = ring_ptr.add(*idx);
                let flags_atom = AtomicU32::from_ptr(core::ptr::addr_of_mut!((*entry).flags));
                let flags = flags_atom.load(Ordering::Acquire);
                if (flags & KVM_DIRTY_GFN_F_MASK) != KVM_DIRTY_GFN_F_DIRTY {
                    break;
                }
                // Low 16 bits of `entry.slot` are the KVM memslot ID (high 16 bits = address space ID).
                let slot_id = core::ptr::read_volatile(core::ptr::addr_of!((*entry).slot)) & 0xffff;
                let offset = core::ptr::read_volatile(core::ptr::addr_of!((*entry).offset));
                flags_atom.store(KVM_DIRTY_GFN_F_RESET, Ordering::Release);
                (slot_id, offset)
            };
            *idx = (*idx + 1) & mask;
            harvested += 1;
            on_entry(slot_id, offset);
        }
        harvested
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_ring_map_rejects_invalid_sizes() {
        let entry_size = core::mem::size_of::<KvmDirtyGfn>();
        for invalid in [
            0,
            1,
            entry_size - 1,
            entry_size + 1,
            entry_size * 3,
            4096 + 16,
        ] {
            assert_eq!(VcpuDirtyRing::map(-1, invalid).err(), Some(EINVAL));
        }
    }
}
