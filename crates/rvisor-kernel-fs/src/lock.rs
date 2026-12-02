//! Advisory file locks: POSIX record locks (`F_SETLK`), open file description
//! locks (`F_OFD_SETLK`) and `flock(2)`, keyed by the file they lock.
//!
//! - POSIX locks belong to an [`FdTable`] (Linux `files_struct`): closing any fd of
//!   the file through that table drops them all ([`Vfs::release_posix_locks`]).
//! - OFD and `flock` locks belong to a [`FileDescription`] and go away with its last
//!   reference ([`FileReleaseHook`]).
//! - Byte ranges of one file sit in a start-sorted `Vec` ([`RangeLocks`]); see
//!   this crate's `BENCHMARKS.md` for the comparison with a segment `BTreeMap`.
//! - Waiters park in [`WaitKind::Interruptible`] and retry after every release on
//!   their file; nothing is held across the wait, so a signal or a stop-the-world
//!   unwind leaves no trace.

use core::sync::atomic::{AtomicUsize, Ordering, fence};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{FileDescription, Task};
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::{TaskTables, WaitKind, WaitResult};

use crate::abi::{OpenFlags, SEEK_CUR, SEEK_END, SEEK_SET};
use crate::fd_table::FdTable;
use crate::file::{FileReleaseHook, PinnedFile};
use crate::vfs::Vfs;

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

struct Waiter {
    task: Handle<Task>,
    key: LockKey,
    flock: bool,
    owner: LockOwner,
    blocker: LockOwner,
}

#[derive(Default)]
struct State {
    files: HashMap<LockKey, FileLockSet>,
    ofds: HashMap<Handle<FileDescription>, LockKey>,
    waiters: Vec<Waiter>,
    /// Range and `flock` records held across all files.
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
    fn wake(&mut self, key: LockKey, flock: bool, out: &mut Vec<Handle<Task>>) {
        self.waiters.retain(|w| {
            let hit = w.key == key && w.flock == flock;
            if hit {
                out.push(w.task);
            }
            !hit
        });
    }

    fn unwait(&mut self, task: Handle<Task>) {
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
                Some(w) => blocker = w.blocker,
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
            blocker,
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
    tasks: Arc<TaskTables>,
    state: Mutex<State>,
    /// Number of files with locks: lets `close` skip the mutex when nothing is locked.
    active: AtomicUsize,
}

impl FileLocks {
    pub fn new(tasks: Arc<TaskTables>) -> Arc<Self> {
        Arc::new(Self {
            tasks,
            state: Mutex::new(State::default()),
            active: AtomicUsize::new(0),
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
    }

    fn run<R>(&self, op: impl FnOnce(&mut State, &mut Vec<Handle<Task>>) -> R) -> R {
        let mut wake = Vec::new();
        let res = {
            let mut st = self.state.lock().unwrap();
            let res = op(&mut st, &mut wake);
            self.active.store(st.files.len(), Ordering::SeqCst);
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
        struct Unwait<'a>(&'a FileLocks, Handle<Task>);
        impl Drop for Unwait<'_> {
            fn drop(&mut self) {
                self.0.state.lock().unwrap().unwait(self.1);
            }
        }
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

impl FileReleaseHook for FileLocks {
    fn on_file_release(&self, _thread: &RegisteredThread, file: Handle<FileDescription>) {
        if self.active.load(Ordering::Acquire) == 0 {
            return;
        }
        self.run(|st, wake| {
            let Some(key) = st.ofds.remove(&file) else {
                return;
            };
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
        });
    }
}

impl Vfs {
    fn lock_key(
        &self,
        thread: &RegisteredThread,
        file: Handle<FileDescription>,
    ) -> Result<(LockKey, OpenFlags), Errno> {
        let pin = thread.pin();
        let files = self.file_table();
        let meta = files.meta_lockfree(&pin, file).ok_or(Errno::EBADF)?;
        let flags = files.status_flags(&pin, file).ok_or(Errno::EBADF)?;
        let key = if meta.inode.is_valid() && meta.mount.is_valid() {
            let fs = self
                .mounts()
                .get_fs_for_thread(thread, meta.mount)
                .ok_or(Errno::EBADF)?;
            LockKey {
                space: fs.id().0,
                id: meta.inode.to_u64(),
            }
        } else {
            LockKey {
                space: u64::MAX - u64::from(meta.kind),
                id: meta.backend_id,
            }
        };
        Ok((key, flags))
    }

    /// Drop `fd_table`'s POSIX locks on the file behind `file` (any close of one of its fds).
    pub(crate) fn release_posix_locks(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        file: Handle<FileDescription>,
    ) {
        if !self.locks().any() {
            return;
        }
        if let Ok((key, _)) = self.lock_key(thread, file) {
            self.locks()
                .release_owner(key, LockOwner::Posix(fd_table.id()));
        }
    }

    /// `fcntl(2)` record locks (`F_GETLK`, `F_SETLK`, `F_SETLKW` and the `F_OFD_*`
    /// variants) on `fd`. `pid` is the caller's thread-group id. `F_GETLK` rewrites `fl`.
    #[allow(clippy::too_many_arguments)]
    pub fn fcntl_lock(
        &self,
        fd_table: &FdTable,
        fd: u32,
        cmd: i32,
        fl: &mut Flock,
        pid: i32,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<(), Errno> {
        let pinned = fd_table.get_and_pin(thread, self.file_table(), fd)?;
        let file = pinned.handle();
        let res = self.fcntl_lock_pinned(fd_table, fd, file, cmd, fl, pid, owner, thread);
        self.unpin_file(thread, pinned);
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn fcntl_lock_pinned(
        &self,
        fd_table: &FdTable,
        fd: u32,
        file: Handle<FileDescription>,
        cmd: i32,
        fl: &mut Flock,
        pid: i32,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<(), Errno> {
        let (key, flags) = self.lock_key(thread, file)?;
        if flags.contains(OpenFlags::PATH) {
            return Err(Errno::EBADF);
        }
        let getlk = matches!(cmd, F_GETLK | F_OFD_GETLK);
        let queryable =
            matches!(fl.l_type, F_RDLCK | F_WRLCK) || (cmd == F_OFD_GETLK && fl.l_type == F_UNLCK);
        if getlk && !queryable {
            return Err(Errno::EINVAL);
        }
        let base = match i32::from(fl.l_whence) {
            SEEK_SET => 0,
            SEEK_CUR => self
                .file_table()
                .offset(&thread.pin(), file)
                .ok_or(Errno::EBADF)? as i64,
            SEEK_END => {
                let size = self
                    .with_pinned_file_ops(thread, file, |ops, ctx| ops.stat(ctx))?
                    .size;
                i64::try_from(size).map_err(|_| EOVERFLOW)?
            }
            _ => return Err(Errno::EINVAL),
        };
        let range = fl.range(base)?;
        let kind = match fl.l_type {
            F_RDLCK => Some(false),
            F_WRLCK => Some(true),
            F_UNLCK => None,
            _ => return Err(Errno::EINVAL),
        };
        let ofd = matches!(cmd, F_OFD_GETLK | F_OFD_SETLK | F_OFD_SETLKW);
        if ofd && fl.l_pid != 0 {
            return Err(Errno::EINVAL);
        }
        let (lock_owner, lock_pid) = if ofd {
            (LockOwner::File(file), -1)
        } else {
            (LockOwner::Posix(fd_table.id()), pid)
        };
        if getlk {
            match self.locks().test(key, range, kind, lock_owner) {
                Some(c) => fl.report(&c),
                None => fl.l_type = F_UNLCK,
            }
            return Ok(());
        }
        match kind {
            Some(false) if !flags.is_readable() => return Err(Errno::EBADF),
            Some(true) if !flags.is_writable() => return Err(Errno::EBADF),
            _ => {}
        }
        let req = RangeRequest {
            range,
            kind,
            owner: lock_owner,
            pid: lock_pid,
        };
        let locks = self.locks();
        if matches!(cmd, F_SETLKW | F_OFD_SETLKW) {
            locks.set_wait(key, req, owner, thread)?;
        } else {
            locks.set(key, req)?;
        }
        if !ofd && kind.is_some() && !self.fd_still_refers(thread, fd_table, fd, file) {
            locks.release_owner(key, lock_owner);
            return Err(Errno::EBADF);
        }
        Ok(())
    }

    /// Linux `fcntl_setlk` close race: a POSIX lock taken while another thread closed
    /// `fd` would otherwise outlive the close.
    fn fd_still_refers(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        file: Handle<FileDescription>,
    ) -> bool {
        fence(Ordering::SeqCst);
        match fd_table.get_and_pin(thread, self.file_table(), fd) {
            Ok(p) => {
                let same = p.handle() == file;
                self.unpin_file(thread, p);
                same
            }
            Err(_) => false,
        }
    }

    /// `flock(2)` on `fd`: `LOCK_SH`, `LOCK_EX` or `LOCK_UN`, optionally `| LOCK_NB`.
    pub fn flock(
        &self,
        fd_table: &FdTable,
        fd: u32,
        op: u32,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<(), Errno> {
        if op & LOCK_MAND != 0 {
            return Ok(());
        }
        let kind = match op & !LOCK_NB {
            LOCK_SH => Some(false),
            LOCK_EX => Some(true),
            LOCK_UN => None,
            _ => return Err(Errno::EINVAL),
        };
        let pinned: PinnedFile = fd_table.get_and_pin(thread, self.file_table(), fd)?;
        let file = pinned.handle();
        let res = self.lock_key(thread, file).and_then(|(key, flags)| {
            if flags.contains(OpenFlags::PATH) {
                Err(Errno::EBADF)
            } else if op & LOCK_NB != 0 || kind.is_none() {
                self.locks().flock(key, file, kind)
            } else {
                self.locks().flock_wait(key, file, kind, owner, thread)
            }
        });
        self.unpin_file(thread, pinned);
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: LockOwner = LockOwner::Posix(1);
    const B: LockOwner = LockOwner::Posix(2);
    const C: LockOwner = LockOwner::Posix(3);

    fn r(start: u64, end: u64) -> LockRange {
        LockRange { start, end }
    }

    fn spans(l: &RangeLocks, owner: LockOwner) -> Vec<(u64, u64, bool)> {
        l.0.iter()
            .filter(|x| x.owner == owner)
            .map(|x| (x.range.start, x.range.end, x.write))
            .collect()
    }

    #[test]
    fn flock_struct_round_trips_at_linux_offsets() {
        let fl = Flock {
            l_type: F_WRLCK,
            l_whence: SEEK_END as i16,
            l_start: -7,
            l_len: 1 << 40,
            l_pid: 4242,
        };
        let b = fl.encode();
        assert_eq!(&b[0..2], &1i16.to_le_bytes());
        assert_eq!(&b[2..4], &2i16.to_le_bytes());
        assert_eq!(&b[4..8], &[0; 4]);
        assert_eq!(&b[8..16], &(-7i64).to_le_bytes());
        assert_eq!(&b[16..24], &(1i64 << 40).to_le_bytes());
        assert_eq!(&b[24..28], &4242i32.to_le_bytes());
        assert_eq!(Flock::decode(&b), fl);
    }

    #[test]
    fn flock_range_follows_linux_rules() {
        let f = |l_start, l_len| Flock {
            l_start,
            l_len,
            ..Flock::default()
        };
        assert_eq!(f(10, 5).range(0), Ok(r(10, 15)));
        assert_eq!(f(10, 0).range(0), Ok(r(10, LOCK_EOF)));
        assert_eq!(f(10, -4).range(0), Ok(r(6, 10)));
        assert_eq!(f(-2, 3).range(100), Ok(r(98, 101)));
        assert_eq!(f(-1, 1).range(0), Err(Errno::EINVAL));
        assert_eq!(f(3, -4).range(0), Err(Errno::EINVAL));
        assert_eq!(f(0, i64::MAX).range(0), Ok(r(0, LOCK_EOF - 1)));
        assert_eq!(f(1, i64::MAX).range(0), Ok(r(1, LOCK_EOF)));
        assert_eq!(f(2, i64::MAX).range(0), Err(EOVERFLOW));
        assert_eq!(f(i64::MAX, 1).range(1), Err(EOVERFLOW));
        let mut out = Flock::default();
        out.report(&RangeLock {
            range: r(5, LOCK_EOF),
            write: true,
            owner: A,
            pid: 9,
        });
        assert_eq!(
            (out.l_type, out.l_start, out.l_len, out.l_pid),
            (F_WRLCK, 5, 0, 9)
        );
    }

    #[test]
    fn unlock_splits_and_relock_merges() {
        let mut l = RangeLocks::default();
        assert!(!l.set(r(0, 100), Some(true), A, 1));
        assert!(l.set(r(40, 60), None, A, 1));
        assert_eq!(spans(&l, A), [(0, 40, true), (60, 100, true)]);
        assert!(!l.set(r(40, 60), Some(true), A, 1));
        assert_eq!(spans(&l, A), [(0, 100, true)]);
        assert!(l.set(r(10, 20), Some(false), A, 1));
        assert_eq!(
            spans(&l, A),
            [(0, 10, true), (10, 20, false), (20, 100, true)]
        );
        assert!(!l.set(r(20, 30), Some(false), B, 2));
        assert!(l.set(r(0, LOCK_EOF), None, A, 1));
        assert_eq!(spans(&l, A), []);
        assert_eq!(spans(&l, B), [(20, 30, false)]);
    }

    #[test]
    fn adjacent_same_type_merges_but_other_type_stays() {
        let mut l = RangeLocks::default();
        l.set(r(0, 10), Some(false), A, 1);
        l.set(r(20, 30), Some(false), A, 1);
        l.set(r(10, 20), Some(false), A, 1);
        assert_eq!(spans(&l, A), [(0, 30, false)]);
        l.set(r(30, 40), Some(true), A, 1);
        assert_eq!(spans(&l, A), [(0, 30, false), (30, 40, true)]);
    }

    #[test]
    fn conflict_matrix() {
        let mut l = RangeLocks::default();
        l.set(r(0, 10), Some(false), A, 1);
        l.set(r(10, 20), Some(true), A, 1);
        assert_eq!(l.conflict(r(0, 10), false, B), None);
        assert_eq!(
            l.conflict(r(0, 10), true, B).map(|c| c.range),
            Some(r(0, 10))
        );
        assert_eq!(l.conflict(r(15, 16), false, B).map(|c| c.write), Some(true));
        assert_eq!(l.conflict(r(20, 30), true, B), None);
        assert_eq!(l.conflict(r(0, 20), true, A), None);
    }

    /// Random operations by three owners against a per-byte model.
    #[test]
    fn matches_byte_model_under_random_ops() {
        const N: usize = 48;
        let owners = [A, B, C];
        let mut model = [[None::<bool>; N]; 3];
        let mut l = RangeLocks::default();
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |m: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % m
        };
        for _ in 0..20_000 {
            let o = next(3) as usize;
            let s = next(N as u64);
            let e = s + 1 + next(N as u64 - s);
            let kind = match next(3) {
                0 => None,
                1 => Some(false),
                _ => Some(true),
            };
            let range = r(s, e);
            let conflict = kind.and_then(|w| l.conflict(range, w, owners[o]));
            let model_conflict = kind.is_some_and(|w| {
                (s..e).any(|b| {
                    (0..3).any(|p| p != o && model[p][b as usize].is_some_and(|held| held || w))
                })
            });
            assert_eq!(conflict.is_some(), model_conflict);
            if conflict.is_some() {
                continue;
            }
            let (before, growth) = (l.len(), l.growth(range, kind, owners[o]));
            l.set(range, kind, owners[o], o as i32);
            assert!(l.len() <= before + growth);
            for b in s..e {
                model[o][b as usize] = kind;
            }
            for w in l.0.windows(2) {
                assert!(w[0].range.start <= w[1].range.start);
            }
            for (p, owner) in owners.iter().enumerate() {
                let mine: Vec<_> = l.0.iter().filter(|x| x.owner == *owner).collect();
                for w in mine.windows(2) {
                    assert!(w[0].range.end <= w[1].range.start);
                    assert!(w[0].range.end < w[1].range.start || w[0].write != w[1].write);
                }
                for b in 0..N as u64 {
                    let got = mine
                        .iter()
                        .find(|x| x.range.start <= b && b < x.range.end)
                        .map(|x| x.write);
                    assert_eq!(got, model[p][b as usize]);
                }
            }
        }
    }
}
