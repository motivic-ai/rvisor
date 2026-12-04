use std::sync::atomic::Ordering;

use crate::error::GuestAccessError;
use crate::raw_mem::{
    raw_atomic_load_u32, raw_atomic_load_u64, raw_atomic_store_u32, raw_atomic_store_u64,
    raw_cas_u32, raw_cas_u64, raw_copy_from_guest, raw_copy_guest_to_guest, raw_copy_to_guest,
    raw_read_u8, raw_read_u16, raw_read_u32, raw_read_u64, raw_write_u8, raw_write_u16,
    raw_write_u32, raw_write_u64,
};
use crate::{PAGE_SHIFT, PAGE_SIZE};

use super::state::{BackingRegion, PoolState};
use super::{ExtentId, ExtentPool};

impl ExtentPool {
    // ========================================================================
    // Non-faulting single-fetch guest reads and writes (u8 / u16 / u32 / u64)
    // ========================================================================

    /// Non-faulting single-fetch load of `u8` at `offset` in `extent`.
    pub fn read_u8(&self, extent: ExtentId, offset: u64) -> Result<u8, GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 1)?;
        // SAFETY: `state.read()` pins the backing region; `resolve_access` verified
        // bounds and page residency for 1 byte at `resolved.ptr`.
        Ok(unsafe { raw_read_u8(resolved.ptr) })
    }

    /// Non-faulting single-fetch load of `u16` at `offset` in `extent`.
    pub fn read_u16(&self, extent: ExtentId, offset: u64) -> Result<u16, GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 2)?;
        // SAFETY: `state.read()` pins the backing region; `resolve_access` verified
        // bounds and residency for 2 bytes at `resolved.ptr`.
        Ok(unsafe { raw_read_u16(resolved.ptr) })
    }

    /// Non-faulting single-fetch load of `u32` at `offset` in `extent`.
    pub fn read_u32(&self, extent: ExtentId, offset: u64) -> Result<u32, GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 4)?;
        // SAFETY: `state.read()` pins the backing region; `resolve_access` verified
        // bounds and residency for 4 bytes at `resolved.ptr`.
        Ok(unsafe { raw_read_u32(resolved.ptr) })
    }

    /// Non-faulting single-fetch load of `u64` at `offset` in `extent`.
    pub fn read_u64(&self, extent: ExtentId, offset: u64) -> Result<u64, GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 8)?;
        // SAFETY: `state.read()` pins the backing region; `resolve_access` verified
        // bounds and residency for 8 bytes at `resolved.ptr`.
        Ok(unsafe { raw_read_u64(resolved.ptr) })
    }

    /// Non-faulting single-fetch store of `u8` at `offset` in `extent`, marking the
    /// touched 4 KiB page dirty.
    pub fn write_u8(&self, extent: ExtentId, offset: u64, val: u8) -> Result<(), GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 1)?;
        // SAFETY: `state.read()` pins the backing region; `resolve_access` verified
        // bounds and residency for 1 byte at `resolved.ptr`.
        unsafe { raw_write_u8(resolved.ptr, val) };
        resolved
            .region
            .mark_pages_dirty(resolved.abs_start_page, resolved.abs_end_page);
        Ok(())
    }

    /// Non-faulting single-fetch store of `u16` at `offset` in `extent`, marking all
    /// touched 4 KiB page(s) dirty.
    pub fn write_u16(
        &self,
        extent: ExtentId,
        offset: u64,
        val: u16,
    ) -> Result<(), GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 2)?;
        // SAFETY: `state.read()` pins the backing region; `resolve_access` verified
        // bounds and residency for 2 bytes at `resolved.ptr`.
        unsafe { raw_write_u16(resolved.ptr, val) };
        resolved
            .region
            .mark_pages_dirty(resolved.abs_start_page, resolved.abs_end_page);
        Ok(())
    }

    /// Non-faulting single-fetch store of `u32` at `offset` in `extent`, marking all
    /// touched 4 KiB page(s) dirty.
    pub fn write_u32(
        &self,
        extent: ExtentId,
        offset: u64,
        val: u32,
    ) -> Result<(), GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 4)?;
        // SAFETY: `state.read()` pins the backing region; `resolve_access` verified
        // bounds and residency for 4 bytes at `resolved.ptr`.
        unsafe { raw_write_u32(resolved.ptr, val) };
        resolved
            .region
            .mark_pages_dirty(resolved.abs_start_page, resolved.abs_end_page);
        Ok(())
    }

    /// Non-faulting single-fetch store of `u64` at `offset` in `extent`, marking all
    /// touched 4 KiB page(s) dirty.
    pub fn write_u64(
        &self,
        extent: ExtentId,
        offset: u64,
        val: u64,
    ) -> Result<(), GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 8)?;
        // SAFETY: `state.read()` pins the backing region; `resolve_access` verified
        // bounds and residency for 8 bytes at `resolved.ptr`.
        unsafe { raw_write_u64(resolved.ptr, val) };
        resolved
            .region
            .mark_pages_dirty(resolved.abs_start_page, resolved.abs_end_page);
        Ok(())
    }

    // ========================================================================
    // Non-faulting aligned atomic loads, stores, and CAS (futex / guest atomics)
    // ========================================================================

    /// Non-faulting aligned atomic `u32` load.
    ///
    /// Returns [`GuestAccessError::Misaligned`] if `offset % 4 != 0`, or
    /// [`GuestAccessError::WouldFault`] if non-resident or out of bounds.
    pub fn load_u32(
        &self,
        extent: ExtentId,
        offset: u64,
        ordering: Ordering,
    ) -> Result<u32, GuestAccessError> {
        if !offset.is_multiple_of(4) {
            return Err(GuestAccessError::Misaligned);
        }
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 4)?;
        // SAFETY: `offset % 4 == 0` and validated backing base is 8-byte aligned,
        // so `resolved.ptr` is 4-byte aligned and resident for 4 bytes while `state.read()` is held.
        Ok(unsafe { raw_atomic_load_u32(resolved.ptr, ordering) })
    }

    /// Non-faulting aligned atomic `u64` load.
    ///
    /// Returns [`GuestAccessError::Misaligned`] if `offset % 8 != 0`, or
    /// [`GuestAccessError::WouldFault`] if non-resident or out of bounds.
    pub fn load_u64(
        &self,
        extent: ExtentId,
        offset: u64,
        ordering: Ordering,
    ) -> Result<u64, GuestAccessError> {
        if !offset.is_multiple_of(8) {
            return Err(GuestAccessError::Misaligned);
        }
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 8)?;
        // SAFETY: `offset % 8 == 0` and validated backing base is 8-byte aligned,
        // so `resolved.ptr` is 8-byte aligned and resident for 8 bytes while `state.read()` is held.
        Ok(unsafe { raw_atomic_load_u64(resolved.ptr, ordering) })
    }

    /// Non-faulting aligned atomic `u32` store, marking the touched 4 KiB page dirty.
    pub fn store_u32(
        &self,
        extent: ExtentId,
        offset: u64,
        val: u32,
        ordering: Ordering,
    ) -> Result<(), GuestAccessError> {
        if !offset.is_multiple_of(4) {
            return Err(GuestAccessError::Misaligned);
        }
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 4)?;
        // SAFETY: `offset % 4 == 0` and validated backing base is 8-byte aligned;
        // `resolved.ptr` is 4-byte aligned and resident for 4 bytes while `state.read()` is held.
        unsafe { raw_atomic_store_u32(resolved.ptr, val, ordering) };
        resolved
            .region
            .mark_pages_dirty(resolved.abs_start_page, resolved.abs_end_page);
        Ok(())
    }

    /// Non-faulting aligned atomic `u64` store, marking the touched 4 KiB page dirty.
    pub fn store_u64(
        &self,
        extent: ExtentId,
        offset: u64,
        val: u64,
        ordering: Ordering,
    ) -> Result<(), GuestAccessError> {
        if !offset.is_multiple_of(8) {
            return Err(GuestAccessError::Misaligned);
        }
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 8)?;
        // SAFETY: `offset % 8 == 0` and validated backing base is 8-byte aligned;
        // `resolved.ptr` is 8-byte aligned and resident for 8 bytes while `state.read()` is held.
        unsafe { raw_atomic_store_u64(resolved.ptr, val, ordering) };
        resolved
            .region
            .mark_pages_dirty(resolved.abs_start_page, resolved.abs_end_page);
        Ok(())
    }

    /// Non-faulting aligned atomic `u32` compare-and-swap (for futex and guest atomics).
    ///
    /// Returns `Ok(Ok(prev))` if the exchange succeeded (marking the touched 4 KiB
    /// page dirty), `Ok(Err(actual))` if the value did not match `expected` (leaving
    /// memory and the dirty set untouched), or `Err(GuestAccessError)`.
    pub fn cas_u32(
        &self,
        extent: ExtentId,
        offset: u64,
        expected: u32,
        new: u32,
        success: Ordering,
        failure: Ordering,
    ) -> Result<Result<u32, u32>, GuestAccessError> {
        if !offset.is_multiple_of(4) {
            return Err(GuestAccessError::Misaligned);
        }
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 4)?;
        // SAFETY: `offset % 4 == 0` and validated backing base is 8-byte aligned;
        // `resolved.ptr` is 4-byte aligned and resident for 4 bytes while `state.read()` is held.
        let cas_result = unsafe { raw_cas_u32(resolved.ptr, expected, new, success, failure) };
        if cas_result.is_ok() {
            resolved
                .region
                .mark_pages_dirty(resolved.abs_start_page, resolved.abs_end_page);
        }
        Ok(cas_result)
    }

    /// Non-faulting aligned atomic `u64` compare-and-swap.
    ///
    /// Marks the touched 4 KiB page dirty if and only if the exchange succeeds.
    pub fn cas_u64(
        &self,
        extent: ExtentId,
        offset: u64,
        expected: u64,
        new: u64,
        success: Ordering,
        failure: Ordering,
    ) -> Result<Result<u64, u64>, GuestAccessError> {
        if !offset.is_multiple_of(8) {
            return Err(GuestAccessError::Misaligned);
        }
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 8)?;
        // SAFETY: `offset % 8 == 0` and validated backing base is 8-byte aligned;
        // `resolved.ptr` is 8-byte aligned and resident for 8 bytes while `state.read()` is held.
        let cas_result = unsafe { raw_cas_u64(resolved.ptr, expected, new, success, failure) };
        if cas_result.is_ok() {
            resolved
                .region
                .mark_pages_dirty(resolved.abs_start_page, resolved.abs_end_page);
        }
        Ok(cas_result)
    }

    // ========================================================================
    // Non-faulting out-of-line bulk copy and extent-level copy
    // ========================================================================

    /// Non-faulting bulk copy from resident guest extent memory into warden buffer `dst`.
    ///
    /// Validates the entire range before copying and returns
    /// [`GuestAccessError::WouldFault`] if any byte is non-resident or out of bounds.
    pub fn copy_from_guest(
        &self,
        extent: ExtentId,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<(), GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, dst.len())?;
        if dst.is_empty() {
            return Ok(());
        }
        // SAFETY: `state.read()` pins the backing region; `resolve_access` verified
        // all pages covering `[offset, offset + dst.len())` are resident and in bounds;
        // `dst` is an exclusively borrowed warden slice non-overlapping with guest backing.
        unsafe { raw_copy_from_guest(dst.as_mut_ptr(), resolved.ptr, dst.len()) };
        Ok(())
    }

    /// Non-faulting bulk copy from warden buffer `src` into resident guest extent memory,
    /// marking every touched 4 KiB page in the software dirty set.
    ///
    /// Validates the entire range before writing; on [`GuestAccessError::WouldFault`],
    /// neither guest memory nor the software dirty set is modified.
    pub fn copy_to_guest(
        &self,
        extent: ExtentId,
        offset: u64,
        src: &[u8],
    ) -> Result<(), GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, src.len())?;
        if src.is_empty() {
            return Ok(());
        }
        // SAFETY: `state.read()` pins the backing region; `resolve_access` verified
        // all pages covering `[offset, offset + src.len())` are resident and in bounds;
        // `src` is a warden slice non-overlapping with guest backing.
        unsafe { raw_copy_to_guest(resolved.ptr, src.as_ptr(), src.len()) };
        resolved
            .region
            .mark_pages_dirty(resolved.abs_start_page, resolved.abs_end_page);
        Ok(())
    }

    /// Extent-level byte copy from `(src_extent, src_offset)` to `(dst_extent, dst_offset)`
    /// for `len` bytes, marking every written 4 KiB destination page in the software dirty set.
    ///
    /// Supports both distinct extents and overlapping ranges within the same extent.
    /// Validates both source and destination residency completely before copying; on
    /// [`GuestAccessError::WouldFault`], destination memory and the dirty set remain untouched.
    pub fn copy_extent(
        &self,
        src_extent: ExtentId,
        src_offset: u64,
        dst_extent: ExtentId,
        dst_offset: u64,
        len: usize,
    ) -> Result<(), GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let src = resolve_access(&state, src_extent, src_offset, len)?;
        let dst = resolve_access(&state, dst_extent, dst_offset, len)?;
        if len == 0 {
            return Ok(());
        }
        // SAFETY: `state.read()` pins both backing regions; `resolve_access` verified
        // bounds and residency of both `src` and `dst` for `len` bytes; `raw_copy_guest_to_guest`
        // handles arbitrary overlap safely without forming Rust slice references.
        unsafe { raw_copy_guest_to_guest(dst.ptr, src.ptr, len) };
        dst.region
            .mark_pages_dirty(dst.abs_start_page, dst.abs_end_page);
        Ok(())
    }
}

struct ResolvedAccess<'a> {
    region: &'a BackingRegion,
    ptr: *mut u8,
    abs_start_page: u32,
    abs_end_page: u32,
}

#[inline]
fn resolve_access<'a>(
    state: &'a PoolState,
    extent: ExtentId,
    offset: u64,
    len: usize,
) -> Result<ResolvedAccess<'a>, GuestAccessError> {
    let entry = state
        .extents
        .get(&extent)
        .ok_or(GuestAccessError::WouldFault)?;
    let byte_len = entry.byte_len();
    let len_u64 = len as u64;
    let end = offset
        .checked_add(len_u64)
        .ok_or(GuestAccessError::WouldFault)?;
    if end > byte_len {
        return Err(GuestAccessError::WouldFault);
    }

    let region = state
        .regions
        .get(&entry.region_id)
        .ok_or(GuestAccessError::WouldFault)?;

    if len == 0 {
        // Still require the extent to exist and offset <= byte_len; do not mark any page dirty.
        let region_byte_offset = ((entry.region_base_page as usize) * PAGE_SIZE)
            .checked_add(offset as usize)
            .ok_or(GuestAccessError::WouldFault)?;
        return Ok(ResolvedAccess {
            region,
            ptr: region.raw_ptr_at(region_byte_offset),
            abs_start_page: entry.region_base_page,
            abs_end_page: entry.region_base_page,
        });
    }

    let start_page = (offset >> PAGE_SHIFT) as u32;
    let last_byte_page = ((end - 1) >> PAGE_SHIFT) as u32;
    let page_count = last_byte_page - start_page + 1;
    if !entry.refs.is_range_resident(start_page, page_count) {
        return Err(GuestAccessError::WouldFault);
    }

    let region_byte_offset = ((entry.region_base_page as usize) * PAGE_SIZE)
        .checked_add(offset as usize)
        .ok_or(GuestAccessError::WouldFault)?;
    let end_region_byte = region_byte_offset
        .checked_add(len)
        .ok_or(GuestAccessError::WouldFault)?;
    if end_region_byte > region.host_region.len {
        return Err(GuestAccessError::WouldFault);
    }

    let abs_start_page = entry.region_base_page + start_page;
    let abs_end_page = abs_start_page + page_count;

    Ok(ResolvedAccess {
        region,
        ptr: region.raw_ptr_at(region_byte_offset),
        abs_start_page,
        abs_end_page,
    })
}
