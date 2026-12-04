//! Address-space inspection, VMA listing, and resident-run queries.

use super::{MmManager, PAGE_SIZE_U64};
use crate::error::MmError;
use crate::types::{MappingFlags, NamedVmaInfo, VmaInfo, VmaOrigin};
use crate::vma::VmaEntry;
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_core::{Platform, Prot};
use rvisor_kernel_frames::ExtentSlice;
use rvisor_kernel_table::Handle;
use std::sync::Arc;

impl<P: Platform> MmManager<P> {
    // =========================================================================
    // Inspection / diagnostic queries
    // =========================================================================

    /// Snapshot all VMAs in `as_handle` in ascending virtual-address order.
    pub fn list_vmas(&self, as_handle: Handle<AddressSpace>) -> Result<Vec<VmaInfo>, MmError> {
        let slot = self.get_slot(as_handle)?;
        let _map_r = self
            .mapping_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let idx = slot
            .vma_index
            .try_read()
            .expect("mapping_lock guarantees reader safety");
        Ok(idx.to_infos())
    }

    /// Snapshot all VMAs together with their optional [`VmaOrigin`] metadata in
    /// ascending virtual-address order (for `/proc/<pid>/maps`).
    pub fn list_vmas_with_origins(
        &self,
        as_handle: Handle<AddressSpace>,
    ) -> Result<Vec<NamedVmaInfo>, MmError> {
        let slot = self.get_slot(as_handle)?;
        let _map_r = self
            .mapping_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let idx = slot
            .vma_index
            .try_read()
            .expect("mapping_lock guarantees reader safety");
        Ok(idx.to_named_infos())
    }

    /// Attach restored [`VmaOrigin`] metadata (and original `file_offset`) to VMAs
    /// matching exact `(start, end)` ranges.
    pub fn restore_vma_origins(
        &self,
        as_handle: Handle<AddressSpace>,
        origins: &[(u64, u64, u64, Arc<VmaOrigin>)],
    ) -> Result<(), MmError> {
        if origins.is_empty() {
            return Ok(());
        }
        let slot = self.get_slot(as_handle)?;
        let _map_w = self
            .mapping_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let mut idx = slot
            .vma_index
            .try_write()
            .expect("mapping_lock guarantees exclusivity");
        for (start, end, file_offset, origin) in origins {
            let _ = idx.set_origin_exact(*start, *end, *file_offset, Arc::clone(origin));
        }
        Ok(())
    }

    /// Bytes of private writable mappings other than stacks: Linux `mm->data_vm`,
    /// what `RLIMIT_DATA` limits.
    pub fn data_vm(&self, as_handle: Handle<AddressSpace>) -> Result<u64, MmError> {
        let data = |v: &VmaInfo| {
            v.flags.contains(MappingFlags::PRIVATE)
                && !v.flags.contains(MappingFlags::STACK)
                && v.prot.contains(Prot::WRITE)
        };
        Ok(self
            .list_vmas(as_handle)?
            .iter()
            .filter(|v| data(v))
            .map(|v| v.len())
            .sum())
    }

    /// Total bytes of all VMAs in `as_handle`: Linux `mm->total_vm << PAGE_SHIFT`,
    /// what `RLIMIT_AS` limits.
    pub fn total_vm(&self, as_handle: Handle<AddressSpace>) -> Result<u64, MmError> {
        Ok(self.list_vmas(as_handle)?.iter().map(|v| v.len()).sum())
    }

    /// Bytes currently mapped inside `[start, end)` (used for `MAP_FIXED`
    /// replacement accounting under `RLIMIT_AS`).
    pub fn mapped_bytes_in_range(
        &self,
        as_handle: Handle<AddressSpace>,
        start: u64,
        end: u64,
    ) -> Result<u64, MmError> {
        if start >= end {
            return Ok(0);
        }
        Ok(self
            .list_vmas(as_handle)?
            .iter()
            .map(|v| {
                let lo = v.start.max(start);
                let hi = v.end.min(end);
                hi.saturating_sub(lo)
            })
            .sum())
    }

    /// Look up the VMA covering `addr`, if any.
    pub fn lookup_vma(
        &self,
        as_handle: Handle<AddressSpace>,
        addr: u64,
    ) -> Result<Option<VmaInfo>, MmError> {
        let slot = self.get_slot(as_handle)?;
        let _map_r = self
            .mapping_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let idx = slot
            .vma_index
            .try_read()
            .expect("mapping_lock guarantees reader safety");
        Ok(idx.lookup(addr).map(VmaEntry::to_info))
    }

    /// Return the currently installed hardware/platform [`Prot`] at `addr`, or `None`
    /// if the page is not currently mapped in `Platform`.
    pub fn installed_prot(
        &self,
        as_handle: Handle<AddressSpace>,
        addr: u64,
    ) -> Result<Option<Prot>, MmError> {
        let slot = self.get_slot(as_handle)?;
        let _active_r = self
            .active_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let active = slot
            .active
            .try_read()
            .expect("active_lock guarantees reader safety");
        Ok(active.find(addr).and_then(|r| r.installed_prot))
    }

    /// Return the 1-page backing [`ExtentSlice`] currently backing `page_va`, if resident.
    pub fn backing_slice_for_page(
        &self,
        as_handle: Handle<AddressSpace>,
        page_va: u64,
    ) -> Result<Option<ExtentSlice>, MmError> {
        if !page_va.is_multiple_of(self.layout.page_size) {
            return Err(MmError::InvalidArgument);
        }
        let slot = self.get_slot(as_handle)?;
        let _active_r = self
            .active_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let active = slot
            .active
            .try_read()
            .expect("active_lock guarantees reader safety");
        Ok(active.find(page_va).map(|r| r.slice_for_page(page_va)))
    }

    /// Return the current active-mapping sequence number of `as_handle`.
    pub fn active_seq(&self, as_handle: Handle<AddressSpace>) -> Result<u64, MmError> {
        let active_r = self
            .active_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        Ok(active_r.read(&self.active_meta).active_seq)
    }

    /// Snapshot all resident backing runs overlapping `[start_va, end_va)` in
    /// ascending virtual-address order, clipped to `[start_va, end_va)`, in
    /// `O(log K + resident_runs)` time without scanning unbacked sparse holes.
    pub fn resident_runs_in_range(
        &self,
        as_handle: Handle<AddressSpace>,
        start_va: u64,
        end_va: u64,
    ) -> Result<Vec<(u64, ExtentSlice)>, MmError> {
        self.resident_runs_filtered(as_handle, start_va, end_va, false)
    }

    /// Resident private CoW overrides of a file mapping. Clean cache mappings will
    /// continue to fault from the backing inode and must retain that identity.
    pub fn private_file_overrides(
        &self,
        as_handle: Handle<AddressSpace>,
        start_va: u64,
        end_va: u64,
    ) -> Result<Vec<(u64, ExtentSlice)>, MmError> {
        self.resident_runs_filtered(as_handle, start_va, end_va, true)
    }

    fn resident_runs_filtered(
        &self,
        as_handle: Handle<AddressSpace>,
        start_va: u64,
        end_va: u64,
        cow_only: bool,
    ) -> Result<Vec<(u64, ExtentSlice)>, MmError> {
        if !start_va.is_multiple_of(self.layout.page_size)
            || !end_va.is_multiple_of(self.layout.page_size)
        {
            return Err(MmError::InvalidArgument);
        }
        if start_va >= end_va {
            let _ = self.get_slot(as_handle)?;
            return Ok(Vec::new());
        }
        let slot = self.get_slot(as_handle)?;
        let _active_r = self
            .active_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let active = slot
            .active
            .try_read()
            .expect("active_lock guarantees reader safety");
        let range = active.overlapping_range(start_va, end_va);
        let mut out = Vec::with_capacity(range.len());
        for run in &active.runs()[range] {
            if cow_only && !run.is_cow_private {
                continue;
            }
            let ov_start = run.start_va.max(start_va);
            let ov_end = run.end_va().min(end_va);
            if ov_start >= ov_end {
                continue;
            }
            let rel_page = ((ov_start - run.start_va) / PAGE_SIZE_U64) as u32;
            let count = ((ov_end - ov_start) / PAGE_SIZE_U64) as u32;
            let sub = run.slice.subrange(rel_page, count).map_err(MmError::from)?;
            out.push((ov_start, sub));
        }
        Ok(out)
    }
}
