use core::sync::atomic::AtomicU8;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGUSR1, SigInfo};
use rvisor_kernel_core::kind::Task;
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_table::{Handle, PrivateOwner, QuiescenceDomain};
use rvisor_kernel_task::{TaskHandleSet, TaskTables};

use crate::abi::{MountFlags, OpenFlags, S_IFREG, SEEK_END, SEEK_SET};
use crate::fd_table::FdTable;
use crate::fs::{Filesystem, FilesystemConfig, FsBacking};
use crate::vfs::Vfs;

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

// ---------------------------------------------------------------------------
// FileLockBackend hook tests (#1465, #2898)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct MockBackendState {
    ranges: HashMap<u64, RangeLocks>,
    flocks: HashMap<u64, Vec<(Handle<FileDescription>, bool)>>,
    waker: Option<LockWaker>,
    retry_after: Option<Duration>,
    set_range_calls: usize,
    set_flock_calls: usize,
    release_calls: Vec<(u64, LockOwner)>,
}

struct MockLockBackend {
    state: Mutex<MockBackendState>,
}

impl MockLockBackend {
    fn new(retry_after: Option<Duration>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(MockBackendState {
                retry_after,
                ..MockBackendState::default()
            }),
        })
    }

    fn remote_lock(&self, ino: u64, range: LockRange, write: bool, owner: LockOwner, pid: i32) {
        let mut st = self.state.lock().unwrap();
        st.ranges
            .entry(ino)
            .or_default()
            .set(range, Some(write), owner, pid);
    }

    fn remote_unlock_and_wake(&self, ino: u64, owner: LockOwner) {
        let waker = {
            let mut st = self.state.lock().unwrap();
            if let Some(r) = st.ranges.get_mut(&ino) {
                r.remove_owner(owner);
            }
            st.waker.clone()
        };
        if let Some(w) = waker {
            w.wake_inode(ino);
        }
    }

    fn remote_flock(&self, ino: u64, file: Handle<FileDescription>, write: bool) {
        let mut st = self.state.lock().unwrap();
        st.flocks.entry(ino).or_default().push((file, write));
    }

    fn remote_unflock_and_wake(&self, ino: u64, file: Handle<FileDescription>) {
        let waker = {
            let mut st = self.state.lock().unwrap();
            if let Some(fl) = st.flocks.get_mut(&ino) {
                fl.retain(|&(f, _)| f != file);
            }
            st.waker.clone()
        };
        if let Some(w) = waker {
            w.wake_flock(ino);
        }
    }
}

impl FileLockBackend for MockLockBackend {
    fn bind_waker(&self, waker: LockWaker) {
        self.state.lock().unwrap().waker = Some(waker);
    }

    fn test_range(
        &self,
        target: FileLockTarget,
        range: LockRange,
        kind: Option<bool>,
        owner: LockOwner,
    ) -> Result<Option<RangeLock>, Errno> {
        let st = self.state.lock().unwrap();
        let Some(ranges) = st.ranges.get(&target.ino) else {
            return Ok(None);
        };
        Ok(match kind {
            Some(write) => ranges.conflict(range, write, owner),
            None => ranges.held(range, owner),
        })
    }

    fn set_range(
        &self,
        target: FileLockTarget,
        req: RangeRequest,
        _blocking: bool,
    ) -> Result<FileLockOutcome, Errno> {
        let mut st = self.state.lock().unwrap();
        st.set_range_calls += 1;
        let retry_after = st.retry_after;
        let ranges = st.ranges.entry(target.ino).or_default();
        if let Some(write) = req.kind
            && ranges.conflict(req.range, write, req.owner).is_some()
        {
            return Ok(FileLockOutcome::Contended { retry_after });
        }
        ranges.set(req.range, req.kind, req.owner, req.pid);
        Ok(FileLockOutcome::Acquired)
    }

    fn set_flock(
        &self,
        target: FileLockTarget,
        file: Handle<FileDescription>,
        kind: Option<bool>,
        _blocking: bool,
    ) -> Result<FileLockOutcome, Errno> {
        let mut st = self.state.lock().unwrap();
        st.set_flock_calls += 1;
        let retry_after = st.retry_after;
        let flocks = st.flocks.entry(target.ino).or_default();
        flocks.retain(|&(f, _)| f != file);
        if let Some(write) = kind {
            if flocks.iter().any(|&(f, w)| f != file && (w || write)) {
                return Ok(FileLockOutcome::Contended { retry_after });
            }
            flocks.push((file, write));
        }
        Ok(FileLockOutcome::Acquired)
    }

    fn release_owner(&self, target: FileLockTarget, owner: LockOwner) {
        let mut st = self.state.lock().unwrap();
        st.release_calls.push((target.ino, owner));
        if let Some(ranges) = st.ranges.get_mut(&target.ino) {
            ranges.remove_owner(owner);
        }
        if let LockOwner::File(file) = owner
            && let Some(flocks) = st.flocks.get_mut(&target.ino)
        {
            flocks.retain(|&(f, _)| f != file);
        }
    }
}

struct BackendFsBacking {
    backend: Arc<dyn FileLockBackend>,
}

impl FsBacking for BackendFsBacking {
    fn file_lock_backend(&self) -> Option<Arc<dyn FileLockBackend>> {
        Some(Arc::clone(&self.backend))
    }
}

#[repr(C, align(4096))]
struct TestPage([AtomicU8; 4096]);

#[derive(Default)]
struct LockTestHost {
    next: AtomicU64,
    clock: AtomicU64,
    regions: Mutex<HashMap<RegionId, Vec<TestPage>>>,
}

impl Host for LockTestHost {
    fn page_size(&self) -> usize {
        4096
    }
    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        let pages: Vec<TestPage> = (0..len.div_ceil(4096))
            .map(|_| TestPage([const { AtomicU8::new(0) }; 4096]))
            .collect();
        let (base, len) = (pages.as_ptr().expose_provenance(), pages.len() * 4096);
        let id = RegionId(self.next.fetch_add(1, Ordering::Relaxed) + 1);
        self.regions.lock().unwrap().insert(id, pages);
        Ok(HostRegion { id, base, len })
    }
    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }
    fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }
    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions.lock().unwrap().remove(&region);
        Ok(())
    }
    fn discard_pages(&self, _: RegionId, _: usize, _: usize) -> Result<(), HostError> {
        Ok(())
    }
    fn dirty_pages(
        &self,
        _: RegionId,
        _: usize,
        _: usize,
        b: &mut [u64],
    ) -> Result<usize, HostError> {
        b.fill(0);
        Ok(0)
    }
    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        buf.fill(0x5A);
        Ok(())
    }
    fn monotonic_nanos(&self) -> u64 {
        self.clock.fetch_add(1_000, Ordering::Relaxed) + 1_000
    }
    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }
    fn realtime_nanos(&self) -> u64 {
        1_750_000_000_000_000_000u64 + self.monotonic_nanos()
    }
    fn write_console(&self, _: &[u8]) {}
}

fn ensure_test_host() {
    static HOST: OnceLock<LockTestHost> = OnceLock::new();
    let _ = init_host(HOST.get_or_init(LockTestHost::default));
}

type BackendVfsFixture = (
    Arc<QuiescenceDomain>,
    Arc<TaskTables>,
    Arc<Vfs>,
    Arc<Filesystem>,
    Handle<rvisor_kernel_core::kind::FsContext>,
    u64,
);

fn setup_backend_vfs(backend: Arc<dyn FileLockBackend>) -> BackendVfsFixture {
    ensure_test_host();
    let q = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&q)).unwrap());
    let vfs = Vfs::with_tasks(Arc::clone(&tasks)).unwrap();
    let thread = q.register();
    let root_fs = Filesystem::new(
        Arc::clone(&q),
        &thread,
        FilesystemConfig::compact("root"),
        None,
    )
    .unwrap();
    vfs.mount_root(&thread, root_fs, MountFlags::EMPTY).unwrap();
    let ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
    vfs.mkdir(&thread, ctx, b"/vol", 0o755).unwrap();

    let vol_fs = Filesystem::new(
        Arc::clone(&q),
        &thread,
        FilesystemConfig::compact("mock-vol"),
        Some(Arc::new(BackendFsBacking { backend })),
    )
    .unwrap();
    vfs.mount_at(
        &thread,
        ctx,
        b"/vol",
        Arc::clone(&vol_fs),
        MountFlags::EMPTY,
    )
    .unwrap();

    let fds = FdTable::new(16);
    let fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/vol/data.bin",
            OpenFlags::RDWR | OpenFlags::CREAT,
            S_IFREG | 0o644,
        )
        .unwrap();
    let ino = vfs.fstat(&thread, &fds, fd).unwrap().ino;
    vfs.close(&thread, &fds, fd).unwrap();
    (q, tasks, vfs, vol_fs, ctx, ino)
}

fn spawn_task(tasks: &Arc<TaskTables>, thread: &RegisteredThread) -> PrivateOwner<Task> {
    tasks
        .spawn_init_process(thread, TaskHandleSet::default())
        .unwrap()
        .owner
}

#[test]
fn backend_hook_delegates_fcntl_getlk_setlk_close_and_ofd_release() {
    let backend = MockLockBackend::new(None);
    let (q, tasks, vfs, vol_fs, ctx, ino) =
        setup_backend_vfs(Arc::clone(&backend) as Arc<dyn FileLockBackend>);
    let mut thread = q.register();
    let task_owner = spawn_task(&tasks, &thread);
    assert!(backend.state.lock().unwrap().waker.is_some());

    let fds1 = FdTable::new(16);
    let fds2 = FdTable::new(16);
    let fd1 = vfs
        .open(&thread, ctx, &fds1, b"/vol/data.bin", OpenFlags::RDWR, 0)
        .unwrap();
    let fd2 = vfs
        .open(&thread, ctx, &fds2, b"/vol/data.bin", OpenFlags::RDWR, 0)
        .unwrap();

    // Closing an unlocked fd must NOT call `backend.release_owner` (zero-RPC fast path).
    let fd_unused = vfs
        .open(&thread, ctx, &fds1, b"/vol/data.bin", OpenFlags::RDONLY, 0)
        .unwrap();
    vfs.close(&thread, &fds1, fd_unused).unwrap();
    assert!(backend.state.lock().unwrap().release_calls.is_empty());

    // Acquire POSIX write lock via fds1.
    let mut fl = Flock {
        l_type: F_WRLCK,
        l_whence: SEEK_SET as i16,
        l_start: 0,
        l_len: 100,
        l_pid: 0,
    };
    vfs.fcntl_lock(&fds1, fd1, F_SETLK, &mut fl, 111, &task_owner, &mut thread)
        .unwrap();
    assert!(vfs.locks().any_in_space(vol_fs.id().raw()));

    // fds2 sees conflict via F_GETLK and EAGAIN via F_SETLK.
    let mut probe = Flock {
        l_type: F_RDLCK,
        l_whence: SEEK_SET as i16,
        l_start: 10,
        l_len: 20,
        l_pid: 0,
    };
    vfs.fcntl_lock(
        &fds2,
        fd2,
        F_GETLK,
        &mut probe,
        222,
        &task_owner,
        &mut thread,
    )
    .unwrap();
    assert_eq!(probe.l_type, F_WRLCK);
    assert_eq!(probe.l_start, 0);
    assert_eq!(probe.l_len, 100);
    assert_eq!(probe.l_pid, 111);

    let mut try_lock = Flock {
        l_type: F_RDLCK,
        l_whence: SEEK_SET as i16,
        l_start: 10,
        l_len: 20,
        l_pid: 0,
    };
    assert_eq!(
        vfs.fcntl_lock(
            &fds2,
            fd2,
            F_SETLK,
            &mut try_lock,
            222,
            &task_owner,
            &mut thread
        ),
        Err(Errno::EAGAIN)
    );

    // Closing fd1 invokes `release_owner(Posix(fds1.id()))`, freeing the lock for fds2.
    vfs.close(&thread, &fds1, fd1).unwrap();
    assert!(!vfs.locks().any_in_space(vol_fs.id().raw()));
    assert_eq!(
        backend.state.lock().unwrap().release_calls,
        vec![(ino, LockOwner::Posix(fds1.id()))]
    );

    // Acquire OFD lock via fds2; closing fd2 invokes FileReleaseHook -> `release_owner(File)`.
    let mut ofd = Flock {
        l_type: F_WRLCK,
        l_whence: SEEK_SET as i16,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    };
    vfs.fcntl_lock(
        &fds2,
        fd2,
        F_OFD_SETLK,
        &mut ofd,
        222,
        &task_owner,
        &mut thread,
    )
    .unwrap();
    assert!(vfs.locks().any_in_space(vol_fs.id().raw()));
    vfs.close(&thread, &fds2, fd2).unwrap();
    assert!(!vfs.locks().any_in_space(vol_fs.id().raw()));
    assert_eq!(backend.state.lock().unwrap().release_calls.len(), 2);
}

#[test]
fn backend_setlkw_parks_on_contended_and_wakes_via_lock_waker() {
    let backend = MockLockBackend::new(None);
    let (q, tasks, vfs, _vol_fs, ctx, ino) =
        setup_backend_vfs(Arc::clone(&backend) as Arc<dyn FileLockBackend>);

    // Remote mount (simulated owner Posix(999)) holds exclusive lock on [0, 64).
    backend.remote_lock(ino, r(0, 64), true, LockOwner::Posix(999), 999);

    let entered = Arc::new(AtomicBool::new(false));
    let entered_bg = Arc::clone(&entered);
    let q_bg = Arc::clone(&q);
    let tasks_bg = Arc::clone(&tasks);
    let vfs_bg = Arc::clone(&vfs);

    let handle = thread::spawn(move || {
        let mut thread = q_bg.register();
        let owner = tasks_bg
            .spawn_init_process(&thread, TaskHandleSet::default())
            .unwrap()
            .owner;
        let fds = FdTable::new(16);
        let fd = vfs_bg
            .open(&thread, ctx, &fds, b"/vol/data.bin", OpenFlags::RDWR, 0)
            .unwrap();
        entered_bg.store(true, Ordering::Release);
        let mut fl = Flock {
            l_type: F_WRLCK,
            l_whence: SEEK_SET as i16,
            l_start: 0,
            l_len: 64,
            l_pid: 0,
        };
        let res = vfs_bg.fcntl_lock(&fds, fd, F_SETLKW, &mut fl, 42, &owner, &mut thread);
        let _ = vfs_bg.close(&thread, &fds, fd);
        res
    });

    while !entered.load(Ordering::Acquire) {
        thread::yield_now();
    }
    // Wait until the waiter has attempted once and parked.
    for _ in 0..200 {
        if backend.state.lock().unwrap().set_range_calls >= 1
            && !vfs.locks().state.lock().unwrap().waiters.is_empty()
        {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    assert!(
        !vfs.locks().state.lock().unwrap().waiters.is_empty(),
        "F_SETLKW must park in FileLocks wait queue on Contended"
    );

    // Remote unlock + LockWaker::wake_inode wakes the parked task cleanly.
    backend.remote_unlock_and_wake(ino, LockOwner::Posix(999));
    assert_eq!(handle.join().unwrap(), Ok(()));
    assert!(backend.state.lock().unwrap().set_range_calls >= 2);
}

#[test]
fn backend_flock_wait_wakes_and_handles_signal_eintr() {
    let backend = MockLockBackend::new(None);
    let (q, tasks, vfs, _vol_fs, ctx, ino) =
        setup_backend_vfs(Arc::clone(&backend) as Arc<dyn FileLockBackend>);

    // Remote flock holder blocks our task.
    let remote_file = Handle::from_u64(0x1234_5678);
    backend.remote_flock(ino, remote_file, true);

    let task_slot: Arc<Mutex<Option<Handle<Task>>>> = Arc::new(Mutex::new(None));
    let task_slot_bg = Arc::clone(&task_slot);
    let q_bg = Arc::clone(&q);
    let tasks_bg = Arc::clone(&tasks);
    let vfs_bg = Arc::clone(&vfs);

    let handle = thread::spawn(move || {
        let mut thread = q_bg.register();
        let owner = tasks_bg
            .spawn_init_process(&thread, TaskHandleSet::default())
            .unwrap()
            .owner;
        *task_slot_bg.lock().unwrap() = Some(owner.handle());
        let fds = FdTable::new(16);
        let fd = vfs_bg
            .open(&thread, ctx, &fds, b"/vol/data.bin", OpenFlags::RDWR, 0)
            .unwrap();
        let res = vfs_bg.flock(&fds, fd, LOCK_EX, &owner, &mut thread);
        let _ = vfs_bg.close(&thread, &fds, fd);
        res
    });

    for _ in 0..200 {
        if !vfs.locks().state.lock().unwrap().waiters.is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    let parked_task = task_slot.lock().unwrap().expect("spawned task handle");
    let main_thread = q.register();
    // Deliver a signal wake -> blocking flock returns EINTR and leaves zero waiter trace.
    tasks
        .queue_task_signal(parked_task, SIGUSR1, SigInfo::default(), &main_thread)
        .unwrap();
    assert_eq!(handle.join().unwrap(), Err(Errno::EINTR));
    assert!(vfs.locks().state.lock().unwrap().waiters.is_empty());

    // Now test normal wake via `remote_unflock_and_wake`.
    let q_bg2 = Arc::clone(&q);
    let tasks_bg2 = Arc::clone(&tasks);
    let vfs_bg2 = Arc::clone(&vfs);
    let handle2 = thread::spawn(move || {
        let mut thread = q_bg2.register();
        let owner = tasks_bg2
            .spawn_init_process(&thread, TaskHandleSet::default())
            .unwrap()
            .owner;
        let fds = FdTable::new(16);
        let fd = vfs_bg2
            .open(&thread, ctx, &fds, b"/vol/data.bin", OpenFlags::RDWR, 0)
            .unwrap();
        let res = vfs_bg2.flock(&fds, fd, LOCK_EX, &owner, &mut thread);
        let _ = vfs_bg2.close(&thread, &fds, fd);
        res
    });
    for _ in 0..200 {
        if !vfs.locks().state.lock().unwrap().waiters.is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    backend.remote_unflock_and_wake(ino, remote_file);
    assert_eq!(handle2.join().unwrap(), Ok(()));
}

#[test]
fn backend_missed_wakeup_immunity_when_waker_fires_during_contended_rpc() {
    struct RacyWakeBackend {
        attempts: AtomicUsize,
        waker: Mutex<Option<LockWaker>>,
    }
    impl FileLockBackend for RacyWakeBackend {
        fn bind_waker(&self, waker: LockWaker) {
            *self.waker.lock().unwrap() = Some(waker);
        }
        fn test_range(
            &self,
            _t: FileLockTarget,
            _r: LockRange,
            _k: Option<bool>,
            _o: LockOwner,
        ) -> Result<Option<RangeLock>, Errno> {
            Ok(None)
        }
        fn set_range(
            &self,
            target: FileLockTarget,
            _req: RangeRequest,
            _blocking: bool,
        ) -> Result<FileLockOutcome, Errno> {
            if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                // Fire wake_inode BEFORE returning Contended! Without generation-counter
                // tracking, the caller would park forever after missing this wakeup.
                if let Some(w) = self.waker.lock().unwrap().clone() {
                    w.wake_inode(target.ino);
                }
                return Ok(FileLockOutcome::Contended { retry_after: None });
            }
            Ok(FileLockOutcome::Acquired)
        }
        fn set_flock(
            &self,
            _t: FileLockTarget,
            _f: Handle<FileDescription>,
            _k: Option<bool>,
            _b: bool,
        ) -> Result<FileLockOutcome, Errno> {
            Ok(FileLockOutcome::Acquired)
        }
        fn release_owner(&self, _t: FileLockTarget, _o: LockOwner) {}
    }

    let backend = Arc::new(RacyWakeBackend {
        attempts: AtomicUsize::new(0),
        waker: Mutex::new(None),
    });
    let (q, tasks, vfs, _vol_fs, ctx, _ino) =
        setup_backend_vfs(Arc::clone(&backend) as Arc<dyn FileLockBackend>);
    let mut thread = q.register();
    let owner = spawn_task(&tasks, &thread);
    let fds = FdTable::new(16);
    let fd = vfs
        .open(&thread, ctx, &fds, b"/vol/data.bin", OpenFlags::RDWR, 0)
        .unwrap();
    let mut fl = Flock {
        l_type: F_WRLCK,
        l_whence: SEEK_SET as i16,
        l_start: 0,
        l_len: 10,
        l_pid: 0,
    };
    vfs.fcntl_lock(&fds, fd, F_SETLKW, &mut fl, 7, &owner, &mut thread)
        .unwrap();
    assert_eq!(backend.attempts.load(Ordering::SeqCst), 2);
    vfs.close(&thread, &fds, fd).unwrap();
}

#[test]
fn unsupported_file_lock_backend_returns_eopnotsupp() {
    let backend: Arc<dyn FileLockBackend> = Arc::new(UnsupportedFileLockBackend);
    let (q, tasks, vfs, _vol_fs, ctx, _ino) = setup_backend_vfs(backend);
    let mut thread = q.register();
    let owner = spawn_task(&tasks, &thread);
    let fds = FdTable::new(16);
    let fd = vfs
        .open(&thread, ctx, &fds, b"/vol/data.bin", OpenFlags::RDWR, 0)
        .unwrap();

    let mut fl = Flock {
        l_type: F_WRLCK,
        l_whence: SEEK_SET as i16,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    };
    assert_eq!(
        vfs.fcntl_lock(&fds, fd, F_GETLK, &mut fl, 1, &owner, &mut thread),
        Err(Errno::EOPNOTSUPP)
    );
    assert_eq!(
        vfs.fcntl_lock(&fds, fd, F_SETLK, &mut fl, 1, &owner, &mut thread),
        Err(Errno::EOPNOTSUPP)
    );
    assert_eq!(
        vfs.fcntl_lock(&fds, fd, F_SETLKW, &mut fl, 1, &owner, &mut thread),
        Err(Errno::EOPNOTSUPP)
    );
    assert_eq!(
        vfs.flock(&fds, fd, LOCK_EX | LOCK_NB, &owner, &mut thread),
        Err(Errno::EOPNOTSUPP)
    );
    assert_eq!(
        vfs.flock(&fds, fd, LOCK_EX, &owner, &mut thread),
        Err(Errno::EOPNOTSUPP)
    );
    assert!(!vfs.locks().any());
    vfs.close(&thread, &fds, fd).unwrap();
}

#[test]
fn backend_overlapping_acquire_prevents_stale_unlock_from_leaking_release() {
    use std::sync::Barrier;

    struct ReorderingBackend {
        unlock_entered: Barrier,
        acquire_recorded: Barrier,
        releases: AtomicUsize,
    }

    impl FileLockBackend for ReorderingBackend {
        fn test_range(
            &self,
            _t: FileLockTarget,
            _r: LockRange,
            _k: Option<bool>,
            _o: LockOwner,
        ) -> Result<Option<RangeLock>, Errno> {
            Ok(None)
        }
        fn set_range(
            &self,
            _t: FileLockTarget,
            req: RangeRequest,
            _b: bool,
        ) -> Result<FileLockOutcome, Errno> {
            if req.kind.is_none() {
                // Signal thread A to run and finish its acquire BEFORE this unlock
                // returns to `record_backend_range_outcome`.
                self.unlock_entered.wait();
                self.acquire_recorded.wait();
            }
            Ok(FileLockOutcome::Acquired)
        }
        fn set_flock(
            &self,
            _t: FileLockTarget,
            _f: Handle<FileDescription>,
            _k: Option<bool>,
            _b: bool,
        ) -> Result<FileLockOutcome, Errno> {
            Ok(FileLockOutcome::Acquired)
        }
        fn release_owner(&self, _t: FileLockTarget, _o: LockOwner) {
            self.releases.fetch_add(1, Ordering::SeqCst);
        }
    }

    let backend = Arc::new(ReorderingBackend {
        unlock_entered: Barrier::new(2),
        acquire_recorded: Barrier::new(2),
        releases: AtomicUsize::new(0),
    });
    let (q, tasks, vfs, vol_fs, ctx, _ino) =
        setup_backend_vfs(Arc::clone(&backend) as Arc<dyn FileLockBackend>);
    let mut thread = q.register();
    let owner_b = spawn_task(&tasks, &thread);
    let fds = FdTable::new(16);
    let fd = vfs
        .open(&thread, ctx, &fds, b"/vol/data.bin", OpenFlags::RDWR, 0)
        .unwrap();

    let q_a = Arc::clone(&q);
    let tasks_a = Arc::clone(&tasks);
    let vfs_a = Arc::clone(&vfs);
    let fds_a = Arc::clone(&fds);
    let backend_a = Arc::clone(&backend);
    let handle_a = thread::spawn(move || {
        let mut reg = q_a.register();
        let owner_a = spawn_task(&tasks_a, &reg);
        backend_a.unlock_entered.wait();
        let mut fl = Flock {
            l_type: F_WRLCK,
            l_whence: SEEK_SET as i16,
            l_start: 0,
            l_len: 16,
            l_pid: 0,
        };
        vfs_a
            .fcntl_lock(&fds_a, fd, F_SETLK, &mut fl, 7, &owner_a, &mut reg)
            .unwrap();
        backend_a.acquire_recorded.wait();
    });

    // Thread B issues a full unlock `[0, LOCK_EOF)` that finishes recording AFTER
    // thread A's overlapping acquire completed.
    let mut unl = Flock {
        l_type: F_UNLCK,
        l_whence: SEEK_SET as i16,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    };
    vfs.fcntl_lock(&fds, fd, F_SETLK, &mut unl, 7, &owner_b, &mut thread)
        .unwrap();
    handle_a.join().unwrap();

    // Holder tracking MUST remain active so closing `fd` invokes `release_owner`.
    assert!(vfs.locks().any_in_space(vol_fs.id().raw()));
    vfs.close(&thread, &fds, fd).unwrap();
    assert_eq!(backend.releases.load(Ordering::SeqCst), 1);
    assert!(!vfs.locks().any_in_space(vol_fs.id().raw()));
}
