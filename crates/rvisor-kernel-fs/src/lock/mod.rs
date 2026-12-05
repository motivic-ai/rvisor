//! Advisory file locks: POSIX record locks (`F_SETLK`), open file description
//! locks (`F_OFD_SETLK`) and `flock(2)`, keyed by the file they lock.
//!
//! - POSIX locks belong to an [`FdTable`] (Linux `files_struct`): closing any fd of
//!   the file through that table drops them all ([`Vfs::release_posix_locks`]).
//! - OFD and `flock` locks belong to a [`FileDescription`] and go away with its last
//!   reference ([`FileReleaseHook`]).
//! - Local filesystems store byte ranges of one file in a start-sorted `Vec`
//!   ([`RangeLocks`]); see this crate's `BENCHMARKS.md` for the comparison with a
//!   segment `BTreeMap`.
//! - Filesystems that coordinate locks remotely (such as `VolumeFs`) or reject
//!   advisory locks (such as `BucketFs`) supply a [`FileLockBackend`] through
//!   [`crate::fs::FsBacking::file_lock_backend`]; blocking calls park on
//!   [`FileLockOutcome::Contended`] and resume via [`LockWaker`].
//! - Waiters park in [`WaitKind::Interruptible`] and retry after every release on
//!   their file; nothing is held across the wait, so a signal or a stop-the-world
//!   unwind leaves no trace.

mod backend;
mod vfs;

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering, fence};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{FileDescription, Task};
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::{TaskTables, WaitKind, WaitResult};

use crate::abi::SEEK_SET;
use crate::file::FileReleaseHook;

pub use backend::{
    FileLockBackend, FileLockOutcome, FileLockTarget, LockWaker, UnsupportedFileLockBackend,
};

pub const EDEADLK: Errno = Errno(35);
pub const ENOLCK: Errno = Errno(37);
pub const EOVERFLOW: Errno = Errno(75);

pub const F_GETLK: i32 = 5;
pub const F_SETLK: i32 = 6;
pub const F_SETLKW: i32 = 7;
pub const F_OFD_GETLK: i32 = 36;
pub const F_OFD_SETLK: i32 = 37;
pub const F_OFD_SETLKW: i32 = 38;

pub const F_RDLCK: i16 = 0;
pub const F_WRLCK: i16 = 1;
pub const F_UNLCK: i16 = 2;

pub const LOCK_SH: u32 = 1;
pub const LOCK_EX: u32 = 2;
pub const LOCK_NB: u32 = 4;
pub const LOCK_UN: u32 = 8;
pub const LOCK_MAND: u32 = 32;

/// One past the last lockable byte (`OFFSET_MAX + 1`): the end of an `l_len == 0` lock.
pub const LOCK_EOF: u64 = 1 << 63;

/// Size of Linux `struct flock` (identical on x86-64 and arm64; neither has `F_GETLK64`).
pub const FLOCK_LEN: usize = 32;

/// Linux `struct flock`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct Flock {
    pub l_type: i16,
    pub l_whence: i16,
    pub l_start: i64,
    pub l_len: i64,
    pub l_pid: i32,
}

impl Flock {
    pub fn decode(b: &[u8; FLOCK_LEN]) -> Self {
        let i64_at = |o: usize| i64::from_le_bytes(b[o..o + 8].try_into().unwrap());
        Self {
            l_type: i16::from_le_bytes([b[0], b[1]]),
            l_whence: i16::from_le_bytes([b[2], b[3]]),
            l_start: i64_at(8),
            l_len: i64_at(16),
            l_pid: i32::from_le_bytes(b[24..28].try_into().unwrap()),
        }
    }

    pub fn encode(&self) -> [u8; FLOCK_LEN] {
        let mut b = [0u8; FLOCK_LEN];
        b[0..2].copy_from_slice(&self.l_type.to_le_bytes());
        b[2..4].copy_from_slice(&self.l_whence.to_le_bytes());
        b[8..16].copy_from_slice(&self.l_start.to_le_bytes());
        b[16..24].copy_from_slice(&self.l_len.to_le_bytes());
        b[24..28].copy_from_slice(&self.l_pid.to_le_bytes());
        b
    }

    /// Resolve `l_start`/`l_len` against `base` (already chosen by `l_whence`), as
    /// Linux `flock_to_posix_lock`.
    pub fn range(&self, base: i64) -> Result<LockRange, Errno> {
        let start = base.checked_add(self.l_start).ok_or(EOVERFLOW)?;
        if start < 0 {
            return Err(Errno::EINVAL);
        }
        let (start, end) = match self.l_len {
            0 => (start, LOCK_EOF),
            len if len > 0 => {
                if len - 1 > i64::MAX - start {
                    return Err(EOVERFLOW);
                }
                (start, start as u64 + len as u64)
            }
            len => {
                let s = start + len;
                if s < 0 {
                    return Err(Errno::EINVAL);
                }
                (s, start as u64)
            }
        };
        Ok(LockRange {
            start: start as u64,
            end,
        })
    }

    /// Fill in a conflicting lock as `F_GETLK` reports it.
    pub fn report(&mut self, c: &RangeLock) {
        self.l_type = if c.write { F_WRLCK } else { F_RDLCK };
        self.l_whence = SEEK_SET as i16;
        self.l_start = c.range.start as i64;
        self.l_len = if c.range.end == LOCK_EOF {
            0
        } else {
            (c.range.end - c.range.start) as i64
        };
        self.l_pid = c.pid;
    }
}

/// Half-open byte range `[start, end)`; `end == LOCK_EOF` runs to end of file.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LockRange {
    pub start: u64,
    pub end: u64,
}

impl LockRange {
    #[inline]
    fn overlaps(self, o: Self) -> bool {
        self.start < o.end && o.start < self.end
    }

    #[inline]
    fn touches(self, o: Self) -> bool {
        self.start <= o.end && o.start <= self.end
    }
}

/// Who holds a lock: an fd table (POSIX record locks) or one open file description
/// (OFD and `flock` locks).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum LockOwner {
    Posix(u64),
    File(Handle<FileDescription>),
}

/// The file a lock applies to: `(filesystem id, inode)`, or `(file kind, backend id)`
/// for inode-less files such as pipes and sockets.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct LockKey {
    pub space: u64,
    pub id: u64,
}

/// One byte-range lock (also what `F_GETLK` reports as the blocker).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RangeLock {
    pub range: LockRange,
    pub write: bool,
    pub owner: LockOwner,
    pub pid: i32,
}

/// Byte-range locks on one file, sorted by start. One owner's ranges never overlap
/// and never touch when they have the same type.
#[derive(Clone, Debug, Default)]
pub struct RangeLocks(Vec<RangeLock>);

impl RangeLocks {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// The first lock of another owner that `range` (read or `write`) conflicts with.
    pub fn conflict(&self, range: LockRange, write: bool, owner: LockOwner) -> Option<RangeLock> {
        self.0
            .iter()
            .take_while(|l| l.range.start < range.end)
            .find(|l| l.owner != owner && l.range.overlaps(range) && (write || l.write))
            .copied()
    }

    /// Set `owner`'s lock on `range` to `kind` (`None` unlocks), splitting and
    /// merging its existing ranges. Returns whether any of its coverage was dropped
    /// or changed type, i.e. whether waiters may now proceed.
    pub fn set(
        &mut self,
        range: LockRange,
        kind: Option<bool>,
        owner: LockOwner,
        pid: i32,
    ) -> bool {
        let mut new = range;
        let mut tail = None;
        let mut released = false;
        self.0.retain_mut(|l| {
            if l.owner != owner || !l.range.touches(new) {
                return true;
            }
            if Some(l.write) == kind {
                new.start = new.start.min(l.range.start);
                new.end = new.end.max(l.range.end);
                return false;
            }
            if !l.range.overlaps(range) {
                return true;
            }
            released = true;
            if l.range.end > range.end {
                tail = Some(RangeLock {
                    range: LockRange {
                        start: range.end,
                        end: l.range.end,
                    },
                    ..*l
                });
            }
            l.range.end = range.start;
            l.range.start < range.start
        });
        let new = kind.map(|write| RangeLock {
            range: new,
            write,
            owner,
            pid,
        });
        for l in tail.into_iter().chain(new) {
            let at = self.0.partition_point(|x| x.range.start <= l.range.start);
            self.0.insert(at, l);
        }
        released
    }

    /// The most records [`set`](Self::set) can add for this request (it may add fewer).
    fn growth(&self, range: LockRange, kind: Option<bool>, owner: LockOwner) -> usize {
        let split = self.0.iter().any(|l| {
            l.owner == owner
                && Some(l.write) != kind
                && l.range.start < range.start
                && l.range.end > range.end
        });
        usize::from(kind.is_some()) + usize::from(split)
    }

    /// The first of `owner`'s own ranges that overlaps `range`.
    pub fn held(&self, range: LockRange, owner: LockOwner) -> Option<RangeLock> {
        self.0
            .iter()
            .take_while(|l| l.range.start < range.end)
            .find(|l| l.owner == owner && l.range.overlaps(range))
            .copied()
    }

    /// Drop every range `owner` holds. Returns how many there were.
    pub fn remove_owner(&mut self, owner: LockOwner) -> usize {
        let before = self.0.len();
        self.0.retain(|l| l.owner != owner);
        before - self.0.len()
    }
}

#[derive(Default)]
struct FileLockSet {
    ranges: RangeLocks,
    flocks: Vec<(Handle<FileDescription>, bool)>,
}

impl FileLockSet {
    fn is_empty(&self) -> bool {
        self.ranges.is_empty() && self.flocks.is_empty()
    }

    /// Drop `file`'s OFD and `flock` locks. Returns how many there were.
    fn remove_file(&mut self, file: Handle<FileDescription>) -> usize {
        let before = self.flocks.len();
        self.flocks.retain(|&(f, _)| f != file);
        before - self.flocks.len() + self.ranges.remove_owner(LockOwner::File(file))
    }
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct BackendHoldFlags {
    pub(super) range: bool,
    pub(super) flock: bool,
}

impl BackendHoldFlags {
    pub(super) const fn is_empty(self) -> bool {
        !self.range && !self.flock
    }
}

pub(super) struct BackendOfdEntry {
    pub(super) key: LockKey,
    pub(super) target: FileLockTarget,
    pub(super) backend: Arc<dyn FileLockBackend>,
}

pub(super) struct Waiter {
    pub(super) task: Handle<Task>,
    pub(super) key: LockKey,
    pub(super) flock: bool,
    pub(super) owner: LockOwner,
    /// Local blocker for POSIX deadlock cycle checks (`None` for backend-managed locks).
    pub(super) blocker: Option<LockOwner>,
}

#[derive(Default)]
pub(super) struct State {
    files: HashMap<LockKey, FileLockSet>,
    ofds: HashMap<Handle<FileDescription>, LockKey>,
    pub(super) backend_holders: HashMap<LockKey, HashMap<LockOwner, BackendHoldFlags>>,
    pub(super) backend_ofds: HashMap<Handle<FileDescription>, BackendOfdEntry>,
    pub(super) waiters: Vec<Waiter>,
    /// Range and `flock` records held across all local files.
    records: usize,
}

/// Linux `MAX_DEADLK_ITERATIONS`.
const MAX_DEADLOCK_STEPS: usize = 10;

/// Sandbox-wide lock records before `ENOLCK`: far above what SQLite, dpkg or tdb hold (a few per file), 640 KiB of 40-byte ranges.
pub const MAX_LOCK_RECORDS: usize = 1 << 14;

impl State {
    fn entry(&mut self, key: LockKey) -> &mut FileLockSet {
        self.files.entry(key).or_default()
    }

    fn tidy(&mut self, key: LockKey) {
        if self.files.get(&key).is_some_and(FileLockSet::is_empty) {
            self.files.remove(&key);
        }
        if self.files.is_empty() {
            self.ofds.clear();
        }
    }

    /// Wake `key`'s waiters and forget them, as Linux does: a woken waiter is no
    /// deadlock edge until its retry blocks again.
    pub(super) fn wake(&mut self, key: LockKey, flock: bool, out: &mut Vec<Handle<Task>>) {
        self.waiters.retain(|w| {
            let hit = w.key == key && w.flock == flock;
            if hit {
                out.push(w.task);
            }
            !hit
        });
    }

    pub(super) fn unwait(&mut self, task: Handle<Task>) {
        self.waiters.retain(|w| w.task != task);
    }

    /// Whether `owner` waiting on `blocker` closes a wait cycle (following both POSIX
    /// and OFD record-lock waiters, as Linux's `posix_locks_deadlock` does when the
    /// caller is a POSIX lock).
    fn deadlock(&self, owner: LockOwner, mut blocker: LockOwner) -> bool {
        for _ in 0..MAX_DEADLOCK_STEPS {
            if blocker == owner {
                return true;
            }
            match self.waiters.iter().find(|w| !w.flock && w.owner == blocker) {
                Some(w) => match w.blocker {
                    Some(next) => blocker = next,
                    None => return false,
                },
                None => return false,
            }
        }
        false
    }

    fn block(
        &mut self,
        waiter: Option<Handle<Task>>,
        key: LockKey,
        flock: bool,
        owner: LockOwner,
        blocker: LockOwner,
    ) -> Errno {
        let Some(task) = waiter else {
            return Errno::EAGAIN;
        };
        self.unwait(task);
        if !flock && matches!(owner, LockOwner::Posix(_)) && self.deadlock(owner, blocker) {
            return EDEADLK;
        }
        self.waiters.push(Waiter {
            task,
            key,
            flock,
            owner,
            blocker: Some(blocker),
        });
        Errno::EAGAIN
    }
}

/// A byte-range lock request (`F_SETLK` family).
#[derive(Copy, Clone, Debug)]
pub struct RangeRequest {
    pub range: LockRange,
    /// `Some(write)` locks, `None` unlocks.
    pub kind: Option<bool>,
    pub owner: LockOwner,
    pub pid: i32,
}

/// Sandbox-wide advisory lock state.
pub struct FileLocks {
    pub(super) tasks: Arc<TaskTables>,
    pub(super) state: Mutex<State>,
    /// Number of files with active local or backend-managed locks: lets `close`
    /// skip the mutex when nothing is locked.
    active: AtomicUsize,
    /// Monotonic counter bumped (`SeqCst`) on every backend wakeup to prevent
    /// lost wakeups between a `Contended` RPC return and parking in `waiters`.
    pub(super) backend_wake_gen: AtomicU64,
    /// Monotonic counter bumped before and after every backend lock-acquire RPC,
    /// paired with `backend_acquires_inflight`, so a concurrent unlock cannot clear
    /// holder tracking when an acquire overlapped with it.
    pub(super) backend_acquire_gen: AtomicU64,
    pub(super) backend_acquires_inflight: AtomicUsize,
}

impl FileLocks {
    pub fn new(tasks: Arc<TaskTables>) -> Arc<Self> {
        Arc::new(Self {
            tasks,
            state: Mutex::new(State::default()),
            active: AtomicUsize::new(0),
            backend_wake_gen: AtomicU64::new(0),
            backend_acquire_gen: AtomicU64::new(0),
            backend_acquires_inflight: AtomicUsize::new(0),
        })
    }

    /// Whether any file has a lock (after a full fence, so a close that just removed an
    /// fd and a lock call that just added one cannot both miss each other).
    #[inline]
    pub fn any(&self) -> bool {
        fence(Ordering::SeqCst);
        self.active.load(Ordering::Relaxed) != 0
    }

    /// Whether any lock is held in lock space `space` (for example `fs.id().raw()`).
    pub fn any_in_space(&self, space: u64) -> bool {
        if !self.any() {
            return false;
        }
        let st = self.state.lock().unwrap();
        st.files.keys().any(|k| k.space == space)
            || st.backend_holders.keys().any(|k| k.space == space)
    }

    pub(super) fn run<R>(&self, op: impl FnOnce(&mut State, &mut Vec<Handle<Task>>) -> R) -> R {
        let mut wake = Vec::new();
        let res = {
            let mut st = self.state.lock().unwrap();
            let res = op(&mut st, &mut wake);
            self.active
                .store(st.files.len() + st.backend_holders.len(), Ordering::SeqCst);
            res
        };
        for task in wake {
            self.tasks.wake_task(task);
        }
        res
    }

    /// Retry `attempt` until it stops reporting `EAGAIN`, parking interruptibly
    /// between tries. A signal yields `EINTR`, a stop-the-world `ERESTARTNOINTR`.
    fn wait(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        mut attempt: impl FnMut(
            &mut State,
            Option<Handle<Task>>,
            &mut Vec<Handle<Task>>,
        ) -> Result<(), Errno>,
    ) -> Result<(), Errno> {
        let task = owner.handle();
        let _unwait = Unwait(self, task);
        loop {
            let ticket = self.tasks.prepare_wait(task);
            match self.run(|st, wake| attempt(st, Some(task), wake)) {
                Err(Errno::EAGAIN) => {}
                other => return other,
            }
            match self
                .tasks
                .wait_with_ticket(owner, thread, ticket, WaitKind::Interruptible, None)
            {
                WaitResult::Woken | WaitResult::TimedOut => {}
                WaitResult::InterruptedBySignal => return Err(Errno::EINTR),
                WaitResult::InterruptedByStop => return Err(Errno::ERESTARTNOINTR),
            }
        }
    }

    /// `F_GETLK`: the lock that would block `owner` from locking `range` as `kind`, or
    /// for `None` (`F_OFD_GETLK` with `F_UNLCK`) `owner`'s own lock on it.
    pub fn test(
        &self,
        key: LockKey,
        range: LockRange,
        kind: Option<bool>,
        owner: LockOwner,
    ) -> Option<RangeLock> {
        let st = self.state.lock().unwrap();
        let ranges = &st.files.get(&key)?.ranges;
        match kind {
            Some(write) => ranges.conflict(range, write, owner),
            None => ranges.held(range, owner),
        }
    }

    fn try_set(
        st: &mut State,
        key: LockKey,
        req: RangeRequest,
        waiter: Option<Handle<Task>>,
        wake: &mut Vec<Handle<Task>>,
    ) -> Result<(), Errno> {
        let set = st.files.entry(key).or_default();
        if let Some(write) = req.kind
            && let Some(c) = set.ranges.conflict(req.range, write, req.owner)
        {
            let err = st.block(waiter, key, false, req.owner, c.owner);
            st.tidy(key);
            return Err(err);
        }
        if st.records + 2 > MAX_LOCK_RECORDS
            && st.records + set.ranges.growth(req.range, req.kind, req.owner) > MAX_LOCK_RECORDS
        {
            st.tidy(key);
            return Err(ENOLCK);
        }
        let before = set.ranges.len();
        let released = set.ranges.set(req.range, req.kind, req.owner, req.pid);
        st.records = st.records + set.ranges.len() - before;
        if released {
            st.wake(key, false, wake);
        }
        if let (Some(_), LockOwner::File(file)) = (req.kind, req.owner) {
            st.ofds.insert(file, key);
        }
        if let Some(task) = waiter {
            st.unwait(task);
        }
        st.tidy(key);
        Ok(())
    }

    /// `F_SETLK`: lock or unlock without blocking (`EAGAIN` on conflict).
    pub fn set(&self, key: LockKey, req: RangeRequest) -> Result<(), Errno> {
        self.run(|st, wake| Self::try_set(st, key, req, None, wake))
    }

    /// `F_SETLKW`: block until the lock is granted (`EDEADLK` on a POSIX cycle).
    pub fn set_wait(
        &self,
        key: LockKey,
        req: RangeRequest,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<(), Errno> {
        self.wait(owner, thread, |st, w, wake| {
            Self::try_set(st, key, req, w, wake)
        })
    }

    fn try_flock(
        st: &mut State,
        key: LockKey,
        file: Handle<FileDescription>,
        kind: Option<bool>,
        waiter: Option<Handle<Task>>,
        wake: &mut Vec<Handle<Task>>,
    ) -> Result<(), Errno> {
        let set = st.entry(key);
        if let Some(i) = set.flocks.iter().position(|&(f, _)| f == file) {
            if Some(set.flocks[i].1) == kind {
                return Ok(());
            }
            set.flocks.swap_remove(i);
            st.records -= 1;
            st.wake(key, true, wake);
        }
        let res = match kind {
            None => Ok(()),
            Some(write) => {
                let set = st.files.entry(key).or_default();
                match set.flocks.iter().find(|&&(f, w)| f != file && (w || write)) {
                    Some(&(holder, _)) => Err(st.block(
                        waiter,
                        key,
                        true,
                        LockOwner::File(file),
                        LockOwner::File(holder),
                    )),
                    None if st.records >= MAX_LOCK_RECORDS => Err(ENOLCK),
                    None => {
                        set.flocks.push((file, write));
                        st.records += 1;
                        st.ofds.insert(file, key);
                        if let Some(task) = waiter {
                            st.unwait(task);
                        }
                        Ok(())
                    }
                }
            }
        };
        st.tidy(key);
        res
    }

    /// Non-blocking `flock(2)` (`EAGAIN` on conflict). Converting drops the old lock
    /// first, as on Linux, so a failed conversion leaves no lock.
    pub fn flock(
        &self,
        key: LockKey,
        file: Handle<FileDescription>,
        kind: Option<bool>,
    ) -> Result<(), Errno> {
        self.run(|st, wake| Self::try_flock(st, key, file, kind, None, wake))
    }

    /// Blocking `flock(2)`.
    pub fn flock_wait(
        &self,
        key: LockKey,
        file: Handle<FileDescription>,
        kind: Option<bool>,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<(), Errno> {
        self.wait(owner, thread, |st, w, wake| {
            Self::try_flock(st, key, file, kind, w, wake)
        })
    }

    /// Drop every POSIX lock `owner` holds on `key` (close of any fd of the file).
    pub fn release_owner(&self, key: LockKey, owner: LockOwner) {
        self.run(|st, wake| {
            let Some(set) = st.files.get_mut(&key) else {
                return;
            };
            let removed = set.ranges.remove_owner(owner);
            if removed != 0 {
                st.records -= removed;
                st.wake(key, false, wake);
                st.tidy(key);
            }
        });
    }
}

pub(super) struct Unwait<'a>(pub(super) &'a FileLocks, pub(super) Handle<Task>);

impl Drop for Unwait<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().unwait(self.1);
    }
}

impl FileReleaseHook for FileLocks {
    fn on_file_release(&self, _thread: &RegisteredThread, file: Handle<FileDescription>) {
        if self.active.load(Ordering::Acquire) == 0 {
            return;
        }
        let backend_release = self.run(|st, wake| {
            if let Some(key) = st.ofds.remove(&file) {
                let removed = st
                    .files
                    .get_mut(&key)
                    .map_or(0, |set| set.remove_file(file));
                if removed != 0 {
                    st.records -= removed;
                    st.wake(key, false, wake);
                    st.wake(key, true, wake);
                }
                st.tidy(key);
            }
            if let Some(entry) = st.backend_ofds.remove(&file) {
                if let Some(owners) = st.backend_holders.get_mut(&entry.key) {
                    owners.remove(&LockOwner::File(file));
                    if owners.is_empty() {
                        st.backend_holders.remove(&entry.key);
                    }
                }
                return Some(entry);
            }
            None
        });
        // Release remote locks strictly outside `self.state` so blocking RPCs or
        // re-entrant `LockWaker` calls cannot deadlock.
        if let Some(entry) = backend_release {
            entry
                .backend
                .release_owner(entry.target, LockOwner::File(file));
            self.wake_backend_key(entry.key, None);
        }
    }
}

#[cfg(test)]
mod tests;
