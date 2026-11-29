//! Columnar object tables, handles, guards, containers, quiescence, and
//! persistence for rvisor (`rvisor-kernel-table`, Packages R1 & S2).
//!
//! # Architecture overview
//! - [`Handle<K>`] & [`AtomicHandle<K>`]: 8-byte typed handles (`index` +
//!   `generation`), local to a [`TableSet`]. Live generations are odd, free
//!   generations are even, and slots saturate at [`RETIRED_GEN`] so stale
//!   handles can never resolve to newly allocated rows.
//! - [`Plain`] & [`AtomicRow`]: safe zero-padding row traits with compile-time
//!   layout enforcement via [`define_plain!`] and [`define_atomic_row!`], usable
//!   by `#![forbid(unsafe_code)]` downstream kernel crates.
//! - **Four column kinds:** [`AtomicColumn`], [`GuardedColumn`],
//!   [`PrivateColumn`] (mediated by [`OwnershipColumn`]), and [`FrozenColumn`].
//! - **Three guard forms & lock ordering:** own-row [`LockColumn`],
//!   container-owned [`ContainerGuardedColumn`] + [`OwnerColumn`], and
//!   either-or-both [`DualGuardedColumn`], plus [`GlobalLock`] and
//!   [`ShardedLock`], supporting `downgrade()`, early outer release, and
//!   [`rvisor_kernel_core::LockLevel`] ordering enforcement.
//! - **Arm64-safe seqlock:** centralized [`SeqLock`] with explicit
//!   `Acquire`/`Release` fences.
//! - **Quiescence:** [`QuiescenceDomain`] with RAII [`RegisteredThread`],
//!   online/offline transitions, parking hooks, and snapshot safe-point flush.
//! - **Table-backed containers:** [`ListHead`]/[`ListLinks`],
//!   [`AtomicCellMap`]/[`AtomicCellSlab`], [`ChainedHashTable`],
//!   [`SparseRadixArray`], and [`DeferredList`]/[`DeferredPool`].
//! - **Table persistence (Package S2):** [`TableSchemaDescriptor`] and
//!   [`ColumnDescriptor`] (never persisting [`LockColumn`]s), dirty-page
//!   queries via `Host::dirty_pages`, deterministic full & incremental delta
//!   dump/restore (in-memory or lazy `Host::map_readonly_private` clones), and
//!   [`TableSchemaUpgrade`] hooks for `rvisor-warden-snapshot`.
//! - **Rule H1:** all backing memory, base mapping, and dirty-page queries flow
//!   strictly through `rvisor_kernel_core::host()`.

pub mod column;
pub mod containers;
pub mod handle;
pub mod lock;
pub mod persist;
pub mod plain;
pub mod quiescence;
pub mod seqlock;
pub mod storage;
pub mod table;

pub use column::{
    AtomicColumn, ClaimedPrivateGuard, ContainerGuardedColumn, DualGuardedColumn, FrozenColumn,
    GuardedColumn, LockColumn, OwnerColumn, OwnershipColumn, OwnershipState, OwnershipWord,
    ParkedOwner, PrivateColumn, PrivateOwner, RowReadGuard, RowWriteGuard, RowWriteGuardPair,
};
pub use containers::{
    AtomicCellMap, AtomicCellSlab, ChainedHashTable, DeferredList, DeferredPool, DeferredWork,
    ListHead, ListLinks,
};
pub use handle::{AtomicHandle, Handle};
pub use lock::{
    GlobalLock, GlobalReadGuard, GlobalWriteGuard, LockDomainId, LockDomainMismatchError,
    LockOrderError, OwnerMismatchError, ReadLockToken, RowLock, ShardedLock, ShardedReadGuard,
    ShardedWriteGuard, WriteLockToken, held_lock_count, is_holding_lock_level, max_held_lock_level,
    set_thread_lock_order_checking,
};
pub use persist::{
    AdditiveZeroUpgrade, BaseChunkPlacement, ChunkFreeState, ColumnDescriptor, ColumnDirtyPages,
    ColumnKind, ColumnSpec, ColumnUpgradePlan, DeltaChunkMode, DirtyPageSlice, PersistError,
    SNAPSHOT_MAGIC, SNAPSHOT_PAGE_SIZE, SNAPSHOT_PREAMBLE_LEN, SnapshotImageKind, SourceRowView,
    TableBaseLayout, TableDirtySnapshot, TableSchemaDescriptor, TableSchemaUpgrade,
    TableSnapshotInfo, inspect_snapshot, parse_base_layout, parse_base_layout_header_only,
};
pub use plain::{AtomicRow, CachePadded, DirectMapSafe, Plain};
pub use quiescence::{
    MAX_REGISTERED_THREADS, OfflineGuard, OnlinePin, QuiescenceDomain, RegisteredThread,
};
pub use seqlock::{SeqLock, SeqStamp, SeqWriteGuard};
pub use storage::{DIRECT_CHUNKS, MAX_CHUNKS, SparseRadixArray};
pub use table::{
    ChunkDirEntry, ChunkState, DraftSlot, Header, LiveSlot, MAX_LIVE_GEN, RETIRED_GEN, Table,
    TableConfig, TableId, TableSet, TableSetId, TableStats,
};
