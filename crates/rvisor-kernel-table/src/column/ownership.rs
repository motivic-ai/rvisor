use core::marker::PhantomData;
use core::ptr;
use core::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use rvisor_kernel_core::{HostRegion, ObjectKind};

use crate::handle::Handle;
use crate::lock::ShardedLeafLocks;
use crate::persist::{ColumnDescriptor, DirtyPageSlice, PersistError};
use crate::plain::{AtomicRow, Plain};
use crate::table::{DraftSlot, Table, TableId};

use super::atomic::AtomicColumn;
use super::plain_storage::PlainStorage;

// ===========================================================================
// 7. PrivateColumn<K, T> & OwnershipWord (`running` / `parked` / `claimed`)
// ===========================================================================

/// Atomic ownership state protecting a task's `private` columns.
#[repr(u32)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum OwnershipState {
    /// Freshly allocated or detached row with no bound owner yet.
    Unbound = 0,
    /// Owned exclusively by the task's thread (including while running guest
    /// code offline for quiescence).
    Running = 1,
    /// Task thread has parked and relinquished private access; available to be
    /// claimed by a tracer, `/proc` reader, or snapshot coordinator.
    Parked = 2,
    /// Temporarily claimed exclusively by another thread while parked.
    Claimed = 3,
}

impl OwnershipState {
    #[inline]
    fn from_u32(v: u32) -> Self {
        match v {
            0 => Self::Unbound,
            1 => Self::Running,
            2 => Self::Parked,
            3 => Self::Claimed,
            other => panic!("corrupt OwnershipWord state: {other}"),
        }
    }
}

/// Atomic ownership word mediating `private` column access for one row.
#[repr(C)]
#[derive(Debug, Default)]
pub struct OwnershipWord {
    pub(super) state: AtomicU32,
}

impl OwnershipWord {
    #[inline]
    pub const fn new_unbound() -> Self {
        Self {
            state: AtomicU32::new(OwnershipState::Unbound as u32),
        }
    }

    #[inline]
    pub const fn new_running() -> Self {
        Self {
            state: AtomicU32::new(OwnershipState::Running as u32),
        }
    }

    #[inline]
    pub fn state(&self) -> OwnershipState {
        OwnershipState::from_u32(self.state.load(Ordering::Acquire))
    }
}

impl AtomicRow for OwnershipWord {
    const PLAIN_SIZE: usize = 4;
    // Never direct-mappable: every restored word MUST be validated `<= 3` so a
    // corrupt snapshot cannot trigger a panic in `OwnershipState::from_u32`.
    const DIRECT_MAP_COMPATIBLE: bool = false;

    #[inline]
    fn new_zeroed() -> Self {
        Self::new_unbound()
    }

    #[inline]
    fn reset_atomic(&self) {
        self.state
            .store(OwnershipState::Unbound as u32, Ordering::Relaxed);
    }

    #[inline]
    fn snapshot_bytes(&self, dst: &mut [u8]) {
        self.state.load(Ordering::Acquire).write_plain(dst);
    }

    #[inline]
    fn validate_bytes(src: &[u8]) -> Result<(), PersistError> {
        let v = u32::read_plain(src);
        if v > 3 {
            return Err(PersistError::CorruptImage(
                "invalid OwnershipState value in snapshot",
            ));
        }
        Ok(())
    }

    #[inline]
    fn restore_bytes(&self, src: &[u8]) {
        let v = u32::read_plain(src);
        debug_assert!(
            v <= 3,
            "OwnershipWord::validate_bytes must run before restore"
        );
        self.state.store(v, Ordering::Relaxed);
    }
}

/// Per-row [`OwnershipWord`] column mediating access to [`PrivateColumn`]s on
/// `Table<K>`.
pub struct OwnershipColumn<K: ObjectKind> {
    pub(super) table_id: TableId,
    pub(super) words: AtomicColumn<K, OwnershipWord>,
    pub(super) bind_locks: Arc<ShardedLeafLocks>,
}

impl<K: ObjectKind> OwnershipColumn<K> {
    /// Atomically mint the single [`PrivateOwner<K>`] capability for a freshly
    /// published (or unbound) row (`Unbound -> Running`).
    ///
    /// Returns `None` if `handle` is stale or already bound (`Running`,
    /// `Parked`, or `Claimed`), preventing safe code from ever minting two
    /// aliasing [`PrivateOwner<K>`] tokens for the same row.
    pub fn bind_owner(&self, table: &Table<K>, handle: Handle<K>) -> Option<PrivateOwner<K>> {
        debug_assert_eq!(self.table_id, table.table_id());
        let (chunk_idx, slot_in_chunk) = table.verify_handle_live(handle)?;
        let word = self.words.get_guarded(table, handle)?;
        let _bind_guard = self.bind_locks.read_shard(handle.index);
        word.state
            .compare_exchange(
                OwnershipState::Unbound as u32,
                OwnershipState::Running as u32,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .ok()?;
        Some(PrivateOwner {
            table_id: self.table_id,
            handle,
            chunk_idx,
            slot_in_chunk,
            _not_sync: PhantomData,
        })
    }

    /// Inspect the current [`OwnershipState`] of `handle`.
    pub fn state_of(&self, table: &Table<K>, handle: Handle<K>) -> Option<OwnershipState> {
        self.words
            .get_guarded(table, handle)
            .map(OwnershipWord::state)
    }

    /// Attempt to claim a `Parked` row (`Parked -> Claimed`) from another
    /// thread (tracer, `/proc`, snapshot).
    ///
    /// Returns `None` if the row is stale, currently `Running` (including while
    /// executing guest code offline!), or already `Claimed`.
    pub fn try_claim<'a>(
        &'a self,
        table: &'a Table<K>,
        handle: Handle<K>,
    ) -> Option<ClaimedPrivateGuard<'a, K>> {
        debug_assert_eq!(self.table_id, table.table_id());
        let (chunk_idx, slot_in_chunk) = table.verify_handle_live(handle)?;
        let word = self.words.get_guarded(table, handle)?;
        word.state
            .compare_exchange(
                OwnershipState::Parked as u32,
                OwnershipState::Claimed as u32,
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .ok()?;
        Some(ClaimedPrivateGuard {
            table_id: self.table_id,
            handle,
            chunk_idx,
            slot_in_chunk,
            word,
        })
    }

    /// Atomically claim ownership of a restored `Parked` row (`Parked -> Running`),
    /// minting a fresh [`PrivateOwner<K>`] after snapshot restore.
    ///
    /// Returns `None` if `handle` is stale or not currently `Parked`.
    pub fn resume_restored_parked(
        &self,
        table: &Table<K>,
        handle: Handle<K>,
    ) -> Option<PrivateOwner<K>> {
        debug_assert_eq!(self.table_id, table.table_id());
        let (chunk_idx, slot_in_chunk) = table.verify_handle_live(handle)?;
        let word = self.words.get_guarded(table, handle)?;
        word.state
            .compare_exchange(
                OwnershipState::Parked as u32,
                OwnershipState::Running as u32,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .ok()?;
        Some(PrivateOwner {
            table_id: self.table_id,
            handle,
            chunk_idx,
            slot_in_chunk,
            _not_sync: PhantomData,
        })
    }

    /// Persistence descriptor for this ownership column.
    #[inline]
    pub fn descriptor(&self) -> &ColumnDescriptor {
        self.words.descriptor()
    }

    /// Total bytes held from [`Host`] by this ownership column.
    pub fn allocated_bytes(&self) -> usize {
        self.words.allocated_bytes()
    }

    /// Backing [`HostRegion`] for `chunk_idx`, if present.
    pub fn chunk_region(&self, chunk_idx: usize) -> Option<HostRegion> {
        self.words.chunk_region(chunk_idx)
    }

    /// Query dirty 4 KiB pages across all present chunks of this ownership
    /// column via `host().dirty_pages(...)`.
    pub fn dirty_pages_for_snapshot(&self) -> Result<Vec<DirtyPageSlice>, PersistError> {
        self.words.dirty_pages_for_snapshot()
    }
}

/// Exclusive capability held by a task's owning thread while in
/// [`OwnershipState::Running`].
///
/// `!Sync` and `!Clone`: cannot be shared across threads. Zero atomic overhead
/// on private-column reads/writes while `Running`. Remains held across
/// quiescence `go_offline()` (guest execution), so guest execution never
/// surrenders private-row ownership.
pub struct PrivateOwner<K: ObjectKind> {
    table_id: TableId,
    handle: Handle<K>,
    chunk_idx: usize,
    slot_in_chunk: usize,
    _not_sync: PhantomData<*mut ()>,
}

// SAFETY: A task can migrate across host threads only by moving the single
// unique `PrivateOwner` value (never shared via `&PrivateOwner` across threads
// because it is `!Sync`).
unsafe impl<K: ObjectKind> Send for PrivateOwner<K> {}

impl<K: ObjectKind> PrivateOwner<K> {
    #[inline]
    pub fn handle(&self) -> Handle<K> {
        self.handle
    }

    /// Park this task (`Running -> Parked`, `Release`), relinquishing private
    /// column access so tracers / `/proc` / snapshots may claim it.
    pub fn park(self, ownership: &OwnershipColumn<K>, table: &Table<K>) -> ParkedOwner<K> {
        assert_eq!(self.table_id, ownership.table_id);
        let word = ownership
            .words
            .get_guarded(table, self.handle)
            .expect("PrivateOwner::park called on stale row");
        let prev = word
            .state
            .swap(OwnershipState::Parked as u32, Ordering::Release);
        debug_assert_eq!(
            prev,
            OwnershipState::Running as u32,
            "PrivateOwner::park expected Running state"
        );
        ParkedOwner {
            table_id: self.table_id,
            handle: self.handle,
            chunk_idx: self.chunk_idx,
            slot_in_chunk: self.slot_in_chunk,
            _not_sync: PhantomData,
        }
    }

    /// Relinquish exclusive ownership completely (`Running -> Unbound`, `Release`),
    /// allowing the row to be rebound later or cleanly retired.
    pub fn unbind(self, ownership: &OwnershipColumn<K>, table: &Table<K>) {
        assert_eq!(self.table_id, ownership.table_id);
        if let Some(word) = ownership.words.get_guarded(table, self.handle) {
            let prev = word
                .state
                .swap(OwnershipState::Unbound as u32, Ordering::Release);
            debug_assert_eq!(
                prev,
                OwnershipState::Running as u32,
                "PrivateOwner::unbind expected Running state"
            );
        }
    }
}

/// Parked capability held by the owning thread while in
/// [`OwnershipState::Parked`]. Cannot access [`PrivateColumn`]s until resumed.
pub struct ParkedOwner<K: ObjectKind> {
    table_id: TableId,
    handle: Handle<K>,
    chunk_idx: usize,
    slot_in_chunk: usize,
    _not_sync: PhantomData<*mut ()>,
}

// SAFETY: Unique ownership token; `!Sync`.
unsafe impl<K: ObjectKind> Send for ParkedOwner<K> {}

impl<K: ObjectKind> ParkedOwner<K> {
    #[inline]
    pub fn handle(&self) -> Handle<K> {
        self.handle
    }

    /// Try once to win ownership back (`Parked -> Running`, `Acquire`).
    /// Returns `Err(self)` if another thread currently holds a
    /// [`ClaimedPrivateGuard`].
    pub fn try_resume(
        self,
        ownership: &OwnershipColumn<K>,
        table: &Table<K>,
    ) -> Result<PrivateOwner<K>, Self> {
        assert_eq!(self.table_id, ownership.table_id);
        let word = ownership
            .words
            .get_guarded(table, self.handle)
            .expect("ParkedOwner::try_resume called on stale row");
        match word.state.compare_exchange(
            OwnershipState::Parked as u32,
            OwnershipState::Running as u32,
            Ordering::Acquire,
            Ordering::Relaxed,
        ) {
            Ok(_) => Ok(PrivateOwner {
                table_id: self.table_id,
                handle: self.handle,
                chunk_idx: self.chunk_idx,
                slot_in_chunk: self.slot_in_chunk,
                _not_sync: PhantomData,
            }),
            Err(_) => Err(self),
        }
    }

    /// Win ownership back (`Parked -> Running`, `Acquire`), spinning/yielding
    /// until any active [`ClaimedPrivateGuard`] drops.
    pub fn resume(self, ownership: &OwnershipColumn<K>, table: &Table<K>) -> PrivateOwner<K> {
        let mut cur = self;
        let mut spins = 0u32;
        loop {
            match cur.try_resume(ownership, table) {
                Ok(owner) => return owner,
                Err(parked) => {
                    cur = parked;
                    if spins < 32 {
                        spins += 1;
                        core::hint::spin_loop();
                    } else {
                        std::thread::yield_now();
                    }
                }
            }
        }
    }
}

/// Exclusive claim guard held by a non-owner thread (tracer, `/proc`, snapshot)
/// while a task is `Parked -> Claimed`. Automatically restores `Parked`
/// (`Release`) on drop.
pub struct ClaimedPrivateGuard<'a, K: ObjectKind> {
    table_id: TableId,
    handle: Handle<K>,
    chunk_idx: usize,
    slot_in_chunk: usize,
    word: &'a OwnershipWord,
}

impl<K: ObjectKind> ClaimedPrivateGuard<'_, K> {
    #[inline]
    pub fn handle(&self) -> Handle<K> {
        self.handle
    }
}

impl<K: ObjectKind> Drop for ClaimedPrivateGuard<'_, K> {
    #[inline]
    fn drop(&mut self) {
        let prev = self
            .word
            .state
            .swap(OwnershipState::Parked as u32, Ordering::Release);
        debug_assert_eq!(prev, OwnershipState::Claimed as u32);
    }
}

/// Task-private plain-data column (`private` kind).
///
/// Accessible only via [`PrivateOwner<K>`] (while `Running`) or
/// [`ClaimedPrivateGuard<K>`] (after claiming a `Parked` task).
pub struct PrivateColumn<K: ObjectKind, T: Plain> {
    pub(super) table_id: TableId,
    pub(super) storage: Arc<PlainStorage<T>>,
    pub(super) _kind: PhantomData<fn() -> K>,
}

impl<K: ObjectKind, T: Plain> PrivateColumn<K, T> {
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

    /// Read private row data from the owning thread while `Running`.
    #[inline]
    pub fn get<'a>(&'a self, owner: &'a PrivateOwner<K>) -> &'a T {
        assert_eq!(self.table_id, owner.table_id);
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(owner.chunk_idx, owner.slot_in_chunk)
            .expect("column chunk must be present for live PrivateOwner");
        // SAFETY: While `PrivateOwner` exists, ownership word is `Running` so
        // no other thread can hold a `ClaimedPrivateGuard`.
        unsafe { &*(*ptr).get() }
    }

    /// Mutably access private row data from the owning thread while `Running`.
    #[inline]
    pub fn get_mut<'a>(&'a self, owner: &'a mut PrivateOwner<K>) -> &'a mut T {
        assert_eq!(self.table_id, owner.table_id);
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(owner.chunk_idx, owner.slot_in_chunk)
            .expect("column chunk must be present for live PrivateOwner");
        // SAFETY: `PrivateOwner` is unique and `!Sync`, ownership word is
        // `Running`, and `&mut PrivateOwner` enforces unique mutable borrow.
        unsafe { &mut *(*ptr).get() }
    }

    /// Read private row data from a non-owner thread holding a
    /// [`ClaimedPrivateGuard`].
    #[inline]
    pub fn get_claimed<'a>(&'a self, claim: &'a ClaimedPrivateGuard<'_, K>) -> &'a T {
        assert_eq!(self.table_id, claim.table_id);
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(claim.chunk_idx, claim.slot_in_chunk)
            .expect("column chunk must be present for claimed row");
        // SAFETY: Ownership word is `Claimed` (CAS from `Parked`), so owner
        // thread is parked and cannot touch this row until claim drops.
        unsafe { &*(*ptr).get() }
    }

    /// Mutably access private row data from a non-owner thread holding a
    /// [`ClaimedPrivateGuard`].
    #[inline]
    pub fn get_claimed_mut<'a>(&'a self, claim: &'a mut ClaimedPrivateGuard<'_, K>) -> &'a mut T {
        assert_eq!(self.table_id, claim.table_id);
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(claim.chunk_idx, claim.slot_in_chunk)
            .expect("column chunk must be present for claimed row");
        // SAFETY: Exclusive `Claimed` state + `&mut ClaimedPrivateGuard`.
        unsafe { &mut *(*ptr).get() }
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
