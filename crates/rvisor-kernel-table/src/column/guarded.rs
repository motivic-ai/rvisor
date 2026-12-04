use core::marker::PhantomData;
use core::ptr;
use core::sync::atomic::Ordering;
use std::sync::Arc;

use rvisor_kernel_core::{HostRegion, ObjectKind};

use crate::handle::{AtomicHandle, Handle};
use crate::lock::{
    LockDomainId, OwnerMismatchError, ReadLockToken, ShardedLeafLocks, WriteLockToken,
};
use crate::persist::{ColumnDescriptor, DirtyPageSlice, PersistError};
use crate::plain::Plain;
use crate::quiescence::OnlinePin;
use crate::table::{DraftSlot, LiveSlot, Table, TableId};

use super::atomic::AtomicColumn;
use super::lock::{RowReadGuard, RowWriteGuard};
use super::plain_storage::PlainStorage;

// ===========================================================================
// 4. GuardedColumn<K, T> (Guard Form 1 — own-row, sharded, or global lock)
// ===========================================================================

/// Plain-data column readable and writable **only** through its protecting lock
/// guard (`guarded` kind).
pub struct GuardedColumn<K: ObjectKind, T: Plain> {
    pub(super) table_id: TableId,
    pub(super) lock_domain: LockDomainId,
    pub(super) storage: Arc<PlainStorage<T>>,
    pub(super) _kind: PhantomData<fn() -> K>,
}

impl<K: ObjectKind, T: Plain> GuardedColumn<K, T> {
    #[inline]
    pub fn lock_domain(&self) -> LockDomainId {
        self.lock_domain
    }

    /// Initialize an unpublished [`DraftSlot`] before publication.
    #[inline]
    pub fn init(&self, draft: &mut DraftSlot<'_, K>, value: T) {
        debug_assert_eq!(self.table_id, draft.table_id());
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(draft.chunk_idx, draft.slot_in_chunk)
            .expect("column chunk must be present for draft slot");
        // SAFETY: `draft` has exclusive unpublished access to this slot.
        unsafe {
            ptr::write((*ptr).get(), value);
        }
    }

    /// Read a row through any matching [`ReadLockToken`] (supports
    /// `GlobalReadGuard`, `GlobalWriteGuard`, `Sharded*Guard`, `Row*Guard`).
    #[inline]
    pub fn read_with<'a, G: ReadLockToken>(
        &'a self,
        guard: &'a G,
        table: &'a Table<K>,
        handle: Handle<K>,
    ) -> Option<&'a T> {
        assert_eq!(self.table_id, table.table_id());
        assert_eq!(
            guard.lock_domain(),
            self.lock_domain,
            "lock guard domain mismatch for GuardedColumn"
        );
        verify_guard_covers_row(guard, handle.index);
        let (chunk_idx, slot_in_chunk) = table.verify_handle_live(handle)?;
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(chunk_idx, slot_in_chunk)?;
        // SAFETY: `guard` holds at least a shared lock covering `handle.index`.
        Some(unsafe { &*(*ptr).get() })
    }

    /// Mutably access a row through any matching exclusive [`WriteLockToken`].
    #[inline]
    pub fn write_with<'a, G: WriteLockToken>(
        &'a self,
        guard: &'a mut G,
        table: &'a Table<K>,
        handle: Handle<K>,
    ) -> Option<&'a mut T> {
        assert_eq!(self.table_id, table.table_id());
        assert_eq!(
            guard.lock_domain(),
            self.lock_domain,
            "lock guard domain mismatch for GuardedColumn"
        );
        verify_guard_covers_row(guard, handle.index);
        let (chunk_idx, slot_in_chunk) = table.verify_handle_live(handle)?;
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(chunk_idx, slot_in_chunk)?;
        // SAFETY: `guard` holds an exclusive lock covering `handle.index`, and
        // `&mut G` ensures unique mutable borrow of this guard.
        Some(unsafe { &mut *(*ptr).get() })
    }

    /// Persistence descriptor for this column.
    #[inline]
    pub fn descriptor(&self) -> &ColumnDescriptor {
        &self.storage.descriptor
    }

    /// Total bytes currently held from [`Host`] by this column.
    pub fn allocated_bytes(&self) -> usize {
        self.storage.chunks.allocated_bytes()
    }

    /// Backing [`HostRegion`] for `chunk_idx`, if present.
    pub fn chunk_region(&self, chunk_idx: usize) -> Option<HostRegion> {
        self.storage.chunks.chunk_region(chunk_idx)
    }

    /// Query dirty 4 KiB pages across all present chunks of this column via
    /// `host().dirty_pages(...)`.
    pub fn dirty_pages_for_snapshot(&self) -> Result<Vec<DirtyPageSlice>, PersistError> {
        self.storage.dirty_pages_all_chunks()
    }
}

#[inline]
fn verify_guard_covers_row<G: ReadLockToken>(guard: &G, row_index: u32) {
    if let Some(locked_idx) = guard.locked_row_index() {
        assert_eq!(
            locked_idx, row_index,
            "per-row guard locks row {locked_idx}, cannot access row {row_index}"
        );
    } else if let Some((shard, mask)) = guard.locked_shard() {
        let h = row_index.wrapping_mul(0x9E37_79B1);
        let expected = ((h >> 16) as usize ^ (h as usize)) & mask;
        assert_eq!(
            shard, expected,
            "sharded guard locks shard {shard}, cannot access row {row_index} (shard {expected})"
        );
    }
}

// ===========================================================================
// 5. Container-owned guard (Guard Form 2)
// ===========================================================================

/// Atomic owner column recording which container row `Handle<C>` currently
/// owns each row in `Table<K>` (e.g., which `WaitQueue` owns a `WaitEntry`).
pub struct OwnerColumn<K: ObjectKind, C: ObjectKind> {
    pub(super) table_id: TableId,
    pub(super) container_lock_domain: LockDomainId,
    pub(super) owners: AtomicColumn<K, AtomicHandle<C>>,
    pub(super) attach_locks: Arc<ShardedLeafLocks>,
}

impl<K: ObjectKind, C: ObjectKind> OwnerColumn<K, C> {
    /// Read the currently recorded container owner of `row` (for diagnostics /
    /// lock-free inspection).
    #[inline]
    pub fn owner_of(&self, table: &Table<K>, row: Handle<K>) -> Option<Handle<C>> {
        self.owners
            .get_guarded(table, row)
            .map(|a| a.load(Ordering::Acquire))
    }

    /// Claim ownership of an unattached `row` (`INVALID -> container`) while
    /// holding the container's exclusive lock guard.
    ///
    /// Returns `Ok(())` on success, or `Err(OwnerMismatchError)` if `row` is
    /// already owned by another container.
    pub fn attach(
        &self,
        container_guard: &mut RowWriteGuard<'_, C>,
        table: &Table<K>,
        row: Handle<K>,
    ) -> Result<(), OwnerMismatchError<C>> {
        assert_eq!(self.table_id, table.table_id());
        assert_eq!(
            container_guard.domain(),
            self.container_lock_domain,
            "container guard domain mismatch on OwnerColumn::attach"
        );
        let cell = self
            .owners
            .get_guarded(table, row)
            .expect("OwnerColumn::attach called on stale row handle");
        let _attach_guard = self.attach_locks.read_shard(row.index);
        match cell.compare_exchange(
            Handle::INVALID,
            container_guard.handle(),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => Ok(()),
            Err(existing) => Err(OwnerMismatchError {
                locked_container: container_guard.handle(),
                recorded_owner: existing,
            }),
        }
    }

    /// Release ownership of `row` (`container -> INVALID`) while holding the
    /// container's exclusive lock guard.
    pub fn detach(
        &self,
        container_guard: &mut RowWriteGuard<'_, C>,
        table: &Table<K>,
        row: Handle<K>,
    ) -> Result<(), OwnerMismatchError<C>> {
        assert_eq!(self.table_id, table.table_id());
        assert_eq!(
            container_guard.domain(),
            self.container_lock_domain,
            "container guard domain mismatch on OwnerColumn::detach"
        );
        let cell = self
            .owners
            .get_guarded(table, row)
            .expect("OwnerColumn::detach called on stale row handle");
        match cell.compare_exchange(
            container_guard.handle(),
            Handle::INVALID,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => Ok(()),
            Err(actual) => Err(OwnerMismatchError {
                locked_container: container_guard.handle(),
                recorded_owner: actual,
            }),
        }
    }

    #[inline]
    fn check_owner(
        &self,
        table: &Table<K>,
        row: Handle<K>,
        locked_container: Handle<C>,
    ) -> Result<(), OwnerMismatchError<C>> {
        let recorded = self
            .owner_of(table, row)
            .expect("container-guarded access on stale row handle");
        if recorded == locked_container {
            Ok(())
        } else {
            Err(OwnerMismatchError {
                locked_container,
                recorded_owner: recorded,
            })
        }
    }

    /// Persistence descriptor for this owner column.
    #[inline]
    pub fn descriptor(&self) -> &ColumnDescriptor {
        self.owners.descriptor()
    }

    /// Total bytes currently held from [`Host`] by this owner column.
    pub fn allocated_bytes(&self) -> usize {
        self.owners.allocated_bytes()
    }

    /// Backing [`HostRegion`] for `chunk_idx`, if present.
    pub fn chunk_region(&self, chunk_idx: usize) -> Option<HostRegion> {
        self.owners.chunk_region(chunk_idx)
    }

    /// Query dirty 4 KiB pages across all present chunks of this owner column
    /// via `host().dirty_pages(...)`.
    pub fn dirty_pages_for_snapshot(&self) -> Result<Vec<DirtyPageSlice>, PersistError> {
        self.owners.dirty_pages_for_snapshot()
    }
}

/// Column on `Table<K>` whose fields are guarded by whichever container row `C`
/// currently owns the row (Guard Form 2, e.g. wait-entry list links guarded by
/// their wait queue's lock).
///
/// Every access checks at run time that `owner_col[row] == locked_container`.
pub struct ContainerGuardedColumn<C: ObjectKind, K: ObjectKind, T: Plain> {
    pub(super) table_id: TableId,
    pub(super) container_lock_domain: LockDomainId,
    pub(super) storage: Arc<PlainStorage<T>>,
    pub(super) _markers: PhantomData<fn() -> (C, K)>,
}

impl<C: ObjectKind, K: ObjectKind, T: Plain> ContainerGuardedColumn<C, K, T> {
    /// Initialize an unpublished [`DraftSlot`] before publication.
    #[inline]
    pub fn init(&self, draft: &mut DraftSlot<'_, K>, value: T) {
        debug_assert_eq!(self.table_id, draft.table_id());
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(draft.chunk_idx, draft.slot_in_chunk)
            .expect("column chunk must be present for draft slot");
        // SAFETY: Exclusive access to unpublished draft slot.
        unsafe {
            ptr::write((*ptr).get(), value);
        }
    }

    /// Checked shared read of `row` under a container read guard, returning
    /// `Err(OwnerMismatchError)` if `row`'s recorded owner does not equal
    /// `container_guard.handle()`.
    pub fn try_read<'a>(
        &'a self,
        container_guard: &'a RowReadGuard<'_, C>,
        owner_col: &OwnerColumn<K, C>,
        table: &'a Table<K>,
        row: Handle<K>,
    ) -> Result<&'a T, OwnerMismatchError<C>> {
        assert_eq!(self.table_id, table.table_id());
        assert_eq!(container_guard.domain(), self.container_lock_domain);
        owner_col.check_owner(table, row, container_guard.handle())?;
        let (chunk_idx, slot_in_chunk) = table
            .verify_handle_live(row)
            .expect("verified owner implies live row");
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(chunk_idx, slot_in_chunk)
            .expect("column chunk must be present");
        // SAFETY: `row` is owned by `container_guard.handle()` (which cannot
        // detach without exclusive container lock), and we hold its read lock.
        Ok(unsafe { &*(*ptr).get() })
    }

    /// Shared read of `row` under a container read guard (panics on owner
    /// mismatch).
    pub fn read<'a>(
        &'a self,
        container_guard: &'a RowReadGuard<'_, C>,
        owner_col: &OwnerColumn<K, C>,
        table: &'a Table<K>,
        row: Handle<K>,
    ) -> &'a T {
        self.try_read(container_guard, owner_col, table, row)
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// Checked shared read of `row` under a container write guard.
    pub fn try_read_from_write<'a>(
        &'a self,
        container_guard: &'a RowWriteGuard<'_, C>,
        owner_col: &OwnerColumn<K, C>,
        table: &'a Table<K>,
        row: Handle<K>,
    ) -> Result<&'a T, OwnerMismatchError<C>> {
        assert_eq!(self.table_id, table.table_id());
        assert_eq!(container_guard.domain(), self.container_lock_domain);
        owner_col.check_owner(table, row, container_guard.handle())?;
        let (chunk_idx, slot_in_chunk) = table
            .verify_handle_live(row)
            .expect("verified owner implies live row");
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(chunk_idx, slot_in_chunk)
            .expect("column chunk must be present");
        // SAFETY: Exclusive container lock + verified ownership.
        Ok(unsafe { &*(*ptr).get() })
    }

    /// Checked exclusive write access to `row` under a container write guard,
    /// returning `Err(OwnerMismatchError)` on mismatched owner.
    pub fn try_write<'a>(
        &'a self,
        container_guard: &'a mut RowWriteGuard<'_, C>,
        owner_col: &OwnerColumn<K, C>,
        table: &'a Table<K>,
        row: Handle<K>,
    ) -> Result<&'a mut T, OwnerMismatchError<C>> {
        assert_eq!(self.table_id, table.table_id());
        assert_eq!(container_guard.domain(), self.container_lock_domain);
        owner_col.check_owner(table, row, container_guard.handle())?;
        let (chunk_idx, slot_in_chunk) = table
            .verify_handle_live(row)
            .expect("verified owner implies live row");
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(chunk_idx, slot_in_chunk)
            .expect("column chunk must be present");
        // SAFETY: Row has at most one owner at a time, and we hold exclusive
        // `&mut RowWriteGuard` on that exact owner container.
        Ok(unsafe { &mut *(*ptr).get() })
    }

    /// Exclusive write access to `row` under a container write guard (panics on
    /// mismatched owner).
    pub fn write<'a>(
        &'a self,
        container_guard: &'a mut RowWriteGuard<'_, C>,
        owner_col: &OwnerColumn<K, C>,
        table: &'a Table<K>,
        row: Handle<K>,
    ) -> &'a mut T {
        self.try_write(container_guard, owner_col, table, row)
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// Persistence descriptor for this column.
    #[inline]
    pub fn descriptor(&self) -> &ColumnDescriptor {
        &self.storage.descriptor
    }

    /// Total bytes held from [`Host`] by this column.
    pub fn allocated_bytes(&self) -> usize {
        self.storage.chunks.allocated_bytes()
    }

    /// Backing [`HostRegion`] for `chunk_idx`, if present.
    pub fn chunk_region(&self, chunk_idx: usize) -> Option<HostRegion> {
        self.storage.chunks.chunk_region(chunk_idx)
    }

    /// Query dirty 4 KiB pages across all present chunks of this column via
    /// `host().dirty_pages(...)`.
    pub fn dirty_pages_for_snapshot(&self) -> Result<Vec<DirtyPageSlice>, PersistError> {
        self.storage.dirty_pages_all_chunks()
    }
}

// ===========================================================================
// 6. Either-or-both guard (Guard Form 3 — DualGuardedColumn)
// ===========================================================================

/// Plain-data column readable under **either** of two locks (`lock_a` or
/// `lock_b`), and writable **only** when holding **both** locks exclusively
/// (Guard Form 3, e.g. a thread group's task list).
pub struct DualGuardedColumn<K: ObjectKind, T: Plain> {
    pub(super) table_id: TableId,
    pub(super) lock_a: LockDomainId,
    pub(super) lock_b: LockDomainId,
    pub(super) storage: Arc<PlainStorage<T>>,
    pub(super) _kind: PhantomData<fn() -> K>,
}

impl<K: ObjectKind, T: Plain> DualGuardedColumn<K, T> {
    /// Initialize an unpublished [`DraftSlot`] before publication.
    #[inline]
    pub fn init(&self, draft: &mut DraftSlot<'_, K>, value: T) {
        debug_assert_eq!(self.table_id, draft.table_id());
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(draft.chunk_idx, draft.slot_in_chunk)
            .expect("column chunk must be present for draft slot");
        // SAFETY: Exclusive access to unpublished draft slot.
        unsafe {
            ptr::write((*ptr).get(), value);
        }
    }

    /// Read `row` while holding **either** `lock_a` OR `lock_b` (shared or
    /// exclusive).
    pub fn read_with_either<'a, G: ReadLockToken>(
        &'a self,
        guard: &'a G,
        table: &'a Table<K>,
        row: Handle<K>,
    ) -> Option<&'a T> {
        assert_eq!(self.table_id, table.table_id());
        let d = guard.lock_domain();
        assert!(
            d == self.lock_a || d == self.lock_b,
            "DualGuardedColumn::read_with_either requires lock domain {:?} or {:?}, got {:?}",
            self.lock_a,
            self.lock_b,
            d
        );
        verify_guard_covers_row(guard, row.index);
        let (chunk_idx, slot_in_chunk) = table.verify_handle_live(row)?;
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(chunk_idx, slot_in_chunk)?;
        // SAFETY: Writing requires holding BOTH locks exclusively, so holding
        // EITHER lock prevents any concurrent writer.
        Some(unsafe { &*(*ptr).get() })
    }

    /// Mutably access `row` while holding **BOTH** `lock_a` AND `lock_b`
    /// exclusively.
    pub fn write_with_both<'a, GA: WriteLockToken, GB: WriteLockToken>(
        &'a self,
        guard_a: &'a mut GA,
        guard_b: &'a mut GB,
        table: &'a Table<K>,
        row: Handle<K>,
    ) -> Option<&'a mut T> {
        assert_eq!(self.table_id, table.table_id());
        let da = guard_a.lock_domain();
        let db = guard_b.lock_domain();
        assert!(
            (da == self.lock_a && db == self.lock_b) || (da == self.lock_b && db == self.lock_a),
            "DualGuardedColumn::write_with_both requires BOTH lock domains {:?} and {:?}, got ({:?}, {:?})",
            self.lock_a,
            self.lock_b,
            da,
            db
        );
        verify_guard_covers_row(guard_a, row.index);
        verify_guard_covers_row(guard_b, row.index);
        let (chunk_idx, slot_in_chunk) = table.verify_handle_live(row)?;
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(chunk_idx, slot_in_chunk)?;
        // SAFETY: Both protecting locks are held exclusively (`&mut GA`,
        // `&mut GB`), ruling out all readers (under A or B) and all other writers.
        Some(unsafe { &mut *(*ptr).get() })
    }

    /// Persistence descriptor for this column.
    #[inline]
    pub fn descriptor(&self) -> &ColumnDescriptor {
        &self.storage.descriptor
    }

    /// Total bytes held from [`Host`] by this column.
    pub fn allocated_bytes(&self) -> usize {
        self.storage.chunks.allocated_bytes()
    }

    /// Backing [`HostRegion`] for `chunk_idx`, if present.
    pub fn chunk_region(&self, chunk_idx: usize) -> Option<HostRegion> {
        self.storage.chunks.chunk_region(chunk_idx)
    }

    /// Query dirty 4 KiB pages across all present chunks of this column via
    /// `host().dirty_pages(...)`.
    pub fn dirty_pages_for_snapshot(&self) -> Result<Vec<DirtyPageSlice>, PersistError> {
        self.storage.dirty_pages_all_chunks()
    }
}

// ===========================================================================
// 8. FrozenColumn<K, T> (immutable after publish, reclaimed after quiescence)
// ===========================================================================

/// Immutable plain-data column (`frozen` kind).
///
/// Written exclusively via [`Self::init`] on an unpublished [`DraftSlot`],
/// published by [`DraftSlot::publish`] (`Release`), then read lock-free by any
/// thread under an [`OnlinePin`] until the row is freed and reclaimed after
/// quiescence.
pub struct FrozenColumn<K: ObjectKind, T: Plain> {
    pub(super) table_id: TableId,
    pub(super) storage: Arc<PlainStorage<T>>,
    pub(super) _kind: PhantomData<fn() -> K>,
}

impl<K: ObjectKind, T: Plain> FrozenColumn<K, T> {
    /// Exclusively initialize the frozen payload before publication.
    #[inline]
    pub fn init(&self, draft: &mut DraftSlot<'_, K>, value: T) {
        debug_assert_eq!(self.table_id, draft.table_id());
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(draft.chunk_idx, draft.slot_in_chunk)
            .expect("column chunk must be present for draft slot");
        // SAFETY: `draft` holds exclusive unpublished ownership (header even);
        // no reader can resolve this slot until `draft.publish()` (`Release`).
        unsafe {
            ptr::write((*ptr).get(), value);
        }
    }

    /// Exclusively mutate the frozen payload before publication.
    #[inline]
    pub fn init_mut<'a>(&'a self, draft: &'a mut DraftSlot<'_, K>) -> &'a mut T {
        debug_assert_eq!(self.table_id, draft.table_id());
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(draft.chunk_idx, draft.slot_in_chunk)
            .expect("column chunk must be present for draft slot");
        // SAFETY: Exclusive unpublished ownership via `&mut DraftSlot`.
        unsafe { &mut *(*ptr).get() }
    }

    /// Lock-free immutable read of a published row under an [`OnlinePin`].
    #[inline]
    pub fn get<'a>(
        &'a self,
        pin: &'a OnlinePin<'_>,
        table: &'a Table<K>,
        handle: Handle<K>,
    ) -> Option<&'a T> {
        debug_assert_eq!(self.table_id, table.table_id());
        let slot = table.resolve(pin, handle)?;
        Some(self.get_slot(slot))
    }

    /// Lock-free immutable read using an already-resolved [`LiveSlot`].
    #[inline]
    pub fn get_slot<'a>(&'a self, slot: LiveSlot<'a, K>) -> &'a T {
        debug_assert_eq!(self.table_id, slot.table_id);
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(slot.chunk_idx, slot.slot_in_chunk)
            .expect("column chunk must be present for live slot");
        // SAFETY: Row was initialized before `DraftSlot::publish` (`Release`),
        // resolved with `Acquire`, is never mutated while reachable, and `slot`
        // borrows from an `OnlinePin` preventing reuse before quiescence.
        unsafe { &*(*ptr).get() }
    }

    /// Persistence descriptor for this column.
    #[inline]
    pub fn descriptor(&self) -> &ColumnDescriptor {
        &self.storage.descriptor
    }

    /// Total bytes held from [`Host`] by this column.
    pub fn allocated_bytes(&self) -> usize {
        self.storage.chunks.allocated_bytes()
    }

    /// Backing [`HostRegion`] for `chunk_idx`, if present.
    pub fn chunk_region(&self, chunk_idx: usize) -> Option<HostRegion> {
        self.storage.chunks.chunk_region(chunk_idx)
    }

    /// Query dirty 4 KiB pages across all present chunks of this column via
    /// `host().dirty_pages(...)`.
    pub fn dirty_pages_for_snapshot(&self) -> Result<Vec<DirtyPageSlice>, PersistError> {
        self.storage.dirty_pages_all_chunks()
    }
}
