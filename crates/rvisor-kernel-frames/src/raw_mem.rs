//! Low-level raw-pointer guest memory access primitives.
//!
//! # Safety Model
//!
//! A running guest vCPU can mutate guest backing pages concurrently with the
//! warden. Forming Rust `&[u8]` or `&mut [u8]` references (or plain `&T` / `&mut T`
//! references) over guest memory is therefore immediate Undefined Behavior.
//!
//! Every guest memory access in `rvisor-kernel-frames` is funneled through this
//! module:
//! - Single-fetch typed reads and writes use `AtomicU8`/`AtomicU16`/`AtomicU32`/
//!   `AtomicU64` over raw pointers (or out-of-line byte-wise atomic copy when
//!   unaligned), returning plain values by value into warden memory.
//! - Aligned atomic loads, stores, and compare-and-swap (`cas_u32`, `cas_u64`)
//!   validate alignment and execute hardware atomic operations directly via
//!   `AtomicU32::from_ptr` / `AtomicU64::from_ptr`.
//! - Bulk copies route through a single `#[inline(never)]` out-of-line raw-pointer
//!   copy helper that never constructs Rust slices over guest memory.
//!
//! Because `Atomic*` types wrap `UnsafeCell`, concurrent reads/writes from other
//! threads or guest vCPUs are free of Rust data races.

use core::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};

/// Single-fetch load of a `u8` from resident guest memory at `ptr`.
///
/// # Safety
/// `ptr` must point to 1 byte of valid, resident guest backing memory that
/// remains mapped for the duration of this call.
#[inline]
pub(crate) unsafe fn raw_read_u8(ptr: *mut u8) -> u8 {
    // SAFETY: Caller guarantees `ptr` points to 1 valid resident byte;
    // `AtomicU8` has alignment 1 and interior mutability for concurrent vCPU mutation.
    unsafe { AtomicU8::from_ptr(ptr).load(Ordering::Relaxed) }
}

/// Single-fetch store of a `u8` into resident guest memory at `ptr`.
///
/// # Safety
/// `ptr` must point to 1 byte of valid, writable, resident guest backing memory
/// that remains mapped for the duration of this call.
#[inline]
pub(crate) unsafe fn raw_write_u8(ptr: *mut u8, val: u8) {
    // SAFETY: Caller guarantees `ptr` points to 1 valid writable resident byte;
    // `AtomicU8` has alignment 1 and interior mutability for concurrent vCPU mutation.
    unsafe { AtomicU8::from_ptr(ptr).store(val, Ordering::Relaxed) }
}

/// Single-fetch load of a `u16` from resident guest memory at `ptr`.
///
/// Uses a single aligned atomic load when 2-byte aligned, and falls back to
/// byte-wise atomic loads via the out-of-line helper when unaligned.
///
/// # Safety
/// `ptr` must point to 2 valid, resident bytes of guest backing memory that
/// remain mapped for the duration of this call.
#[inline]
pub(crate) unsafe fn raw_read_u16(ptr: *mut u8) -> u16 {
    if (ptr as usize).is_multiple_of(core::mem::align_of::<u16>()) {
        // SAFETY: `ptr` is 2-byte aligned and caller guarantees 2 valid resident bytes.
        unsafe { AtomicU16::from_ptr(ptr.cast::<u16>()).load(Ordering::Relaxed) }
    } else {
        let mut buf = [0u8; 2];
        // SAFETY: `ptr` is valid for 2 resident guest bytes; `buf` is exclusive stack memory.
        unsafe { raw_copy_from_guest(buf.as_mut_ptr(), ptr, 2) };
        u16::from_ne_bytes(buf)
    }
}

/// Single-fetch store of a `u16` into resident guest memory at `ptr`.
///
/// # Safety
/// `ptr` must point to 2 valid, writable, resident bytes of guest backing memory
/// that remain mapped for the duration of this call.
#[inline]
pub(crate) unsafe fn raw_write_u16(ptr: *mut u8, val: u16) {
    if (ptr as usize).is_multiple_of(core::mem::align_of::<u16>()) {
        // SAFETY: `ptr` is 2-byte aligned and caller guarantees 2 valid writable resident bytes.
        unsafe { AtomicU16::from_ptr(ptr.cast::<u16>()).store(val, Ordering::Relaxed) }
    } else {
        let buf = val.to_ne_bytes();
        // SAFETY: `ptr` is valid for 2 writable resident guest bytes; `buf` is exclusive stack memory.
        unsafe { raw_copy_to_guest(ptr, buf.as_ptr(), 2) };
    }
}

/// Single-fetch load of a `u32` from resident guest memory at `ptr`.
///
/// # Safety
/// `ptr` must point to 4 valid, resident bytes of guest backing memory that
/// remain mapped for the duration of this call.
#[inline]
pub(crate) unsafe fn raw_read_u32(ptr: *mut u8) -> u32 {
    if (ptr as usize).is_multiple_of(core::mem::align_of::<u32>()) {
        // SAFETY: `ptr` is 4-byte aligned and caller guarantees 4 valid resident bytes.
        unsafe { AtomicU32::from_ptr(ptr.cast::<u32>()).load(Ordering::Relaxed) }
    } else {
        let mut buf = [0u8; 4];
        // SAFETY: `ptr` is valid for 4 resident guest bytes; `buf` is exclusive stack memory.
        unsafe { raw_copy_from_guest(buf.as_mut_ptr(), ptr, 4) };
        u32::from_ne_bytes(buf)
    }
}

/// Single-fetch store of a `u32` into resident guest memory at `ptr`.
///
/// # Safety
/// `ptr` must point to 4 valid, writable, resident bytes of guest backing memory
/// that remain mapped for the duration of this call.
#[inline]
pub(crate) unsafe fn raw_write_u32(ptr: *mut u8, val: u32) {
    if (ptr as usize).is_multiple_of(core::mem::align_of::<u32>()) {
        // SAFETY: `ptr` is 4-byte aligned and caller guarantees 4 valid writable resident bytes.
        unsafe { AtomicU32::from_ptr(ptr.cast::<u32>()).store(val, Ordering::Relaxed) }
    } else {
        let buf = val.to_ne_bytes();
        // SAFETY: `ptr` is valid for 4 writable resident guest bytes; `buf` is exclusive stack memory.
        unsafe { raw_copy_to_guest(ptr, buf.as_ptr(), 4) };
    }
}

/// Single-fetch load of a `u64` from resident guest memory at `ptr`.
///
/// # Safety
/// `ptr` must point to 8 valid, resident bytes of guest backing memory that
/// remain mapped for the duration of this call.
#[inline]
pub(crate) unsafe fn raw_read_u64(ptr: *mut u8) -> u64 {
    if (ptr as usize).is_multiple_of(core::mem::align_of::<u64>()) {
        // SAFETY: `ptr` is 8-byte aligned and caller guarantees 8 valid resident bytes.
        unsafe { AtomicU64::from_ptr(ptr.cast::<u64>()).load(Ordering::Relaxed) }
    } else {
        let mut buf = [0u8; 8];
        // SAFETY: `ptr` is valid for 8 resident guest bytes; `buf` is exclusive stack memory.
        unsafe { raw_copy_from_guest(buf.as_mut_ptr(), ptr, 8) };
        u64::from_ne_bytes(buf)
    }
}

/// Single-fetch store of a `u64` into resident guest memory at `ptr`.
///
/// # Safety
/// `ptr` must point to 8 valid, writable, resident bytes of guest backing memory
/// that remain mapped for the duration of this call.
#[inline]
pub(crate) unsafe fn raw_write_u64(ptr: *mut u8, val: u64) {
    if (ptr as usize).is_multiple_of(core::mem::align_of::<u64>()) {
        // SAFETY: `ptr` is 8-byte aligned and caller guarantees 8 valid writable resident bytes.
        unsafe { AtomicU64::from_ptr(ptr.cast::<u64>()).store(val, Ordering::Relaxed) }
    } else {
        let buf = val.to_ne_bytes();
        // SAFETY: `ptr` is valid for 8 writable resident guest bytes; `buf` is exclusive stack memory.
        unsafe { raw_copy_to_guest(ptr, buf.as_ptr(), 8) };
    }
}

/// Aligned atomic `u32` load with explicit memory ordering.
///
/// # Safety
/// `ptr` must be 4-byte aligned and point to 4 valid, resident bytes of guest
/// backing memory that remain mapped for the duration of this call.
#[inline]
pub(crate) unsafe fn raw_atomic_load_u32(ptr: *mut u8, ordering: Ordering) -> u32 {
    debug_assert!((ptr as usize).is_multiple_of(core::mem::align_of::<u32>()));
    // SAFETY: Caller guarantees 4-byte alignment and 4 valid resident guest bytes.
    unsafe { AtomicU32::from_ptr(ptr.cast::<u32>()).load(ordering) }
}

/// Aligned atomic `u64` load with explicit memory ordering.
///
/// # Safety
/// `ptr` must be 8-byte aligned and point to 8 valid, resident bytes of guest
/// backing memory that remain mapped for the duration of this call.
#[inline]
pub(crate) unsafe fn raw_atomic_load_u64(ptr: *mut u8, ordering: Ordering) -> u64 {
    debug_assert!((ptr as usize).is_multiple_of(core::mem::align_of::<u64>()));
    // SAFETY: Caller guarantees 8-byte alignment and 8 valid resident guest bytes.
    unsafe { AtomicU64::from_ptr(ptr.cast::<u64>()).load(ordering) }
}

/// Aligned atomic `u32` store with explicit memory ordering.
///
/// # Safety
/// `ptr` must be 4-byte aligned and point to 4 valid, writable, resident bytes
/// of guest backing memory that remain mapped for the duration of this call.
#[inline]
pub(crate) unsafe fn raw_atomic_store_u32(ptr: *mut u8, val: u32, ordering: Ordering) {
    debug_assert!((ptr as usize).is_multiple_of(core::mem::align_of::<u32>()));
    // SAFETY: Caller guarantees 4-byte alignment and 4 valid writable resident guest bytes.
    unsafe { AtomicU32::from_ptr(ptr.cast::<u32>()).store(val, ordering) }
}

/// Aligned atomic `u64` store with explicit memory ordering.
///
/// # Safety
/// `ptr` must be 8-byte aligned and point to 8 valid, writable, resident bytes
/// of guest backing memory that remain mapped for the duration of this call.
#[inline]
pub(crate) unsafe fn raw_atomic_store_u64(ptr: *mut u8, val: u64, ordering: Ordering) {
    debug_assert!((ptr as usize).is_multiple_of(core::mem::align_of::<u64>()));
    // SAFETY: Caller guarantees 8-byte alignment and 8 valid writable resident guest bytes.
    unsafe { AtomicU64::from_ptr(ptr.cast::<u64>()).store(val, ordering) }
}

/// Aligned atomic `u32` compare-and-swap (for futex and concurrent guest atomics).
///
/// # Safety
/// `ptr` must be 4-byte aligned and point to 4 valid, writable, resident bytes
/// of guest backing memory that remain mapped for the duration of this call.
#[inline]
pub(crate) unsafe fn raw_cas_u32(
    ptr: *mut u8,
    expected: u32,
    new: u32,
    success: Ordering,
    failure: Ordering,
) -> Result<u32, u32> {
    debug_assert!((ptr as usize).is_multiple_of(core::mem::align_of::<u32>()));
    // SAFETY: Caller guarantees 4-byte alignment and 4 valid writable resident guest bytes.
    unsafe {
        AtomicU32::from_ptr(ptr.cast::<u32>()).compare_exchange(expected, new, success, failure)
    }
}

/// Aligned atomic `u64` compare-and-swap.
///
/// # Safety
/// `ptr` must be 8-byte aligned and point to 8 valid, writable, resident bytes
/// of guest backing memory that remain mapped for the duration of this call.
#[inline]
pub(crate) unsafe fn raw_cas_u64(
    ptr: *mut u8,
    expected: u64,
    new: u64,
    success: Ordering,
    failure: Ordering,
) -> Result<u64, u64> {
    debug_assert!((ptr as usize).is_multiple_of(core::mem::align_of::<u64>()));
    // SAFETY: Caller guarantees 8-byte alignment and 8 valid writable resident guest bytes.
    unsafe {
        AtomicU64::from_ptr(ptr.cast::<u64>()).compare_exchange(expected, new, success, failure)
    }
}

/// Direction and kind for the single out-of-line raw-pointer bulk copy engine.
#[derive(Copy, Clone, Eq, PartialEq)]
enum CopyMode {
    GuestToWarden,
    WardenToGuest,
    GuestToGuest,
}

/// Single out-of-line raw-pointer bulk copy routine for all guest memory copies.
///
/// Never forms `&[u8]` or `&mut [u8]` references over guest memory. Uses aligned
/// 64-bit relaxed atomic loads/stores on guest pointers for throughput and 8-bit
/// relaxed atomics for unaligned head/tail bytes. Handles overlapping
/// `GuestToGuest` ranges safely (like `memmove`).
///
/// # Safety
/// - `dst` must be valid for writes of `len` bytes for the duration of this call.
/// - `src` must be valid for reads of `len` bytes for the duration of this call.
/// - For `GuestToWarden`: `dst` is exclusive warden memory, `src` is resident guest memory
///   (non-overlapping with `dst`).
/// - For `WardenToGuest`: `dst` is writable resident guest memory, `src` is warden memory
///   (non-overlapping with `dst`).
/// - For `GuestToGuest`: both `dst` and `src` are resident guest memory (may overlap;
///   `dst` must be writable).
#[inline(never)]
unsafe fn raw_bulk_copy_engine(mut dst: *mut u8, mut src: *mut u8, mut len: usize, mode: CopyMode) {
    if len == 0 {
        return;
    }

    match mode {
        CopyMode::GuestToWarden => {
            // Align `src` (guest) to 8 bytes via AtomicU8 loads.
            while len > 0 && !(src as usize).is_multiple_of(8) {
                // SAFETY: `src` and `dst` have at least `len >= 1` remaining valid bytes.
                unsafe {
                    let b = AtomicU8::from_ptr(src).load(Ordering::Relaxed);
                    dst.write(b);
                    src = src.add(1);
                    dst = dst.add(1);
                }
                len -= 1;
            }
            // Bulk 8-byte aligned AtomicU64 loads from guest, unaligned writes to warden buffer.
            while len >= 8 {
                // SAFETY: `src` is 8-byte aligned with >= 8 valid guest bytes;
                // `dst` is exclusive warden memory with >= 8 valid bytes.
                unsafe {
                    let word = AtomicU64::from_ptr(src.cast::<u64>()).load(Ordering::Relaxed);
                    core::ptr::write_unaligned(dst.cast::<u64>(), word);
                    src = src.add(8);
                    dst = dst.add(8);
                }
                len -= 8;
            }
            // Remaining tail bytes (< 8).
            while len > 0 {
                // SAFETY: `src` and `dst` have at least `len >= 1` remaining valid bytes.
                unsafe {
                    let b = AtomicU8::from_ptr(src).load(Ordering::Relaxed);
                    dst.write(b);
                    src = src.add(1);
                    dst = dst.add(1);
                }
                len -= 1;
            }
        }
        CopyMode::WardenToGuest => {
            // Align `dst` (guest) to 8 bytes via AtomicU8 stores.
            while len > 0 && !(dst as usize).is_multiple_of(8) {
                // SAFETY: `src` and `dst` have at least `len >= 1` remaining valid bytes.
                unsafe {
                    let b = src.read();
                    AtomicU8::from_ptr(dst).store(b, Ordering::Relaxed);
                    src = src.add(1);
                    dst = dst.add(1);
                }
                len -= 1;
            }
            // Bulk 8-byte unaligned reads from warden buffer, aligned AtomicU64 stores to guest.
            while len >= 8 {
                // SAFETY: `dst` is 8-byte aligned with >= 8 valid writable guest bytes;
                // `src` is valid warden memory with >= 8 bytes.
                unsafe {
                    let word = core::ptr::read_unaligned(src.cast::<u64>());
                    AtomicU64::from_ptr(dst.cast::<u64>()).store(word, Ordering::Relaxed);
                    src = src.add(8);
                    dst = dst.add(8);
                }
                len -= 8;
            }
            // Remaining tail bytes (< 8).
            while len > 0 {
                // SAFETY: `src` and `dst` have at least `len >= 1` remaining valid bytes.
                unsafe {
                    let b = src.read();
                    AtomicU8::from_ptr(dst).store(b, Ordering::Relaxed);
                    src = src.add(1);
                    dst = dst.add(1);
                }
                len -= 1;
            }
        }
        CopyMode::GuestToGuest => {
            let src_addr = src as usize;
            let dst_addr = dst as usize;
            if src_addr == dst_addr {
                return;
            }

            // Detect backward-copy requirement when `dst` falls strictly inside `(src, src + len)`.
            let copy_backward = dst_addr > src_addr && (dst_addr - src_addr) < len;
            let same_align_mod8 = (src_addr & 7) == (dst_addr & 7);

            if copy_backward {
                // SAFETY: `src.add(len)` and `dst.add(len)` are one-past-the-end of valid ranges.
                unsafe {
                    src = src.add(len);
                    dst = dst.add(len);
                }
                if same_align_mod8 {
                    while len > 0 && !(src as usize).is_multiple_of(8) {
                        // SAFETY: Moving backward within `[orig, orig + orig_len)`.
                        unsafe {
                            src = src.sub(1);
                            dst = dst.sub(1);
                            let b = AtomicU8::from_ptr(src).load(Ordering::Relaxed);
                            AtomicU8::from_ptr(dst).store(b, Ordering::Relaxed);
                        }
                        len -= 1;
                    }
                    while len >= 8 {
                        // SAFETY: Both `src` and `dst` are 8-byte aligned and have >= 8 bytes before them.
                        unsafe {
                            src = src.sub(8);
                            dst = dst.sub(8);
                            let word =
                                AtomicU64::from_ptr(src.cast::<u64>()).load(Ordering::Relaxed);
                            AtomicU64::from_ptr(dst.cast::<u64>()).store(word, Ordering::Relaxed);
                        }
                        len -= 8;
                    }
                }
                while len > 0 {
                    // SAFETY: Moving backward within valid guest ranges.
                    unsafe {
                        src = src.sub(1);
                        dst = dst.sub(1);
                        let b = AtomicU8::from_ptr(src).load(Ordering::Relaxed);
                        AtomicU8::from_ptr(dst).store(b, Ordering::Relaxed);
                    }
                    len -= 1;
                }
            } else {
                if same_align_mod8 {
                    while len > 0 && !(src as usize).is_multiple_of(8) {
                        // SAFETY: `src` and `dst` have >= 1 valid remaining byte.
                        unsafe {
                            let b = AtomicU8::from_ptr(src).load(Ordering::Relaxed);
                            AtomicU8::from_ptr(dst).store(b, Ordering::Relaxed);
                            src = src.add(1);
                            dst = dst.add(1);
                        }
                        len -= 1;
                    }
                    while len >= 8 {
                        // SAFETY: Both `src` and `dst` are 8-byte aligned with >= 8 valid guest bytes.
                        unsafe {
                            let word =
                                AtomicU64::from_ptr(src.cast::<u64>()).load(Ordering::Relaxed);
                            AtomicU64::from_ptr(dst.cast::<u64>()).store(word, Ordering::Relaxed);
                            src = src.add(8);
                            dst = dst.add(8);
                        }
                        len -= 8;
                    }
                }
                while len > 0 {
                    // SAFETY: `src` and `dst` have >= 1 valid remaining byte.
                    unsafe {
                        let b = AtomicU8::from_ptr(src).load(Ordering::Relaxed);
                        AtomicU8::from_ptr(dst).store(b, Ordering::Relaxed);
                        src = src.add(1);
                        dst = dst.add(1);
                    }
                    len -= 1;
                }
            }
        }
    }
}

/// Copies `len` bytes from resident guest memory (`src`) into exclusive warden memory (`dst`).
///
/// # Safety
/// `src` must point to `len` valid, resident guest bytes; `dst` must point to `len`
/// valid writable warden bytes non-overlapping with `src`.
#[inline]
pub(crate) unsafe fn raw_copy_from_guest(dst: *mut u8, src: *mut u8, len: usize) {
    // SAFETY: Preconditions forwarded directly to `raw_bulk_copy_engine`.
    unsafe { raw_bulk_copy_engine(dst, src, len, CopyMode::GuestToWarden) }
}

/// Copies `len` bytes from warden memory (`src`) into writable resident guest memory (`dst`).
///
/// # Safety
/// `dst` must point to `len` valid, writable, resident guest bytes; `src` must point to
/// `len` valid readable warden bytes non-overlapping with `dst`.
#[inline]
pub(crate) unsafe fn raw_copy_to_guest(dst: *mut u8, src: *const u8, len: usize) {
    // SAFETY: `WardenToGuest` only reads through `src` (`src.read()` / `read_unaligned`)
    // and never mutates through `src`; preconditions forwarded to `raw_bulk_copy_engine`.
    unsafe { raw_bulk_copy_engine(dst, src.cast_mut(), len, CopyMode::WardenToGuest) }
}

/// Copies `len` bytes between resident guest backing ranges (handling overlap safely).
///
/// # Safety
/// `src` must point to `len` valid, resident guest bytes; `dst` must point to `len`
/// valid, writable, resident guest bytes. Ranges may overlap.
#[inline]
pub(crate) unsafe fn raw_copy_guest_to_guest(dst: *mut u8, src: *mut u8, len: usize) {
    // SAFETY: Preconditions forwarded directly to `raw_bulk_copy_engine`.
    unsafe { raw_bulk_copy_engine(dst, src, len, CopyMode::GuestToGuest) }
}

/// Zeroes `len` bytes of reclaimed anonymous guest backing memory without forming `&mut [u8]`.
///
/// # Safety
/// `dst` must be 8-byte aligned, `len` must be a multiple of 8, and `dst` must point
/// to `len` valid, writable bytes of unreferenced host backing memory.
#[inline(never)]
pub(crate) unsafe fn raw_zero_guest(mut dst: *mut u8, mut len: usize) {
    debug_assert!((dst as usize).is_multiple_of(8));
    debug_assert!(len.is_multiple_of(8));
    while len >= 8 {
        // SAFETY: `dst` is 8-byte aligned with >= 8 valid writable bytes.
        unsafe {
            AtomicU64::from_ptr(dst.cast::<u64>()).store(0, Ordering::Relaxed);
            dst = dst.add(8);
        }
        len -= 8;
    }
}
