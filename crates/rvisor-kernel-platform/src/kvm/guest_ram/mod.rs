//! Owned host mapping of one guest RAM backing region.

mod gate;
#[cfg(test)]
mod tests;

use core::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::os::fd::AsRawFd;
use std::sync::Arc;

use rvisor_kernel_core::{PlatformError, RegionId};

use crate::host::BackingRegistry;

use super::sys::{
    EINVAL, MAP_FAILED, MAP_SHARED, PROT_READ, PROT_WRITE, alloc_anon_ram, errno_to_platform_error,
    last_errno, mmap, unmap_ram,
};

use gate::page_words;
pub(super) use gate::{Gate, RamMapping};

/// One region of guest RAM, mapped into this process.
///
/// Backed either by a shared memfd ([`GuestRam::map`], `MAP_SHARED`) or by a
/// private anonymous reservation ([`GuestRam::reserve`], `MAP_PRIVATE |
/// MAP_ANONYMOUS`) into which page-aligned file ranges may be mapped privately
/// via [`GuestRam::map_piece`].
///
/// [`read`](Self::read)/[`write`](Self::write) (which copy aligned 8-byte words
/// with 1-byte head and tail accesses, all relaxed) and the aligned 2-, 4-, and
/// 8-byte accessors may be used on overlapping bytes from different threads,
/// and the guest writes the same memory outside the language altogether. Rust's
/// atomic model, like C++'s, does not define racing atomic accesses of different
/// sizes; this type relies on what its two targets guarantee, that an aligned
/// 1-, 2-, 4-, or 8-byte load or store on x86-64 and aarch64 is a single access,
/// so a racing reader sees some mix of old and new bytes and nothing else, and
/// on the compiler lowering each atomic access to exactly that instruction.
/// During a [`write`](Self::write), a concurrent reader may observe any mix of
/// old and new bytes across the range; the copy as a whole is not atomic, and
/// relaxed word stores are not ordered against each other or against byte reads.
/// No non-atomic reference to guest memory is ever formed. Callers that need a
/// consistent multi-byte value use one aligned accessor of that width.
pub struct GuestRam {
    pub(super) mapping: Arc<RamMapping>,
}

const _: () = {
    fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<GuestRam>;
    assert!(core::mem::size_of::<AtomicU8>() == 1);
    assert!(core::mem::align_of::<AtomicU8>() == 1);
    assert!(core::mem::size_of::<AtomicU16>() == 2);
    assert!(core::mem::align_of::<AtomicU16>() == 2);
    assert!(core::mem::size_of::<AtomicU32>() == 4);
    assert!(core::mem::align_of::<AtomicU32>() == 4);
    assert!(core::mem::size_of::<AtomicU64>() == 8);
    assert!(core::mem::align_of::<AtomicU64>() == 8);
};

#[inline]
fn check_load_ordering(order: Ordering) -> Result<(), PlatformError> {
    match order {
        Ordering::Relaxed | Ordering::Acquire | Ordering::SeqCst => Ok(()),
        _ => Err(PlatformError::InvalidArgument),
    }
}

#[inline]
fn check_store_ordering(order: Ordering) -> Result<(), PlatformError> {
    match order {
        Ordering::Relaxed | Ordering::Release | Ordering::SeqCst => Ok(()),
        _ => Err(PlatformError::InvalidArgument),
    }
}

impl GuestRam {
    /// Maps the whole of `region`, which must be a shareable backing region
    /// registered in `registry`.
    pub fn map(registry: &BackingRegistry, region: RegionId) -> Result<Self, PlatformError> {
        let page_size = crate::sys::host_page_size();
        let (dup_fd, len, fd_offset) = registry.dup_shared_memfd(region)?;
        if len == 0 || !len.is_multiple_of(page_size) || !fd_offset.is_multiple_of(page_size as u64)
        {
            return Err(PlatformError::InvalidArgument);
        }

        let file_off = i64::try_from(fd_offset).map_err(|_| PlatformError::InvalidArgument)?;
        let end = fd_offset
            .checked_add(len as u64)
            .ok_or(PlatformError::InvalidArgument)?;
        i64::try_from(end).map_err(|_| PlatformError::InvalidArgument)?;

        let file = std::fs::File::from(dup_fd);
        let meta = file.metadata().map_err(|e| {
            e.raw_os_error()
                .map_or(PlatformError::InvalidArgument, errno_to_platform_error)
        })?;
        if meta.len() < end {
            return Err(PlatformError::InvalidArgument);
        }

        // SAFETY: `file` owns a valid duplicated `SharedMemfd` descriptor of at
        // least `fd_offset + len` bytes, `len` is non-zero and page-aligned,
        // and `file_off` is non-negative and page-aligned.
        let ptr = unsafe {
            mmap(
                core::ptr::null_mut(),
                len,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                file.as_raw_fd(),
                file_off,
            )
        };
        if ptr == MAP_FAILED {
            return Err(errno_to_platform_error(last_errno()));
        }

        Ok(Self {
            mapping: Arc::new(RamMapping::new(ptr.cast::<u8>(), len, false, page_size)),
        })
    }

    /// Reserves `len` bytes of private anonymous zero memory (`MAP_PRIVATE |
    /// MAP_ANONYMOUS`), readable and writable, page-aligned, and not backed by a
    /// memfd.
    ///
    /// Individual page-aligned ranges may then be backed by private file
    /// mappings via [`Self::map_piece`]. Uncovered ranges read as zero.
    pub fn reserve(len: u64) -> Result<Self, PlatformError> {
        let page_size = crate::sys::host_page_size();
        let len_usize = usize::try_from(len).map_err(|_| PlatformError::InvalidArgument)?;
        if len_usize == 0
            || !len_usize.is_multiple_of(page_size)
            || isize::try_from(len_usize).is_err()
        {
            return Err(PlatformError::InvalidArgument);
        }

        let base = alloc_anon_ram(len_usize)?;
        // A huge page faulted in by one write would make its neighbours present, and a range
        // watched afterwards would read as zeroes without its resolver being asked. `EINVAL`
        // is a kernel built without transparent huge pages.
        // SAFETY: `[base, base + len_usize)` was just mapped above.
        let advised = unsafe { crate::sys::madvise(base, len_usize, crate::sys::MADV_NOHUGEPAGE) };
        if let Err(errno) = advised
            && errno != EINVAL
        {
            unmap_ram(base, len_usize);
            return Err(errno_to_platform_error(errno));
        }

        Ok(Self {
            mapping: Arc::new(RamMapping::new(base as *mut u8, len_usize, true, page_size)),
        })
    }

    /// Reserves `len` bytes of private anonymous zero memory (`MAP_PRIVATE |
    /// MAP_ANONYMOUS`) intended for dense guest RAM workloads.
    ///
    /// - When `len >= 2 MiB`, the host virtual address is guaranteed 2 MiB-aligned
    ///   and advised with `MADV_HUGEPAGE` (ignoring `EINVAL` / `EOPNOTSUPP` on
    ///   kernels without transparent hugepages).
    /// - When `len < 2 MiB`, behaves identically to [`Self::reserve`] with
    ///   `MADV_NOHUGEPAGE`.
    pub fn reserve_dense(len: u64) -> Result<Self, PlatformError> {
        let page_size = crate::sys::host_page_size();
        let len_usize = usize::try_from(len).map_err(|_| PlatformError::InvalidArgument)?;
        if len_usize == 0
            || !len_usize.is_multiple_of(page_size)
            || isize::try_from(len_usize).is_err()
        {
            return Err(PlatformError::InvalidArgument);
        }

        let (base, advice) = if len_usize >= crate::host::linux::HUGE_PAGE_SIZE {
            let base = crate::host::linux::mmap_aligned_2m(
                len_usize,
                (crate::sys::PROT_READ | crate::sys::PROT_WRITE) as usize,
                (crate::sys::MAP_PRIVATE | crate::sys::MAP_ANONYMOUS) as usize,
                -1,
                0,
            )
            .map_err(errno_to_platform_error)?;
            (base, crate::sys::MADV_HUGEPAGE)
        } else {
            let base = alloc_anon_ram(len_usize)?;
            (base, crate::sys::MADV_NOHUGEPAGE)
        };

        // SAFETY: `[base, base + len_usize)` was just mapped above.
        let advised = unsafe { crate::sys::madvise(base, len_usize, advice) };
        if let Err(errno) = advised
            && errno != EINVAL
            && errno != crate::sys::Errno::EOPNOTSUPP.raw()
        {
            unmap_ram(base, len_usize);
            return Err(errno_to_platform_error(errno));
        }

        Ok(Self {
            mapping: Arc::new(RamMapping::new(base as *mut u8, len_usize, true, page_size)),
        })
    }

    /// Advises the kernel to back `[offset, offset + len)` with 2 MiB transparent
    /// hugepages (`MADV_HUGEPAGE`).
    ///
    /// Rejects ranges covered by [`Self::map_piece`] or an active [`MissingWatch`],
    /// out-of-bounds ranges, zero `len`, or ranges where `(host_base + offset)` or
    /// `len` is not 2 MiB-aligned with [`PlatformError::InvalidArgument`].
    /// Returns `Ok(true)` if the kernel accepted the advice, or `Ok(false)` if the
    /// kernel does not support it (`EINVAL` / `EOPNOTSUPP` / `ENOSYS`).
    pub fn advise_hugepage(&self, offset: u64, len: usize) -> Result<bool, PlatformError> {
        self.hugepage_madvise(offset, len, crate::sys::MADV_HUGEPAGE)
    }

    /// Synchronously collapses `[offset, offset + len)` into 2 MiB transparent
    /// hugepages via Linux 6.1+ `MADV_COLLAPSE`.
    ///
    /// Applies the same alignment, bounds, and watch/piece safety checks as
    /// [`Self::advise_hugepage`]. Returns `Ok(true)` on success, or `Ok(false)`
    /// if the kernel does not support `MADV_COLLAPSE` (`EINVAL` / `EOPNOTSUPP` /
    /// `ENOSYS`).
    pub fn collapse_hugepages(&self, offset: u64, len: usize) -> Result<bool, PlatformError> {
        self.hugepage_madvise(offset, len, crate::sys::MADV_COLLAPSE)
    }

    fn hugepage_madvise(
        &self,
        offset: u64,
        len: usize,
        advice: usize,
    ) -> Result<bool, PlatformError> {
        let huge = crate::host::linux::HUGE_PAGE_SIZE;
        let len_u64 = u64::try_from(len).map_err(|_| PlatformError::InvalidArgument)?;
        let end = offset
            .checked_add(len_u64)
            .ok_or(PlatformError::InvalidArgument)?;
        if len == 0 || end > self.len() {
            return Err(PlatformError::InvalidArgument);
        }
        let off_usize = usize::try_from(offset).map_err(|_| PlatformError::InvalidArgument)?;
        let addr = (self.mapping.base as usize)
            .checked_add(off_usize)
            .ok_or(PlatformError::InvalidArgument)?;
        if !addr.is_multiple_of(huge) || !len.is_multiple_of(huge) {
            return Err(PlatformError::InvalidArgument);
        }

        self.mapping
            .with_unwatched_unpieced(off_usize, off_usize + len, || {
                // SAFETY: `[addr, addr + len)` lies wholly within `self.mapping`,
                // stays mapped for `&self`'s lifetime, has no active watch, and
                // overlaps no `map_piece` file mapping.
                match unsafe { crate::sys::madvise(addr, len, advice) } {
                    Ok(()) => Ok(true),
                    Err(e)
                        if e == EINVAL
                            || e == crate::sys::Errno::EOPNOTSUPP.raw()
                            || e == crate::sys::Errno::ENOSYS.raw() =>
                    {
                        Ok(false)
                    }
                    Err(e) => Err(errno_to_platform_error(e)),
                }
            })
    }

    /// Returns the host virtual base address of this guest RAM mapping.
    #[inline]
    pub fn host_base(&self) -> usize {
        self.mapping.base as usize
    }

    /// Returns the mapped length in bytes.
    #[inline]
    pub fn len(&self) -> u64 {
        self.mapping.len as u64
    }

    /// Returns `true` if this region was created with [`Self::reserve`] or [`Self::reserve_dense`]
    /// (private anonymous reservation supporting [`Self::map_piece`] and [`Self::reset_to_zero`]).
    #[inline]
    pub fn is_reserved(&self) -> bool {
        self.mapping.is_reserved()
    }

    /// Returns `true` if the mapped region has zero length.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.mapping.len == 0
    }

    #[inline]
    fn checked_range(&self, offset: u64, len: usize) -> Result<usize, PlatformError> {
        let len_u64 = u64::try_from(len).map_err(|_| PlatformError::InvalidArgument)?;
        let end = offset
            .checked_add(len_u64)
            .ok_or(PlatformError::InvalidArgument)?;
        if end > self.len() {
            return Err(PlatformError::InvalidArgument);
        }
        let off = usize::try_from(offset).map_err(|_| PlatformError::InvalidArgument)?;
        self.ready(off, len)?;
        Ok(off)
    }

    /// # Safety
    ///
    /// `off + out.len() <= self.mapping.len`.
    #[inline]
    unsafe fn load_bytes(&self, off: usize, out: &mut [u8]) {
        // SAFETY: `self.mapping.base` points to a readable mapping of
        // `self.mapping.len` bytes kept mapped for the lifetime of
        // `self.mapping`, and the caller keeps `off + out.len()` within it.
        // `AtomicU8` has size and alignment 1, so each byte pointer is in
        // bounds and aligned. See `GuestRam` for concurrent access.
        unsafe {
            let src = self.mapping.base.add(off);
            for (i, dst) in out.iter_mut().enumerate() {
                *dst = AtomicU8::from_ptr(src.add(i)).load(Ordering::Relaxed);
            }
        }
    }

    /// # Safety
    ///
    /// `off + data.len() <= self.mapping.len`.
    #[inline]
    unsafe fn store_bytes(&self, off: usize, data: &[u8]) {
        // SAFETY: `self.mapping.base` points to a writable mapping
        // of `self.mapping.len` bytes kept mapped for the lifetime of
        // `self.mapping`, and the caller keeps `off + data.len()` within it.
        // `AtomicU8` has size and alignment 1, so each byte pointer is in
        // bounds and aligned. See `GuestRam` for concurrent access.
        unsafe {
            let dst = self.mapping.base.add(off);
            for (i, &byte) in data.iter().enumerate() {
                AtomicU8::from_ptr(dst.add(i)).store(byte, Ordering::Relaxed);
            }
        }
    }

    /// # Safety
    ///
    /// `off + 8 * out.len() <= self.mapping.len`, and `off` is a multiple of 8
    /// unless `out` is empty.
    #[inline]
    unsafe fn load_words(&self, off: usize, out: &mut [[u8; 8]]) {
        // SAFETY: `self.mapping.base` is page-aligned (from `mmap`) and kept
        // mapped for the lifetime of `self.mapping`. The caller keeps every
        // word within `self.mapping.len`, and where a word is loaded `off` is
        // a multiple of 8, so `base.add(off).cast::<u64>().add(i)` is in
        // bounds and 8-byte aligned, matching `AtomicU64`. See `GuestRam` for
        // concurrent access.
        unsafe {
            let src = self.mapping.base.add(off).cast::<u64>();
            for (i, dst) in out.iter_mut().enumerate() {
                *dst = AtomicU64::from_ptr(src.add(i))
                    .load(Ordering::Relaxed)
                    .to_ne_bytes();
            }
        }
    }

    /// # Safety
    ///
    /// `off + 8 * data.len() <= self.mapping.len`, and `off` is a multiple of 8
    /// unless `data` is empty.
    #[inline]
    unsafe fn store_words(&self, off: usize, data: &[[u8; 8]]) {
        // SAFETY: `self.mapping.base` is a writable page-aligned mapping
        // kept mapped for the lifetime of `self.mapping`. The caller
        // keeps every word within `self.mapping.len`, and where a word is
        // stored `off` is a multiple of 8, so
        // `base.add(off).cast::<u64>().add(i)` is in bounds and 8-byte
        // aligned, matching `AtomicU64`. See `GuestRam` for concurrent access.
        unsafe {
            let dst = self.mapping.base.add(off).cast::<u64>();
            for (i, &word) in data.iter().enumerate() {
                AtomicU64::from_ptr(dst.add(i)).store(u64::from_ne_bytes(word), Ordering::Relaxed);
            }
        }
    }

    /// Copies `out.len()` bytes starting at `offset` out of guest RAM.
    pub fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), PlatformError> {
        let off = self.checked_range(offset, out.len())?;
        let head = (off.wrapping_neg() & 7).min(out.len());
        let (head_bytes, rest) = out.split_at_mut(head);
        let (words, tail_bytes) = rest.as_chunks_mut::<8>();
        let tail_off = off + head + 8 * words.len();
        // SAFETY: the three pieces are consecutive and together cover
        // `off..off + out.len()`, which `checked_range` found inside the
        // mapping. If `words` is not empty, `head` was not cut short by
        // `min`, so `off + head` is a multiple of 8.
        unsafe {
            self.load_bytes(off, head_bytes);
            self.load_words(off + head, words);
            self.load_bytes(tail_off, tail_bytes);
        }
        Ok(())
    }

    /// Copies `data` into guest RAM starting at `offset`.
    pub fn write(&self, offset: u64, data: &[u8]) -> Result<(), PlatformError> {
        let off = self.checked_range(offset, data.len())?;
        let head = (off.wrapping_neg() & 7).min(data.len());
        let (head_bytes, rest) = data.split_at(head);
        let (words, tail_bytes) = rest.as_chunks::<8>();
        let tail_off = off + head + 8 * words.len();
        // SAFETY: the three pieces are consecutive and together cover
        // `off..off + data.len()`, which `checked_range` found inside the
        // mapping. If `words` is not empty, `head` was not cut short by
        // `min`, so `off + head` is a multiple of 8.
        unsafe {
            self.store_bytes(off, head_bytes);
            self.store_words(off + head, words);
            self.store_bytes(tail_off, tail_bytes);
        }
        self.mark_written(off, data.len());
        Ok(())
    }

    /// The byte-at-a-time copy `read` replaced, kept as the benchmark's baseline.
    #[doc(hidden)]
    pub fn read_bytewise(&self, offset: u64, out: &mut [u8]) -> Result<(), PlatformError> {
        let off = self.checked_range(offset, out.len())?;
        // SAFETY: `checked_range` found `off..off + out.len()` inside the mapping.
        unsafe { self.load_bytes(off, out) };
        Ok(())
    }

    /// The byte-at-a-time copy `write` replaced, kept as the benchmark's baseline.
    #[doc(hidden)]
    pub fn write_bytewise(&self, offset: u64, data: &[u8]) -> Result<(), PlatformError> {
        let off = self.checked_range(offset, data.len())?;
        // SAFETY: `checked_range` found `off..off + data.len()` inside the mapping.
        unsafe { self.store_bytes(off, data) };
        self.mark_written(off, data.len());
        Ok(())
    }

    // Unconditional SeqCst fetch_or (no pre-check, no tracking flag): testing a flag after storing
    // data races with clearing it before reading data (store buffering) and can lose the mark.
    fn mark_written(&self, offset: usize, len: usize) {
        if len == 0 {
            return;
        }
        let page_size = crate::sys::host_page_size();
        let first_page = offset / page_size;
        let last_page = (offset + len - 1) / page_size;
        page_words(first_page, last_page, |word_idx, mask| {
            self.mapping.written[word_idx].fetch_or(mask, Ordering::SeqCst);
            false
        });
    }

    #[inline]
    fn checked_aligned_offset(&self, offset: u64, width: u64) -> Result<usize, PlatformError> {
        if !offset.is_multiple_of(width) {
            return Err(PlatformError::InvalidArgument);
        }
        let end = offset
            .checked_add(width)
            .ok_or(PlatformError::InvalidArgument)?;
        if end > self.len() {
            return Err(PlatformError::InvalidArgument);
        }
        let off = usize::try_from(offset).map_err(|_| PlatformError::InvalidArgument)?;
        self.ready(off, width as usize)?;
        Ok(off)
    }

    /// Atomically loads a little-endian `u16` from `offset`.
    ///
    /// Fails with [`PlatformError::InvalidArgument`] if `offset` is not 2-byte
    /// aligned, lies outside the mapped region, or `order` is invalid for a load.
    pub fn load_u16(&self, offset: u64, order: Ordering) -> Result<u16, PlatformError> {
        check_load_ordering(order)?;
        let off = self.checked_aligned_offset(offset, 2)?;
        // SAFETY: `self.mapping.base` is page-aligned (from `mmap`) and kept
        // mapped for the lifetime of `self.mapping`. `off` is a multiple of 2
        // and `off + 2 <= self.mapping.len`, so `base.add(off).cast::<u16>()`
        // is in bounds and 2-byte aligned, matching `AtomicU16`. `order` was
        // validated for loads. See `GuestRam` for concurrent access.
        let raw =
            unsafe { AtomicU16::from_ptr(self.mapping.base.add(off).cast::<u16>()).load(order) };
        Ok(u16::from_le(raw))
    }

    /// Atomically stores a little-endian `u16` at `offset`.
    ///
    /// Fails with [`PlatformError::InvalidArgument`] if `offset` is not 2-byte
    /// aligned, lies outside the mapped region, or `order` is invalid for a store.
    pub fn store_u16(&self, offset: u64, value: u16, order: Ordering) -> Result<(), PlatformError> {
        check_store_ordering(order)?;
        let off = self.checked_aligned_offset(offset, 2)?;
        // SAFETY: `self.mapping.base` is a writable page-aligned
        // mapping kept mapped for the lifetime of `self.mapping`. `off` is a
        // multiple of 2 and `off + 2 <= self.mapping.len`, so
        // `base.add(off).cast::<u16>()` is in bounds and 2-byte aligned,
        // matching `AtomicU16`. `order` was validated for stores. See
        // `GuestRam` for concurrent access.
        unsafe {
            AtomicU16::from_ptr(self.mapping.base.add(off).cast::<u16>())
                .store(value.to_le(), order);
        }
        self.mark_written(off, 2);
        Ok(())
    }

    /// Atomically loads a little-endian `u32` from `offset`.
    ///
    /// Fails with [`PlatformError::InvalidArgument`] if `offset` is not 4-byte
    /// aligned, lies outside the mapped region, or `order` is invalid for a load.
    pub fn load_u32(&self, offset: u64, order: Ordering) -> Result<u32, PlatformError> {
        check_load_ordering(order)?;
        let off = self.checked_aligned_offset(offset, 4)?;
        // SAFETY: `self.mapping.base` is page-aligned (from `mmap`) and kept
        // mapped for the lifetime of `self.mapping`. `off` is a multiple of 4
        // and `off + 4 <= self.mapping.len`, so `base.add(off).cast::<u32>()`
        // is in bounds and 4-byte aligned, matching `AtomicU32`. `order` was
        // validated for loads. See `GuestRam` for concurrent access.
        let raw =
            unsafe { AtomicU32::from_ptr(self.mapping.base.add(off).cast::<u32>()).load(order) };
        Ok(u32::from_le(raw))
    }

    /// Atomically stores a little-endian `u32` at `offset`.
    ///
    /// Fails with [`PlatformError::InvalidArgument`] if `offset` is not 4-byte
    /// aligned, lies outside the mapped region, or `order` is invalid for a store.
    pub fn store_u32(&self, offset: u64, value: u32, order: Ordering) -> Result<(), PlatformError> {
        check_store_ordering(order)?;
        let off = self.checked_aligned_offset(offset, 4)?;
        // SAFETY: `self.mapping.base` is a writable page-aligned
        // mapping kept mapped for the lifetime of `self.mapping`. `off` is a
        // multiple of 4 and `off + 4 <= self.mapping.len`, so
        // `base.add(off).cast::<u32>()` is in bounds and 4-byte aligned,
        // matching `AtomicU32`. `order` was validated for stores. See
        // `GuestRam` for concurrent access.
        unsafe {
            AtomicU32::from_ptr(self.mapping.base.add(off).cast::<u32>())
                .store(value.to_le(), order);
        }
        self.mark_written(off, 4);
        Ok(())
    }

    /// Atomically loads a little-endian `u64` from `offset`.
    ///
    /// Fails with [`PlatformError::InvalidArgument`] if `offset` is not 8-byte
    /// aligned, lies outside the mapped region, or `order` is invalid for a load.
    pub fn load_u64(&self, offset: u64, order: Ordering) -> Result<u64, PlatformError> {
        check_load_ordering(order)?;
        let off = self.checked_aligned_offset(offset, 8)?;
        // SAFETY: `self.mapping.base` is page-aligned (from `mmap`) and kept
        // mapped for the lifetime of `self.mapping`. `off` is a multiple of 8
        // and `off + 8 <= self.mapping.len`, so `base.add(off).cast::<u64>()`
        // is in bounds and 8-byte aligned, matching `AtomicU64`. `order` was
        // validated for loads. See `GuestRam` for concurrent access.
        let raw =
            unsafe { AtomicU64::from_ptr(self.mapping.base.add(off).cast::<u64>()).load(order) };
        Ok(u64::from_le(raw))
    }

    /// Atomically stores a little-endian `u64` at `offset`.
    ///
    /// Fails with [`PlatformError::InvalidArgument`] if `offset` is not 8-byte
    /// aligned, lies outside the mapped region, or `order` is invalid for a store.
    pub fn store_u64(&self, offset: u64, value: u64, order: Ordering) -> Result<(), PlatformError> {
        check_store_ordering(order)?;
        let off = self.checked_aligned_offset(offset, 8)?;
        // SAFETY: `self.mapping.base` is a writable page-aligned
        // mapping kept mapped for the lifetime of `self.mapping`. `off` is a
        // multiple of 8 and `off + 8 <= self.mapping.len`, so
        // `base.add(off).cast::<u64>()` is in bounds and 8-byte aligned,
        // matching `AtomicU64`. `order` was validated for stores. See
        // `GuestRam` for concurrent access.
        unsafe {
            AtomicU64::from_ptr(self.mapping.base.add(off).cast::<u64>())
                .store(value.to_le(), order);
        }
        self.mark_written(off, 8);
        Ok(())
    }

    #[inline]
    pub(super) fn userspace_addr(&self) -> u64 {
        self.mapping.userspace_addr()
    }

    #[inline]
    pub(super) fn clone_mapping(&self) -> Arc<RamMapping> {
        Arc::clone(&self.mapping)
    }

    #[cfg(all(test, target_arch = "x86_64"))]
    pub(super) fn downgrade_mapping(&self) -> std::sync::Weak<RamMapping> {
        Arc::downgrade(&self.mapping)
    }
}
