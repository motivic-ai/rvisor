use core::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use rvisor_kernel_core::ObjectKind;

use crate::handle::AtomicHandle;
use crate::lock::{
    LockDomainAccess, LockDomainId, ShardedLeafLocks, SnapshotLockAttempt, SnapshotRowReadGuard,
    SnapshotRowWriteGuard,
};
use crate::persist::PersistError;
use crate::quiescence::QuiescenceDomain;
use crate::storage::ChunkedArray;
use crate::table::Header;

use super::atomic::AtomicStorage;
use super::ownership::{OwnershipState, OwnershipWord};

// ===========================================================================
// Shared table snapshot synchronization context (for sound `&self` dumps)
// ===========================================================================

pub(crate) trait OwnerColumnSnapshotAccess: Send + Sync {
    /// Load raw packed `AtomicHandle<C>` (`0 == Handle::INVALID`; otherwise
    /// `raw as u32` is the owning container's row index).
    fn owner_raw(&self, chunk_idx: usize, slot_in_chunk: usize) -> Option<u64>;

    /// Non-blocking exclusive lock on `attach_locks[shard(row_index)]`,
    /// preventing concurrent `OwnerColumn::attach` while dumping an `INVALID`-
    /// owned slot.
    fn try_lock_attach_exclusive(&self, row_index: u32) -> Option<SnapshotRowWriteGuard<'_>>;
}

pub(super) struct OwnerColumnSnapshotBinding<C: ObjectKind> {
    pub(super) owners: Arc<AtomicStorage<AtomicHandle<C>>>,
    pub(super) attach_locks: Arc<ShardedLeafLocks>,
}

impl<C: ObjectKind> OwnerColumnSnapshotAccess for OwnerColumnSnapshotBinding<C> {
    #[inline]
    fn owner_raw(&self, chunk_idx: usize, slot_in_chunk: usize) -> Option<u64> {
        let ptr = self
            .owners
            .chunks
            .slot_ptr_split(chunk_idx, slot_in_chunk)?;
        // SAFETY: Caller holds `SnapshotEpochPin` preventing chunk unmap;
        // every slot in a present `AtomicStorage` chunk is initialized.
        Some(unsafe { (*ptr).as_raw().load(Ordering::Acquire) })
    }

    #[inline]
    fn try_lock_attach_exclusive(&self, row_index: u32) -> Option<SnapshotRowWriteGuard<'_>> {
        self.attach_locks.try_write_shard(row_index)
    }
}

pub(crate) enum PrivateSlotSnapshotGuard<'a> {
    /// Atomically claimed `Parked -> Claimed`; restores `Parked` (`Release`) on drop.
    Claimed(&'a OwnershipWord),
    /// Confirmed `Unbound` while holding exclusive leaf lock blocking `bind_owner`.
    UnboundLocked(#[allow(dead_code)] SnapshotRowWriteGuard<'a>),
}

impl Drop for PrivateSlotSnapshotGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        if let Self::Claimed(word) = self {
            let prev = word
                .state
                .swap(OwnershipState::Parked as u32, Ordering::Release);
            debug_assert_eq!(prev, OwnershipState::Claimed as u32);
        }
    }
}

pub(crate) struct OwnershipColumnAccess {
    pub(super) words: Arc<AtomicStorage<OwnershipWord>>,
    pub(super) bind_locks: Arc<ShardedLeafLocks>,
}

impl OwnershipColumnAccess {
    pub(super) fn try_acquire_private_slot(
        &self,
        chunk_idx: usize,
        slot_in_chunk: usize,
        row_index: u32,
    ) -> Result<PrivateSlotSnapshotGuard<'_>, PersistError> {
        let Some(ptr) = self.words.chunks.slot_ptr_split(chunk_idx, slot_in_chunk) else {
            return Err(PersistError::NotQuiesced);
        };
        // SAFETY: Caller holds `SnapshotEpochPin` preventing chunk unmap;
        // every slot in a present `AtomicStorage` chunk is initialized.
        let word = unsafe { &*ptr };
        let st = word.state.load(Ordering::Acquire);
        match st {
            x if x == OwnershipState::Unbound as u32 => {
                let guard = self
                    .bind_locks
                    .try_write_shard(row_index)
                    .ok_or(PersistError::NotQuiesced)?;
                if word.state.load(Ordering::Acquire) == OwnershipState::Unbound as u32 {
                    Ok(PrivateSlotSnapshotGuard::UnboundLocked(guard))
                } else {
                    Err(PersistError::NotQuiesced)
                }
            }
            x if x == OwnershipState::Parked as u32 => {
                word.state
                    .compare_exchange(
                        OwnershipState::Parked as u32,
                        OwnershipState::Claimed as u32,
                        Ordering::Acquire,
                        Ordering::Relaxed,
                    )
                    .map_err(|_| PersistError::NotQuiesced)?;
                Ok(PrivateSlotSnapshotGuard::Claimed(word))
            }
            _ => Err(PersistError::NotQuiesced),
        }
    }
}

/// Shared snapshot synchronization context owned by [`Table<K>`] and referenced
/// by its attached columns so safe `&self` snapshot reads (`dump_full`,
/// `dump_dirty_delta*`, `dirty_pages_for_snapshot`) can verify liveness and
/// acquire non-blocking read protection without aliasing concurrent writers.
pub(crate) struct TableSnapshotCtx {
    pub(crate) quiescence: Arc<QuiescenceDomain>,
    pub(crate) headers: Arc<ChunkedArray<Header>>,
    pub(crate) chunk_shift: u32,
    owner_cols: Mutex<Vec<(LockDomainId, Arc<dyn OwnerColumnSnapshotAccess>)>>,
    ownership_cols: Mutex<Vec<Arc<OwnershipColumnAccess>>>,
}

impl TableSnapshotCtx {
    pub(crate) fn new(
        quiescence: Arc<QuiescenceDomain>,
        headers: Arc<ChunkedArray<Header>>,
        chunk_shift: u32,
    ) -> Self {
        Self {
            quiescence,
            headers,
            chunk_shift,
            owner_cols: Mutex::new(Vec::new()),
            ownership_cols: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn register_owner_col(
        &self,
        container_lock_domain: LockDomainId,
        access: Arc<dyn OwnerColumnSnapshotAccess>,
    ) {
        self.owner_cols
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((container_lock_domain, access));
    }

    pub(crate) fn register_ownership_col(&self, access: Arc<OwnershipColumnAccess>) {
        self.ownership_cols
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(access);
    }

    pub(super) fn owner_cols_for(
        &self,
        container_lock_domain: LockDomainId,
    ) -> Vec<Arc<dyn OwnerColumnSnapshotAccess>> {
        self.owner_cols
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(dom, _)| *dom == container_lock_domain)
            .map(|(_, acc)| Arc::clone(acc))
            .collect()
    }

    pub(super) fn ownership_cols(&self) -> Vec<Arc<OwnershipColumnAccess>> {
        self.ownership_cols
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[derive(Copy, Clone)]
pub(super) enum PlainDumpPolicy {
    Frozen,
    Guarded {
        lock_domain: LockDomainId,
    },
    ContainerGuarded {
        container_lock_domain: LockDomainId,
    },
    DualGuarded {
        lock_a: LockDomainId,
        lock_b: LockDomainId,
    },
    Private,
}

pub(super) enum ActiveDumpSync<'a> {
    Frozen,
    AlreadyLocked,
    PerRow(&'a dyn LockDomainAccess),
    Dual {
        a: &'a dyn LockDomainAccess,
        b: &'a dyn LockDomainAccess,
    },
    Container {
        container_lock: &'a dyn LockDomainAccess,
        owner_cols: &'a [Arc<dyn OwnerColumnSnapshotAccess>],
    },
    Private {
        ownership_cols: &'a [Arc<OwnershipColumnAccess>],
    },
}

pub(super) enum ContainerSlotGuard<'a> {
    Owned(#[allow(dead_code)] SnapshotRowReadGuard<'a>),
    Unowned(#[allow(dead_code)] SnapshotRowWriteGuard<'a>),
}

pub(super) fn acquire_container_slot_guard<'a>(
    container_lock: &'a dyn LockDomainAccess,
    owner_col: &'a dyn OwnerColumnSnapshotAccess,
    chunk_idx: usize,
    slot: usize,
    row_index: u32,
) -> Result<ContainerSlotGuard<'a>, PersistError> {
    for _ in 0..2 {
        let attach_guard =
            owner_col
                .try_lock_attach_exclusive(row_index)
                .ok_or(PersistError::Busy(
                    "container ownership transition in progress during snapshot",
                ))?;
        let Some(raw) = owner_col.owner_raw(chunk_idx, slot) else {
            return Err(PersistError::Busy(
                "owner column chunk absent during snapshot",
            ));
        };
        if raw == 0 {
            return Ok(ContainerSlotGuard::Unowned(attach_guard));
        }
        drop(attach_guard);

        let container_idx = raw as u32;
        match container_lock.try_read_row(container_idx) {
            SnapshotLockAttempt::Busy => {
                return Err(PersistError::Busy(
                    "container lock write-locked during snapshot",
                ));
            }
            SnapshotLockAttempt::NoSlot => {
                return Err(PersistError::Busy(
                    "container guarding lock slot absent during snapshot",
                ));
            }
            SnapshotLockAttempt::Locked(cg) => {
                if owner_col.owner_raw(chunk_idx, slot) == Some(raw) {
                    return Ok(ContainerSlotGuard::Owned(cg));
                }
            }
        }
    }
    Err(PersistError::Busy(
        "container owner concurrently changing during snapshot",
    ))
}
