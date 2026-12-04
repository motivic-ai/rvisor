//! Initial ELF segment, stack, CoW extent, and shared anonymous mappings.

use super::{MmManager, PAGE_SIZE_U64};
use crate::active::ActiveRun;
use crate::error::MmError;
use crate::types::{MappingFlags, MappingKind, VmaOrigin};
use crate::vma::{validate_and_align_len, validate_user_range};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED_NOREPLACE, MAP_PRIVATE, MAP_STACK};
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_core::{GuestRange, Platform, Prot};
use rvisor_kernel_frames::ExtentSlice;
use rvisor_kernel_table::{Handle, RegisteredThread};
use std::sync::Arc;

impl<P: Platform> MmManager<P> {
    // =========================================================================
    // ELF segment loading, stack mapping, CoW extent mapping, and fork_cow
    // =========================================================================

    /// Map an initial ELF `PT_LOAD` segment at page-aligned `[start, align_up(start + mem_len))`,
    /// allocating zero-filled backing pages (covering BSS automatically), writing `init_bytes`
    /// starting at `init_offset` inside the segment, and optionally installing the platform
    /// mapping eagerly (`eager_map == true`).
    #[allow(clippy::too_many_arguments)]
    pub fn map_initial_segment(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        start: u64,
        mem_len: u64,
        prot: Prot,
        init_offset: usize,
        init_bytes: &[u8],
        eager_map: bool,
    ) -> Result<GuestRange, MmError> {
        self.map_initial_segment_with_origin(
            thread,
            as_handle,
            start,
            mem_len,
            prot,
            init_offset,
            init_bytes,
            eager_map,
            0,
            None,
        )
    }

    /// [`Self::map_initial_segment`] attaching `file_offset` and optional `/proc/<pid>/maps`
    /// [`VmaOrigin`] metadata.
    #[allow(clippy::too_many_arguments)]
    pub fn map_initial_segment_with_origin(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        start: u64,
        mem_len: u64,
        prot: Prot,
        init_offset: usize,
        init_bytes: &[u8],
        eager_map: bool,
        file_offset: u64,
        origin: Option<Arc<VmaOrigin>>,
    ) -> Result<GuestRange, MmError> {
        let range = validate_user_range(&self.layout, start, mem_len)?;
        let end = range.start + range.len;
        let end_init = init_offset
            .checked_add(init_bytes.len())
            .ok_or(MmError::InvalidArgument)?;
        if (end_init as u64) > range.len {
            return Err(MmError::InvalidArgument);
        }

        let page_count =
            u32::try_from(range.len / self.layout.page_size).map_err(|_| MmError::OutOfMemory)?;
        let slice = self.pool.alloc_extent(page_count)?;
        if !init_bytes.is_empty()
            && self
                .pool
                .copy_to_guest(slice.extent, init_offset as u64, init_bytes)
                .is_err()
        {
            let _ = self.pool.release_range(slice);
            return Err(MmError::InvalidArgument);
        }

        let slot = match self.get_slot(as_handle) {
            Ok(s) => s,
            Err(e) => {
                let _ = self.pool.release_range(slice);
                return Err(e);
            }
        };

        let flags = MappingFlags::PRIVATE;
        let mut map_w = match self.mapping_lock.write(&self.as_table, as_handle) {
            Some(g) => g,
            None => {
                let _ = self.pool.release_range(slice);
                return Err(MmError::InvalidAddressSpace);
            }
        };

        if slot
            .vma_index
            .try_read()
            .expect("mapping_lock guarantees exclusivity")
            .overlaps_any(start, end)
        {
            drop(map_w);
            let _ = self.pool.release_range(slice);
            return Err(MmError::Exists);
        }

        if let Err(e) = self.insert_vma_locked(
            thread,
            &mut map_w,
            &slot,
            start,
            end,
            prot,
            MappingKind::ElfLoad,
            flags,
            file_offset,
            origin,
        ) {
            drop(map_w);
            let _ = self.pool.release_range(slice);
            return Err(e);
        }
        map_w.write(&self.mapping_meta).mapping_seq =
            map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);

        let mut active_w = self
            .active_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        drop(map_w);

        let installed_prot = if eager_map && prot != Prot::NONE {
            let run = self.pool.extent_run(slice)?;
            if prot.write() {
                let _ = self.pool.mark_slice_dirty(slice);
            }
            if let Err(e) = self
                .platform
                .map_extent(slot.platform_space, range, run, prot)
            {
                drop(active_w);
                let _ = self.munmap(thread, as_handle, start, range.len);
                let _ = self.pool.release_range(slice);
                return Err(MmError::from(e));
            }
            Some(prot)
        } else {
            None
        };

        let (backed, installed) = {
            let mut active = slot
                .active
                .try_write()
                .expect("active_lock guarantees exclusivity");
            active.insert(ActiveRun::new(start, slice, prot, installed_prot, flags));
            (active.backed_pages(), active.installed_pages())
        };
        let meta = active_w.write(&self.active_meta);
        meta.backed_pages = backed;
        meta.installed_pages = installed;
        meta.active_seq = meta.active_seq.wrapping_add(1);
        Ok(range)
    }

    /// Map an anonymous read+write stack `[stack_top - align_up(size), stack_top)`.
    pub fn map_stack(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        stack_top: u64,
        size: u64,
    ) -> Result<GuestRange, MmError> {
        let aligned_len = validate_and_align_len(&self.layout, size)?;
        if !stack_top.is_multiple_of(self.layout.page_size) {
            return Err(MmError::InvalidArgument);
        }
        let start = stack_top
            .checked_sub(aligned_len)
            .ok_or(MmError::RuleH2Violation)?;
        let range = validate_user_range(&self.layout, start, aligned_len)?;
        let _ = self.mmap_anonymous_with_origin(
            thread,
            as_handle,
            range.start,
            range.len,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_STACK | MAP_FIXED_NOREPLACE,
            Some(VmaOrigin::stack()),
        )?;
        Ok(range)
    }

    /// Map an existing [`ExtentSlice`] as a private copy-on-write VMA at `start`,
    /// incrementing its reference count via `ExtentPool::share_range` so the caller
    /// retains its own reference (`refcount >= 2`, i.e., shared CoW state).
    ///
    /// The mapping starts with `installed_prot = None` so the first guest fault
    /// resolves through `handle_fault` (mapping `Prot::READ` on read/`Access::UNKNOWN`,
    /// then breaking CoW on write/`Access::UNKNOWN`).
    pub fn map_cow_extent(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        start: u64,
        slice: ExtentSlice,
        prot: Prot,
    ) -> Result<GuestRange, MmError> {
        if slice.page_count == 0 {
            return Err(MmError::InvalidArgument);
        }
        let range = validate_user_range(&self.layout, start, slice.byte_len())?;
        let end = range.start + range.len;
        let slot = self.get_slot(as_handle)?;

        let shared_slice = self.pool.share_range(slice)?;
        let flags = MappingFlags::PRIVATE;

        let mut map_w = match self.mapping_lock.write(&self.as_table, as_handle) {
            Some(g) => g,
            None => {
                let _ = self.pool.release_range(shared_slice);
                return Err(MmError::InvalidAddressSpace);
            }
        };

        if slot
            .vma_index
            .try_read()
            .expect("mapping_lock guarantees exclusivity")
            .overlaps_any(start, end)
        {
            drop(map_w);
            let _ = self.pool.release_range(shared_slice);
            return Err(MmError::Exists);
        }

        if let Err(e) = self.insert_vma_locked(
            thread,
            &mut map_w,
            &slot,
            start,
            end,
            prot,
            MappingKind::PrivateExtent,
            flags,
            0,
            None,
        ) {
            drop(map_w);
            let _ = self.pool.release_range(shared_slice);
            return Err(e);
        }
        map_w.write(&self.mapping_meta).mapping_seq =
            map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);

        let mut active_w = self
            .active_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        drop(map_w);

        let (backed, installed) = {
            let mut active = slot
                .active
                .try_write()
                .expect("active_lock guarantees exclusivity");
            active.insert(ActiveRun::new(start, shared_slice, prot, None, flags));
            (active.backed_pages(), active.installed_pages())
        };
        let meta = active_w.write(&self.active_meta);
        meta.backed_pages = backed;
        meta.installed_pages = installed;
        meta.active_seq = meta.active_seq.wrapping_add(1);
        Ok(range)
    }

    /// Back the unbacked range at `start` inside one anonymous `MAP_SHARED` VMA with
    /// `slice`, taking a new reference via `ExtentPool::share_range`. Every address space
    /// given the same slice shares those pages, as after `fork_cow`.
    pub fn map_shared_anon_slice(
        &self,
        as_handle: Handle<AddressSpace>,
        start: u64,
        slice: ExtentSlice,
    ) -> Result<(), MmError> {
        if slice.page_count == 0 || !start.is_multiple_of(PAGE_SIZE_U64) {
            return Err(MmError::InvalidArgument);
        }
        let end = start
            .checked_add(slice.byte_len())
            .ok_or(MmError::InvalidArgument)?;
        let slot = self.get_slot(as_handle)?;
        let map_r = self
            .mapping_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let vma = slot
            .vma_index
            .try_read()
            .expect("mapping_lock guarantees reader safety")
            .lookup(start)
            .ok_or(MmError::NotMapped)?;
        if vma.is_file_backed()
            || !vma.flags.is_anonymous()
            || !vma.flags.is_shared()
            || vma.end < end
        {
            return Err(MmError::InvalidArgument);
        }
        let mut active_w = self
            .active_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        drop(map_r);
        let (backed, installed) = {
            let mut active = slot
                .active
                .try_write()
                .expect("active_lock guarantees exclusivity");
            if !active.overlapping_range(start, end).is_empty() {
                return Err(MmError::Exists);
            }
            let shared_slice = self.pool.share_range(slice)?;
            active.insert(ActiveRun::new(
                start,
                shared_slice,
                vma.prot,
                None,
                vma.flags,
            ));
            (active.backed_pages(), active.installed_pages())
        };
        let meta = active_w.write(&self.active_meta);
        meta.backed_pages = backed;
        meta.installed_pages = installed;
        meta.active_seq = meta.active_seq.wrapping_add(1);
        Ok(())
    }
}
