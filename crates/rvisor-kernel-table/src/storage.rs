//! Chunked `Host`-backed storage arrays (`ChunkedArray<T>` and
//! `SparseChunkedArray<T>`).
//!
//! # Rule H1
//! Every byte of backing storage (both data chunks and radix overflow directory
//! pages) is allocated and released strictly through
//! `rvisor_kernel_core::host()`. No direct OS memory syscalls appear here.
//!
//! # Soundness invariants
//! - Chunk pointers are published into the lock-free spine with
//!   `Ordering::Release` ONLY after every slot in the chunk has been properly
//!   initialized (or attached from a valid read-only private mapping).
//! - Lock-free readers load chunk pointers with `Ordering::Acquire` while
//!   holding an [`OnlinePin`](crate::OnlinePin).
//! - Detaching a chunk stores `null` into the spine with `Ordering::Release`
//!   and returns the [`HostRegion`] to the caller so `Host::release_region` is
//!   invoked ONLY after quiescence confirms no online reader retains the old
//!   pointer.

use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::ptr;
use core::sync::atomic::{AtomicPtr, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rvisor_kernel_core::{HostError, HostRegion, host};

use crate::plain::{AtomicRow, Plain, is_atomic_zero_fill_init, is_plain_zero_fill_init};

/// RAII guard that releases a newly allocated/mapped [`HostRegion`] if dropped
/// before being explicitly disarmed (prevents leaks on assertion failure,
/// error return, or panic inside slot initialization).
pub(crate) struct RegionGuard {
    region: Option<HostRegion>,
}

impl RegionGuard {
    #[inline]
    pub(crate) fn new(region: HostRegion) -> Self {
        Self {
            region: Some(region),
        }
    }

    #[inline]
    pub(crate) fn region(&self) -> HostRegion {
        self.region.expect("RegionGuard already disarmed")
    }

    #[inline]
    pub(crate) fn disarm(mut self) -> HostRegion {
        self.region.take().expect("RegionGuard already disarmed")
    }
}

impl Drop for RegionGuard {
    fn drop(&mut self) {
        if let Some(region) = self.region.take()
            && let Some(h) = rvisor_kernel_core::try_host()
        {
            let _ = h.release_region(region.id);
        }
    }
}

/// Private, unshared backing region for a single chunk staged during
/// `Table::restore_*` BEFORE publication into any [`ChunkedArray`] spine.
///
/// If any error or unwinding panic occurs before the infallible commit phase,
/// dropping `StagedChunk` releases the never-published [`HostRegion`] cleanly
/// with zero quiescence hazards and zero visibility to concurrent readers.
pub(crate) struct StagedChunk {
    pub(crate) chunk_idx: usize,
    guard: RegionGuard,
}

impl StagedChunk {
    #[inline]
    pub(crate) fn region(&self) -> HostRegion {
        self.guard.region()
    }

    #[inline]
    pub(crate) fn into_guard(self) -> RegionGuard {
        self.guard
    }
}

/// Private, unshared overflow radix nodes (L1 + L2) staged ahead of the
/// infallible commit phase so even overflow-chunk publication requires zero
/// `Host` allocations and can never partially publish on OOM/error/panic.
pub(crate) struct StagedRadix {
    l1: Option<RegionGuard>,
    l2: Vec<(usize, RegionGuard)>,
}

/// Number of chunks stored inline in the direct fast-path array.
/// At default `chunk_len = 1024`, 16 direct chunks cover 16,384 rows with a
/// single atomic load and zero indirection.
pub const DIRECT_CHUNKS: usize = 16;

/// Fanout of each level in the 2-level overflow radix tree (`256 * 256 = 65,536`
/// chunks; at `1024` slots/chunk that covers 67,108,864 rows).
const RADIX_FANOUT: usize = 256;
const RADIX_SHIFT: u32 = 8;
const RADIX_MASK: usize = RADIX_FANOUT - 1;

/// Maximum number of chunks addressable by [`ChunkedArray`] and
/// [`SparseChunkedArray`].
pub const MAX_CHUNKS: usize = RADIX_FANOUT * RADIX_FANOUT;

#[repr(C)]
struct L2Node<T> {
    ptrs: [AtomicPtr<T>; RADIX_FANOUT],
}

#[repr(C)]
struct L1Node<T> {
    l2: [AtomicPtr<L2Node<T>>; RADIX_FANOUT],
}

/// Backing storage for one present chunk inside a [`ChunkedArray`].
///
/// Either a standalone owned [`HostRegion`] (restored `MAP_PRIVATE` chunks or
/// columns added after chunk allocation) or a page-aligned sub-slice of a
/// shared per-chunk slab allocated by [`crate::Table`] for its headers and
/// columns together. Dropping the last reference to a slab releases the
/// underlying [`HostRegion`] exactly once.
pub(crate) enum ChunkBacking {
    Owned(RegionGuard),
    Shared {
        slab: Arc<RegionGuard>,
        byte_offset: usize,
        byte_len: usize,
    },
}

impl ChunkBacking {
    #[inline]
    pub(crate) fn region(&self) -> HostRegion {
        match self {
            Self::Owned(guard) => guard.region(),
            Self::Shared {
                slab,
                byte_offset,
                byte_len,
            } => {
                let r = slab.region();
                HostRegion {
                    id: r.id,
                    base: r.base + *byte_offset,
                    len: *byte_len,
                }
            }
        }
    }

    #[inline]
    pub(crate) fn page_offset_in_region(&self) -> usize {
        match self {
            Self::Owned(_) => 0,
            Self::Shared { byte_offset, .. } => *byte_offset / crate::persist::SNAPSHOT_PAGE_SIZE,
        }
    }

    #[inline]
    pub(crate) fn byte_len(&self) -> usize {
        match self {
            Self::Owned(guard) => guard.region().len,
            Self::Shared { byte_len, .. } => *byte_len,
        }
    }
}

struct RegionAccounting {
    /// Data chunk backings keyed by `chunk_idx`.
    chunks: HashMap<usize, ChunkBacking>,
    /// Overflow radix L1 region (if allocated).
    l1_region: Option<HostRegion>,
    /// Overflow radix L2 regions keyed by `l1_idx`.
    l2_regions: HashMap<usize, HostRegion>,
}

/// Lock-free readable, `Host`-backed chunked array of `T`.
///
/// Chunks `0..DIRECT_CHUNKS` are accessed via a single atomic load; chunks
/// `DIRECT_CHUNKS..MAX_CHUNKS` are indexed via a lazily allocated 2-level radix
/// tree whose internal nodes are also backed by [`rvisor_kernel_core::Host`].
pub(crate) struct ChunkedArray<T> {
    chunk_shift: u32,
    chunk_len: usize,
    chunk_mask: usize,
    direct: [AtomicPtr<T>; DIRECT_CHUNKS],
    overflow: AtomicPtr<L1Node<T>>,
    regions: Mutex<RegionAccounting>,
    _marker: PhantomData<T>,
}

// SAFETY: `ChunkedArray<T>` exposes raw pointers only under table/column
// aliasing rules (sync atomics, locked guarded columns, owned private columns,
// or immutable frozen columns). All chunk publication/detachment uses atomic
// Acquire/Release ordering and `regions` is mutex-protected.
unsafe impl<T: Send> Send for ChunkedArray<T> {}
unsafe impl<T: Sync> Sync for ChunkedArray<T> {}

impl<T> ChunkedArray<T> {
    /// Create an empty chunked array with `1 << chunk_shift` slots per chunk.
    pub(crate) fn new(chunk_shift: u32) -> Self {
        assert!(
            chunk_shift <= 20,
            "chunk_shift ({chunk_shift}) must be <= 20"
        );
        let chunk_len = 1usize << chunk_shift;
        Self {
            chunk_shift,
            chunk_len,
            chunk_mask: chunk_len - 1,
            direct: core::array::from_fn(|_| AtomicPtr::new(ptr::null_mut())),
            overflow: AtomicPtr::new(ptr::null_mut()),
            regions: Mutex::new(RegionAccounting {
                chunks: HashMap::new(),
                l1_region: None,
                l2_regions: HashMap::new(),
            }),
            _marker: PhantomData,
        }
    }

    #[inline]
    pub(crate) fn chunk_len(&self) -> usize {
        self.chunk_len
    }

    /// Required backing byte length for one chunk, rounded up to both the host
    /// page size and the 4 KiB snapshot dirty-page granularity.
    #[inline]
    pub(crate) fn chunk_byte_len(&self) -> usize {
        let raw = self
            .chunk_len
            .checked_mul(core::mem::size_of::<T>())
            .expect("chunk byte length overflow");
        let page = host().page_size().max(crate::persist::SNAPSHOT_PAGE_SIZE);
        let min_len = raw.max(page);
        let rem = min_len % page;
        if rem == 0 {
            min_len
        } else {
            min_len
                .checked_add(page - rem)
                .expect("chunk_byte_len alignment overflow")
        }
    }

    /// Lock-free lookup of the base pointer of `chunk_idx`.
    ///
    /// Returns `null` if `chunk_idx` is absent or out of range.
    #[inline]
    pub(crate) fn chunk_ptr(&self, chunk_idx: usize) -> *mut T {
        if chunk_idx < DIRECT_CHUNKS {
            return self.direct[chunk_idx].load(Ordering::Acquire);
        }
        self.chunk_ptr_overflow(chunk_idx)
    }

    #[cold]
    fn chunk_ptr_overflow(&self, chunk_idx: usize) -> *mut T {
        if chunk_idx >= MAX_CHUNKS {
            return ptr::null_mut();
        }
        let l1 = self.overflow.load(Ordering::Acquire);
        if l1.is_null() {
            return ptr::null_mut();
        }
        let l1_idx = chunk_idx >> RADIX_SHIFT;
        let l2_idx = chunk_idx & RADIX_MASK;
        // SAFETY: `l1` was initialized and published with Release ordering and
        // remains alive until `ChunkedArray::drop`.
        let l2 = unsafe { (*l1).l2[l1_idx].load(Ordering::Acquire) };
        if l2.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: `l2` was initialized and published with Release ordering and
        // remains alive until `ChunkedArray::drop`.
        unsafe { (*l2).ptrs[l2_idx].load(Ordering::Acquire) }
    }

    /// Lock-free pointer to element `index` (returns `None` if its chunk is
    /// absent).
    #[inline]
    pub(crate) fn slot_ptr(&self, index: u32) -> Option<*mut T> {
        let idx = index as usize;
        let chunk_idx = idx >> self.chunk_shift;
        let offset = idx & self.chunk_mask;
        let base = self.chunk_ptr(chunk_idx);
        if base.is_null() {
            return None;
        }
        // SAFETY: `offset < chunk_len` and the allocated region holds at least
        // `chunk_len * size_of::<T>()` bytes.
        Some(unsafe { base.add(offset) })
    }

    /// Pointer to `(chunk_idx, slot_in_chunk)` when the caller already split
    /// the index.
    #[inline]
    pub(crate) fn slot_ptr_split(&self, chunk_idx: usize, slot_in_chunk: usize) -> Option<*mut T> {
        debug_assert!(slot_in_chunk < self.chunk_len);
        let base = self.chunk_ptr(chunk_idx);
        if base.is_null() {
            return None;
        }
        // SAFETY: `slot_in_chunk < chunk_len` and region size >= chunk_len * size_of::<T>().
        Some(unsafe { base.add(slot_in_chunk) })
    }

    /// Allocate a fresh chunk from `rvisor_kernel_core::host()` if absent,
    /// running `init_slot(slot_ptr, slot_in_chunk)` for every slot BEFORE
    /// publishing the chunk pointer.
    ///
    /// `init_slot` runs on every slot whatever the host returned. Only
    /// [`Self::ensure_zeroed_chunk`] relies on a zero-filled host region.
    pub(crate) fn ensure_chunk_with(
        &self,
        chunk_idx: usize,
        mut init_slot: impl FnMut(*mut T, usize),
    ) -> Result<*mut T, HostError> {
        self.ensure_chunk_impl(chunk_idx, Some(&mut init_slot))
    }

    /// Allocate chunk `chunk_idx` if absent with every slot all-zero bytes. When
    /// the host guarantees zero-filled regions (`Host::alloc_region_zero_filled`)
    /// no slot is written, so pages stay unfaulted until a slot in them is used.
    ///
    /// # Safety
    /// The all-zero bit pattern must be a valid `T` equal to the slot's initial
    /// value. The docs of `Plain::zeroed` / `AtomicRow::new_zeroed` do not
    /// establish that (both traits are safe to implement): row types come here
    /// only through `ensure_atomic_chunk` / `ensure_plain_chunk`.
    pub(crate) unsafe fn ensure_zeroed_chunk(&self, chunk_idx: usize) -> Result<*mut T, HostError> {
        if host().alloc_region_zero_filled() {
            return self.ensure_chunk_impl(chunk_idx, None);
        }
        self.ensure_chunk_impl(
            chunk_idx,
            Some(&mut |slot_ptr: *mut T, _| {
                // SAFETY: fresh unshared slot; all-zero bytes are a valid `T` (caller contract).
                unsafe { ptr::write_bytes(slot_ptr, 0, 1) }
            }),
        )
    }

    fn ensure_chunk_impl(
        &self,
        chunk_idx: usize,
        init_slot: Option<&mut dyn FnMut(*mut T, usize)>,
    ) -> Result<*mut T, HostError> {
        assert!(
            chunk_idx < MAX_CHUNKS,
            "chunk_idx {chunk_idx} exceeds MAX_CHUNKS ({MAX_CHUNKS})"
        );
        let existing = self.chunk_ptr(chunk_idx);
        if !existing.is_null() {
            return Ok(existing);
        }

        let mut acc = self.regions.lock().unwrap();
        let existing = self.chunk_ptr(chunk_idx);
        if !existing.is_null() {
            return Ok(existing);
        }

        let byte_len = self.chunk_byte_len();
        let required = self
            .chunk_len
            .checked_mul(core::mem::size_of::<T>())
            .expect("chunk byte length overflow");
        let region = host().alloc_region(byte_len)?;
        let guard = RegionGuard::new(region);
        assert!(
            region.base != 0,
            "Host::alloc_region returned null base address"
        );
        assert!(
            region.len >= required,
            "Host::alloc_region returned undersized region ({} < {})",
            region.len,
            required
        );
        let align = core::mem::align_of::<T>();
        assert!(
            region.base % align == 0,
            "Host::alloc_region base {:#x} not aligned to {align}",
            region.base
        );

        let base = region.base as *mut T;
        if let Some(init_slot) = init_slot {
            for i in 0..self.chunk_len {
                // SAFETY: `base` points to freshly allocated, non-null, exclusively
                // owned region memory of at least `chunk_len * size_of::<T>()`
                // bytes, aligned to `align_of::<T>()`, not yet published to any
                // reader. If `init_slot` panics, `guard` releases `region`.
                unsafe {
                    init_slot(base.add(i), i);
                }
            }
        }

        self.publish_chunk_locked(&mut acc, chunk_idx, guard, base)?;
        Ok(base)
    }

    /// Attach a page-aligned sub-slice of a shared per-chunk slab to `chunk_idx`,
    /// running `init_slot` on every slot BEFORE publishing the chunk pointer.
    pub(crate) fn attach_slab_chunk_with(
        &self,
        chunk_idx: usize,
        slab: Arc<RegionGuard>,
        byte_offset: usize,
        byte_len: usize,
        mut init_slot: impl FnMut(*mut T, usize),
    ) -> Result<*mut T, HostError> {
        self.attach_slab_chunk_impl(chunk_idx, slab, byte_offset, byte_len, Some(&mut init_slot))
    }

    /// Attach a page-aligned sub-slice of a shared per-chunk slab to `chunk_idx`
    /// with every slot all-zero bytes. When the host guarantees zero-filled
    /// regions (`Host::alloc_region_zero_filled`), no slot is written.
    ///
    /// # Safety
    /// Same contract as [`Self::ensure_zeroed_chunk`]: the all-zero bit pattern
    /// must be a valid `T` equal to the slot's initial value.
    pub(crate) unsafe fn attach_slab_zeroed_chunk(
        &self,
        chunk_idx: usize,
        slab: Arc<RegionGuard>,
        byte_offset: usize,
        byte_len: usize,
    ) -> Result<*mut T, HostError> {
        if host().alloc_region_zero_filled() {
            return self.attach_slab_chunk_impl(chunk_idx, slab, byte_offset, byte_len, None);
        }
        self.attach_slab_chunk_impl(
            chunk_idx,
            slab,
            byte_offset,
            byte_len,
            Some(&mut |slot_ptr: *mut T, _| {
                // SAFETY: fresh unshared slot; all-zero bytes are a valid `T` (caller contract).
                unsafe { ptr::write_bytes(slot_ptr, 0, 1) }
            }),
        )
    }

    fn attach_slab_chunk_impl(
        &self,
        chunk_idx: usize,
        slab: Arc<RegionGuard>,
        byte_offset: usize,
        byte_len: usize,
        init_slot: Option<&mut dyn FnMut(*mut T, usize)>,
    ) -> Result<*mut T, HostError> {
        assert!(
            chunk_idx < MAX_CHUNKS,
            "chunk_idx {chunk_idx} exceeds MAX_CHUNKS ({MAX_CHUNKS})"
        );
        let mut acc = self.regions.lock().unwrap();
        assert!(
            self.chunk_ptr(chunk_idx).is_null(),
            "cannot attach slab slice to already-present chunk {chunk_idx}"
        );

        let slab_region = slab.region();
        let required = self
            .chunk_len
            .checked_mul(core::mem::size_of::<T>())
            .expect("chunk byte length overflow");
        assert!(
            byte_offset.is_multiple_of(crate::persist::SNAPSHOT_PAGE_SIZE),
            "slab byte_offset {byte_offset} not page-aligned"
        );
        assert!(
            byte_offset
                .checked_add(byte_len)
                .is_some_and(|end| end <= slab_region.len),
            "slab slice {byte_offset}..+{byte_len} exceeds region len {}",
            slab_region.len
        );
        assert!(
            byte_len >= required,
            "slab slice len ({byte_len}) < required ({required})"
        );
        let slice_base = slab_region.base + byte_offset;
        assert!(slice_base != 0, "slab slice base is null");
        let align = core::mem::align_of::<T>();
        assert!(
            slice_base.is_multiple_of(align),
            "slab slice base {slice_base:#x} not aligned to {align}"
        );

        let base = slice_base as *mut T;
        if let Some(init_slot) = init_slot {
            for i in 0..self.chunk_len {
                // SAFETY: `base` points to freshly allocated, non-null, exclusively
                // owned sub-slice memory of at least `chunk_len * size_of::<T>()`
                // bytes, aligned to `align_of::<T>()`, not yet published.
                unsafe {
                    init_slot(base.add(i), i);
                }
            }
        }

        self.publish_chunk_backing_locked(
            &mut acc,
            chunk_idx,
            ChunkBacking::Shared {
                slab,
                byte_offset,
                byte_len,
            },
            base,
        )?;
        Ok(base)
    }

    /// Attach a read-only private (copy-on-write) base mapping from
    /// `host().map_readonly_private(source_id, offset, byte_len)` to
    /// `chunk_idx` WITHOUT touching its pages (preserving CoW sharing).
    ///
    /// # Safety
    /// The mapped bytes in `(source_id, offset, byte_len)` must already form a
    /// valid initialized `[T; chunk_len]` representation.
    pub(crate) unsafe fn attach_readonly_private_chunk(
        &self,
        chunk_idx: usize,
        source_id: u64,
        offset: u64,
    ) -> Result<HostRegion, HostError> {
        assert!(chunk_idx < MAX_CHUNKS);
        let mut acc = self.regions.lock().unwrap();
        assert!(
            self.chunk_ptr(chunk_idx).is_null(),
            "cannot attach private mapping to already-present chunk {chunk_idx}"
        );
        let byte_len = self.chunk_byte_len();
        let required = self
            .chunk_len
            .checked_mul(core::mem::size_of::<T>())
            .expect("chunk byte length overflow");
        let region = host().map_readonly_private(source_id, offset, byte_len)?;
        let guard = RegionGuard::new(region);
        assert!(
            region.base != 0,
            "Host::map_readonly_private returned null base address"
        );
        assert!(
            region.len >= required,
            "Host::map_readonly_private returned undersized region ({} < {})",
            region.len,
            required
        );
        assert!(
            region.base % core::mem::align_of::<T>() == 0,
            "Host::map_readonly_private base {:#x} not aligned to {}",
            region.base,
            core::mem::align_of::<T>()
        );
        let base = region.base as *mut T;
        self.publish_chunk_locked(&mut acc, chunk_idx, guard, base)?;
        Ok(region)
    }

    /// Stage a fresh private anonymous chunk via `host().alloc_region(...)` and
    /// run `init_slot` on every slot WITHOUT publishing it into `self`.
    pub(crate) fn stage_chunk_with(
        &self,
        chunk_idx: usize,
        mut init_slot: impl FnMut(*mut T, usize),
    ) -> Result<StagedChunk, HostError> {
        assert!(
            chunk_idx < MAX_CHUNKS,
            "chunk_idx {chunk_idx} exceeds MAX_CHUNKS ({MAX_CHUNKS})"
        );
        let byte_len = self.chunk_byte_len();
        let required = self
            .chunk_len
            .checked_mul(core::mem::size_of::<T>())
            .expect("chunk byte length overflow");
        let region = host().alloc_region(byte_len)?;
        let guard = RegionGuard::new(region);
        assert!(
            region.base != 0,
            "Host::alloc_region returned null base address"
        );
        assert!(
            region.len >= required,
            "Host::alloc_region returned undersized region ({} < {})",
            region.len,
            required
        );
        let align = core::mem::align_of::<T>();
        assert!(
            region.base % align == 0,
            "Host::alloc_region base {:#x} not aligned to {align}",
            region.base
        );

        let base = region.base as *mut T;
        for i in 0..self.chunk_len {
            // SAFETY: `base` points to freshly allocated, non-null, exclusively
            // owned region memory of at least `chunk_len * size_of::<T>()`
            // bytes, aligned to `align_of::<T>()`, not yet published to any
            // reader. If `init_slot` panics, `guard` releases `region`.
            unsafe {
                init_slot(base.add(i), i);
            }
        }
        Ok(StagedChunk { chunk_idx, guard })
    }

    /// Stage a read-only private (`MAP_PRIVATE`) base mapping from
    /// `host().map_readonly_private(source_id, offset, byte_len)` WITHOUT
    /// touching its pages and WITHOUT publishing it into `self`.
    ///
    /// # Safety
    /// The mapped bytes in `(source_id, offset, byte_len)` must already form a
    /// valid initialized `[T; chunk_len]` representation (or become valid after
    /// exclusive pre-publication overlays on the returned `StagedChunk`).
    pub(crate) unsafe fn stage_readonly_private_chunk(
        &self,
        chunk_idx: usize,
        source_id: u64,
        offset: u64,
    ) -> Result<StagedChunk, HostError> {
        assert!(
            chunk_idx < MAX_CHUNKS,
            "chunk_idx {chunk_idx} exceeds MAX_CHUNKS ({MAX_CHUNKS})"
        );
        let byte_len = self.chunk_byte_len();
        let required = self
            .chunk_len
            .checked_mul(core::mem::size_of::<T>())
            .expect("chunk byte length overflow");
        let region = host().map_readonly_private(source_id, offset, byte_len)?;
        let guard = RegionGuard::new(region);
        assert!(
            region.base != 0,
            "Host::map_readonly_private returned null base address"
        );
        assert!(
            region.len >= required,
            "Host::map_readonly_private returned undersized region ({} < {})",
            region.len,
            required
        );
        assert!(
            region.base % core::mem::align_of::<T>() == 0,
            "Host::map_readonly_private base {:#x} not aligned to {}",
            region.base,
            core::mem::align_of::<T>()
        );
        Ok(StagedChunk { chunk_idx, guard })
    }

    /// Privately allocate and initialize all overflow radix nodes (L1 + L2)
    /// needed to commit `chunk_indices` without touching `self`.
    pub(crate) fn stage_radix_for_chunks(
        &self,
        chunk_indices: &[usize],
    ) -> Result<StagedRadix, HostError> {
        let mut l1_indices: Vec<usize> = chunk_indices
            .iter()
            .copied()
            .filter(|&idx| {
                assert!(
                    idx < MAX_CHUNKS,
                    "chunk_idx {idx} exceeds MAX_CHUNKS ({MAX_CHUNKS})"
                );
                idx >= DIRECT_CHUNKS
            })
            .map(|idx| idx >> RADIX_SHIFT)
            .collect();
        l1_indices.sort_unstable();
        l1_indices.dedup();

        if l1_indices.is_empty() {
            return Ok(StagedRadix {
                l1: None,
                l2: Vec::new(),
            });
        }

        let l1_byte_len = align_up_page(core::mem::size_of::<L1Node<T>>());
        let l1_region = host().alloc_region(l1_byte_len)?;
        let l1_guard = RegionGuard::new(l1_region);
        assert!(
            l1_region.base != 0,
            "Host::alloc_region returned null base address for staged L1 node"
        );
        assert!(l1_region.len >= core::mem::size_of::<L1Node<T>>());
        assert!(l1_region.base % core::mem::align_of::<L1Node<T>>() == 0);
        let l1_ptr = l1_region.base as *mut L1Node<T>;
        // SAFETY: Exclusively owned freshly allocated non-null region.
        unsafe {
            for i in 0..RADIX_FANOUT {
                ptr::write(
                    ptr::addr_of_mut!((*l1_ptr).l2[i]),
                    AtomicPtr::new(ptr::null_mut()),
                );
            }
        }

        let l2_byte_len = align_up_page(core::mem::size_of::<L2Node<T>>());
        let mut l2_guards = Vec::with_capacity(l1_indices.len());
        for l1_idx in l1_indices {
            let l2_region = host().alloc_region(l2_byte_len)?;
            let l2_guard = RegionGuard::new(l2_region);
            assert!(
                l2_region.base != 0,
                "Host::alloc_region returned null base address for staged L2 node"
            );
            assert!(l2_region.len >= core::mem::size_of::<L2Node<T>>());
            assert!(l2_region.base % core::mem::align_of::<L2Node<T>>() == 0);
            let l2_ptr = l2_region.base as *mut L2Node<T>;
            // SAFETY: Exclusively owned freshly allocated non-null region.
            unsafe {
                for i in 0..RADIX_FANOUT {
                    ptr::write(
                        ptr::addr_of_mut!((*l2_ptr).ptrs[i]),
                        AtomicPtr::new(ptr::null_mut()),
                    );
                }
                (*l1_ptr).l2[l1_idx].store(l2_ptr, Ordering::Relaxed);
            }
            l2_guards.push((l1_idx, l2_guard));
        }

        Ok(StagedRadix {
            l1: Some(l1_guard),
            l2: l2_guards,
        })
    }

    /// Infallibly publish all privately staged chunks and overflow radix nodes
    /// into a freshly empty [`ChunkedArray<T>`].
    ///
    /// Performs ZERO `Host` calls and reserves map capacity before disarming
    /// any `RegionGuard`. Direct chunk pointers are published with `Release`;
    /// overflow chunk pointers are populated into the still-private L2 nodes
    /// before a single `Release` store publishes `self.overflow`.
    pub(crate) fn commit_staged_chunks(&self, radix: StagedRadix, chunks: Vec<StagedChunk>) {
        let mut acc = self.regions.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            acc.chunks.is_empty()
                && acc.l1_region.is_none()
                && acc.l2_regions.is_empty()
                && self.overflow.load(Ordering::Acquire).is_null(),
            "commit_staged_chunks requires a freshly empty ChunkedArray"
        );

        let l1_ptr = radix
            .l1
            .as_ref()
            .map_or(ptr::null_mut(), |g| g.region().base as *mut L1Node<T>);

        // Pre-verify all preconditions and reserve map storage BEFORE disarming
        // any RegionGuard so publication itself cannot panic or leak.
        for staged in &chunks {
            let chunk_idx = staged.chunk_idx;
            assert!(chunk_idx < MAX_CHUNKS);
            if chunk_idx >= DIRECT_CHUNKS {
                assert!(
                    !l1_ptr.is_null(),
                    "staged overflow chunk {chunk_idx} missing StagedRadix"
                );
                let l1_idx = chunk_idx >> RADIX_SHIFT;
                // SAFETY: `l1_ptr` is exclusively owned by `radix` and initialized.
                let l2_ptr = unsafe { (*l1_ptr).l2[l1_idx].load(Ordering::Relaxed) };
                assert!(
                    !l2_ptr.is_null(),
                    "staged overflow chunk {chunk_idx} missing L2 node {l1_idx}"
                );
            }
        }
        acc.chunks.reserve(chunks.len());
        acc.l2_regions.reserve(radix.l2.len());

        for staged in chunks {
            let chunk_idx = staged.chunk_idx;
            let guard = staged.into_guard();
            let base = guard.region().base as *mut T;
            let prev = acc.chunks.insert(chunk_idx, ChunkBacking::Owned(guard));
            debug_assert!(prev.is_none(), "duplicate staged chunk_idx {chunk_idx}");
            if chunk_idx < DIRECT_CHUNKS {
                self.direct[chunk_idx].store(base, Ordering::Release);
            } else {
                let l1_idx = chunk_idx >> RADIX_SHIFT;
                let l2_idx = chunk_idx & RADIX_MASK;
                // SAFETY: `l1_ptr` and `l2_ptr` are still private (not yet
                // published into `self.overflow`) and validated non-null above.
                unsafe {
                    let l2_ptr = (*l1_ptr).l2[l1_idx].load(Ordering::Relaxed);
                    (*l2_ptr).ptrs[l2_idx].store(base, Ordering::Release);
                }
            }
        }

        if let Some(l1_guard) = radix.l1 {
            for (l1_idx, l2_guard) in radix.l2 {
                acc.l2_regions.insert(l1_idx, l2_guard.disarm());
            }
            let l1_region = l1_guard.disarm();
            let l1_raw = l1_region.base as *mut L1Node<T>;
            acc.l1_region = Some(l1_region);
            self.overflow.store(l1_raw, Ordering::Release);
        }
    }

    fn publish_chunk_locked(
        &self,
        acc: &mut RegionAccounting,
        chunk_idx: usize,
        guard: RegionGuard,
        base: *mut T,
    ) -> Result<(), HostError> {
        self.publish_chunk_backing_locked(acc, chunk_idx, ChunkBacking::Owned(guard), base)
    }

    fn publish_chunk_backing_locked(
        &self,
        acc: &mut RegionAccounting,
        chunk_idx: usize,
        backing: ChunkBacking,
        base: *mut T,
    ) -> Result<(), HostError> {
        if chunk_idx < DIRECT_CHUNKS {
            acc.chunks.insert(chunk_idx, backing);
            self.direct[chunk_idx].store(base, Ordering::Release);
            return Ok(());
        }

        let l1_ptr = self.ensure_l1_locked(acc)?;
        let l1_idx = chunk_idx >> RADIX_SHIFT;
        let l2_idx = chunk_idx & RADIX_MASK;
        let l2_ptr = self.ensure_l2_locked(acc, l1_ptr, l1_idx)?;

        acc.chunks.insert(chunk_idx, backing);
        // SAFETY: `l2_ptr` is initialized and owned by `self` until drop.
        unsafe {
            (*l2_ptr).ptrs[l2_idx].store(base, Ordering::Release);
        }
        Ok(())
    }

    fn ensure_l1_locked(&self, acc: &mut RegionAccounting) -> Result<*mut L1Node<T>, HostError> {
        let cur = self.overflow.load(Ordering::Acquire);
        if !cur.is_null() {
            return Ok(cur);
        }
        let byte_len = align_up_page(core::mem::size_of::<L1Node<T>>());
        let region = host().alloc_region(byte_len)?;
        let guard = RegionGuard::new(region);
        assert!(
            region.base != 0,
            "Host::alloc_region returned null base address for L1 node"
        );
        assert!(region.len >= core::mem::size_of::<L1Node<T>>());
        assert!(region.base % core::mem::align_of::<L1Node<T>>() == 0);
        let ptr = region.base as *mut L1Node<T>;
        // SAFETY: Exclusively owned freshly allocated non-null region;
        // initialize every `AtomicPtr` slot to null before publishing.
        unsafe {
            for i in 0..RADIX_FANOUT {
                ptr::write(
                    ptr::addr_of_mut!((*ptr).l2[i]),
                    AtomicPtr::new(ptr::null_mut()),
                );
            }
        }
        acc.l1_region = Some(guard.disarm());
        self.overflow.store(ptr, Ordering::Release);
        Ok(ptr)
    }

    fn ensure_l2_locked(
        &self,
        acc: &mut RegionAccounting,
        l1: *mut L1Node<T>,
        l1_idx: usize,
    ) -> Result<*mut L2Node<T>, HostError> {
        // SAFETY: `l1` is initialized and alive until drop.
        let cur = unsafe { (*l1).l2[l1_idx].load(Ordering::Acquire) };
        if !cur.is_null() {
            return Ok(cur);
        }
        let byte_len = align_up_page(core::mem::size_of::<L2Node<T>>());
        let region = host().alloc_region(byte_len)?;
        let guard = RegionGuard::new(region);
        assert!(
            region.base != 0,
            "Host::alloc_region returned null base address for L2 node"
        );
        assert!(region.len >= core::mem::size_of::<L2Node<T>>());
        assert!(region.base % core::mem::align_of::<L2Node<T>>() == 0);
        let ptr = region.base as *mut L2Node<T>;
        // SAFETY: Exclusively owned freshly allocated non-null region;
        // initialize every `AtomicPtr` slot to null before publishing.
        unsafe {
            for i in 0..RADIX_FANOUT {
                ptr::write(
                    ptr::addr_of_mut!((*ptr).ptrs[i]),
                    AtomicPtr::new(ptr::null_mut()),
                );
            }
        }
        acc.l2_regions.insert(l1_idx, guard.disarm());
        // SAFETY: `l1` is initialized and alive until drop.
        unsafe {
            (*l1).l2[l1_idx].store(ptr, Ordering::Release);
        }
        Ok(ptr)
    }

    /// Detach `chunk_idx` from the lock-free spine and return its [`ChunkBacking`]
    /// so the caller can drop/release it to [`Host`] AFTER quiescence.
    pub(crate) fn detach_chunk(&self, chunk_idx: usize) -> Option<ChunkBacking> {
        let mut acc = self.regions.lock().unwrap();
        let backing = acc.chunks.remove(&chunk_idx)?;
        if chunk_idx < DIRECT_CHUNKS {
            self.direct[chunk_idx].store(ptr::null_mut(), Ordering::Release);
        } else {
            let l1 = self.overflow.load(Ordering::Acquire);
            if !l1.is_null() {
                let l1_idx = chunk_idx >> RADIX_SHIFT;
                let l2_idx = chunk_idx & RADIX_MASK;
                // SAFETY: `l1` and `l2` stay alive until drop.
                unsafe {
                    let l2 = (*l1).l2[l1_idx].load(Ordering::Acquire);
                    if !l2.is_null() {
                        (*l2).ptrs[l2_idx].store(ptr::null_mut(), Ordering::Release);
                    }
                }
            }
        }
        Some(backing)
    }

    /// Return the [`HostRegion`] backing `chunk_idx`, if currently present.
    pub(crate) fn chunk_region(&self, chunk_idx: usize) -> Option<HostRegion> {
        self.regions
            .lock()
            .unwrap()
            .chunks
            .get(&chunk_idx)
            .map(ChunkBacking::region)
    }

    /// Return the [`HostRegion`] slice and its starting 4 KiB page offset
    /// inside the underlying host region, if currently present.
    pub(crate) fn chunk_region_with_offset(&self, chunk_idx: usize) -> Option<(HostRegion, usize)> {
        self.regions
            .lock()
            .unwrap()
            .chunks
            .get(&chunk_idx)
            .map(|b| (b.region(), b.page_offset_in_region()))
    }

    /// Total bytes currently held from [`Host`] (data chunks + radix nodes).
    pub(crate) fn allocated_bytes(&self) -> usize {
        let acc = self.regions.lock().unwrap();
        let data: usize = acc.chunks.values().map(ChunkBacking::byte_len).sum();
        let l1 = acc.l1_region.map_or(0, |r| r.len);
        let l2: usize = acc.l2_regions.values().map(|r| r.len).sum();
        data + l1 + l2
    }

    /// Number of data chunks currently present.
    pub(crate) fn present_chunk_count(&self) -> usize {
        self.regions.lock().unwrap().chunks.len()
    }

    /// Sorted list of chunk indices currently present in this array.
    pub(crate) fn present_chunk_indices(&self) -> Vec<usize> {
        let acc = self.regions.lock().unwrap();
        let mut indices: Vec<usize> = acc.chunks.keys().copied().collect();
        indices.sort_unstable();
        indices
    }

    /// Detach and release every data chunk AND overflow radix L1/L2 node
    /// currently attached to this array.
    ///
    /// Used exclusively to roll back a failed restore on a fresh, unshared
    /// table (or a failed column registration before publication), leaving
    /// `allocated_bytes() == 0`.
    pub(crate) fn clear_all_chunks_for_rollback(&self) {
        let mut acc = self.regions.lock().unwrap_or_else(|e| e.into_inner());
        self.regions.clear_poison();
        for slot in &self.direct {
            slot.store(ptr::null_mut(), Ordering::Release);
        }
        self.overflow.store(ptr::null_mut(), Ordering::Release);
        acc.chunks.clear();
        if let Some(h) = rvisor_kernel_core::try_host() {
            for (_, region) in acc.l2_regions.drain() {
                let _ = h.release_region(region.id);
            }
            if let Some(region) = acc.l1_region.take() {
                let _ = h.release_region(region.id);
            }
        } else {
            acc.l2_regions.clear();
            acc.l1_region = None;
        }
    }
}

impl<A: AtomicRow> ChunkedArray<A> {
    /// Allocate chunk `chunk_idx` if absent with every slot `A::new_zeroed()`.
    pub(crate) fn ensure_atomic_chunk(&self, chunk_idx: usize) -> Result<*mut A, HostError> {
        if is_atomic_zero_fill_init::<A>() {
            // SAFETY: the crate certifies all-zero bytes as `A::new_zeroed()`.
            return unsafe { self.ensure_zeroed_chunk(chunk_idx) };
        }
        self.ensure_chunk_with(chunk_idx, |slot_ptr, _| {
            // SAFETY: fresh unshared region slot.
            unsafe { ptr::write(slot_ptr, A::new_zeroed()) }
        })
    }

    /// Attach a shared-slab sub-slice for `chunk_idx` with every slot `A::new_zeroed()`.
    pub(crate) fn attach_slab_atomic_chunk(
        &self,
        chunk_idx: usize,
        slab: Arc<RegionGuard>,
        byte_offset: usize,
        byte_len: usize,
    ) -> Result<*mut A, HostError> {
        if is_atomic_zero_fill_init::<A>() {
            // SAFETY: the crate certifies all-zero bytes as `A::new_zeroed()`.
            return unsafe {
                self.attach_slab_zeroed_chunk(chunk_idx, slab, byte_offset, byte_len)
            };
        }
        self.attach_slab_chunk_with(chunk_idx, slab, byte_offset, byte_len, |slot_ptr, _| {
            // SAFETY: fresh unshared region slot.
            unsafe { ptr::write(slot_ptr, A::new_zeroed()) }
        })
    }
}

impl<T: Plain> ChunkedArray<UnsafeCell<T>> {
    /// Allocate chunk `chunk_idx` if absent with every slot `T::zeroed()`.
    pub(crate) fn ensure_plain_chunk(
        &self,
        chunk_idx: usize,
    ) -> Result<*mut UnsafeCell<T>, HostError> {
        if is_plain_zero_fill_init::<T>() {
            // SAFETY: the crate certifies all-zero bytes as `T::zeroed()`, and
            // `UnsafeCell<T>` has the layout of `T`.
            return unsafe { self.ensure_zeroed_chunk(chunk_idx) };
        }
        self.ensure_chunk_with(chunk_idx, |slot_ptr, _| {
            // SAFETY: fresh unshared region slot.
            unsafe { ptr::write(slot_ptr, UnsafeCell::new(T::zeroed())) }
        })
    }

    /// Attach a shared-slab sub-slice for `chunk_idx` with every slot `T::zeroed()`.
    pub(crate) fn attach_slab_plain_chunk(
        &self,
        chunk_idx: usize,
        slab: Arc<RegionGuard>,
        byte_offset: usize,
        byte_len: usize,
    ) -> Result<*mut UnsafeCell<T>, HostError> {
        if is_plain_zero_fill_init::<T>() {
            // SAFETY: the crate certifies all-zero bytes as `T::zeroed()`, and
            // `UnsafeCell<T>` has the layout of `T`.
            return unsafe {
                self.attach_slab_zeroed_chunk(chunk_idx, slab, byte_offset, byte_len)
            };
        }
        self.attach_slab_chunk_with(chunk_idx, slab, byte_offset, byte_len, |slot_ptr, _| {
            // SAFETY: fresh unshared region slot.
            unsafe { ptr::write(slot_ptr, UnsafeCell::new(T::zeroed())) }
        })
    }
}

impl<T> Drop for ChunkedArray<T> {
    fn drop(&mut self) {
        let acc = self.regions.get_mut().unwrap_or_else(|e| e.into_inner());
        // Dropping `ChunkBacking` releases owned regions and decrements shared
        // slab refcounts (releasing the slab once its last reference drops).
        acc.chunks.clear();
        // Skip host calls only if no Host was ever installed (defensive);
        // normally every allocated region is cleanly returned to `Host`.
        let Some(h) = rvisor_kernel_core::try_host() else {
            return;
        };
        for (_, region) in acc.l2_regions.drain() {
            let _ = h.release_region(region.id);
        }
        if let Some(region) = acc.l1_region.take() {
            let _ = h.release_region(region.id);
        }
    }
}

#[inline]
fn align_up_page(len: usize) -> usize {
    let page = host().page_size().max(1);
    let min_len = len.max(page);
    let rem = min_len % page;
    if rem == 0 {
        min_len
    } else {
        min_len
            .checked_add(page - rem)
            .expect("align_up_page overflow")
    }
}

/// Sparse radix-chunked array for sparse index spaces such as file descriptor
/// tables (so `dup2(fd, 1_000_000)` allocates only the touched leaf chunk and
/// its single L2 radix page, never the empty range in between).
///
/// Built directly on [`ChunkedArray<A>`] where `A: AtomicRow`, giving
/// lock-free wait-free lookups and strictly `Host`-backed storage.
pub struct SparseRadixArray<A: crate::plain::AtomicRow> {
    inner: ChunkedArray<A>,
}

impl<A: crate::plain::AtomicRow> SparseRadixArray<A> {
    /// Create a sparse radix array with `1 << chunk_shift` slots per leaf chunk
    /// (default recommended: `chunk_shift = 9` -> `512` `AtomicHandle`s = 1 exact
    /// 4 KiB page, covering up to `33,554,432` sparse indices).
    pub fn new(chunk_shift: u32) -> Self {
        Self {
            inner: ChunkedArray::new(chunk_shift),
        }
    }

    /// Lock-free read of slot `index`. Returns `None` if the leaf chunk for
    /// `index` has never been allocated.
    #[inline]
    pub fn get(&self, index: u32) -> Option<&A> {
        let ptr = self.inner.slot_ptr(index)?;
        // SAFETY: Every slot in a published chunk held a valid `A`
        // (`ensure_atomic_chunk`) before Release publication, and chunks remain valid
        // until `SparseRadixArray::drop` (or post-quiescence detach).
        Some(unsafe { &*ptr })
    }

    /// Ensure the leaf chunk containing `index` is allocated via [`Host`] and
    /// return `&A` for atomic updates.
    pub fn get_or_alloc(&self, index: u32) -> Result<&A, HostError> {
        let idx = index as usize;
        let chunk_idx = idx >> self.inner.chunk_shift;
        let offset = idx & self.inner.chunk_mask;
        let base = self.inner.ensure_atomic_chunk(chunk_idx)?;
        // SAFETY: `offset < chunk_len` and chunk is initialized and published.
        Ok(unsafe { &*base.add(offset) })
    }

    /// Number of leaf chunks currently allocated.
    pub fn allocated_chunks(&self) -> usize {
        self.inner.present_chunk_count()
    }

    /// Total bytes currently held from [`Host`] (leaf chunks + radix nodes).
    pub fn allocated_bytes(&self) -> usize {
        self.inner.allocated_bytes()
    }

    /// Slots per leaf chunk.
    #[inline]
    pub fn chunk_len(&self) -> usize {
        self.inner.chunk_len()
    }
}
