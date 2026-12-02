//! Fixed-address `memfd`-backed shared parameter arena with safe concurrent slot allocation.
//!
//! Both the broker and every attached warden map the same size-sealed `memfd` at the exact
//! same virtual address (`MAP_SHARED | MAP_FIXED_NOREPLACE`), allowing the warden to populate
//! nested ioctl parameter structures with final broker-space pointer values directly without
//! any relocation bytecode or driver ABI knowledge in the broker.
//!
//! All safe public read/write operations go exclusively through [`ArenaLease`], which enforces
//! disjoint ownership of byte ranges across threads in the same process.

use std::collections::HashMap;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

use crate::error::{BrokerError, Result};
use crate::sys;

/// Cache-line alignment for concurrent arena slot allocations to avoid false sharing.
pub const ARENA_SLOT_ALIGN: usize = 64;

/// Minimum supported shared parameter arena size (64 KiB).
pub const MIN_ARENA_SIZE: usize = 64 * 1024;

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
struct MappingKey {
    dev: u64,
    ino: u64,
    base: u64,
    size: usize,
}

struct ActiveMapping {
    ptr: *mut u8,
    refcount: usize,
}

// SAFETY: `ActiveMapping` only stores the immutable base pointer of a `MAP_SHARED` region
// whose lifetime is strictly reference-counted under the registry mutex.
unsafe impl Send for ActiveMapping {}

fn mapping_registry() -> &'static Mutex<HashMap<MappingKey, ActiveMapping>> {
    static REGISTRY: OnceLock<Mutex<HashMap<MappingKey, ActiveMapping>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Reference-counted fixed-address mapping of an underlying `memfd`.
///
/// Using a process-local `(st_dev, st_ino, base, size)` registry guarantees:
/// - Mapping a distinct `memfd` onto an already-occupied VA fails cleanly with
///   [`BrokerError::ArenaAddressMismatch`] (`MAP_FIXED_NOREPLACE`).
/// - Multiple handles in the same process referencing the *identical* `memfd`
///   safely share the mapping and only call `munmap` when the last handle drops.
/// - The registry mutex stays held across `munmap` so a concurrent `acquire` on the
///   same `(base, size)` cannot race with unmapping and hit a spurious `EEXIST`.
struct FixedMapping {
    key: MappingKey,
    ptr: *mut u8,
}

// SAFETY: `FixedMapping` points to a `MAP_SHARED` region valid until its refcount drops to 0.
unsafe impl Send for FixedMapping {}
// SAFETY: Concurrent accesses are bounds-checked and synchronized via `ArenaLease` / IPC barriers.
unsafe impl Sync for FixedMapping {}

impl FixedMapping {
    fn acquire(fd: &OwnedFd, base: u64, size: usize) -> Result<Self> {
        let (dev, ino, actual_size) = sys::fstat_identity(fd.as_raw_fd())?;
        if (actual_size as usize) < size {
            return Err(BrokerError::InvalidArgument(format!(
                "arena memfd size {actual_size} is smaller than expected {size}"
            )));
        }

        let key = MappingKey {
            dev,
            ino,
            base,
            size,
        };
        let mut reg = mapping_registry().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = reg.get_mut(&key) {
            entry.refcount += 1;
            return Ok(Self {
                key,
                ptr: entry.ptr,
            });
        }

        let ptr = sys::mmap_fixed_noreplace(fd.as_raw_fd(), base, size)?;
        reg.insert(key, ActiveMapping { ptr, refcount: 1 });
        Ok(Self { key, ptr })
    }
}

impl Drop for FixedMapping {
    fn drop(&mut self) {
        let mut reg = mapping_registry().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = reg.get_mut(&self.key) {
            entry.refcount -= 1;
            if entry.refcount == 0 {
                let ptr = entry.ptr;
                let size = self.key.size;
                reg.remove(&self.key);
                // Keep `reg` locked across `munmap_region` so a concurrent `acquire`
                // on the same fixed address cannot observe a transient `EEXIST`.
                // SAFETY: Refcount reached 0 under lock, so no live `SharedArena` references it.
                let _ = unsafe { sys::munmap_region(ptr, size) };
            }
        }
    }
}

/// Coalescing interval free-list allocator for concurrent thread-safe arena slot leasing.
///
/// Allocator metadata is kept strictly in-process (never inside the shared arena bytes)
/// so attaching a new warden during an upgrade never mutates or zeroes live arena contents.
struct FreeList {
    /// Sorted, disjoint `(offset, len)` free intervals.
    free: Vec<(usize, usize)>,
}

impl FreeList {
    fn new(size: usize) -> Self {
        Self {
            free: vec![(0, size)],
        }
    }

    fn alloc(&mut self, len: usize, align: usize) -> Option<(usize, usize)> {
        let align = align.max(ARENA_SLOT_ALIGN);
        if !align.is_power_of_two() || len == 0 {
            return None;
        }
        let rounded_len = align_up(len, ARENA_SLOT_ALIGN)?;

        for idx in 0..self.free.len() {
            let (start, avail) = self.free[idx];
            let aligned_start = align_up(start, align)?;
            let prefix = aligned_start.checked_sub(start)?;
            let needed = prefix.checked_add(rounded_len)?;
            if needed <= avail {
                let suffix_start = aligned_start + rounded_len;
                let suffix_len = (start + avail) - suffix_start;
                self.free.remove(idx);
                let mut insert_at = idx;
                if prefix > 0 {
                    self.free.insert(insert_at, (start, prefix));
                    insert_at += 1;
                }
                if suffix_len > 0 {
                    self.free.insert(insert_at, (suffix_start, suffix_len));
                }
                return Some((aligned_start, rounded_len));
            }
        }
        None
    }

    /// Reserves an exact `[offset, offset + rounded_len)` range if completely free.
    fn alloc_at(&mut self, offset: usize, len: usize) -> Option<usize> {
        if len == 0 || !offset.is_multiple_of(ARENA_SLOT_ALIGN) {
            return None;
        }
        let rounded_len = align_up(len, ARENA_SLOT_ALIGN)?;
        let req_end = offset.checked_add(rounded_len)?;

        for idx in 0..self.free.len() {
            let (start, avail) = self.free[idx];
            let end = start + avail;
            if start <= offset && req_end <= end {
                let prefix = offset - start;
                let suffix = end - req_end;
                self.free.remove(idx);
                let mut insert_at = idx;
                if prefix > 0 {
                    self.free.insert(insert_at, (start, prefix));
                    insert_at += 1;
                }
                if suffix > 0 {
                    self.free.insert(insert_at, (req_end, suffix));
                }
                return Some(rounded_len);
            }
        }
        None
    }

    fn free(&mut self, offset: usize, len: usize) {
        let pos = self.free.partition_point(|&(start, _)| start < offset);
        self.free.insert(pos, (offset, len));
        // Coalesce with right neighbor.
        if pos + 1 < self.free.len() {
            let (cur_s, cur_l) = self.free[pos];
            let (next_s, next_l) = self.free[pos + 1];
            if cur_s + cur_l == next_s {
                self.free[pos].1 = cur_l + next_l;
                self.free.remove(pos + 1);
            }
        }
        // Coalesce with left neighbor.
        if pos > 0 {
            let (prev_s, prev_l) = self.free[pos - 1];
            let (cur_s, cur_l) = self.free[pos];
            if prev_s + prev_l == cur_s {
                self.free[pos - 1].1 = prev_l + cur_l;
                self.free.remove(pos);
            }
        }
    }
}

fn align_up(value: usize, align: usize) -> Option<usize> {
    let mask = align - 1;
    value.checked_add(mask).map(|v| v & !mask)
}

/// Fixed-address `memfd`-backed parameter arena shared between the broker and wardens.
pub struct SharedArena {
    fd: OwnedFd,
    mapping: FixedMapping,
    base: u64,
    size: usize,
    allocator: Mutex<FreeList>,
    retired: AtomicBool,
}

impl SharedArena {
    /// Creates a new size-sealed `memfd`-backed shared arena mapped at `base`.
    pub fn create(base: u64, size: usize) -> Result<Self> {
        let page = sys::page_size();
        if size < MIN_ARENA_SIZE || !size.is_multiple_of(page) {
            return Err(BrokerError::InvalidArgument(format!(
                "arena size {size} must be >= {MIN_ARENA_SIZE} and page-aligned ({page})"
            )));
        }
        let fd = sys::create_memfd("rvisor-gpuio-arena", size)?;
        let mapping = FixedMapping::acquire(&fd, base, size)?;
        Ok(Self {
            fd,
            mapping,
            base,
            size,
            allocator: Mutex::new(FreeList::new(size)),
            retired: AtomicBool::new(false),
        })
    }

    /// Maps an existing broker arena `memfd` received via `SCM_RIGHTS` at `expected_base`.
    ///
    /// Verifies that the mapping lands at the exact `expected_base` address and does not
    /// touch or zero the existing arena contents.
    pub fn from_fd(fd: OwnedFd, expected_base: u64, size: usize) -> Result<Self> {
        let page = sys::page_size();
        if size < MIN_ARENA_SIZE || !size.is_multiple_of(page) {
            return Err(BrokerError::InvalidArgument(format!(
                "arena size {size} must be >= {MIN_ARENA_SIZE} and page-aligned ({page})"
            )));
        }
        let mapping = FixedMapping::acquire(&fd, expected_base, size)?;
        Ok(Self {
            fd,
            mapping,
            base: expected_base,
            size,
            allocator: Mutex::new(FreeList::new(size)),
            retired: AtomicBool::new(false),
        })
    }

    /// Borrows the underlying sealed `memfd` for `SCM_RIGHTS` descriptor passing.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    /// Fixed virtual address of the arena (identical in both broker and warden).
    pub const fn base(&self) -> u64 {
        self.base
    }

    /// Total arena capacity in bytes.
    pub const fn size(&self) -> usize {
        self.size
    }

    /// Raw base pointer of the mapped arena.
    pub(crate) const fn as_ptr(&self) -> *mut u8 {
        self.mapping.ptr
    }

    /// Computes the broker virtual address for `offset` inside the arena, checking bounds.
    pub fn broker_va(&self, offset: usize) -> Result<u64> {
        if offset >= self.size {
            return Err(BrokerError::ArenaOutOfBounds {
                offset: offset as u64,
                len: 1,
                arena_size: self.size as u64,
            });
        }
        Ok(self.base + offset as u64)
    }

    /// Validates that `[offset, offset + len)` lies completely within this arena.
    pub fn validate_range(&self, offset: u64, len: u64) -> Result<usize> {
        let end = offset
            .checked_add(len)
            .ok_or(BrokerError::ArenaOutOfBounds {
                offset,
                len,
                arena_size: self.size as u64,
            })?;
        if end > self.size as u64 {
            return Err(BrokerError::ArenaOutOfBounds {
                offset,
                len,
                arena_size: self.size as u64,
            });
        }
        Ok(offset as usize)
    }

    /// Crate-internal byte write used exclusively by [`ArenaLease::write`], which guarantees
    /// exclusive ownership of `[offset, offset + src.len())` within the calling process.
    pub(crate) fn write_at(&self, offset: usize, src: &[u8]) -> Result<()> {
        let off = self.validate_range(offset as u64, src.len() as u64)?;
        if src.is_empty() {
            return Ok(());
        }
        // SAFETY: `off + src.len() <= self.size` is verified above, `self.mapping.ptr`
        // points to a live size-sealed `MAP_SHARED` mapping, and `ArenaLease` guarantees
        // no concurrent intra-process access to this range.
        unsafe {
            ptr::copy_nonoverlapping(src.as_ptr(), self.mapping.ptr.add(off), src.len());
        }
        Ok(())
    }

    /// Crate-internal byte read used exclusively by [`ArenaLease::read`], which guarantees
    /// no concurrent intra-process writer to `[offset, offset + dst.len())`.
    pub(crate) fn read_at(&self, offset: usize, dst: &mut [u8]) -> Result<()> {
        let off = self.validate_range(offset as u64, dst.len() as u64)?;
        if dst.is_empty() {
            return Ok(());
        }
        // SAFETY: `off + dst.len() <= self.size` is verified above, `self.mapping.ptr`
        // points to a live size-sealed `MAP_SHARED` mapping, and `ArenaLease` guarantees
        // no concurrent intra-process mutation of this range.
        unsafe {
            ptr::copy_nonoverlapping(self.mapping.ptr.add(off), dst.as_mut_ptr(), dst.len());
        }
        Ok(())
    }

    /// Permanently stops new leases from this allocator. Existing leases remain valid.
    pub(crate) fn retire(&self) {
        self.retired.store(true, Ordering::Release);
    }

    pub(crate) fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    fn active_allocator(&self) -> Result<MutexGuard<'_, FreeList>> {
        let fl = self.allocator.lock().unwrap_or_else(|e| e.into_inner());
        // Check under the lock so a lease cannot be freed between this check and allocation.
        if self.is_retired() {
            Err(BrokerError::Closed)
        } else {
            Ok(fl)
        }
    }

    /// Allocates a cache-line-aligned parameter slot of at least `len` bytes.
    pub fn alloc(&self, len: usize) -> Result<ArenaLease<'_>> {
        self.alloc_aligned(len, ARENA_SLOT_ALIGN)
    }

    /// Allocates an `align`-aligned parameter slot of at least `len` bytes.
    pub fn alloc_aligned(&self, len: usize, align: usize) -> Result<ArenaLease<'_>> {
        let mut fl = self.active_allocator()?;
        if len == 0 {
            return Err(BrokerError::InvalidArgument(
                "cannot allocate zero-length arena lease".into(),
            ));
        }
        if align == 0 || !align.is_power_of_two() {
            return Err(BrokerError::InvalidArgument(format!(
                "arena alignment {align} must be a non-zero power of two"
            )));
        }
        let Some((offset, reserved_len)) = fl.alloc(len, align) else {
            return Err(BrokerError::Busy);
        };
        Ok(ArenaLease {
            arena: self,
            offset,
            len,
            reserved_len,
        })
    }

    /// Allocates an exclusive lease at an exact [`ARENA_SLOT_ALIGN`]-aligned `offset`.
    ///
    /// Useful after a warden upgrade to safely inspect or reuse a known arena region
    /// through an exclusive [`ArenaLease`] without raw unchecked pointer access.
    pub fn alloc_at(&self, offset: usize, len: usize) -> Result<ArenaLease<'_>> {
        let mut fl = self.active_allocator()?;
        if len == 0 {
            return Err(BrokerError::InvalidArgument(
                "cannot allocate zero-length arena lease".into(),
            ));
        }
        if !offset.is_multiple_of(ARENA_SLOT_ALIGN) {
            return Err(BrokerError::InvalidArgument(format!(
                "arena offset {offset} must be aligned to {ARENA_SLOT_ALIGN} bytes"
            )));
        }
        self.validate_range(offset as u64, len as u64)?;
        let Some(reserved_len) = fl.alloc_at(offset, len) else {
            return Err(BrokerError::Busy);
        };
        Ok(ArenaLease {
            arena: self,
            offset,
            len,
            reserved_len,
        })
    }

    fn release(&self, offset: usize, reserved_len: usize) {
        let mut fl = self.allocator.lock().unwrap_or_else(|e| e.into_inner());
        fl.free(offset, reserved_len);
    }
}

/// RAII lease granting exclusive client-side ownership of a disjoint slice of [`SharedArena`].
///
/// Automatically returns its region to the arena allocator on drop.
pub struct ArenaLease<'a> {
    arena: &'a SharedArena,
    offset: usize,
    len: usize,
    reserved_len: usize,
}

impl<'a> ArenaLease<'a> {
    /// Byte offset of this lease from the start of the shared arena.
    pub const fn offset(&self) -> usize {
        self.offset
    }

    /// Requested byte length of this lease.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Always returns `false` since zero-length leases are rejected at allocation.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Exact virtual address of the start of this lease in both broker and warden address spaces.
    pub const fn broker_va(&self) -> u64 {
        self.arena.base + self.offset as u64
    }

    /// Exact broker virtual address of `rel_offset` within this lease, useful for populating
    /// nested pointer fields inside ioctl parameter structs without broker-side relocation.
    pub fn broker_va_at(&self, rel_offset: usize) -> Result<u64> {
        if rel_offset >= self.len {
            return Err(BrokerError::ArenaOutOfBounds {
                offset: self.offset.saturating_add(rel_offset) as u64,
                len: 1,
                arena_size: (self.offset + self.len) as u64,
            });
        }
        Ok(self.broker_va() + rel_offset as u64)
    }

    /// Writes `data` at `rel_offset` within this lease.
    pub fn write(&mut self, rel_offset: usize, data: &[u8]) -> Result<()> {
        let end =
            rel_offset
                .checked_add(data.len())
                .ok_or_else(|| BrokerError::ArenaOutOfBounds {
                    offset: self.offset.saturating_add(rel_offset) as u64,
                    len: data.len() as u64,
                    arena_size: (self.offset + self.len) as u64,
                })?;
        if end > self.len {
            return Err(BrokerError::ArenaOutOfBounds {
                offset: self.offset.saturating_add(rel_offset) as u64,
                len: data.len() as u64,
                arena_size: (self.offset + self.len) as u64,
            });
        }
        self.arena.write_at(self.offset + rel_offset, data)
    }

    /// Reads bytes starting at `rel_offset` within this lease into `dst`.
    pub fn read(&self, rel_offset: usize, dst: &mut [u8]) -> Result<()> {
        let end =
            rel_offset
                .checked_add(dst.len())
                .ok_or_else(|| BrokerError::ArenaOutOfBounds {
                    offset: self.offset.saturating_add(rel_offset) as u64,
                    len: dst.len() as u64,
                    arena_size: (self.offset + self.len) as u64,
                })?;
        if end > self.len {
            return Err(BrokerError::ArenaOutOfBounds {
                offset: self.offset.saturating_add(rel_offset) as u64,
                len: dst.len() as u64,
                arena_size: (self.offset + self.len) as u64,
            });
        }
        self.arena.read_at(self.offset + rel_offset, dst)
    }

    /// Convenience helper writing a little-endian `u64` (e.g., nested broker VA) at `rel_offset`.
    pub fn write_u64(&mut self, rel_offset: usize, val: u64) -> Result<()> {
        self.write(rel_offset, &val.to_le_bytes())
    }

    /// Convenience helper reading a little-endian `i32` at `rel_offset`.
    pub fn read_i32(&self, rel_offset: usize) -> Result<i32> {
        let mut buf = [0u8; 4];
        self.read(rel_offset, &mut buf)?;
        Ok(i32::from_le_bytes(buf))
    }

    /// Convenience helper reading a little-endian `u32` at `rel_offset`.
    pub fn read_u32(&self, rel_offset: usize) -> Result<u32> {
        let mut buf = [0u8; 4];
        self.read(rel_offset, &mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    /// Convenience helper reading a little-endian `u64` at `rel_offset`.
    pub fn read_u64(&self, rel_offset: usize) -> Result<u64> {
        let mut buf = [0u8; 8];
        self.read(rel_offset, &mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }
}

impl Drop for ArenaLease<'_> {
    fn drop(&mut self) {
        self.arena.release(self.offset, self.reserved_len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    const TEST_ARENA_BASE_1: u64 = 0x0000_3100_0000_0000;
    const TEST_ARENA_BASE_2: u64 = 0x0000_3110_0000_0000;

    #[test]
    fn fixed_address_arena_preserves_nested_pointers_and_refcounts() {
        let arena1 = SharedArena::create(TEST_ARENA_BASE_1, 256 * 1024).unwrap();
        assert_eq!(arena1.base(), TEST_ARENA_BASE_1);
        assert_eq!(arena1.as_ptr() as usize as u64, TEST_ARENA_BASE_1);

        // Write a nested pointer inside a lease pointing to a sub-buffer inside the same lease.
        let mut lease = arena1.alloc(128).unwrap();
        let nested_va = lease.broker_va_at(64).unwrap();
        lease.write_u64(0, nested_va).unwrap();
        lease.write(64, b"nested-payload").unwrap();

        // Duplicate memfd and attach a second SharedArena handle at the exact same fixed VA.
        let dup_fd = sys::dup_cloexec(arena1.fd().as_raw_fd()).unwrap();
        let arena2 = SharedArena::from_fd(dup_fd, TEST_ARENA_BASE_1, 256 * 1024).unwrap();
        assert_eq!(arena2.base(), TEST_ARENA_BASE_1);

        // Dropping the first handle must NOT unmap the shared mapping while `arena2` is alive.
        drop(lease);
        drop(arena1);

        let lease2 = arena2.alloc_at(0, 128).unwrap();
        let got_va = lease2.read_u64(0).unwrap();
        assert_eq!(got_va, nested_va);

        let nested_rel = (got_va - lease2.broker_va()) as usize;
        let mut data = [0u8; 14];
        lease2.read(nested_rel, &mut data).unwrap();
        assert_eq!(&data, b"nested-payload");
    }

    #[test]
    fn distinct_memfd_at_occupied_base_fails_with_address_mismatch() {
        let _arena1 = SharedArena::create(TEST_ARENA_BASE_2, 256 * 1024).unwrap();
        let err = SharedArena::create(TEST_ARENA_BASE_2, 256 * 1024)
            .err()
            .expect("second distinct memfd at occupied fixed VA must fail");
        assert!(matches!(err, BrokerError::ArenaAddressMismatch { .. }));
    }

    #[test]
    fn invalid_align_and_overflow_offsets_return_clean_errors_without_panic() {
        let base = 0x0000_3130_0000_0000;
        let arena = SharedArena::create(base, 128 * 1024).unwrap();
        assert!(matches!(
            arena.alloc_aligned(64, 3),
            Err(BrokerError::InvalidArgument(_))
        ));
        assert!(matches!(
            arena.alloc_aligned(64, 0),
            Err(BrokerError::InvalidArgument(_))
        ));

        let mut lease = arena.alloc_at(4096, 128).unwrap();
        assert!(matches!(
            lease.broker_va_at(usize::MAX),
            Err(BrokerError::ArenaOutOfBounds { .. })
        ));
        assert!(matches!(
            lease.write(usize::MAX, b"abc"),
            Err(BrokerError::ArenaOutOfBounds { .. })
        ));
        let mut buf = [0u8; 4];
        assert!(matches!(
            lease.read(usize::MAX, &mut buf),
            Err(BrokerError::ArenaOutOfBounds { .. })
        ));
    }

    #[test]
    fn retirement_refuses_new_leases_and_preserves_live_ones() {
        let arena = SharedArena::create(0x0000_3140_0000_0000, 128 * 1024).unwrap();
        let mut lease = arena.alloc(8).unwrap();
        lease.write_u64(0, 42).unwrap();
        let offset = lease.offset();

        arena.retire();
        assert!(matches!(arena.alloc(8), Err(BrokerError::Closed)));
        assert!(matches!(
            arena.alloc_aligned(8, 128),
            Err(BrokerError::Closed)
        ));
        assert_eq!(lease.read_u64(0).unwrap(), 42);
        drop(lease);
        assert!(matches!(
            arena.alloc_at(offset, 8),
            Err(BrokerError::Closed)
        ));
    }

    #[test]
    fn concurrent_slot_allocation_is_disjoint_and_coalesces() {
        let base = 0x0000_3120_0000_0000;
        let arena = Arc::new(SharedArena::create(base, 512 * 1024).unwrap());
        let mut handles = Vec::new();
        for tid in 0..8u8 {
            let a = Arc::clone(&arena);
            handles.push(thread::spawn(move || {
                for iter in 0..200usize {
                    let sz = 64 + ((iter * 137) % 4096);
                    let mut lease = a.alloc(sz).unwrap();
                    assert_eq!(lease.offset() % ARENA_SLOT_ALIGN, 0);
                    let fill = vec![tid.wrapping_add(iter as u8); sz];
                    lease.write(0, &fill).unwrap();
                    let mut verify = vec![0u8; sz];
                    lease.read(0, &mut verify).unwrap();
                    assert_eq!(verify, fill);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        // After all leases drop, the full arena must coalesce into one contiguous free region.
        let full = arena.alloc(512 * 1024).unwrap();
        assert_eq!(full.offset(), 0);
    }
}
