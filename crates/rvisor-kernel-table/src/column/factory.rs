use core::marker::PhantomData;
use std::sync::{Arc, Weak};

use rvisor_kernel_core::{HostError, LockLevel, ObjectKind};

use crate::handle::AtomicHandle;
use crate::lock::{
    LockDomainAccess, LockDomainId, RowLock, ShardedLeafLocks, register_lock_domain,
};
use crate::persist::{ColumnKind, ColumnSpec};
use crate::plain::{
    AtomicRow, CachePadded, Plain, is_atomic_direct_map_compatible, is_plain_direct_map_compatible,
};
use crate::storage::ChunkedArray;
use crate::table::Table;

use super::atomic::{AtomicColumn, AtomicStorage};
use super::guarded::{
    ContainerGuardedColumn, DualGuardedColumn, FrozenColumn, GuardedColumn, OwnerColumn,
};
use super::lock::{DenseLockStorage, LockColumn, LockStorageInner, PaddedLockStorage};
use super::ownership::{OwnershipColumn, OwnershipWord, PrivateColumn};
use super::plain_storage::PlainStorage;
use super::snapshot::{OwnerColumnSnapshotBinding, OwnershipColumnAccess, PlainDumpPolicy};

// ===========================================================================
// Table<K> column-factory methods
// ===========================================================================

impl<K: ObjectKind> Table<K> {
    fn add_atomic_column_inner<A: AtomicRow>(
        &self,
        spec: Option<ColumnSpec>,
        kind: ColumnKind,
    ) -> Result<AtomicColumn<K, A>, HostError> {
        self.add_atomic_column_inner_with_hook(spec, kind, |_| {})
    }

    fn add_atomic_column_inner_with_hook<A: AtomicRow>(
        &self,
        spec: Option<ColumnSpec>,
        kind: ColumnKind,
        on_registered: impl FnOnce(&Arc<AtomicStorage<A>>),
    ) -> Result<AtomicColumn<K, A>, HostError> {
        let shift = self.chunk_shift();
        let quiescence = Arc::clone(self.quiescence());
        let (_, storage) = self.register_column_with_on_state(
            spec,
            kind,
            A::PLAIN_SIZE,
            core::mem::size_of::<A>(),
            is_atomic_direct_map_compatible::<A>(),
            |descriptor| {
                Arc::new(AtomicStorage {
                    descriptor,
                    chunks: ChunkedArray::new(shift),
                    quiescence,
                })
            },
            on_registered,
        )?;
        Ok(AtomicColumn {
            table_id: self.table_id(),
            storage,
            _kind: PhantomData,
        })
    }

    fn add_plain_storage<T: Plain>(
        &self,
        spec: Option<ColumnSpec>,
        kind: ColumnKind,
        policy: PlainDumpPolicy,
    ) -> Result<Arc<PlainStorage<T>>, HostError> {
        let shift = self.chunk_shift();
        let snap_ctx = self.snapshot_ctx();
        let (_, storage) = self.register_column_with(
            spec,
            kind,
            T::PLAIN_SIZE,
            core::mem::size_of::<T>(),
            is_plain_direct_map_compatible::<T>(),
            |descriptor| {
                Arc::new(PlainStorage {
                    descriptor,
                    chunks: ChunkedArray::new(shift),
                    policy,
                    snap_ctx,
                })
            },
        )?;
        Ok(storage)
    }

    /// Attach a new lock-free [`AtomicColumn<K, A>`] to this table.
    pub fn add_atomic_column<A: AtomicRow>(&self) -> Result<AtomicColumn<K, A>, HostError> {
        self.add_atomic_column_inner(None, ColumnKind::Atomic)
    }

    /// Attach a named [`AtomicColumn<K, A>`] with explicit schema metadata.
    pub fn add_named_atomic_column<A: AtomicRow>(
        &self,
        spec: impl Into<ColumnSpec>,
    ) -> Result<AtomicColumn<K, A>, HostError> {
        self.add_atomic_column_inner(Some(spec.into()), ColumnKind::Atomic)
    }

    /// Attach a dense (4 bytes/row) per-row [`LockColumn<K>`] at `level`.
    pub fn add_lock_column(&self, level: LockLevel) -> Result<LockColumn<K>, HostError> {
        self.add_lock_column_inner(None, level)
    }

    /// Attach a named dense (4 bytes/row) per-row [`LockColumn<K>`] at `level`
    /// (`persisted == false`).
    pub fn add_named_lock_column(
        &self,
        spec: impl Into<ColumnSpec>,
        level: LockLevel,
    ) -> Result<LockColumn<K>, HostError> {
        self.add_lock_column_inner(Some(spec.into()), level)
    }

    fn add_lock_column_inner(
        &self,
        spec: Option<ColumnSpec>,
        level: LockLevel,
    ) -> Result<LockColumn<K>, HostError> {
        let shift = self.chunk_shift();
        let domain = LockDomainId::next();
        let quiescence = Arc::clone(self.quiescence());
        let (_, storage) = self.register_column_with_on_state(
            spec,
            ColumnKind::LockDense,
            core::mem::size_of::<RowLock>(),
            core::mem::size_of::<RowLock>(),
            false,
            |descriptor| {
                Arc::new(DenseLockStorage {
                    descriptor,
                    domain,
                    quiescence,
                    chunks: ChunkedArray::new(shift),
                })
            },
            |storage| {
                let weak: Weak<dyn LockDomainAccess> =
                    Arc::downgrade(storage) as Weak<dyn LockDomainAccess>;
                register_lock_domain(domain, weak);
            },
        )?;
        Ok(LockColumn {
            table_id: self.table_id(),
            level,
            domain,
            storage: LockStorageInner::Dense(storage),
            _kind: PhantomData,
        })
    }

    /// Attach a cache-line-padded (64 bytes/row) per-row [`LockColumn<K>`] at
    /// `level` (eliminates false sharing on neighbouring-row lock writes).
    pub fn add_padded_lock_column(&self, level: LockLevel) -> Result<LockColumn<K>, HostError> {
        self.add_padded_lock_column_inner(None, level)
    }

    /// Attach a named cache-line-padded (64 bytes/row) per-row
    /// [`LockColumn<K>`] at `level` (`persisted == false`).
    pub fn add_named_padded_lock_column(
        &self,
        spec: impl Into<ColumnSpec>,
        level: LockLevel,
    ) -> Result<LockColumn<K>, HostError> {
        self.add_padded_lock_column_inner(Some(spec.into()), level)
    }

    fn add_padded_lock_column_inner(
        &self,
        spec: Option<ColumnSpec>,
        level: LockLevel,
    ) -> Result<LockColumn<K>, HostError> {
        let shift = self.chunk_shift();
        let domain = LockDomainId::next();
        let quiescence = Arc::clone(self.quiescence());
        let (_, storage) = self.register_column_with_on_state(
            spec,
            ColumnKind::LockPadded,
            core::mem::size_of::<RowLock>(),
            core::mem::size_of::<CachePadded<RowLock>>(),
            false,
            |descriptor| {
                Arc::new(PaddedLockStorage {
                    descriptor,
                    domain,
                    quiescence,
                    chunks: ChunkedArray::new(shift),
                })
            },
            |storage| {
                let weak: Weak<dyn LockDomainAccess> =
                    Arc::downgrade(storage) as Weak<dyn LockDomainAccess>;
                register_lock_domain(domain, weak);
            },
        )?;
        Ok(LockColumn {
            table_id: self.table_id(),
            level,
            domain,
            storage: LockStorageInner::Padded(storage),
            _kind: PhantomData,
        })
    }

    /// Attach a [`GuardedColumn<K, T>`] protected by lock domain `lock_domain`
    /// (from a `LockColumn::domain()`, `ShardedLock::domain()`, or
    /// `GlobalLock::domain()`).
    pub fn add_guarded_column<T: Plain>(
        &self,
        lock_domain: LockDomainId,
    ) -> Result<GuardedColumn<K, T>, HostError> {
        let storage = self.add_plain_storage::<T>(
            None,
            ColumnKind::Guarded,
            PlainDumpPolicy::Guarded { lock_domain },
        )?;
        Ok(GuardedColumn {
            table_id: self.table_id(),
            lock_domain,
            storage,
            _kind: PhantomData,
        })
    }

    /// Attach a named [`GuardedColumn<K, T>`] with explicit schema metadata.
    pub fn add_named_guarded_column<T: Plain>(
        &self,
        spec: impl Into<ColumnSpec>,
        lock_domain: LockDomainId,
    ) -> Result<GuardedColumn<K, T>, HostError> {
        let storage = self.add_plain_storage::<T>(
            Some(spec.into()),
            ColumnKind::Guarded,
            PlainDumpPolicy::Guarded { lock_domain },
        )?;
        Ok(GuardedColumn {
            table_id: self.table_id(),
            lock_domain,
            storage,
            _kind: PhantomData,
        })
    }

    fn add_owner_column_inner<C: ObjectKind>(
        &self,
        spec: Option<ColumnSpec>,
        container_lock: &LockColumn<C>,
    ) -> Result<OwnerColumn<K, C>, HostError> {
        let attach_locks = Arc::new(ShardedLeafLocks::new());
        let container_lock_domain = container_lock.domain();
        let snap_ctx = self.snapshot_ctx();
        let attach_locks_reg = Arc::clone(&attach_locks);
        let owners = self.add_atomic_column_inner_with_hook::<AtomicHandle<C>>(
            spec,
            ColumnKind::Owner,
            move |storage| {
                let binding = Arc::new(OwnerColumnSnapshotBinding {
                    owners: Arc::clone(storage),
                    attach_locks: attach_locks_reg,
                });
                snap_ctx.register_owner_col(container_lock_domain, binding);
            },
        )?;
        Ok(OwnerColumn {
            table_id: self.table_id(),
            container_lock_domain,
            owners,
            attach_locks,
        })
    }

    /// Attach an [`OwnerColumn<K, C>`] recording which container row `C` owns
    /// each row of this table (for Guard Form 2).
    pub fn add_owner_column<C: ObjectKind>(
        &self,
        container_lock: &LockColumn<C>,
    ) -> Result<OwnerColumn<K, C>, HostError> {
        self.add_owner_column_inner(None, container_lock)
    }

    /// Attach a named [`OwnerColumn<K, C>`] with explicit schema metadata.
    pub fn add_named_owner_column<C: ObjectKind>(
        &self,
        spec: impl Into<ColumnSpec>,
        container_lock: &LockColumn<C>,
    ) -> Result<OwnerColumn<K, C>, HostError> {
        self.add_owner_column_inner(Some(spec.into()), container_lock)
    }

    /// Attach a [`ContainerGuardedColumn<C, K, T>`] guarded by the lock of the
    /// container row recorded in `owner_col` (Guard Form 2).
    pub fn add_container_guarded_column<C: ObjectKind, T: Plain>(
        &self,
        container_lock: &LockColumn<C>,
    ) -> Result<ContainerGuardedColumn<C, K, T>, HostError> {
        let storage = self.add_plain_storage::<T>(
            None,
            ColumnKind::ContainerGuarded,
            PlainDumpPolicy::ContainerGuarded {
                container_lock_domain: container_lock.domain(),
            },
        )?;
        Ok(ContainerGuardedColumn {
            table_id: self.table_id(),
            container_lock_domain: container_lock.domain(),
            storage,
            _markers: PhantomData,
        })
    }

    /// Attach a named [`ContainerGuardedColumn<C, K, T>`] with explicit schema
    /// metadata.
    pub fn add_named_container_guarded_column<C: ObjectKind, T: Plain>(
        &self,
        spec: impl Into<ColumnSpec>,
        container_lock: &LockColumn<C>,
    ) -> Result<ContainerGuardedColumn<C, K, T>, HostError> {
        let storage = self.add_plain_storage::<T>(
            Some(spec.into()),
            ColumnKind::ContainerGuarded,
            PlainDumpPolicy::ContainerGuarded {
                container_lock_domain: container_lock.domain(),
            },
        )?;
        Ok(ContainerGuardedColumn {
            table_id: self.table_id(),
            container_lock_domain: container_lock.domain(),
            storage,
            _markers: PhantomData,
        })
    }

    /// Attach a [`DualGuardedColumn<K, T>`] readable under either `lock_a` or
    /// `lock_b`, and writable only under both (Guard Form 3).
    pub fn add_dual_guarded_column<T: Plain>(
        &self,
        lock_a: LockDomainId,
        lock_b: LockDomainId,
    ) -> Result<DualGuardedColumn<K, T>, HostError> {
        assert_ne!(
            lock_a, lock_b,
            "DualGuardedColumn requires two distinct lock domains"
        );
        let storage = self.add_plain_storage::<T>(
            None,
            ColumnKind::DualGuarded,
            PlainDumpPolicy::DualGuarded { lock_a, lock_b },
        )?;
        Ok(DualGuardedColumn {
            table_id: self.table_id(),
            lock_a,
            lock_b,
            storage,
            _kind: PhantomData,
        })
    }

    /// Attach a named [`DualGuardedColumn<K, T>`] with explicit schema metadata.
    pub fn add_named_dual_guarded_column<T: Plain>(
        &self,
        spec: impl Into<ColumnSpec>,
        lock_a: LockDomainId,
        lock_b: LockDomainId,
    ) -> Result<DualGuardedColumn<K, T>, HostError> {
        assert_ne!(
            lock_a, lock_b,
            "DualGuardedColumn requires two distinct lock domains"
        );
        let storage = self.add_plain_storage::<T>(
            Some(spec.into()),
            ColumnKind::DualGuarded,
            PlainDumpPolicy::DualGuarded { lock_a, lock_b },
        )?;
        Ok(DualGuardedColumn {
            table_id: self.table_id(),
            lock_a,
            lock_b,
            storage,
            _kind: PhantomData,
        })
    }

    fn add_ownership_column_inner(
        &self,
        spec: Option<ColumnSpec>,
    ) -> Result<OwnershipColumn<K>, HostError> {
        let bind_locks = Arc::new(ShardedLeafLocks::new());
        let snap_ctx = self.snapshot_ctx();
        let bind_locks_reg = Arc::clone(&bind_locks);
        let words = self.add_atomic_column_inner_with_hook::<OwnershipWord>(
            spec,
            ColumnKind::Ownership,
            move |storage| {
                let access = Arc::new(OwnershipColumnAccess {
                    words: Arc::clone(storage),
                    bind_locks: bind_locks_reg,
                });
                snap_ctx.register_ownership_col(access);
            },
        )?;
        Ok(OwnershipColumn {
            table_id: self.table_id(),
            words,
            bind_locks,
        })
    }

    /// Attach an [`OwnershipColumn<K>`] (`Running` / `Parked` / `Claimed`) to
    /// mediate [`PrivateColumn`] access for rows of this table.
    pub fn add_ownership_column(&self) -> Result<OwnershipColumn<K>, HostError> {
        self.add_ownership_column_inner(None)
    }

    /// Attach a named [`OwnershipColumn<K>`] with explicit schema metadata.
    pub fn add_named_ownership_column(
        &self,
        spec: impl Into<ColumnSpec>,
    ) -> Result<OwnershipColumn<K>, HostError> {
        self.add_ownership_column_inner(Some(spec.into()))
    }

    /// Attach a task-private [`PrivateColumn<K, T>`] to this table.
    pub fn add_private_column<T: Plain>(&self) -> Result<PrivateColumn<K, T>, HostError> {
        let storage =
            self.add_plain_storage::<T>(None, ColumnKind::Private, PlainDumpPolicy::Private)?;
        Ok(PrivateColumn {
            table_id: self.table_id(),
            storage,
            _kind: PhantomData,
        })
    }

    /// Attach a named [`PrivateColumn<K, T>`] with explicit schema metadata.
    pub fn add_named_private_column<T: Plain>(
        &self,
        spec: impl Into<ColumnSpec>,
    ) -> Result<PrivateColumn<K, T>, HostError> {
        let storage = self.add_plain_storage::<T>(
            Some(spec.into()),
            ColumnKind::Private,
            PlainDumpPolicy::Private,
        )?;
        Ok(PrivateColumn {
            table_id: self.table_id(),
            storage,
            _kind: PhantomData,
        })
    }

    /// Attach an immutable-after-publish [`FrozenColumn<K, T>`] to this table.
    pub fn add_frozen_column<T: Plain>(&self) -> Result<FrozenColumn<K, T>, HostError> {
        let storage =
            self.add_plain_storage::<T>(None, ColumnKind::Frozen, PlainDumpPolicy::Frozen)?;
        Ok(FrozenColumn {
            table_id: self.table_id(),
            storage,
            _kind: PhantomData,
        })
    }

    /// Attach a named [`FrozenColumn<K, T>`] with explicit schema metadata.
    pub fn add_named_frozen_column<T: Plain>(
        &self,
        spec: impl Into<ColumnSpec>,
    ) -> Result<FrozenColumn<K, T>, HostError> {
        let storage = self.add_plain_storage::<T>(
            Some(spec.into()),
            ColumnKind::Frozen,
            PlainDumpPolicy::Frozen,
        )?;
        Ok(FrozenColumn {
            table_id: self.table_id(),
            storage,
            _kind: PhantomData,
        })
    }
}
