//! Per-filesystem advisory lock backend hook (`#1465`, `#2898`) and
//! missed-wakeup-free [`LockWaker`] park/retry loop.

use core::sync::atomic::Ordering;
use core::time::Duration;
use std::sync::{Arc, Weak};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::host;
use rvisor_kernel_core::kind::{FileDescription, Task};
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::{ClockId, Deadline, WaitKind, WaitResult};

use super::{
    BackendOfdEntry, FileLocks, LOCK_EOF, LockKey, LockOwner, LockRange, RangeLock, RangeRequest,
    Unwait, Waiter,
};

/// Context identifying the locked file in a [`FileLockBackend`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct FileLockTarget {
    /// Filesystem-local inode number (`InodeMeta::ino`, e.g., `VolumeFs` `InodeId`).
    pub ino: u64,
    /// Filesystem-specific `InodeMeta::backend_id`.
    pub backend_id: u64,
    /// Open file description handle on which the syscall was issued.
    pub file: Handle<FileDescription>,
}

/// Outcome of a single non-blocking lock attempt on a [`FileLockBackend`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum FileLockOutcome {
    /// The lock (or unlock) was granted.
    Acquired,
    /// Another lock conflicts with this request.
    ///
    /// - For non-blocking calls (`F_SETLK`, `F_OFD_SETLK`, `LOCK_NB`), the kernel
    ///   returns `Errno::EAGAIN`.
    /// - For blocking calls (`F_SETLKW`, `F_OFD_SETLKW`, blocking `flock`), the
    ///   kernel parks the caller interruptibly (holding zero locks) until
    ///   [`LockWaker::wake_inode`] / [`LockWaker::wake_all`] fires or `retry_after`
    ///   elapses.
    Contended {
        /// Optional bounded retry interval for backends without push wakeups.
        /// `None` parks until explicitly woken via [`LockWaker`], a signal, or STW.
        retry_after: Option<Duration>,
    },
}

/// Cloneable wakeup handle supplied to a [`FileLockBackend`] when its filesystem
/// is mounted on a [`crate::vfs::Vfs`].
///
/// Backends call [`Self::wake_inode`] (or [`Self::wake_all`] on reconnect/session
/// reset) from any thread (such as a recall/notice driver) whenever a contended
/// lock may now be acquirable.
#[derive(Clone, Debug)]
pub struct LockWaker {
    locks: Weak<FileLocks>,
    space: u64,
}

impl LockWaker {
    pub(super) fn new(locks: &Arc<FileLocks>, space: u64) -> Self {
        Self {
            locks: Arc::downgrade(locks),
            space,
        }
    }

    /// Wake all tasks parked on [`FileLockOutcome::Contended`] for `ino` (both
    /// byte-range and `flock` waiters).
    pub fn wake_inode(&self, ino: u64) {
        if let Some(locks) = self.locks.upgrade() {
            locks.wake_backend_key(
                LockKey {
                    space: self.space,
                    id: ino,
                },
                None,
            );
        }
    }

    /// Wake byte-range lock (`F_SETLKW` / `F_OFD_SETLKW`) waiters on `ino`.
    pub fn wake_range(&self, ino: u64) {
        if let Some(locks) = self.locks.upgrade() {
            locks.wake_backend_key(
                LockKey {
                    space: self.space,
                    id: ino,
                },
                Some(false),
            );
        }
    }

    /// Wake `flock(2)` waiters on `ino`.
    pub fn wake_flock(&self, ino: u64) {
        if let Some(locks) = self.locks.upgrade() {
            locks.wake_backend_key(
                LockKey {
                    space: self.space,
                    id: ino,
                },
                Some(true),
            );
        }
    }

    /// Wake every waiter parked on any inode of this filesystem (for example after
    /// a transport reconnect or lease-table reset).
    pub fn wake_all(&self) {
        if let Some(locks) = self.locks.upgrade() {
            locks.wake_backend_space(self.space);
        }
    }
}

/// Optional per-filesystem advisory lock hook (`#1465`, `#2898`).
///
/// Local filesystems return `None` from [`crate::fs::FsBacking::file_lock_backend`]
/// and use the in-kernel [`FileLocks`] table directly with zero overhead.
/// Distributed filesystems (`VolumeFs`) or filesystems that reject advisory locks
/// (`BucketFs`) implement this trait.
///
/// All methods are invoked strictly outside `FileLocks` and VFS locks and with no
/// quiescence epoch pin held, so implementations may safely perform blocking RPCs.
pub trait FileLockBackend: Send + Sync {
    /// Invoked when the filesystem is mounted on a [`crate::vfs::Vfs`] so the
    /// backend can wake parked [`FileLockOutcome::Contended`] tasks via [`LockWaker`].
    fn bind_waker(&self, _waker: LockWaker) {}

    /// `F_GETLK` / `F_OFD_GETLK`: return the first conflicting lock (or for
    /// `kind == None` under `F_OFD_GETLK`, `owner`'s own lock), or `Ok(None)`.
    fn test_range(
        &self,
        target: FileLockTarget,
        range: LockRange,
        kind: Option<bool>,
        owner: LockOwner,
    ) -> Result<Option<RangeLock>, Errno>;

    /// `F_SETLK` / `F_SETLKW` / `F_OFD_SETLK` / `F_OFD_SETLKW` single attempt.
    ///
    /// When `blocking` is `true` and the lock is contended, implementations MUST
    /// return `Ok(FileLockOutcome::Contended { .. })` rather than sleeping
    /// uninterruptibly, so guest signals (`EINTR`) and stop-the-world unwinds work
    /// cleanly with zero kernel locks held.
    fn set_range(
        &self,
        target: FileLockTarget,
        req: RangeRequest,
        blocking: bool,
    ) -> Result<FileLockOutcome, Errno>;

    /// `flock(2)` single attempt (`kind = Some(false)` shared, `Some(true)`
    /// exclusive, `None` unlock).
    fn set_flock(
        &self,
        target: FileLockTarget,
        file: Handle<FileDescription>,
        kind: Option<bool>,
        blocking: bool,
    ) -> Result<FileLockOutcome, Errno>;

    /// Release all locks held by `owner` on `target`:
    /// - `LockOwner::Posix(fd_table_id)` when any fd referring to the file is closed;
    /// - `LockOwner::File(file)` when the last reference to the open file description
    ///   drops (must release both OFD range locks and `flock` locks for `file`).
    fn release_owner(&self, target: FileLockTarget, owner: LockOwner);
}

/// Ready-made [`FileLockBackend`] that rejects all `fcntl` and `flock` lock calls
/// with `Errno::EOPNOTSUPP` (intended for cloud-bucket mounts such as `BucketFs`).
#[derive(Copy, Clone, Debug, Default)]
pub struct UnsupportedFileLockBackend;

impl FileLockBackend for UnsupportedFileLockBackend {
    fn test_range(
        &self,
        _target: FileLockTarget,
        _range: LockRange,
        _kind: Option<bool>,
        _owner: LockOwner,
    ) -> Result<Option<RangeLock>, Errno> {
        Err(Errno::EOPNOTSUPP)
    }

    fn set_range(
        &self,
        _target: FileLockTarget,
        _req: RangeRequest,
        _blocking: bool,
    ) -> Result<FileLockOutcome, Errno> {
        Err(Errno::EOPNOTSUPP)
    }

    fn set_flock(
        &self,
        _target: FileLockTarget,
        _file: Handle<FileDescription>,
        _kind: Option<bool>,
        _blocking: bool,
    ) -> Result<FileLockOutcome, Errno> {
        Err(Errno::EOPNOTSUPP)
    }

    fn release_owner(&self, _target: FileLockTarget, _owner: LockOwner) {}
}

struct BackendAcquireGuard<'a>(&'a FileLocks);

impl<'a> BackendAcquireGuard<'a> {
    fn enter(locks: &'a FileLocks) -> Self {
        locks
            .backend_acquires_inflight
            .fetch_add(1, Ordering::SeqCst);
        locks.backend_acquire_gen.fetch_add(1, Ordering::SeqCst);
        Self(locks)
    }
}

impl Drop for BackendAcquireGuard<'_> {
    fn drop(&mut self) {
        self.0.backend_acquire_gen.fetch_add(1, Ordering::SeqCst);
        self.0
            .backend_acquires_inflight
            .fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Copy, Clone)]
struct UnlockSnapshot {
    gen_before: u64,
    inflight_before: usize,
}

impl FileLocks {
    fn snapshot_unlock(&self) -> UnlockSnapshot {
        let inflight_before = self.backend_acquires_inflight.load(Ordering::SeqCst);
        let gen_before = self.backend_acquire_gen.load(Ordering::SeqCst);
        UnlockSnapshot {
            gen_before,
            inflight_before,
        }
    }

    fn no_overlapping_acquire(&self, snap: UnlockSnapshot) -> bool {
        snap.inflight_before == 0
            && self.backend_acquires_inflight.load(Ordering::SeqCst) == 0
            && self.backend_acquire_gen.load(Ordering::SeqCst) == snap.gen_before
    }

    /// Create a [`LockWaker`] targeting lock space `space` (typically `fs.id().raw()`).
    pub fn waker_for_space(self: &Arc<Self>, space: u64) -> LockWaker {
        LockWaker::new(self, space)
    }

    pub(super) fn wake_backend_key(&self, key: LockKey, flock_filter: Option<bool>) {
        self.backend_wake_gen.fetch_add(1, Ordering::SeqCst);
        self.run(|st, wake| match flock_filter {
            Some(flock) => st.wake(key, flock, wake),
            None => {
                st.wake(key, false, wake);
                st.wake(key, true, wake);
            }
        });
    }

    pub(super) fn wake_backend_space(&self, space: u64) {
        self.backend_wake_gen.fetch_add(1, Ordering::SeqCst);
        self.run(|st, wake| {
            st.waiters.retain(|w| {
                if w.key.space == space {
                    wake.push(w.task);
                    false
                } else {
                    true
                }
            });
        });
    }

    fn record_backend_range_outcome(
        &self,
        key: LockKey,
        target: FileLockTarget,
        req: RangeRequest,
        backend: &Arc<dyn FileLockBackend>,
        unlock_snap: Option<UnlockSnapshot>,
    ) {
        self.run(|st, _wake| {
            if req.kind.is_some() {
                let owners = st.backend_holders.entry(key).or_default();
                owners.entry(req.owner).or_default().range = true;
                if let LockOwner::File(file) = req.owner {
                    st.backend_ofds
                        .entry(file)
                        .or_insert_with(|| BackendOfdEntry {
                            key,
                            target,
                            backend: Arc::clone(backend),
                        });
                }
            } else if req.range.start == 0
                && req.range.end == LOCK_EOF
                && unlock_snap.is_some_and(|s| self.no_overlapping_acquire(s))
                && let Some(owners) = st.backend_holders.get_mut(&key)
            {
                if let Some(flags) = owners.get_mut(&req.owner) {
                    flags.range = false;
                    if flags.is_empty() {
                        owners.remove(&req.owner);
                        if let LockOwner::File(file) = req.owner {
                            st.backend_ofds.remove(&file);
                        }
                    }
                }
                if owners.is_empty() {
                    st.backend_holders.remove(&key);
                }
            }
        });
        // Unlock or downgrade (write -> read) may allow parked waiters to proceed.
        if req.kind != Some(true) {
            self.wake_backend_key(key, Some(false));
        }
    }

    fn record_backend_flock_outcome(
        &self,
        key: LockKey,
        target: FileLockTarget,
        file: Handle<FileDescription>,
        kind: Option<bool>,
        backend: &Arc<dyn FileLockBackend>,
        unlock_snap: Option<UnlockSnapshot>,
    ) {
        let owner = LockOwner::File(file);
        self.run(|st, _wake| {
            if kind.is_some() {
                let owners = st.backend_holders.entry(key).or_default();
                owners.entry(owner).or_default().flock = true;
                st.backend_ofds
                    .entry(file)
                    .or_insert_with(|| BackendOfdEntry {
                        key,
                        target,
                        backend: Arc::clone(backend),
                    });
            } else if unlock_snap.is_some_and(|s| self.no_overlapping_acquire(s))
                && let Some(owners) = st.backend_holders.get_mut(&key)
            {
                if let Some(flags) = owners.get_mut(&owner) {
                    flags.flock = false;
                    if flags.is_empty() {
                        owners.remove(&owner);
                        st.backend_ofds.remove(&file);
                    }
                }
                if owners.is_empty() {
                    st.backend_holders.remove(&key);
                }
            }
        });
        if kind != Some(true) {
            self.wake_backend_key(key, Some(true));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn wait_backend(
        &self,
        key: LockKey,
        flock: bool,
        lock_owner: LockOwner,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        mut attempt: impl FnMut() -> Result<FileLockOutcome, Errno>,
    ) -> Result<(), Errno> {
        let task = owner.handle();
        let _unwait = Unwait(self, task);
        loop {
            let gen_before = self.backend_wake_gen.load(Ordering::SeqCst);
            let ticket = self.tasks.prepare_wait(task);
            match attempt()? {
                FileLockOutcome::Acquired => return Ok(()),
                FileLockOutcome::Contended { retry_after } => {
                    let already_woken = self.run(|st, _wake| {
                        if self.backend_wake_gen.load(Ordering::SeqCst) != gen_before {
                            return true;
                        }
                        st.unwait(task);
                        st.waiters.push(Waiter {
                            task,
                            key,
                            flock,
                            owner: lock_owner,
                            blocker: None,
                        });
                        false
                    });
                    if already_woken {
                        continue;
                    }
                    let deadline = retry_after.map(|dur| {
                        let delta = u64::try_from(dur.as_nanos()).unwrap_or(u64::MAX);
                        Deadline::new(
                            ClockId::Monotonic,
                            host().monotonic_nanos().saturating_add(delta),
                        )
                    });
                    match self.tasks.wait_with_ticket(
                        owner,
                        thread,
                        ticket,
                        WaitKind::Interruptible,
                        deadline,
                    ) {
                        WaitResult::Woken | WaitResult::TimedOut => {}
                        WaitResult::InterruptedBySignal => return Err(Errno::EINTR),
                        WaitResult::InterruptedByStop => return Err(Errno::ERESTARTNOINTR),
                    }
                }
            }
        }
    }

    pub(super) fn set_backend_range(
        &self,
        key: LockKey,
        target: FileLockTarget,
        backend: &Arc<dyn FileLockBackend>,
        req: RangeRequest,
    ) -> Result<(), Errno> {
        let _acq = req.kind.is_some().then(|| BackendAcquireGuard::enter(self));
        let unlock_snap = req.kind.is_none().then(|| self.snapshot_unlock());
        match backend.set_range(target, req, false)? {
            FileLockOutcome::Acquired => {
                self.record_backend_range_outcome(key, target, req, backend, unlock_snap);
                Ok(())
            }
            FileLockOutcome::Contended { .. } => Err(Errno::EAGAIN),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn set_backend_range_wait(
        &self,
        key: LockKey,
        target: FileLockTarget,
        backend: &Arc<dyn FileLockBackend>,
        req: RangeRequest,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<(), Errno> {
        let _acq = req.kind.is_some().then(|| BackendAcquireGuard::enter(self));
        let unlock_snap = req.kind.is_none().then(|| self.snapshot_unlock());
        self.wait_backend(key, false, req.owner, owner, thread, || {
            backend.set_range(target, req, true)
        })?;
        self.record_backend_range_outcome(key, target, req, backend, unlock_snap);
        Ok(())
    }

    pub(super) fn set_backend_flock(
        &self,
        key: LockKey,
        target: FileLockTarget,
        backend: &Arc<dyn FileLockBackend>,
        file: Handle<FileDescription>,
        kind: Option<bool>,
    ) -> Result<(), Errno> {
        let _acq = kind.is_some().then(|| BackendAcquireGuard::enter(self));
        let unlock_snap = kind.is_none().then(|| self.snapshot_unlock());
        match backend.set_flock(target, file, kind, false)? {
            FileLockOutcome::Acquired => {
                self.record_backend_flock_outcome(key, target, file, kind, backend, unlock_snap);
                Ok(())
            }
            FileLockOutcome::Contended { .. } => Err(Errno::EAGAIN),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn set_backend_flock_wait(
        &self,
        key: LockKey,
        target: FileLockTarget,
        backend: &Arc<dyn FileLockBackend>,
        file: Handle<FileDescription>,
        kind: Option<bool>,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<(), Errno> {
        let _acq = kind.is_some().then(|| BackendAcquireGuard::enter(self));
        let unlock_snap = kind.is_none().then(|| self.snapshot_unlock());
        self.wait_backend(key, true, LockOwner::File(file), owner, thread, || {
            backend.set_flock(target, file, kind, true)
        })?;
        self.record_backend_flock_outcome(key, target, file, kind, backend, unlock_snap);
        Ok(())
    }

    /// Release `owner`'s backend-managed locks on `key`, skipping the backend call
    /// entirely if `owner` never acquired a lock on `key`.
    pub(super) fn release_backend_owner(
        &self,
        key: LockKey,
        target: FileLockTarget,
        owner: LockOwner,
        backend: &Arc<dyn FileLockBackend>,
    ) {
        let had_lock = self.run(|st, _wake| {
            let Some(owners) = st.backend_holders.get_mut(&key) else {
                return false;
            };
            let removed = owners.remove(&owner).is_some();
            if owners.is_empty() {
                st.backend_holders.remove(&key);
            }
            if removed && let LockOwner::File(file) = owner {
                st.backend_ofds.remove(&file);
            }
            removed
        });
        if had_lock {
            backend.release_owner(target, owner);
            self.wake_backend_key(key, None);
        }
    }
}
