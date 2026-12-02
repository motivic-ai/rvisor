//! Owned host mapping of one guest RAM backing region.

use core::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::os::fd::AsRawFd;
use std::sync::Arc;

use rvisor_kernel_core::{PlatformError, RegionId};

use crate::host::BackingRegistry;

use super::sys::{
    MAP_FAILED, MAP_SHARED, PROT_READ, PROT_WRITE, errno_to_platform_error, last_errno, mmap,
    unmap_ram,
};

pub(super) struct RamMapping {
    base: *mut u8,
    len: usize,
    written: Box<[AtomicU64]>,
}

impl RamMapping {
    #[inline]
    pub(super) fn len(&self) -> u64 {
        self.len as u64
    }

    #[inline]
    pub(super) fn userspace_addr(&self) -> u64 {
        self.base as usize as u64
    }

    pub(crate) fn take_written(&self, mut f: impl FnMut(u64)) {
        for (word_idx, word) in self.written.iter().enumerate() {
            if word.load(Ordering::SeqCst) == 0 {
                continue;
            }
            let mut bits = word.swap(0, Ordering::SeqCst);
            let base_page = (word_idx as u64) * 64;
            while bits != 0 {
                let bit = bits.trailing_zeros() as u64;
                f(base_page + bit);
                bits &= bits - 1;
            }
        }
    }
}

impl Drop for RamMapping {
    fn drop(&mut self) {
        unmap_ram(self.base as usize, self.len);
    }
}

// SAFETY: `base` points to a `MAP_SHARED` mapping of `len` bytes that stays
// mapped for the lifetime of `Arc<RamMapping>`; it has no thread-local state.
// See `GuestRam` for the concurrent-access invariant.
unsafe impl Send for RamMapping {}
// SAFETY: `base` points to a `MAP_SHARED` mapping of `len` bytes that stays
// mapped for the lifetime of `Arc<RamMapping>`, and every accessor checks
// bounds and alignment and forms only atomic references into guest memory,
// never `&u8` or `&mut`. See `GuestRam` for the concurrent-access invariant.
unsafe impl Sync for RamMapping {}

/// One region of guest RAM, mapped into this process.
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
    mapping: Arc<RamMapping>,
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
        let (dup_fd, len, fd_offset) = registry
            .dup_shared_memfd(region)
            .ok_or(PlatformError::InvalidArgument)?;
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

        let num_pages = len / page_size;
        let num_words = num_pages.div_ceil(64);
        let written: Box<[AtomicU64]> = (0..num_words).map(|_| AtomicU64::new(0)).collect();

        Ok(Self {
            mapping: Arc::new(RamMapping {
                base: ptr.cast::<u8>(),
                len,
                written,
            }),
        })
    }

    /// Returns the mapped length in bytes.
    #[inline]
    pub fn len(&self) -> u64 {
        self.mapping.len as u64
    }

    /// Returns `true` if the mapped region has zero length.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.mapping.len == 0
    }

    #[inline]
    fn checked_range(&self, offset: u64, len: usize) -> Result<usize, PlatformError> {
        let len = u64::try_from(len).map_err(|_| PlatformError::InvalidArgument)?;
        let end = offset
            .checked_add(len)
            .ok_or(PlatformError::InvalidArgument)?;
        if end > self.len() {
            return Err(PlatformError::InvalidArgument);
        }
        usize::try_from(offset).map_err(|_| PlatformError::InvalidArgument)
    }

    /// # Safety
    ///
    /// `off + out.len() <= self.mapping.len`.
    #[inline]
    unsafe fn load_bytes(&self, off: usize, out: &mut [u8]) {
        // SAFETY: `self.mapping.base` points to a `MAP_SHARED` mapping of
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
        // SAFETY: `self.mapping.base` points to a writable `MAP_SHARED` mapping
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
        // SAFETY: `self.mapping.base` is a writable page-aligned `MAP_SHARED`
        // mapping kept mapped for the lifetime of `self.mapping`. The caller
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
        let first_word = first_page / 64;
        let last_word = last_page / 64;
        for word_idx in first_word..=last_word {
            let lo = if word_idx == first_word {
                first_page % 64
            } else {
                0
            };
            let hi = if word_idx == last_word {
                last_page % 64
            } else {
                63
            };
            let count = hi - lo + 1;
            let mask = if count == 64 {
                u64::MAX
            } else {
                ((1u64 << count) - 1) << lo
            };
            self.mapping.written[word_idx].fetch_or(mask, Ordering::SeqCst);
        }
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
        usize::try_from(offset).map_err(|_| PlatformError::InvalidArgument)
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
        // SAFETY: `self.mapping.base` is a writable page-aligned `MAP_SHARED`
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
        // SAFETY: `self.mapping.base` is a writable page-aligned `MAP_SHARED`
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
        // SAFETY: `self.mapping.base` is a writable page-aligned `MAP_SHARED`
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

#[cfg(test)]
mod tests {
    use rvisor_kernel_core::Host;

    use crate::host::LinuxHost;

    use super::*;

    fn alloc_ram(pages: usize) -> (LinuxHost, rvisor_kernel_core::HostRegion, GuestRam) {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host
            .alloc_backing(pages * crate::sys::host_page_size())
            .expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        (host, region, ram)
    }

    fn drain(ram: &GuestRam) -> Vec<u64> {
        let mut out = Vec::new();
        ram.mapping.take_written(|p| out.push(p));
        out
    }

    #[test]
    fn mark_written_first_and_last_page() {
        let ps = crate::sys::host_page_size();
        let (host, region, ram) = alloc_ram(10);

        ram.mark_written(0, 1);
        ram.mark_written(10 * ps - 1, 1);
        assert_eq!(drain(&ram), vec![0, 9]);
        assert!(drain(&ram).is_empty());

        let mut buf = vec![0u8; 2 * ps];
        ram.read(0, &mut buf).expect("read");
        assert!(drain(&ram).is_empty());

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn wide_atomic_round_trip_and_little_endian_layout() {
        let (host, region, ram) = alloc_ram(1);
        let len = ram.len();

        ram.store_u16(0, 0x1234, Ordering::Release)
            .expect("store_u16");
        assert_eq!(ram.load_u16(0, Ordering::Acquire), Ok(0x1234));
        let mut b2 = [0u8; 2];
        ram.read(0, &mut b2).expect("read u16 bytes");
        assert_eq!(b2, [0x34, 0x12]);

        ram.store_u32(8, 0x1234_5678, Ordering::Release)
            .expect("store_u32");
        assert_eq!(ram.load_u32(8, Ordering::Acquire), Ok(0x1234_5678));
        let mut b4 = [0u8; 4];
        ram.read(8, &mut b4).expect("read u32 bytes");
        assert_eq!(b4, [0x78, 0x56, 0x34, 0x12]);

        ram.store_u64(16, 0x0123_4567_89ab_cdef, Ordering::SeqCst)
            .expect("store_u64");
        assert_eq!(
            ram.load_u64(16, Ordering::SeqCst),
            Ok(0x0123_4567_89ab_cdef)
        );
        let mut b8 = [0u8; 8];
        ram.read(16, &mut b8).expect("read u64 bytes");
        assert_eq!(b8, [0xef, 0xcd, 0xab, 0x89, 0x67, 0x45, 0x23, 0x01]);

        ram.store_u16(len - 2, 0xabcd, Ordering::Relaxed)
            .expect("store_u16 at end");
        assert_eq!(ram.load_u16(len - 2, Ordering::Relaxed), Ok(0xabcd));

        ram.store_u32(len - 4, 0xdead_beef, Ordering::Relaxed)
            .expect("store_u32 at end");
        assert_eq!(ram.load_u32(len - 4, Ordering::Relaxed), Ok(0xdead_beef));

        ram.store_u64(len - 8, 0xcafe_babe_1122_3344, Ordering::Relaxed)
            .expect("store_u64 at end");
        assert_eq!(
            ram.load_u64(len - 8, Ordering::Relaxed),
            Ok(0xcafe_babe_1122_3344)
        );

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn mark_written_range_over_64_pages() {
        let ps = crate::sys::host_page_size();
        let (host, region, ram) = alloc_ram(135);

        ram.mark_written(3 * ps + 17, 130 * ps);
        let expected: Vec<u64> = (3..=133).collect();
        assert_eq!(drain(&ram), expected);
        assert!(drain(&ram).is_empty());

        ram.mark_written(0, 64 * ps);
        assert_eq!(drain(&ram), (0..64).collect::<Vec<u64>>());

        ram.mark_written(0, 65 * ps);
        assert_eq!(drain(&ram), (0..65).collect::<Vec<u64>>());

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn mark_written_zero_length() {
        let ps = crate::sys::host_page_size();
        let (host, region, ram) = alloc_ram(4);

        ram.mark_written(0, 0);
        ram.mark_written(ps, 0);
        ram.mark_written(4 * ps, 0);
        ram.write(0, &[]).expect("empty write");
        assert!(drain(&ram).is_empty());

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn mark_written_non_multiple_of_64_pages() {
        let ps = crate::sys::host_page_size();
        for pages in [1usize, 5, 63, 65, 130] {
            let (host, region, ram) = alloc_ram(pages);
            ram.mark_written(0, pages * ps);
            assert_eq!(drain(&ram), (0..pages as u64).collect::<Vec<u64>>());
            assert!(drain(&ram).is_empty());

            if pages >= 65 {
                ram.mark_written(63 * ps + ps - 1, 2);
                assert_eq!(drain(&ram), vec![63, 64]);
            }

            drop(ram);
            host.release_region(region.id).expect("release_region");
        }
    }

    #[test]
    fn wide_atomic_stores_mark_their_page_written() {
        let ps = crate::sys::host_page_size() as u64;
        let (host, region, ram) = alloc_ram(4);

        ram.store_u16(ps - 2, 1, Ordering::Relaxed).expect("u16");
        ram.store_u32(2 * ps, 1, Ordering::Release).expect("u32");
        ram.store_u64(4 * ps - 8, 1, Ordering::SeqCst).expect("u64");
        assert_eq!(drain(&ram), vec![0, 2, 3]);

        ram.load_u64(ps, Ordering::Relaxed).expect("load");
        assert_eq!(
            ram.store_u32(ps + 1, 1, Ordering::Relaxed),
            Err(PlatformError::InvalidArgument)
        );
        assert!(drain(&ram).is_empty());

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn wide_atomic_valid_and_invalid_orderings() {
        let (host, region, ram) = alloc_ram(1);

        for order in [Ordering::Relaxed, Ordering::Release, Ordering::SeqCst] {
            assert_eq!(ram.store_u16(0, 0x11, order), Ok(()));
            assert_eq!(ram.store_u32(4, 0x22, order), Ok(()));
            assert_eq!(ram.store_u64(8, 0x33, order), Ok(()));
        }
        for order in [Ordering::Relaxed, Ordering::Acquire, Ordering::SeqCst] {
            assert_eq!(ram.load_u16(0, order), Ok(0x11));
            assert_eq!(ram.load_u32(4, order), Ok(0x22));
            assert_eq!(ram.load_u64(8, order), Ok(0x33));
        }

        for bad_load in [Ordering::Release, Ordering::AcqRel] {
            assert_eq!(
                ram.load_u16(0, bad_load),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                ram.load_u32(4, bad_load),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                ram.load_u64(8, bad_load),
                Err(PlatformError::InvalidArgument)
            );
        }
        for bad_store in [Ordering::Acquire, Ordering::AcqRel] {
            assert_eq!(
                ram.store_u16(0, 1, bad_store),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                ram.store_u32(4, 1, bad_store),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                ram.store_u64(8, 1, bad_store),
                Err(PlatformError::InvalidArgument)
            );
        }

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn wide_atomic_rejects_unaligned_and_out_of_range_offsets() {
        let (host, region, ram) = alloc_ram(1);
        let len = ram.len();

        assert_eq!(
            ram.load_u16(1, Ordering::Relaxed),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            ram.store_u16(1, 0, Ordering::Relaxed),
            Err(PlatformError::InvalidArgument)
        );
        for off in [1u64, 2, 3] {
            assert_eq!(
                ram.load_u32(off, Ordering::Relaxed),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                ram.store_u32(off, 0, Ordering::Relaxed),
                Err(PlatformError::InvalidArgument)
            );
        }
        for off in 1u64..8 {
            assert_eq!(
                ram.load_u64(off, Ordering::Relaxed),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                ram.store_u64(off, 0, Ordering::Relaxed),
                Err(PlatformError::InvalidArgument)
            );
        }

        for off in [len, len - 1, u64::MAX - 1, u64::MAX] {
            assert_eq!(
                ram.load_u16(off, Ordering::Relaxed),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                ram.store_u16(off, 0, Ordering::Relaxed),
                Err(PlatformError::InvalidArgument)
            );
        }
        for off in [len, len - 2, u64::MAX - 3, u64::MAX] {
            assert_eq!(
                ram.load_u32(off, Ordering::Relaxed),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                ram.store_u32(off, 0, Ordering::Relaxed),
                Err(PlatformError::InvalidArgument)
            );
        }
        for off in [len, len - 4, u64::MAX - 7, u64::MAX] {
            assert_eq!(
                ram.load_u64(off, Ordering::Relaxed),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                ram.store_u64(off, 0, Ordering::Relaxed),
                Err(PlatformError::InvalidArgument)
            );
        }

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn read_write_small_offsets_and_lengths_preserve_sentinels() {
        let (host, region, ram) = alloc_ram(1);
        const WINDOW: usize = 128;
        let sentinel: Vec<u8> = (0..WINDOW)
            .map(|i| (i as u8).wrapping_mul(37).wrapping_add(0xa5))
            .collect();

        for offset in 0u64..=16 {
            let off = offset as usize;
            for len in 0usize..=40 {
                let payload: Vec<u8> = (0..len)
                    .map(|i| {
                        sentinel[off + i]
                            .wrapping_add(1)
                            .wrapping_add((i as u8).wrapping_mul(13) % 250)
                    })
                    .collect();

                ram.write_bytewise(0, &sentinel).expect("init sentinel");
                ram.write(offset, &payload).expect("write");

                let mut got = vec![0u8; len];
                ram.read(offset, &mut got).expect("read");
                assert_eq!(got, payload, "offset={offset} len={len}");

                let mut expected = sentinel.clone();
                expected[off..off + len].copy_from_slice(&payload);

                let mut window_bw = vec![0u8; WINDOW];
                ram.read_bytewise(0, &mut window_bw).expect("read_bytewise");
                assert_eq!(
                    window_bw, expected,
                    "bytewise check offset={offset} len={len}"
                );

                let mut window_word = vec![0u8; WINDOW];
                ram.read(0, &mut window_word).expect("read window");
                assert_eq!(
                    window_word, expected,
                    "word check offset={offset} len={len}"
                );

                // Cross-check word `read` against `write_bytewise`.
                ram.write_bytewise(0, &sentinel).expect("reset sentinel");
                ram.write_bytewise(offset, &payload)
                    .expect("write_bytewise");
                let mut got_from_bw = vec![0u8; len];
                ram.read(offset, &mut got_from_bw).expect("read from bw");
                assert_eq!(got_from_bw, payload, "from bw offset={offset} len={len}");
            }
        }

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn read_write_large_lengths_match_reference() {
        let ps = crate::sys::host_page_size();
        let lengths = [4095usize, 4096, 4097, 65543];
        let offsets = [0u64, 1, 3, 7, 8, 4095, 4096, 4099];
        let max_end = offsets.iter().copied().max().expect("max off") as usize
            + lengths.iter().copied().max().expect("max len");
        let pages = max_end.div_ceil(ps) + 1;
        let (host, region, ram) = alloc_ram(pages);
        let total = ram.len() as usize;

        let mut reference: Vec<u8> = (0..total)
            .map(|i| (i.wrapping_mul(29).wrapping_add(0x3c)) as u8)
            .collect();
        ram.write_bytewise(0, &reference).expect("init reference");

        let mut whole = vec![0u8; total];
        let mut whole_bw = vec![0u8; total];
        let mut seed = 1u8;
        for &offset in &offsets {
            let off = offset as usize;
            for &len in &lengths {
                seed = seed.wrapping_add(17);
                let payload: Vec<u8> = (0..len)
                    .map(|i| (i as u8).wrapping_mul(11).wrapping_add(seed))
                    .collect();

                reference[off..off + len].copy_from_slice(&payload);
                ram.write(offset, &payload).expect("write");

                let mut got = vec![0u8; len];
                ram.read(offset, &mut got).expect("read");
                assert_eq!(got, payload, "offset={offset} len={len}");

                ram.read(0, &mut whole).expect("read whole");
                assert_eq!(whole, reference, "whole word offset={offset} len={len}");

                ram.read_bytewise(0, &mut whole_bw)
                    .expect("read whole bytewise");
                assert_eq!(whole_bw, reference, "whole bw offset={offset} len={len}");
            }
        }

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn read_write_mapping_end_and_one_past_end() {
        let (host, region, ram) = alloc_ram(2);
        let len = ram.len();
        let total = len as usize;

        let sentinel: Vec<u8> = (0..total)
            .map(|i| (i.wrapping_mul(43).wrapping_add(0x55)) as u8)
            .collect();
        ram.write(0, &sentinel).expect("init sentinel");
        let _ = drain(&ram);

        for copy_len in [1usize, 2, 3, 7, 8, 9, 15, 16, 17, 31, 33] {
            let start = len - copy_len as u64;
            let payload: Vec<u8> = (0..copy_len)
                .map(|i| (i as u8).wrapping_mul(19).wrapping_add(copy_len as u8))
                .collect();

            ram.write(start, &payload).expect("write at exact end");
            let mut got = vec![0u8; copy_len];
            ram.read(start, &mut got).expect("read at exact end");
            assert_eq!(got, payload, "exact end copy_len={copy_len}");
            let _ = drain(&ram);

            let reject_payload = vec![0xffu8; copy_len];
            assert_eq!(
                ram.write(start + 1, &reject_payload),
                Err(PlatformError::InvalidArgument),
                "write past end copy_len={copy_len}"
            );
            assert!(drain(&ram).is_empty(), "failed write must not mark pages");

            let mut read_buf = vec![0xeeu8; copy_len];
            assert_eq!(
                ram.read(start + 1, &mut read_buf),
                Err(PlatformError::InvalidArgument),
                "read past end copy_len={copy_len}"
            );
            assert_eq!(read_buf, vec![0xeeu8; copy_len]);

            let mut check = vec![0u8; copy_len];
            ram.read(start, &mut check).expect("verify unchanged");
            assert_eq!(check, payload, "failed write altered mapping");
        }

        // Verify bytes before the largest tail write (33 bytes) remained sentinel.
        let mut prefix = vec![0u8; total - 33];
        ram.read(0, &mut prefix).expect("read prefix");
        assert_eq!(prefix, sentinel[..total - 33]);

        assert_eq!(ram.write(len, &[]), Ok(()));
        assert_eq!(ram.read(len, &mut []), Ok(()));
        assert!(drain(&ram).is_empty());
        assert_eq!(ram.write(len, &[1]), Err(PlatformError::InvalidArgument));
        assert_eq!(ram.read(len, &mut [0]), Err(PlatformError::InvalidArgument));
        assert_eq!(
            ram.write(u64::MAX, &[1]),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            ram.read(u64::MAX, &mut [0]),
            Err(PlatformError::InvalidArgument)
        );

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn write_straddling_page_boundary_marks_same_pages_as_bytewise() {
        let ps = crate::sys::host_page_size() as u64;
        let (host, region, ram) = alloc_ram(4);

        // One byte on page 0 and one byte on page 1.
        ram.write(ps - 1, &[0xaa, 0xbb]).expect("word write");
        let pages_word = drain(&ram);
        ram.write_bytewise(ps - 1, &[0xcc, 0xdd])
            .expect("bytewise write");
        let pages_bw = drain(&ram);
        assert_eq!(pages_word, vec![0, 1]);
        assert_eq!(pages_word, pages_bw);

        // One byte on page 0, all of page 1 (word loop), and one byte on page 2.
        let span = vec![0x5au8; ps as usize + 2];
        ram.write(ps - 1, &span).expect("multi-page word write");
        let pages_word = drain(&ram);
        ram.write_bytewise(ps - 1, &span)
            .expect("multi-page bytewise write");
        let pages_bw = drain(&ram);
        assert_eq!(pages_word, vec![0, 1, 2]);
        assert_eq!(pages_word, pages_bw);

        let mut buf = vec![0u8; ps as usize + 2];
        ram.read(ps - 1, &mut buf).expect("read straddling");
        assert!(drain(&ram).is_empty());

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }
}
