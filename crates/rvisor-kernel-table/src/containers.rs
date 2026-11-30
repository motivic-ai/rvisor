//! Table-backed containers (zero heap collections inside kernel objects):
//!
//! 1. **Intrusive doubly-linked list** ([`ListLinks`], [`ListHead`]) working
//!    with both own-table [`GuardedColumn`] and container-owned
//!    [`ContainerGuardedColumn`].
//! 2. **Lock-free per-directory atomic-cell hash map** ([`AtomicCellSlab`],
//!    [`AtomicCellMap`]) backed strictly by [`rvisor_kernel_core::Host`] slabs
//!    with quiescence-reclaimed resize.
//! 3. **Per-filesystem fixed-row RCU chained hash table**
//!    ([`ChainedHashTable`]) with bucket array allocated via [`Host`] and chain
//!    links stored in an [`AtomicColumn`].
//! 4. **Table-backed per-thread deferred-work list** ([`DeferredPool`],
//!    [`DeferredList`]) that queues work under lock guards and drains only once
//!    no guard is held (`held_lock_count() == 0`).

use core::marker::PhantomData;
use core::ptr;
use core::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rvisor_kernel_core::{HostError, HostRegion, LockLevel, ObjectKind, host};

use crate::column::{
    AtomicColumn, ContainerGuardedColumn, GuardedColumn, OwnerColumn, RowWriteGuard,
};
use crate::handle::{AtomicHandle, Handle};
use crate::lock::{ReadLockToken, ShardedLock, WriteLockToken, held_lock_count};
use crate::plain::{DirectMapSafe, Plain, sealed};
use crate::quiescence::{OnlinePin, QuiescenceDomain, RegisteredThread};
use crate::table::{Table, TableConfig};

// ===========================================================================
// 1. Table-backed Intrusive Doubly-Linked List
// ===========================================================================

crate::define_plain! {
    /// Intrusive doubly-linked list links stored in a column of `Table<K>`.
    /// Exactly 16 bytes, zero padding.
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct ListLinks<K: ObjectKind> {
        pub prev: Handle<K>,
        pub next: Handle<K>,
    }
}

impl<K: ObjectKind> sealed::Sealed for ListLinks<K> {}
impl<K: ObjectKind> DirectMapSafe for ListLinks<K> {}

impl<K: ObjectKind> ListLinks<K> {
    #[inline]
    pub const fn unlinked() -> Self {
        Self {
            prev: Handle::INVALID,
            next: Handle::INVALID,
        }
    }
}

crate::define_plain! {
    /// Intrusive doubly-linked list head (`24` bytes, zero padding) embeddable
    /// inside any `Plain` column row (e.g., a directory or wait-queue row).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct ListHead<K: ObjectKind> {
        pub head: Handle<K>,
        pub tail: Handle<K>,
        pub len: u32,
        pub _pad: u32,
    }
}

impl<K: ObjectKind> sealed::Sealed for ListHead<K> {}
impl<K: ObjectKind> DirectMapSafe for ListHead<K> {}

impl<K: ObjectKind> ListHead<K> {
    #[inline]
    pub const fn empty() -> Self {
        Self {
            head: Handle::INVALID,
            tail: Handle::INVALID,
            len: 0,
            _pad: 0,
        }
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub const fn len(&self) -> u32 {
        self.len
    }

    /// Push `item` onto the back of the list when links live in a table-wide
    /// [`GuardedColumn`] (e.g., guarded by a [`GlobalLock`](crate::GlobalLock)).
    pub fn push_back<G: WriteLockToken>(
        &mut self,
        guard: &mut G,
        table: &Table<K>,
        links: &GuardedColumn<K, ListLinks<K>>,
        item: Handle<K>,
    ) {
        let old_tail = self.tail;
        {
            let node = links
                .write_with(guard, table, item)
                .expect("push_back on stale handle");
            node.prev = old_tail;
            node.next = Handle::INVALID;
        }
        if old_tail.is_valid() {
            let tail_node = links
                .write_with(guard, table, old_tail)
                .expect("list tail handle stale");
            tail_node.next = item;
        } else {
            self.head = item;
        }
        self.tail = item;
        self.len += 1;
    }

    /// Push `item` onto the front of the list under a table-wide write guard.
    pub fn push_front<G: WriteLockToken>(
        &mut self,
        guard: &mut G,
        table: &Table<K>,
        links: &GuardedColumn<K, ListLinks<K>>,
        item: Handle<K>,
    ) {
        let old_head = self.head;
        {
            let node = links
                .write_with(guard, table, item)
                .expect("push_front on stale handle");
            node.prev = Handle::INVALID;
            node.next = old_head;
        }
        if old_head.is_valid() {
            let head_node = links
                .write_with(guard, table, old_head)
                .expect("list head handle stale");
            head_node.prev = item;
        } else {
            self.tail = item;
        }
        self.head = item;
        self.len += 1;
    }

    /// Pop the front handle from the list under a table-wide write guard.
    pub fn pop_front<G: WriteLockToken>(
        &mut self,
        guard: &mut G,
        table: &Table<K>,
        links: &GuardedColumn<K, ListLinks<K>>,
    ) -> Option<Handle<K>> {
        if !self.head.is_valid() {
            return None;
        }
        let item = self.head;
        self.remove(guard, table, links, item);
        Some(item)
    }

    /// Unlink `item` from anywhere in the list under a table-wide write guard.
    pub fn remove<G: WriteLockToken>(
        &mut self,
        guard: &mut G,
        table: &Table<K>,
        links: &GuardedColumn<K, ListLinks<K>>,
        item: Handle<K>,
    ) {
        let (prev, next) = {
            let node = links
                .write_with(guard, table, item)
                .expect("remove on stale handle");
            let pair = (node.prev, node.next);
            node.prev = Handle::INVALID;
            node.next = Handle::INVALID;
            pair
        };

        if prev.is_valid() {
            let p = links
                .write_with(guard, table, prev)
                .expect("list prev handle stale");
            p.next = next;
        } else {
            self.head = next;
        }

        if next.is_valid() {
            let n = links
                .write_with(guard, table, next)
                .expect("list next handle stale");
            n.prev = prev;
        } else {
            self.tail = prev;
        }

        self.len = self.len.saturating_sub(1);
    }

    /// Visit every handle in the list from head to tail under a shared or
    /// exclusive guard.
    pub fn for_each<G: ReadLockToken>(
        &self,
        guard: &G,
        table: &Table<K>,
        links: &GuardedColumn<K, ListLinks<K>>,
        mut f: impl FnMut(Handle<K>),
    ) {
        let mut cur = self.head;
        while cur.is_valid() {
            let next = links
                .read_with(guard, table, cur)
                .map_or(Handle::INVALID, |l| l.next);
            f(cur);
            cur = next;
        }
    }

    /// Push `item` onto the back of a **container-guarded** intrusive list
    /// (Guard Form 2, e.g. linking a `WaitEntry` into a `WaitQueue`).
    ///
    /// Attaches ownership in `owner_col` to `container_guard.handle()` and
    /// verifies owner matching on every link update.
    pub fn push_back_container<C: ObjectKind>(
        &mut self,
        container_guard: &mut RowWriteGuard<'_, C>,
        owner_col: &OwnerColumn<K, C>,
        table: &Table<K>,
        links: &ContainerGuardedColumn<C, K, ListLinks<K>>,
        item: Handle<K>,
    ) {
        owner_col
            .attach(container_guard, table, item)
            .expect("item already owned by another container");
        let old_tail = self.tail;
        {
            let node = links.write(container_guard, owner_col, table, item);
            node.prev = old_tail;
            node.next = Handle::INVALID;
        }
        if old_tail.is_valid() {
            let tail_node = links.write(container_guard, owner_col, table, old_tail);
            tail_node.next = item;
        } else {
            self.head = item;
        }
        self.tail = item;
        self.len += 1;
    }

    /// Pop the front item from a **container-guarded** intrusive list and
    /// detach its ownership in `owner_col`.
    pub fn pop_front_container<C: ObjectKind>(
        &mut self,
        container_guard: &mut RowWriteGuard<'_, C>,
        owner_col: &OwnerColumn<K, C>,
        table: &Table<K>,
        links: &ContainerGuardedColumn<C, K, ListLinks<K>>,
    ) -> Option<Handle<K>> {
        if !self.head.is_valid() {
            return None;
        }
        let item = self.head;
        self.remove_container(container_guard, owner_col, table, links, item);
        Some(item)
    }

    /// Unlink `item` from a **container-guarded** intrusive list and detach its
    /// ownership in `owner_col`.
    pub fn remove_container<C: ObjectKind>(
        &mut self,
        container_guard: &mut RowWriteGuard<'_, C>,
        owner_col: &OwnerColumn<K, C>,
        table: &Table<K>,
        links: &ContainerGuardedColumn<C, K, ListLinks<K>>,
        item: Handle<K>,
    ) {
        let (prev, next) = {
            let node = links.write(container_guard, owner_col, table, item);
            let pair = (node.prev, node.next);
            node.prev = Handle::INVALID;
            node.next = Handle::INVALID;
            pair
        };

        if prev.is_valid() {
            let p = links.write(container_guard, owner_col, table, prev);
            p.next = next;
        } else {
            self.head = next;
        }

        if next.is_valid() {
            let n = links.write(container_guard, owner_col, table, next);
            n.prev = prev;
        } else {
            self.tail = prev;
        }

        owner_col
            .detach(container_guard, table, item)
            .expect("item owner mismatch during remove_container");
        self.len = self.len.saturating_sub(1);
    }
}

// ===========================================================================
// 2. Lock-Free Atomic-Cell Hash Map (Candidate A: per-directory index)
// ===========================================================================

const TOMBSTONE_RAW: u64 = u64::MAX;

/// Single 16-byte atomic bucket slot (`hash` written once before `handle`
/// transitions `0 -> live_handle -> TOMBSTONE`).
#[repr(C)]
struct AtomicCellSlot {
    hash: AtomicU64,
    handle: AtomicU64,
}

const _: () = {
    assert!(core::mem::size_of::<AtomicCellSlot>() == 16);
    assert!(core::mem::align_of::<AtomicCellSlot>() == 8);
};

#[repr(C)]
struct BucketBlockHeader {
    capacity: usize,
    mask: usize,
    slots_ptr: *mut AtomicCellSlot,
    /// Size class index (`0 => 8 slots`, `1 => 16`, ...) for slab return.
    size_class: u8,
    /// `Some(region)` if this large block was allocated as a dedicated HostRegion.
    dedicated_region: Option<HostRegion>,
}

const MIN_BUCKET_SHIFT: u32 = 3; // 8 slots = 128 bytes
const MAX_SLAB_CLASS: usize = 10; // up to 4096 slots = 64 KiB in slab
const SLAB_REGION_BYTES: usize = 64 * 1024;

struct SlabState {
    regions: Vec<HostRegion>,
    free_blocks: [Vec<*mut BucketBlockHeader>; MAX_SLAB_CLASS],
    limbo: Vec<(u64, *mut BucketBlockHeader)>,
    allocated_bytes: usize,
}

// SAFETY: Raw pointers inside `SlabState` point into `HostRegion`s owned by
// `AtomicCellSlab` and `Box`-allocated headers retired only after quiescence.
unsafe impl Send for SlabState {}

/// `Host`-backed slab allocator for [`AtomicCellMap`] bucket arrays.
///
/// All bucket slot memory comes strictly from `rvisor_kernel_core::host()`
/// (Rule H1). Resized bucket arrays are retired via [`QuiescenceDomain`] so
/// concurrent lock-free readers never observe freed or overwritten buckets.
pub struct AtomicCellSlab {
    quiescence: Arc<QuiescenceDomain>,
    state: Mutex<SlabState>,
}

impl AtomicCellSlab {
    pub fn new(quiescence: Arc<QuiescenceDomain>) -> Arc<Self> {
        Arc::new(Self {
            quiescence,
            state: Mutex::new(SlabState {
                regions: Vec::new(),
                free_blocks: core::array::from_fn(|_| Vec::new()),
                limbo: Vec::new(),
                allocated_bytes: 0,
            }),
        })
    }

    fn alloc_block(&self, capacity: usize) -> Result<*mut BucketBlockHeader, HostError> {
        assert!(capacity.is_power_of_two() && capacity >= (1 << MIN_BUCKET_SHIFT));
        let shift = capacity.trailing_zeros();
        let class = (shift - MIN_BUCKET_SHIFT) as usize;

        let mut st = self.state.lock().unwrap();
        self.reclaim_limbo_locked(&mut st);

        if class < MAX_SLAB_CLASS {
            if let Some(hdr) = st.free_blocks[class].pop() {
                // Reset slots cleanly before publishing.
                // SAFETY: Block passed quiescence before returning to free list.
                unsafe {
                    let slots = (*hdr).slots_ptr;
                    for i in 0..capacity {
                        (*slots.add(i)).hash.store(0, Ordering::Relaxed);
                        (*slots.add(i)).handle.store(0, Ordering::Relaxed);
                    }
                }
                return Ok(hdr);
            }

            // Carve a fresh 64 KiB `HostRegion` into blocks of this size class.
            let block_bytes = capacity * core::mem::size_of::<AtomicCellSlot>();
            let region_bytes = SLAB_REGION_BYTES.max(block_bytes);
            let region = host().alloc_region(region_bytes)?;
            st.allocated_bytes += region.len;
            st.regions.push(region);

            let zero_filled = host().alloc_region_zero_filled();
            let count = region.len / block_bytes;
            let base = region.base as *mut u8;
            for i in (1..count).rev() {
                // SAFETY: `i * block_bytes + block_bytes <= region.len` and 16B aligned.
                let slots_ptr = unsafe { base.add(i * block_bytes) as *mut AtomicCellSlot };
                if !zero_filled {
                    // SAFETY: Newly allocated region memory.
                    unsafe {
                        for s in 0..capacity {
                            ptr::write(
                                slots_ptr.add(s),
                                AtomicCellSlot {
                                    hash: AtomicU64::new(0),
                                    handle: AtomicU64::new(0),
                                },
                            );
                        }
                    }
                }
                let hdr = Box::into_raw(Box::new(BucketBlockHeader {
                    capacity,
                    mask: capacity - 1,
                    slots_ptr,
                    size_class: class as u8,
                    dedicated_region: None,
                }));
                st.free_blocks[class].push(hdr);
            }

            let first_slots = base as *mut AtomicCellSlot;
            if !zero_filled {
                // SAFETY: Newly allocated region memory.
                unsafe {
                    for s in 0..capacity {
                        ptr::write(
                            first_slots.add(s),
                            AtomicCellSlot {
                                hash: AtomicU64::new(0),
                                handle: AtomicU64::new(0),
                            },
                        );
                    }
                }
            }
            let first_hdr = Box::into_raw(Box::new(BucketBlockHeader {
                capacity,
                mask: capacity - 1,
                slots_ptr: first_slots,
                size_class: class as u8,
                dedicated_region: None,
            }));
            Ok(first_hdr)
        } else {
            // Large dedicated HostRegion allocation.
            let byte_len = align_up_page(capacity * core::mem::size_of::<AtomicCellSlot>());
            let region = host().alloc_region(byte_len)?;
            st.allocated_bytes += region.len;
            let slots_ptr = region.base as *mut AtomicCellSlot;
            if !host().alloc_region_zero_filled() {
                // SAFETY: Fresh region memory of at least `capacity * 16` bytes.
                unsafe {
                    for s in 0..capacity {
                        ptr::write(
                            slots_ptr.add(s),
                            AtomicCellSlot {
                                hash: AtomicU64::new(0),
                                handle: AtomicU64::new(0),
                            },
                        );
                    }
                }
            }
            Ok(Box::into_raw(Box::new(BucketBlockHeader {
                capacity,
                mask: capacity - 1,
                slots_ptr,
                size_class: u8::MAX,
                dedicated_region: Some(region),
            })))
        }
    }

    fn retire_block(&self, hdr: *mut BucketBlockHeader) {
        if hdr.is_null() {
            return;
        }
        let retire_epoch = self.quiescence.capture_retire_epoch();
        let mut st = self.state.lock().unwrap();
        st.limbo.push((retire_epoch, hdr));
        self.reclaim_limbo_locked(&mut st);
    }

    fn reclaim_limbo_locked(&self, st: &mut SlabState) {
        let safe = self.quiescence.safe_epoch();
        let mut i = 0;
        while i < st.limbo.len() {
            if st.limbo[i].0 <= safe {
                let (_, hdr) = st.limbo.swap_remove(i);
                // SAFETY: `hdr` passed quiescence; no reader holds it.
                let class = unsafe { (*hdr).size_class as usize };
                if class < MAX_SLAB_CLASS {
                    st.free_blocks[class].push(hdr);
                } else {
                    // SAFETY: Dedicated allocation created by `Box::into_raw`.
                    let boxed = unsafe { Box::from_raw(hdr) };
                    if let Some(reg) = boxed.dedicated_region {
                        st.allocated_bytes = st.allocated_bytes.saturating_sub(reg.len);
                        let _ = host().release_region(reg.id);
                    }
                }
            } else {
                i += 1;
            }
        }
    }

    /// Reclaim any quiescent retired bucket arrays back to the slab free lists.
    pub fn poll_reclaim(&self) {
        let _ = self.quiescence.try_advance();
        let mut st = self.state.lock().unwrap();
        self.reclaim_limbo_locked(&mut st);
    }

    /// Total `Host` bytes currently held by this slab.
    pub fn allocated_bytes(&self) -> usize {
        self.state.lock().unwrap().allocated_bytes
    }
}

impl Drop for AtomicCellSlab {
    fn drop(&mut self) {
        let h = rvisor_kernel_core::try_host();
        let st = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        for (_, hdr) in st.limbo.drain(..) {
            // SAFETY: Slab is being dropped exclusively.
            let boxed = unsafe { Box::from_raw(hdr) };
            if let (Some(host_ref), Some(reg)) = (h, boxed.dedicated_region) {
                let _ = host_ref.release_region(reg.id);
            }
        }
        for free in &mut st.free_blocks {
            for hdr in free.drain(..) {
                // SAFETY: Created by `Box::into_raw`.
                unsafe {
                    drop(Box::from_raw(hdr));
                }
            }
        }
        if let Some(host_ref) = h {
            for reg in st.regions.drain(..) {
                let _ = host_ref.release_region(reg.id);
            }
        }
    }
}

/// Lock-free readable, table-backed atomic-cell hash map (Candidate A for
/// per-directory child lookup).
///
/// - **Reads (`lookup`)** are wait-free and lock-free under an [`OnlinePin`],
///   performing zero writes to shared cache lines.
/// - **Writes (`insert`, `remove`)** are externally serialized (e.g., by the
///   owning directory's row write lock).
/// - Slots inside each bucket array transition monotonically
///   `EMPTY -> LIVE -> TOMBSTONE`, and resize swaps the atomic block pointer
///   (`Release`) while retiring the old array via [`QuiescenceDomain`].
pub struct AtomicCellMap<K: ObjectKind> {
    slab: Arc<AtomicCellSlab>,
    current: AtomicPtr<BucketBlockHeader>,
    /// Writer-only counts (mutated only under the external directory write lock).
    meta: Mutex<AtomicCellMapMeta>,
    _kind: PhantomData<fn() -> K>,
}

struct AtomicCellMapMeta {
    live: usize,
    used: usize, // live + tombstones
}

// SAFETY: `current` points to a slab-owned `BucketBlockHeader` retired only
// after quiescence; `meta` is mutex-protected.
unsafe impl<K: ObjectKind> Send for AtomicCellMap<K> {}
unsafe impl<K: ObjectKind> Sync for AtomicCellMap<K> {}

impl<K: ObjectKind> AtomicCellMap<K> {
    /// Create a new [`AtomicCellMap`] with initial capacity `initial_cap`
    /// (rounded up to a power of two >= 8).
    pub fn new(slab: Arc<AtomicCellSlab>, initial_cap: usize) -> Result<Self, HostError> {
        let cap = initial_cap.max(1 << MIN_BUCKET_SHIFT).next_power_of_two();
        let block = slab.alloc_block(cap)?;
        Ok(Self {
            slab,
            current: AtomicPtr::new(block),
            meta: Mutex::new(AtomicCellMapMeta { live: 0, used: 0 }),
            _kind: PhantomData,
        })
    }

    /// Lock-free lookup by 64-bit `key_hash` and key-equality predicate
    /// `matches(handle)`.
    #[inline]
    pub fn lookup(
        &self,
        _pin: &OnlinePin<'_>,
        key_hash: u64,
        mut matches: impl FnMut(Handle<K>) -> bool,
    ) -> Option<Handle<K>> {
        let block = self.current.load(Ordering::Acquire);
        if block.is_null() {
            return None;
        }
        // SAFETY: `block` is live until retired + quiescence, and `_pin` keeps
        // the caller online throughout this lookup.
        let (mask, slots) = unsafe { ((*block).mask, (*block).slots_ptr) };
        let mut idx = (key_hash as usize) & mask;
        loop {
            // SAFETY: `idx <= mask < capacity`.
            let slot = unsafe { &*slots.add(idx) };
            let raw = slot.handle.load(Ordering::Acquire);
            if raw == 0 {
                return None;
            }
            if raw != TOMBSTONE_RAW && slot.hash.load(Ordering::Relaxed) == key_hash {
                let h = Handle::from_u64(raw);
                if matches(h) {
                    return Some(h);
                }
            }
            idx = (idx + 1) & mask;
        }
    }

    /// Insert `(key_hash, handle)` (or replace an existing matching key if
    /// `matches(existing)` returns `true`). Returns the replaced handle if any.
    ///
    /// Caller must serialize concurrent writers to this map (e.g., hold the
    /// directory's write guard).
    pub fn insert(
        &self,
        key_hash: u64,
        handle: Handle<K>,
        mut matches: impl FnMut(Handle<K>) -> bool,
    ) -> Result<Option<Handle<K>>, HostError> {
        debug_assert!(handle.is_valid());
        let mut meta = self.meta.lock().unwrap();
        let mut block = self.current.load(Ordering::Relaxed);
        // SAFETY: Writers are serialized by `meta` lock.
        let cap = unsafe { (*block).capacity };
        if (meta.used + 1) * 10 >= cap * 6 {
            let new_cap = if meta.live * 10 >= cap * 4 {
                cap * 2
            } else {
                cap // compact tombstones in same capacity
            };
            block = self.rehash_locked(block, new_cap)?;
            meta.used = meta.live;
        }

        // SAFETY: `block` is current and exclusively written under `meta`.
        let (mask, slots) = unsafe { ((*block).mask, (*block).slots_ptr) };
        let mut idx = (key_hash as usize) & mask;
        loop {
            // SAFETY: `idx <= mask < capacity`.
            let slot = unsafe { &*slots.add(idx) };
            let raw = slot.handle.load(Ordering::Relaxed);
            if raw == 0 {
                slot.hash.store(key_hash, Ordering::Relaxed);
                slot.handle.store(handle.to_u64(), Ordering::Release);
                meta.live += 1;
                meta.used += 1;
                return Ok(None);
            }
            if raw != TOMBSTONE_RAW && slot.hash.load(Ordering::Relaxed) == key_hash {
                let existing = Handle::from_u64(raw);
                if matches(existing) {
                    slot.handle.store(handle.to_u64(), Ordering::Release);
                    return Ok(Some(existing));
                }
            }
            idx = (idx + 1) & mask;
        }
    }

    /// Remove the entry matching `(key_hash, matches)`, marking its slot with a
    /// tombstone. Returns the removed handle, if present.
    pub fn remove(
        &self,
        key_hash: u64,
        mut matches: impl FnMut(Handle<K>) -> bool,
    ) -> Option<Handle<K>> {
        let mut meta = self.meta.lock().unwrap();
        let block = self.current.load(Ordering::Relaxed);
        if block.is_null() {
            return None;
        }
        // SAFETY: Serialized by `meta`.
        let (mask, slots) = unsafe { ((*block).mask, (*block).slots_ptr) };
        let mut idx = (key_hash as usize) & mask;
        loop {
            // SAFETY: `idx <= mask < capacity`.
            let slot = unsafe { &*slots.add(idx) };
            let raw = slot.handle.load(Ordering::Relaxed);
            if raw == 0 {
                return None;
            }
            if raw != TOMBSTONE_RAW && slot.hash.load(Ordering::Relaxed) == key_hash {
                let existing = Handle::from_u64(raw);
                if matches(existing) {
                    slot.handle.store(TOMBSTONE_RAW, Ordering::Release);
                    meta.live = meta.live.saturating_sub(1);
                    return Some(existing);
                }
            }
            idx = (idx + 1) & mask;
        }
    }

    /// Number of currently live entries in this map.
    pub fn len(&self) -> usize {
        self.meta.lock().unwrap().live
    }

    /// Returns `true` if the map has zero live entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn rehash_locked(
        &self,
        old_block: *mut BucketBlockHeader,
        new_cap: usize,
    ) -> Result<*mut BucketBlockHeader, HostError> {
        let new_block = self.slab.alloc_block(new_cap)?;
        // SAFETY: Both `old_block` (current) and `new_block` (unshared) are valid.
        unsafe {
            let old_cap = (*old_block).capacity;
            let old_slots = (*old_block).slots_ptr;
            let new_mask = (*new_block).mask;
            let new_slots = (*new_block).slots_ptr;

            for i in 0..old_cap {
                let raw = (*old_slots.add(i)).handle.load(Ordering::Relaxed);
                if raw != 0 && raw != TOMBSTONE_RAW {
                    let h = (*old_slots.add(i)).hash.load(Ordering::Relaxed);
                    let mut dst = (h as usize) & new_mask;
                    while (*new_slots.add(dst)).handle.load(Ordering::Relaxed) != 0 {
                        dst = (dst + 1) & new_mask;
                    }
                    (*new_slots.add(dst)).hash.store(h, Ordering::Relaxed);
                    (*new_slots.add(dst)).handle.store(raw, Ordering::Relaxed);
                }
            }
        }
        self.current.store(new_block, Ordering::Release);
        self.slab.retire_block(old_block);
        Ok(new_block)
    }
}

impl<K: ObjectKind> Drop for AtomicCellMap<K> {
    fn drop(&mut self) {
        let block = self.current.swap(ptr::null_mut(), Ordering::AcqRel);
        if !block.is_null() {
            self.slab.retire_block(block);
        }
    }
}

// ===========================================================================
// 3. Per-Filesystem RCU Chained Hash Table (Candidate B)
// ===========================================================================

/// Fixed-row table-backed RCU hash table (Candidate B for per-filesystem child
/// lookup keyed by `(parent, name_hash)`).
///
/// - Bucket array is allocated strictly via `rvisor_kernel_core::host()`
///   (Rule H1).
/// - Chain links (`hash_next: AtomicHandle<K>`) live in an [`AtomicColumn`] on
///   `Table<K>` so rows remain fixed-size with zero variable-sized per-directory
///   bucket allocations.
/// - **Reads (`lookup`)** are completely lock-free under an [`OnlinePin`].
/// - **Writes (`insert`, `remove`)** acquire only a sharded bucket lock,
///   scaling linearly across disjoint buckets.
pub struct ChainedHashTable<K: ObjectKind> {
    region: HostRegion,
    buckets_ptr: *mut AtomicHandle<K>,
    mask: usize,
    locks: ShardedLock,
    _kind: PhantomData<fn() -> K>,
}

// SAFETY: `buckets_ptr` points to a `HostRegion` of initialized
// `AtomicHandle<K>`s owned until `Drop`.
unsafe impl<K: ObjectKind> Send for ChainedHashTable<K> {}
unsafe impl<K: ObjectKind> Sync for ChainedHashTable<K> {}

impl<K: ObjectKind> ChainedHashTable<K> {
    /// Allocate a new chained hash table with `bucket_count` buckets (power of
    /// two) and `lock_shards` bucket-lock shards (power of two) at `level`.
    pub fn new(
        bucket_count: usize,
        lock_shards: usize,
        level: LockLevel,
    ) -> Result<Self, HostError> {
        assert!(bucket_count.is_power_of_two());
        let byte_len = align_up_page(bucket_count * core::mem::size_of::<AtomicHandle<K>>());
        let region = host().alloc_region(byte_len)?;
        assert!(region.base % core::mem::align_of::<AtomicHandle<K>>() == 0);
        let buckets_ptr = region.base as *mut AtomicHandle<K>;
        // `AtomicHandle::invalid()` is an all-zero `AtomicU64(0)`, so on hosts
        // whose `alloc_region` returns freshly zero-filled pages we skip
        // writing every bucket and avoid faulting unused hash pages.
        if !host().alloc_region_zero_filled() {
            // SAFETY: Fresh region memory owned exclusively before returning `Self`.
            unsafe {
                for i in 0..bucket_count {
                    ptr::write(buckets_ptr.add(i), AtomicHandle::invalid());
                }
            }
        }
        Ok(Self {
            region,
            buckets_ptr,
            mask: bucket_count - 1,
            locks: ShardedLock::new(level, lock_shards),
            _kind: PhantomData,
        })
    }

    #[inline]
    fn bucket(&self, hash: u64) -> &AtomicHandle<K> {
        let idx = (hash as usize) & self.mask;
        // SAFETY: `idx <= self.mask < bucket_count` and `region` stays alive until `Drop`.
        unsafe { &*self.buckets_ptr.add(idx) }
    }

    /// Lock-free lookup traversing the RCU singly-linked chain at `hash`.
    ///
    /// Uses [`AtomicColumn::get_pinned_by_index`] so even if a node mid-chain
    /// is concurrently unlinked and freed during this epoch, its `next` link
    /// remains safely readable until after `pin` drops.
    #[inline]
    pub fn lookup<'a>(
        &self,
        pin: &'a OnlinePin<'_>,
        table: &'a Table<K>,
        next_col: &'a AtomicColumn<K, AtomicHandle<K>>,
        hash: u64,
        mut matches: impl FnMut(crate::table::LiveSlot<'a, K>) -> bool,
    ) -> Option<Handle<K>> {
        let mut cur = self.bucket(hash).load(Ordering::Acquire);
        while cur.is_valid() {
            // Read `next` BEFORE checking liveness so concurrent free cannot
            // truncate our chain traversal.
            let next = next_col
                .get_pinned_by_index(pin, cur.index)
                .map_or(Handle::INVALID, |cell| cell.load(Ordering::Acquire));
            if let Some(slot) = table.resolve(pin, cur)
                && matches(slot)
            {
                return Some(cur);
            }
            cur = next;
        }
        None
    }

    /// Insert `handle` at the head of bucket `hash` under the bucket's shard
    /// lock.
    pub fn insert(
        &self,
        table: &Table<K>,
        next_col: &AtomicColumn<K, AtomicHandle<K>>,
        hash: u64,
        handle: Handle<K>,
    ) {
        let _guard = self.locks.write((hash as usize & self.mask) as u32);
        let bucket = self.bucket(hash);
        let old_head = bucket.load(Ordering::Relaxed);
        let node_next = next_col
            .get_guarded(table, handle)
            .expect("ChainedHashTable::insert on stale handle");
        node_next.store(old_head, Ordering::Relaxed);
        bucket.store(handle, Ordering::Release);
    }

    /// Unlink `handle` from bucket `hash` under the bucket's shard lock.
    ///
    /// Preserves `handle`'s own `next` pointer (it will be reset only on slot
    /// reuse after quiescence) so concurrent lock-free readers currently on
    /// `handle` finish walking the remainder of the chain cleanly.
    ///
    /// # Caller Invariant (RCU)
    /// Callers must remove a handle **before** freeing it, and must **not**
    /// re-insert the same handle into another (or the same) bucket until a
    /// quiescent period has elapsed (otherwise [`Self::insert`] would overwrite
    /// `next_col[handle]` while a concurrent lock-free reader may still be
    /// traversing the old chain).
    pub fn remove(
        &self,
        table: &Table<K>,
        next_col: &AtomicColumn<K, AtomicHandle<K>>,
        hash: u64,
        handle: Handle<K>,
    ) -> bool {
        let _guard = self.locks.write((hash as usize & self.mask) as u32);
        let bucket = self.bucket(hash);
        let mut prev_link: &AtomicHandle<K> = bucket;
        let mut cur = bucket.load(Ordering::Relaxed);
        while cur.is_valid() {
            let Some(cur_next_cell) = next_col.get_guarded(table, cur) else {
                break;
            };
            let next = cur_next_cell.load(Ordering::Relaxed);
            if cur == handle {
                prev_link.store(next, Ordering::Release);
                return true;
            }
            prev_link = cur_next_cell;
            cur = next;
        }
        false
    }

    /// Total `Host` bytes held for the bucket array.
    pub fn allocated_bytes(&self) -> usize {
        self.region.len
    }
}

impl<K: ObjectKind> Drop for ChainedHashTable<K> {
    fn drop(&mut self) {
        if let Some(h) = rvisor_kernel_core::try_host() {
            let _ = h.release_region(self.region.id);
        }
    }
}

// ===========================================================================
// 4. Table-Backed Per-Thread Deferred-Work List
// ===========================================================================

/// Internal object kind marker for rows stored in a [`DeferredPool`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct DeferredWork;

impl ObjectKind for DeferredWork {
    const KIND_ID: u16 = 0xFF01;
    const NAME: &'static str = "deferred_work";
    const IS_COUNTED: bool = false;
}

/// Shared `Host`-backed table storing deferred-work nodes (`next` handle +
/// `Plain` payload `W`) so snapshots automatically preserve undrained deferred
/// work across stops.
pub struct DeferredPool<W: Plain> {
    table: Table<DeferredWork>,
    next_col: AtomicColumn<DeferredWork, AtomicHandle<DeferredWork>>,
    payload_col: crate::column::FrozenColumn<DeferredWork, W>,
}

impl<W: Plain> DeferredPool<W> {
    /// Create a new table-backed deferred-work pool.
    pub fn new(quiescence: Arc<QuiescenceDomain>) -> Result<Self, HostError> {
        let table = Table::new(quiescence, TableConfig::small());
        let next_col = table.add_atomic_column::<AtomicHandle<DeferredWork>>()?;
        let payload_col = table.add_frozen_column::<W>()?;
        Ok(Self {
            table,
            next_col,
            payload_col,
        })
    }

    /// Underlying [`Table<DeferredWork>`] (for snapshot flush / inspection).
    pub fn table(&self) -> &Table<DeferredWork> {
        &self.table
    }
}

crate::define_plain! {
    /// Per-thread table-backed deferred-work FIFO queue descriptor (`24` bytes,
    /// zero padding, directly embeddable in a task row for snapshots).
    ///
    /// Work may be pushed while holding **any** kernel lock guard (allocates
    /// from the per-thread magazine without taking any `LockLevel` lock), and
    /// drained **only** once zero guards are held (`held_lock_count() == 0`).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct DeferredList {
        pub head: Handle<DeferredWork>,
        pub tail: Handle<DeferredWork>,
        pub len: u32,
        pub _pad: u32,
    }
}

impl sealed::Sealed for DeferredList {}
impl DirectMapSafe for DeferredList {}

impl DeferredList {
    #[inline]
    pub const fn new() -> Self {
        Self {
            head: Handle::INVALID,
            tail: Handle::INVALID,
            len: 0,
            _pad: 0,
        }
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub const fn len(&self) -> u32 {
        self.len
    }

    /// Queue a deferred work item `payload` into `pool`.
    ///
    /// Safe to call while holding any kernel lock guard (acquires zero
    /// `LockLevel` locks).
    pub fn push<W: Plain>(
        &mut self,
        pool: &DeferredPool<W>,
        thread: &RegisteredThread,
        payload: W,
    ) -> Result<Handle<DeferredWork>, HostError> {
        let mut draft = pool.table.alloc_draft(thread)?;
        pool.payload_col.init(&mut draft, payload);
        pool.next_col.init(&draft, |n| {
            n.store(Handle::INVALID, Ordering::Relaxed);
        });
        let handle = draft.publish();

        if self.tail.is_valid() {
            let tail_next = pool
                .next_col
                .get_guarded(&pool.table, self.tail)
                .expect("DeferredList tail handle stale");
            tail_next.store(handle, Ordering::Release);
        } else {
            self.head = handle;
        }
        self.tail = handle;
        self.len += 1;
        Ok(handle)
    }

    /// Drain every queued work item in FIFO order, executing `f(payload)` for
    /// each item and freeing its table slot.
    ///
    /// # Panics
    /// Panics if the calling thread currently holds **any** kernel lock guard
    /// (`held_lock_count() != 0`), preventing lock-order inversions.
    pub fn drain<W: Plain>(
        &mut self,
        pool: &DeferredPool<W>,
        thread: &RegisteredThread,
        mut f: impl FnMut(W),
    ) -> usize {
        assert_eq!(
            held_lock_count(),
            0,
            "DeferredList::drain must only be called when zero lock guards are held (currently holding {})",
            held_lock_count()
        );

        let mut drained = 0usize;
        while self.head.is_valid() {
            let cur = self.head;
            let (next, payload) = {
                let pin = thread.pin();
                let slot = pool
                    .table
                    .resolve(&pin, cur)
                    .expect("DeferredList head handle stale");
                let next = pool.next_col.get_slot(slot).load(Ordering::Acquire);
                let payload = *pool.payload_col.get_slot(slot);
                (next, payload)
            };

            self.head = next;
            if !self.head.is_valid() {
                self.tail = Handle::INVALID;
            }
            self.len = self.len.saturating_sub(1);

            let freed = pool.table.free(thread, cur);
            debug_assert!(freed, "DeferredList node double-free");

            f(payload);
            drained += 1;
        }
        drained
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
        min_len + (page - rem)
    }
}
