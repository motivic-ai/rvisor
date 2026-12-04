//! The four column kinds (`atomic`, `guarded`, `private`, `frozen`), plus
//! per-row [`LockColumn`], container-owned [`ContainerGuardedColumn`], and
//! either-or-both [`DualGuardedColumn`].
//!
//! # Soundness summary
//! - [`AtomicColumn<K, A>`]: exposes only `&A` (never `&mut A`). Every slot in
//!   a published chunk holds `A::new_zeroed()` before publication (written per
//!   slot, or a zero-filled host region for the types the crate certifies as
//!   all-zero), and reuse resets via `A::reset_atomic(&self)`.
//! - [`GuardedColumn<K, T>`]: exposes `&T` / `&mut T` **only** through a
//!   matching lock guard (`RowReadGuard`, `RowWriteGuard`, `Sharded*Guard`, or
//!   `Global*Guard`) whose [`LockDomainId`](crate::lock::LockDomainId) equals
//!   the column's lock domain.
//! - [`ContainerGuardedColumn<C, K, T>`]: exposes `&T` / `&mut T` **only**
//!   through a guard on container `C`, after checking at run time that the
//!   row's recorded owner in [`OwnerColumn<K, C>`] equals the locked container.
//! - [`DualGuardedColumn<K, T>`]: exposes `&T` under **either** of two lock
//!   domains (`lock_a` or `lock_b`), and `&mut T` **only** when holding **both**
//!   exclusively.
//! - [`PrivateColumn<K, T>`]: mediated by [`OwnershipColumn<K>`] (`Running` /
//!   `Parked` / `Claimed`). The owning task thread accesses `&T` / `&mut T` via
//!   its non-`Sync` [`PrivateOwner<K>`] while `Running` (including across
//!   offline guest execution). Another thread accesses `&T` / `&mut T` only
//!   after claiming a `Parked` task (`Parked -> Claimed`).
//! - [`FrozenColumn<K, T>`]: written exclusively via
//!   [`DraftSlot`](crate::table::DraftSlot) before publication (`Release`),
//!   then read lock-free via `&T` under an
//!   [`OnlinePin`](crate::quiescence::OnlinePin) until reclaimed after
//!   quiescence.

mod atomic;
mod factory;
mod guarded;
mod lock;
mod ownership;
mod plain_storage;
mod snapshot;

pub use atomic::AtomicColumn;
pub use guarded::{
    ContainerGuardedColumn, DualGuardedColumn, FrozenColumn, GuardedColumn, OwnerColumn,
};
pub use lock::{LockColumn, RowReadGuard, RowWriteGuard, RowWriteGuardPair};
pub use ownership::{
    ClaimedPrivateGuard, OwnershipColumn, OwnershipState, OwnershipWord, ParkedOwner,
    PrivateColumn, PrivateOwner,
};
pub(crate) use snapshot::TableSnapshotCtx;
