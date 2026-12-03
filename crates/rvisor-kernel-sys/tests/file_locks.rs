#![forbid(unsafe_code)]

//! Advisory file locks through the generated dispatch tables on both arm64 and x86-64:
//! `fcntl` POSIX record locks (`F_GETLK`/`F_SETLK`/`F_SETLKW`), OFD locks
//! (`F_OFD_*`) and `flock(2)`. Each "process" is its own thread group with its own
//! `FdTable` and guest memory, sharing one `Vfs`; blocking calls run on their own host
//! thread. Behaviour follows Linux and gVisor's `fcntl.cc` / `flock.cc`.

mod common;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGTERM, SigInfo, SigSet};
use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
use rvisor_kernel_arch::x86_64::X86_64_LAYOUT;
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind};
use rvisor_kernel_core::Access;
use rvisor_kernel_core::kind::{AddressSpace, FsContext, Task, ThreadGroup};
use rvisor_kernel_fs::{
    EDEADLK, ENOLCK, EOVERFLOW, FdTable, MAX_LOCK_RECORDS, MemFs, MountFlags, Vfs,
};
use rvisor_kernel_mm::{FaultError, FaultResolution, MmError};
use rvisor_kernel_sys::{
    GuestMm, RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome, dispatch_syscall_arm64,
    dispatch_syscall_x86_64,
};
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::{SpawnedTask, TaskHandleSet, TaskTables};

const ARCHES: [ArchKind; 2] = [ArchKind::Arm64, ArchKind::X86_64];

const F_DUPFD: u64 = 0;
const F_GETLK: u64 = 5;
const F_SETLK: u64 = 6;
const F_SETLKW: u64 = 7;
const F_OFD_GETLK: u64 = 36;
const F_OFD_SETLK: u64 = 37;
const F_OFD_SETLKW: u64 = 38;
const F_GETLK64_32BIT: u64 = 12;
const RD: i16 = 0;
const WR: i16 = 1;
const UN: i16 = 2;
const SEEK_SET: i16 = 0;
const SEEK_CUR: i16 = 1;
const SEEK_END: i16 = 2;
const LOCK_SH: u64 = 1;
const LOCK_EX: u64 = 2;
const LOCK_NB: u64 = 4;
const LOCK_UN: u64 = 8;
const O_RDONLY: u64 = 0;
const O_WRONLY: u64 = 1;
const O_RDWR: u64 = 2;
const O_CREAT: u64 = 0o100;
const O_PATH: u64 = 0o10000000;
const AT_FDCWD: u64 = -100i64 as u64;

const MEM_BASE: u64 = 0x1000_0000;
const MEM_LEN: usize = 4096;
const FLOCK_VA: u64 = MEM_BASE;
const PATH_VA: u64 = MEM_BASE + 256;
const DATA_VA: u64 = MEM_BASE + 1024;
const BAD_VA: u64 = 0x10;

/// Syscall numbers `(arm64, x86-64)`.
const OPENAT: (usize, usize) = (56, 257);
const CLOSE: (usize, usize) = (57, 3);
const FCNTL: (usize, usize) = (25, 72);
const FLOCK: (usize, usize) = (32, 73);
const WRITE: (usize, usize) = (64, 1);
const LSEEK: (usize, usize) = (62, 8);
const DUP3: (usize, usize) = (24, 292);
const PIPE2: (usize, usize) = (59, 293);

// ============================================================================
// Flat guest memory: only copy_in / copy_out are needed.
// ============================================================================

struct FlatMm {
    arch: ArchKind,
    mem: Mutex<Vec<u8>>,
}

impl FlatMm {
    fn range(&self, addr: u64, len: usize) -> Result<usize, MmError> {
        let fault = MmError::Fault { addr, copied: 0 };
        let off = addr.checked_sub(MEM_BASE).ok_or(fault)? as usize;
        if off + len > MEM_LEN {
            return Err(fault);
        }
        Ok(off)
    }
}

impl GuestMm for FlatMm {
    fn arch(&self) -> ArchKind {
        self.arch
    }

    fn layout(&self) -> AddressSpaceLayout {
        match self.arch {
            ArchKind::Arm64 => ARM64_LAYOUT,
            ArchKind::X86_64 => X86_64_LAYOUT,
        }
    }

    fn brk(&self, _: &RegisteredThread, _: Handle<AddressSpace>, _: u64) -> Result<u64, MmError> {
        Err(MmError::InvalidArgument)
    }

    fn current_brk(&self, _: Handle<AddressSpace>) -> Result<u64, MmError> {
        Err(MmError::InvalidArgument)
    }

    fn mmap_anonymous_abi(
        &self,
        _: &RegisteredThread,
        _: Handle<AddressSpace>,
        _: u64,
        _: u64,
        _: u32,
        _: u32,
    ) -> Result<u64, MmError> {
        Err(MmError::InvalidArgument)
    }

    fn munmap(
        &self,
        _: &RegisteredThread,
        _: Handle<AddressSpace>,
        _: u64,
        _: u64,
    ) -> Result<(), MmError> {
        Err(MmError::InvalidArgument)
    }

    fn mprotect_abi(
        &self,
        _: &RegisteredThread,
        _: Handle<AddressSpace>,
        _: u64,
        _: u64,
        _: u32,
    ) -> Result<(), MmError> {
        Err(MmError::InvalidArgument)
    }

    fn copy_in(&self, _: Handle<AddressSpace>, addr: u64, dst: &mut [u8]) -> Result<(), MmError> {
        let off = self.range(addr, dst.len())?;
        dst.copy_from_slice(&self.mem.lock().unwrap()[off..off + dst.len()]);
        Ok(())
    }

    fn copy_out(&self, _: Handle<AddressSpace>, addr: u64, src: &[u8]) -> Result<(), MmError> {
        let off = self.range(addr, src.len())?;
        self.mem.lock().unwrap()[off..off + src.len()].copy_from_slice(src);
        Ok(())
    }

    fn zero_user(&self, a: Handle<AddressSpace>, addr: u64, len: usize) -> Result<(), MmError> {
        self.copy_out(a, addr, &vec![0; len])
    }

    fn handle_fault(
        &self,
        _: Handle<AddressSpace>,
        addr: u64,
        _: Access,
    ) -> Result<FaultResolution, FaultError> {
        Err(FaultError::SigSegv { code: 1, addr })
    }
}

// ============================================================================
// One sandbox, several processes.
// ============================================================================

struct Sandbox {
    tasks: Arc<TaskTables>,
    vfs: Arc<Vfs>,
    _root: MemFs,
    fs_ctx: Handle<FsContext>,
    thread: RegisteredThread,
    first_tg: Mutex<Option<Handle<ThreadGroup>>>,
}

impl Sandbox {
    fn new() -> Self {
        common::ensure_test_host();
        let domain = rvisor_kernel_table::QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
        let vfs = Vfs::with_tasks(Arc::clone(&tasks)).unwrap();
        let thread = domain.register();
        let root = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        Self {
            tasks,
            vfs,
            _root: root,
            fs_ctx,
            thread,
            first_tg: Mutex::new(None),
        }
    }

    fn process(&self, arch: ArchKind) -> Proc {
        let mut first = self.first_tg.lock().unwrap();
        let spawned = match *first {
            None => self
                .tasks
                .spawn_init_process(&self.thread, TaskHandleSet::default()),
            Some(tg) => self.tasks.clone_process(
                tg,
                false,
                SigSet::EMPTY,
                &self.thread,
                TaskHandleSet::default(),
            ),
        };
        let SpawnedTask {
            task,
            thread_group,
            owner,
            tgid,
            ..
        } = spawned.unwrap();
        first.get_or_insert(thread_group);
        Proc {
            arch,
            tasks: Arc::clone(&self.tasks),
            vfs: Arc::clone(&self.vfs),
            fs_ctx: self.fs_ctx,
            fds: FdTable::with_default_limit(),
            mm: FlatMm {
                arch,
                mem: Mutex::new(vec![0; MEM_LEN]),
            },
            thread: self.tasks.quiescence().register(),
            deferred: DeferredList::new(),
            task,
            tg: thread_group,
            tgid: tgid as i32,
            owner: Some(owner),
        }
    }

    fn signal(&self, tg: Handle<ThreadGroup>) {
        let reg = self.tasks.quiescence().register();
        self.tasks
            .queue_group_signal(tg, SIGTERM, SigInfo::default(), &reg)
            .unwrap();
    }
}

struct Proc {
    arch: ArchKind,
    tasks: Arc<TaskTables>,
    vfs: Arc<Vfs>,
    fs_ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
    mm: FlatMm,
    thread: RegisteredThread,
    deferred: DeferredList,
    task: Handle<Task>,
    tg: Handle<ThreadGroup>,
    tgid: i32,
    owner: Option<PrivateOwner<Task>>,
}

/// What `F_GETLK` wrote back.
#[derive(Debug, Eq, PartialEq)]
struct Got {
    ty: i16,
    whence: i16,
    start: i64,
    len: i64,
    pid: i32,
}

impl Proc {
    fn sys(&mut self, nr: (usize, usize), a: [u64; 6]) -> SyscallOutcome {
        let nr = match self.arch {
            ArchKind::Arm64 => nr.0,
            ArchKind::X86_64 => nr.1,
        };
        let mut ctx = SyscallCtx {
            mm: &self.mm,
            tasks: &self.tasks,
            owner: self.owner.as_mut().unwrap(),
            thread_group: self.tg,
            address_space: Handle::INVALID,
            thread: &mut self.thread,
            deferred: &mut self.deferred,
            syscall_nr: nr as u64,
            orig_arg0: a[0],
            fp_restored: false,
            fp_xstate: None,
            vfs: Some(&self.vfs),
            fd_table: Some(&self.fds),
            fs_ctx: Some(self.fs_ctx),
            net: None,
            kernel: None,
        };
        let args = SyscallArgs { args: a };
        match self.arch {
            ArchKind::Arm64 => dispatch_syscall_arm64(nr, &mut ctx, &args),
            ArchKind::X86_64 => dispatch_syscall_x86_64(nr, &mut ctx, &args),
        }
    }

    fn poke(&self, addr: u64, b: &[u8]) {
        self.mm.copy_out(Handle::INVALID, addr, b).unwrap();
    }

    fn peek(&self, addr: u64, len: usize) -> Vec<u8> {
        let mut v = vec![0; len];
        self.mm.copy_in(Handle::INVALID, addr, &mut v).unwrap();
        v
    }

    fn open(&mut self, path: &str, flags: u64) -> u64 {
        let mut p = path.as_bytes().to_vec();
        p.push(0);
        self.poke(PATH_VA, &p);
        let create = if path == "/" || flags & O_PATH != 0 {
            0
        } else {
            O_CREAT
        };
        ok(self.sys(OPENAT, [AT_FDCWD, PATH_VA, flags | create, 0o644, 0, 0]))
    }

    fn write(&mut self, fd: u64, n: usize) {
        self.poke(DATA_VA, &vec![b'x'; n]);
        assert_eq!(
            ok(self.sys(WRITE, [fd, DATA_VA, n as u64, 0, 0, 0])),
            n as u64
        );
    }

    fn close(&mut self, fd: u64) {
        ok(self.sys(CLOSE, [fd, 0, 0, 0, 0, 0]));
    }

    /// Lay out `struct flock` by hand (Linux offsets 0, 2, 8, 16, 24) and call `fcntl`.
    fn lk_at(&mut self, fd: u64, cmd: u64, fl: (i16, i16, i64, i64, i32)) -> SyscallOutcome {
        let (ty, whence, start, len, pid) = fl;
        let mut b = [0xAAu8; 32];
        b[0..2].copy_from_slice(&ty.to_le_bytes());
        b[2..4].copy_from_slice(&whence.to_le_bytes());
        b[8..16].copy_from_slice(&start.to_le_bytes());
        b[16..24].copy_from_slice(&len.to_le_bytes());
        b[24..28].copy_from_slice(&pid.to_le_bytes());
        self.poke(FLOCK_VA, &b);
        self.sys(FCNTL, [fd, cmd, FLOCK_VA, 0, 0, 0])
    }

    fn lk(&mut self, fd: u64, cmd: u64, ty: i16, start: i64, len: i64) -> SyscallOutcome {
        self.lk_at(fd, cmd, (ty, SEEK_SET, start, len, 0))
    }

    fn getlk(&mut self, fd: u64, cmd: u64, ty: i16, start: i64, len: i64) -> Got {
        ok(self.lk(fd, cmd, ty, start, len));
        let b = self.peek(FLOCK_VA, 32);
        Got {
            ty: i16::from_le_bytes([b[0], b[1]]),
            whence: i16::from_le_bytes([b[2], b[3]]),
            start: i64::from_le_bytes(b[8..16].try_into().unwrap()),
            len: i64::from_le_bytes(b[16..24].try_into().unwrap()),
            pid: i32::from_le_bytes(b[24..28].try_into().unwrap()),
        }
    }

    /// `F_GETLK` from this process for a write lock on `[start, start+len)`: the blocking
    /// lock's `(type, start, len, pid)`, or `None` when nothing blocks it.
    fn blocker(&mut self, fd: u64, start: i64, len: i64) -> Option<(i16, i64, i64, i32)> {
        let g = self.getlk(fd, F_GETLK, WR, start, len);
        (g.ty != UN).then_some((g.ty, g.start, g.len, g.pid))
    }

    fn flock(&mut self, fd: u64, op: u64) -> SyscallOutcome {
        self.sys(FLOCK, [fd, op, 0, 0, 0, 0])
    }

    fn take_signal(&mut self) {
        let _ = self
            .tasks
            .dequeue_deliverable_signal(self.owner.as_ref().unwrap(), &self.thread);
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        self.vfs.close_all_fds(&self.thread, &self.fds);
        if let Some(owner) = self.owner.take() {
            self.tasks.exit_task(owner, 0, &self.thread);
        }
    }
}

fn ok(o: SyscallOutcome) -> u64 {
    match o {
        SyscallOutcome::Return(v) => v,
        other => panic!("expected success, got {other:?}"),
    }
}

fn err(e: Errno) -> SyscallOutcome {
    SyscallOutcome::Error(e)
}

const OK: SyscallOutcome = SyscallOutcome::Return(0);

fn wait_parked(tasks: &TaskTables, task: Handle<Task>) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !tasks.waiters().is_in_interruptible_wait(task) {
        assert!(Instant::now() < deadline, "task never parked");
        thread::sleep(Duration::from_millis(1));
    }
}

/// `h` stays blocked: give a wrongly woken waiter time to finish, then check.
fn still_blocked<T>(tasks: &TaskTables, task: Handle<Task>, h: &thread::ScopedJoinHandle<'_, T>) {
    thread::sleep(Duration::from_millis(50));
    wait_parked(tasks, task);
    assert!(!h.is_finished());
}

// ============================================================================
// Tests
// ============================================================================

#[test]
fn posix_conflict_matrix_between_two_processes() {
    for arch in ARCHES {
        let sb = Sandbox::new();
        let (mut a, mut b) = (sb.process(arch), sb.process(arch));
        let fa = a.open("/f", O_RDWR);
        let fb = b.open("/f", O_RDWR);

        assert_eq!(a.lk(fa, F_SETLK, RD, 0, 10), OK);
        assert_eq!(b.lk(fb, F_SETLK, RD, 0, 10), OK);
        assert_eq!(b.lk(fb, F_SETLK, WR, 5, 1), err(Errno::EAGAIN));
        assert_eq!(b.lk(fb, F_SETLK, UN, 0, 10), OK);

        assert_eq!(a.lk(fa, F_SETLK, WR, 0, 10), OK, "own read lock upgrades");
        assert_eq!(b.lk(fb, F_SETLK, RD, 9, 1), err(Errno::EAGAIN));
        assert_eq!(b.lk(fb, F_SETLK, WR, 0, 1), err(Errno::EAGAIN));
        assert_eq!(b.lk(fb, F_SETLK, WR, 10, 5), OK, "disjoint range");
        assert_eq!(
            a.lk(fa, F_SETLK, RD, 0, 10),
            OK,
            "own write lock downgrades"
        );
        assert_eq!(b.lk(fb, F_SETLK, RD, 0, 10), OK);
        assert_eq!(a.lk(fa, F_SETLK, WR, 0, 0), err(Errno::EAGAIN));
    }
}

#[test]
fn posix_locks_survive_at_external_pin_limit() {
    const MAX: u32 = (1 << 31) - 1;
    for arch in ARCHES {
        let sb = Sandbox::new();
        let (mut a, mut b) = (sb.process(arch), sb.process(arch));
        let fa = a.open("/f", O_RDWR);
        let fb = b.open("/f", O_RDWR);
        assert_eq!(a.lk(fa, F_SETLK, WR, 0, 10), OK);

        let pinned = a
            .fds
            .get_and_pin(&a.thread, a.vfs.file_table(), fa as u32)
            .unwrap();
        let file = pinned.handle();
        a.vfs
            .file_table()
            .set_external_pins_for_test(&a.thread.pin(), file, MAX - 1);
        let second = a.lk(fa, F_SETLK, WR, 20, 10);
        let first_conflict = b.lk(fb, F_SETLK, WR, 0, 10);
        a.vfs
            .file_table()
            .set_external_pins_for_test(&a.thread.pin(), file, MAX);
        let refused = a.lk(fa, F_SETLK, WR, 40, 10);
        a.vfs
            .file_table()
            .set_external_pins_for_test(&a.thread.pin(), file, 2);
        a.vfs.unpin_file(&a.thread, pinned);

        assert_eq!((second, first_conflict), (OK, err(Errno::EAGAIN)));
        assert_eq!(refused, err(Errno::EMFILE));
        assert_eq!(b.lk(fb, F_SETLK, WR, 0, 10), err(Errno::EAGAIN));
        assert_eq!(b.lk(fb, F_SETLK, WR, 20, 10), err(Errno::EAGAIN));
        assert_eq!(b.lk(fb, F_SETLK, WR, 40, 10), OK);
    }
}

/// Spin until `at` holds `want`; `false` if it holds `u64::MAX` (the other side gave up).
fn spin_until(at: &AtomicU64, want: u64) -> bool {
    let began = Instant::now();
    let mut spins = 0u32;
    loop {
        match at.load(Ordering::Acquire) {
            v if v == want => return true,
            u64::MAX => return false,
            _ => {}
        }
        spins += 1;
        if spins.is_multiple_of(256) {
            assert!(began.elapsed() < Duration::from_secs(20), "peer stalled");
            thread::yield_now();
        }
        core::hint::spin_loop();
    }
}

/// Releases the other side's `spin_until` when this side panics.
struct GiveUp<'a>(&'a AtomicU64);

impl Drop for GiveUp<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.store(u64::MAX, Ordering::Release);
        }
    }
}

#[test]
fn posix_lock_racing_a_close_of_its_fd_does_not_outlive_the_close() {
    const ROUNDS: u64 = 5_000;
    for arch in ARCHES {
        let sb = Sandbox::new();
        let (mut a, mut closer, mut b) = (sb.process(arch), sb.process(arch), sb.process(arch));
        closer.fds = Arc::clone(&a.fds);
        let fb = b.open("/f", O_RDWR);
        let (opened, closed, fd_now) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
        thread::scope(|s| {
            s.spawn(|| {
                let _give_up = GiveUp(&closed);
                for round in 1..=ROUNDS {
                    if !spin_until(&opened, round) {
                        return;
                    }
                    closer.close(fd_now.load(Ordering::Acquire));
                    closed.store(round, Ordering::Release);
                }
            });
            let _give_up = GiveUp(&opened);
            for round in 1..=ROUNDS {
                let fd = a.open("/f", O_RDWR);
                fd_now.store(fd, Ordering::Release);
                opened.store(round, Ordering::Release);
                for _ in 0..round % 64 {
                    core::hint::spin_loop();
                }
                let got = a.lk(fd, F_SETLK, WR, 0, 10);
                assert!(
                    got == OK || got == err(Errno::EBADF),
                    "round {round}: {got:?}"
                );
                assert!(spin_until(&closed, round), "round {round}: closer gave up");
                assert_eq!(
                    b.lk(fb, F_SETLK, WR, 0, 10),
                    OK,
                    "round {round}: the lock ({got:?}) outlived the close of its descriptor"
                );
                assert_eq!(b.lk(fb, F_SETLK, UN, 0, 10), OK);
            }
        });
    }
}

#[test]
fn getlk_reports_blocker_with_pid_and_leaves_struct_alone_when_free() {
    for arch in ARCHES {
        let sb = Sandbox::new();
        let (mut a, mut b) = (sb.process(arch), sb.process(arch));
        let fa = a.open("/f", O_RDWR);
        let fb = b.open("/f", O_RDONLY);
        assert_eq!(a.lk(fa, F_SETLK, WR, 100, 0), OK);

        let g = b.getlk(fb, F_GETLK, RD, 0, 200);
        assert_eq!(
            g,
            Got {
                ty: WR,
                whence: SEEK_SET,
                start: 100,
                len: 0,
                pid: a.tgid
            }
        );
        let g = b.getlk(fb, F_GETLK, RD, 0, 100);
        assert_eq!((g.ty, g.start, g.len), (UN, 0, 100), "only l_type changes");
        assert_eq!(
            a.getlk(fa, F_GETLK, WR, 0, 0).ty,
            UN,
            "own locks never block"
        );
        assert_eq!(b.lk(fb, F_GETLK, UN, 0, 0), err(Errno::EINVAL));
        assert_eq!(b.lk(fb, F_GETLK64_32BIT, RD, 0, 0), err(Errno::EINVAL));
    }
}

#[test]
fn unlock_splits_and_relock_merges() {
    for arch in ARCHES {
        let sb = Sandbox::new();
        let (mut a, mut b) = (sb.process(arch), sb.process(arch));
        let fa = a.open("/f", O_RDWR);
        let fb = b.open("/f", O_RDWR);
        let pid = a.tgid;

        assert_eq!(a.lk(fa, F_SETLK, WR, 0, 100), OK);
        assert_eq!(a.lk(fa, F_SETLK, UN, 40, 20), OK);
        assert_eq!(b.blocker(fb, 0, 100), Some((WR, 0, 40, pid)));
        assert_eq!(b.blocker(fb, 40, 20), None);
        assert_eq!(b.blocker(fb, 45, 100), Some((WR, 60, 40, pid)));

        assert_eq!(a.lk(fa, F_SETLK, WR, 40, 20), OK);
        assert_eq!(b.blocker(fb, 99, 1), Some((WR, 0, 100, pid)), "merged back");

        assert_eq!(a.lk(fa, F_SETLK, RD, 10, 10), OK);
        assert_eq!(
            b.lk(fb, F_SETLK, RD, 10, 10),
            OK,
            "read hole in a write lock"
        );
        assert_eq!(b.lk(fb, F_SETLK, RD, 9, 2), err(Errno::EAGAIN));
        assert_eq!(b.lk(fb, F_SETLK, UN, 0, 0), OK);
        assert_eq!(b.blocker(fb, 10, 10), Some((RD, 10, 10, pid)));
        assert_eq!(b.blocker(fb, 20, 1), Some((WR, 20, 80, pid)));

        assert_eq!(
            a.lk(fa, F_SETLK, RD, 0, 0),
            OK,
            "one read lock over everything"
        );
        assert_eq!(b.blocker(fb, 1000, 1), Some((RD, 0, 0, pid)));
        assert_eq!(a.lk(fa, F_SETLK, UN, 0, 0), OK);
        assert_eq!(b.blocker(fb, 0, 0), None);
    }
}

#[test]
fn whence_lengths_and_argument_errors() {
    for arch in ARCHES {
        let sb = Sandbox::new();
        let (mut a, mut b) = (sb.process(arch), sb.process(arch));
        let fa = a.open("/f", O_RDWR);
        let fb = b.open("/f", O_RDWR);
        let pid = a.tgid;
        a.write(fa, 50);

        assert_eq!(ok(a.sys(LSEEK, [fa, 20, 0, 0, 0, 0])), 20);
        assert_eq!(a.lk_at(fa, F_SETLK, (WR, SEEK_CUR, -5, 10, 0)), OK);
        assert_eq!(b.blocker(fb, 0, 0), Some((WR, 15, 10, pid)));
        assert_eq!(a.lk_at(fa, F_SETLK, (WR, SEEK_END, -10, 0, 0)), OK);
        assert_eq!(b.blocker(fb, 30, 0), Some((WR, 40, 0, pid)));
        assert_eq!(a.lk(fa, F_SETLK, UN, 0, 0), OK);
        assert_eq!(
            a.lk(fa, F_SETLK, WR, 10, -4),
            OK,
            "negative l_len locks before l_start"
        );
        assert_eq!(b.blocker(fb, 0, 0), Some((WR, 6, 4, pid)));

        assert_eq!(a.lk(fa, F_SETLK, WR, -1, 1), err(Errno::EINVAL));
        assert_eq!(a.lk(fa, F_SETLK, WR, 3, -4), err(Errno::EINVAL));
        assert_eq!(a.lk(fa, F_SETLK, WR, 2, i64::MAX), err(EOVERFLOW));
        assert_eq!(a.lk_at(fa, F_SETLK, (WR, 3, 0, 1, 0)), err(Errno::EINVAL));
        assert_eq!(a.lk(fa, F_SETLK, 7, 0, 1), err(Errno::EINVAL));
        assert_eq!(a.lk(fa, F_SETLK, UN, 0, 0), OK, "unlock with nothing held");
        assert_eq!(
            a.sys(FCNTL, [fa, F_SETLK, BAD_VA, 0, 0, 0]),
            err(Errno::EFAULT)
        );
        assert_eq!(a.lk(77, F_SETLK, WR, 0, 0), err(Errno::EBADF));

        let ro = a.open("/f", O_RDONLY);
        let wo = a.open("/f", O_WRONLY);
        let path = a.open("/f", O_PATH);
        assert_eq!(a.lk(ro, F_SETLK, WR, 0, 1), err(Errno::EBADF));
        assert_eq!(a.lk(wo, F_SETLK, RD, 0, 1), err(Errno::EBADF));
        assert_eq!(a.lk(ro, F_SETLK, RD, 0, 1), OK);
        assert_eq!(a.lk(wo, F_SETLK, WR, 1, 1), OK);
        assert_eq!(a.lk(path, F_SETLK, RD, 0, 1), err(Errno::EBADF));
        assert_eq!(a.lk(path, F_GETLK, RD, 0, 1), err(Errno::EBADF));
    }
}

#[test]
fn closing_any_fd_of_the_file_drops_the_process_locks() {
    for arch in ARCHES {
        let sb = Sandbox::new();
        let (mut a, mut b) = (sb.process(arch), sb.process(arch));
        let fa = a.open("/f", O_RDWR);
        let other = a.open("/f", O_RDONLY);
        let unrelated = a.open("/g", O_RDWR);
        let fb = b.open("/f", O_RDWR);

        assert_eq!(a.lk(fa, F_SETLK, WR, 0, 0), OK);
        a.close(unrelated);
        assert!(
            b.blocker(fb, 0, 0).is_some(),
            "another file's close keeps the lock"
        );
        let fb2 = b.open("/f", O_RDONLY);
        b.close(fb2);
        assert!(
            b.blocker(fb, 0, 0).is_some(),
            "another process's close keeps the lock"
        );
        a.close(other);
        assert_eq!(
            b.blocker(fb, 0, 0),
            None,
            "close of a different OFD drops it"
        );

        assert_eq!(a.lk(fa, F_SETLK, WR, 0, 0), OK);
        let dup = ok(a.sys(FCNTL, [fa, F_DUPFD, 10, 0, 0, 0]));
        a.close(dup);
        assert_eq!(b.blocker(fb, 0, 0), None, "close of a dup drops it");

        assert_eq!(a.lk(fa, F_SETLK, WR, 0, 0), OK);
        let dup = ok(a.sys(FCNTL, [fa, F_DUPFD, 10, 0, 0, 0]));
        a.vfs.dup2(&a.thread, &a.fds, fa as u32, fa as u32).unwrap();
        assert!(b.blocker(fb, 0, 0).is_some(), "dup2(fd, fd) closes nothing");
        assert_eq!(ok(a.sys(DUP3, [fa, dup, 0, 0, 0, 0])), dup);
        assert_eq!(
            b.blocker(fb, 0, 0),
            None,
            "dup3 over an fd of the file drops it"
        );
    }
}

#[test]
fn ofd_locks_belong_to_the_open_file_description() {
    for arch in ARCHES {
        let sb = Sandbox::new();
        let (mut a, mut b) = (sb.process(arch), sb.process(arch));
        let fa = a.open("/f", O_RDWR);
        let fa2 = a.open("/f", O_RDWR);
        let fb = b.open("/f", O_RDWR);

        assert_eq!(a.lk(fa, F_OFD_SETLK, WR, 0, 10), OK);
        assert_eq!(a.lk(fa, F_OFD_SETLK, WR, 0, 10), OK, "same OFD relocks");
        assert_eq!(
            a.lk(fa2, F_OFD_SETLK, RD, 0, 1),
            err(Errno::EAGAIN),
            "other OFD, same process"
        );
        assert_eq!(
            a.lk(fa2, F_SETLK, RD, 0, 1),
            err(Errno::EAGAIN),
            "POSIX vs OFD conflict"
        );
        let g = b.getlk(fb, F_GETLK, RD, 0, 0);
        assert_eq!(
            (g.ty, g.start, g.len, g.pid),
            (WR, 0, 10, -1),
            "OFD holder reports pid -1"
        );
        assert_eq!(
            a.lk_at(fa, F_OFD_SETLK, (WR, SEEK_SET, 0, 10, 1)),
            err(Errno::EINVAL)
        );
        assert_eq!(
            a.lk_at(fa, F_OFD_GETLK, (WR, SEEK_SET, 0, 10, 1)),
            err(Errno::EINVAL)
        );

        let dup = ok(a.sys(FCNTL, [fa, F_DUPFD, 10, 0, 0, 0]));
        a.close(fa2);
        assert!(
            b.blocker(fb, 0, 0).is_some(),
            "POSIX-style close does not drop OFD locks"
        );
        a.close(fa);
        assert!(b.blocker(fb, 0, 0).is_some(), "a dup keeps the OFD alive");
        assert_eq!(
            a.lk(dup, F_OFD_SETLK, RD, 0, 10),
            OK,
            "lock reachable through the dup"
        );
        a.close(dup);
        assert_eq!(b.blocker(fb, 0, 0), None, "last close drops it");

        let fa = a.open("/f", O_RDWR);
        assert_eq!(a.lk(fa, F_SETLK, WR, 0, 0), OK);
        let g = a.getlk(fa, F_OFD_GETLK, WR, 0, 0);
        assert_eq!(
            (g.ty, g.pid),
            (WR, a.tgid),
            "OFD query sees own process POSIX locks"
        );
        assert_eq!(a.getlk(fa, F_GETLK, WR, 0, 0).ty, UN);
    }
}

#[test]
fn flock_semantics() {
    for arch in ARCHES {
        let sb = Sandbox::new();
        let (mut a, mut b) = (sb.process(arch), sb.process(arch));
        let fa = a.open("/f", O_RDONLY);
        let fa2 = a.open("/f", O_WRONLY);
        let fb = b.open("/f", O_RDWR);

        assert_eq!(
            a.flock(fa, LOCK_EX | LOCK_NB),
            OK,
            "any access mode can flock"
        );
        assert_eq!(a.flock(fa, LOCK_EX | LOCK_NB), OK, "repeat by the holder");
        assert_eq!(
            a.flock(fa2, LOCK_SH | LOCK_NB),
            err(Errno::EAGAIN),
            "other OFD"
        );
        assert_eq!(
            b.lk(fb, F_SETLK, WR, 0, 0),
            OK,
            "independent of fcntl locks"
        );
        assert_eq!(a.flock(fa, LOCK_SH | LOCK_NB), OK, "downgrade");
        assert_eq!(a.flock(fa2, LOCK_SH | LOCK_NB), OK);
        assert_eq!(b.flock(fb, LOCK_SH | LOCK_NB), OK);
        assert_eq!(b.flock(fb, LOCK_EX | LOCK_NB), err(Errno::EAGAIN));
        assert_eq!(a.flock(fa2, LOCK_EX | LOCK_NB), err(Errno::EAGAIN));
        assert_eq!(
            a.flock(fa, LOCK_EX | LOCK_NB),
            OK,
            "failed conversions dropped their shared locks"
        );

        let dup = ok(a.sys(FCNTL, [fa, F_DUPFD, 10, 0, 0, 0]));
        a.close(fa);
        assert_eq!(
            b.flock(fb, LOCK_SH | LOCK_NB),
            err(Errno::EAGAIN),
            "dup holds it"
        );
        assert_eq!(a.flock(dup, LOCK_UN), OK, "unlock through the dup");
        assert_eq!(b.flock(fb, LOCK_EX | LOCK_NB), OK);
        b.close(fb);
        assert_eq!(
            a.flock(dup, LOCK_EX | LOCK_NB),
            OK,
            "last close released it"
        );

        assert_eq!(a.flock(dup, 0), err(Errno::EINVAL));
        assert_eq!(a.flock(dup, LOCK_NB), err(Errno::EINVAL));
        assert_eq!(a.flock(dup, LOCK_SH | LOCK_EX), err(Errno::EINVAL));
        assert_eq!(a.flock(77, LOCK_UN), err(Errno::EBADF));
        assert_eq!(a.flock(u64::MAX, 0), err(Errno::EINVAL));
        assert_eq!(a.flock(u64::MAX, LOCK_UN), err(Errno::EBADF));
        let path = a.open("/f", O_PATH);
        assert_eq!(a.flock(path, LOCK_SH | LOCK_NB), err(Errno::EBADF));
        let dir = a.open("/", O_RDONLY);
        assert_eq!(a.flock(dir, LOCK_EX | LOCK_NB), OK, "directories lock too");
    }
}

#[test]
fn pipe_ends_share_one_lock_target() {
    let sb = Sandbox::new();
    let mut a = sb.process(ArchKind::X86_64);
    assert_eq!(a.sys(PIPE2, [DATA_VA, 0, 0, 0, 0, 0]), OK);
    let fds = a.peek(DATA_VA, 8);
    let r = u64::from(u32::from_le_bytes(fds[0..4].try_into().unwrap()));
    let w = u64::from(u32::from_le_bytes(fds[4..8].try_into().unwrap()));
    assert_eq!(a.flock(r, LOCK_EX | LOCK_NB), OK);
    assert_eq!(a.flock(w, LOCK_EX | LOCK_NB), err(Errno::EAGAIN));
    assert_eq!(
        a.lk(r, F_SETLK, WR, 0, 0),
        err(Errno::EBADF),
        "read end cannot write-lock"
    );
    assert_eq!(a.lk(w, F_OFD_SETLK, WR, 0, 0), OK);
    assert_eq!(a.lk(r, F_OFD_SETLK, RD, 0, 0), err(Errno::EAGAIN));
}

#[test]
fn setlkw_waits_for_the_other_process() {
    for arch in ARCHES {
        let sb = Sandbox::new();
        let (mut a, mut b) = (sb.process(arch), sb.process(arch));
        let fa = a.open("/f", O_RDWR);
        let fb = b.open("/f", O_RDWR);
        let b_task = b.task;
        let b_pid = b.tgid;
        assert_eq!(a.lk(fa, F_SETLK, WR, 0, 0), OK);
        thread::scope(|s| {
            let h = s.spawn(|| b.lk(fb, F_SETLKW, WR, 0, 10));
            wait_parked(&sb.tasks, b_task);
            assert_eq!(a.lk(fa, F_SETLK, UN, 100, 0), OK);
            still_blocked(&sb.tasks, b_task, &h);
            assert_eq!(a.lk(fa, F_SETLK, UN, 0, 0), OK);
            assert_eq!(h.join().unwrap(), OK);
        });
        assert_eq!(a.blocker(fa, 0, 0), Some((WR, 0, 10, b_pid)));

        let fb2 = b.open("/f", O_RDWR);
        assert_eq!(a.flock(fa, LOCK_SH), OK);
        thread::scope(|s| {
            let h = s.spawn(|| b.flock(fb2, LOCK_EX));
            wait_parked(&sb.tasks, b_task);
            assert_eq!(a.flock(fa, LOCK_UN), OK);
            assert_eq!(h.join().unwrap(), OK);
        });
        assert_eq!(a.flock(fa, LOCK_SH | LOCK_NB), err(Errno::EAGAIN));

        let fb3 = b.open("/f", O_RDWR);
        assert_eq!(a.lk(fa, F_OFD_SETLK, WR, 50, 1), OK);
        thread::scope(|s| {
            let h = s.spawn(|| b.lk(fb3, F_OFD_SETLKW, RD, 50, 1));
            wait_parked(&sb.tasks, b_task);
            a.close(fa);
            assert_eq!(
                h.join().unwrap(),
                OK,
                "last close of the OFD wakes the waiter"
            );
        });
    }
}

#[test]
fn blocked_waits_unwind_on_signal_and_stop_the_world() {
    for arch in ARCHES {
        let sb = Sandbox::new();
        let (mut a, mut b) = (sb.process(arch), sb.process(arch));
        let fa = a.open("/f", O_RDWR);
        let fb = b.open("/f", O_RDWR);
        let fb2 = b.open("/f", O_RDWR);
        let (b_task, b_tg) = (b.task, b.tg);
        assert_eq!(a.lk(fa, F_SETLK, WR, 0, 0), OK);
        assert_eq!(a.flock(fa, LOCK_EX), OK);

        for cmd in [F_SETLKW, F_OFD_SETLKW] {
            thread::scope(|s| {
                let h = s.spawn(|| b.lk(fb, cmd, RD, 0, 1));
                wait_parked(&sb.tasks, b_task);
                sb.signal(b_tg);
                assert_eq!(h.join().unwrap(), SyscallOutcome::Restart(RestartKind::Sys));
            });
            b.take_signal();
            thread::scope(|s| {
                let h = s.spawn(|| b.lk(fb, cmd, RD, 0, 1));
                wait_parked(&sb.tasks, b_task);
                sb.tasks.request_stop_all();
                assert_eq!(
                    h.join().unwrap(),
                    SyscallOutcome::Restart(RestartKind::StopTheWorld)
                );
            });
            sb.tasks.unpark_all();
        }
        thread::scope(|s| {
            let h = s.spawn(|| b.flock(fb2, LOCK_SH));
            wait_parked(&sb.tasks, b_task);
            sb.signal(b_tg);
            assert_eq!(h.join().unwrap(), SyscallOutcome::Restart(RestartKind::Sys));
        });
        b.take_signal();

        assert_eq!(a.lk(fa, F_SETLK, UN, 0, 0), OK);
        assert_eq!(a.flock(fa, LOCK_UN), OK);
        assert_eq!(
            a.blocker(fa, 0, 0),
            None,
            "an interrupted wait took no lock"
        );
        assert_eq!(a.flock(fa, LOCK_EX | LOCK_NB), OK);
    }
}

#[test]
fn edeadlk_on_a_simple_cycle() {
    for arch in ARCHES {
        let sb = Sandbox::new();
        let (mut a, mut b) = (sb.process(arch), sb.process(arch));
        let fa = a.open("/f", O_RDWR);
        let fb = b.open("/f", O_RDWR);
        let b_task = b.task;
        assert_eq!(a.lk(fa, F_SETLK, WR, 0, 1), OK);
        assert_eq!(b.lk(fb, F_SETLK, WR, 1, 1), OK);
        thread::scope(|s| {
            let h = s.spawn(|| b.lk(fb, F_SETLKW, WR, 0, 1));
            wait_parked(&sb.tasks, b_task);
            assert_eq!(a.lk(fa, F_SETLKW, WR, 1, 1), err(EDEADLK));
            assert_eq!(a.lk(fa, F_OFD_SETLK, WR, 5, 1), OK);
            assert_eq!(a.lk(fa, F_SETLK, UN, 0, 1), OK);
            assert_eq!(h.join().unwrap(), OK);
        });
        let fa2 = a.open("/f", O_RDWR);
        thread::scope(|s| {
            let h = s.spawn(|| b.lk(fb, F_SETLKW, WR, 5, 1));
            wait_parked(&sb.tasks, b_task);
            assert_eq!(a.lk(fa2, F_SETLK, WR, 1, 1), err(Errno::EAGAIN));
            a.close(fa);
            assert_eq!(
                h.join().unwrap(),
                OK,
                "OFD holder is not a deadlock participant"
            );
        });
    }
}

#[test]
fn unlock_wakes_only_waiters_it_unblocks() {
    let sb = Sandbox::new();
    let arch = ArchKind::Arm64;
    let (mut a, mut b, mut c) = (sb.process(arch), sb.process(arch), sb.process(arch));
    let fa = a.open("/f", O_RDWR);
    let fb = b.open("/f", O_RDWR);
    let fc = c.open("/f", O_RDWR);
    let (bt, ct) = (b.task, c.task);
    assert_eq!(a.lk(fa, F_SETLK, WR, 0, 10), OK);
    thread::scope(|s| {
        let hb = s.spawn(|| b.lk(fb, F_SETLKW, WR, 0, 5));
        let hc = s.spawn(|| c.lk(fc, F_SETLKW, RD, 5, 5));
        wait_parked(&sb.tasks, bt);
        wait_parked(&sb.tasks, ct);
        assert_eq!(a.lk(fa, F_SETLK, UN, 0, 5), OK);
        assert_eq!(hb.join().unwrap(), OK);
        still_blocked(&sb.tasks, ct, &hc);
        assert_eq!(
            a.lk(fa, F_SETLK, RD, 5, 5),
            OK,
            "downgrade to read unblocks a reader"
        );
        assert_eq!(hc.join().unwrap(), OK);
    });
}

#[test]
fn one_unlock_grants_one_of_two_writers() {
    let sb = Sandbox::new();
    let arch = ArchKind::X86_64;
    let (mut a, mut b, mut c) = (sb.process(arch), sb.process(arch), sb.process(arch));
    let fa = a.open("/f", O_RDWR);
    let fb = b.open("/f", O_RDWR);
    let fc = c.open("/f", O_RDWR);
    let (bt, ct) = (b.task, c.task);
    let bp = b.tgid;
    assert_eq!(a.lk(fa, F_SETLK, WR, 0, 0), OK);
    let first = Mutex::new(None);
    let release = AtomicBool::new(false);
    let hold = |p: &mut Proc, fd: u64| {
        let r = p.lk(fd, F_SETLKW, WR, 0, 0);
        first.lock().unwrap().get_or_insert(p.tgid);
        while !release.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(1));
        }
        p.close(fd);
        r
    };
    thread::scope(|s| {
        let hb = s.spawn(|| hold(&mut b, fb));
        let hc = s.spawn(|| hold(&mut c, fc));
        wait_parked(&sb.tasks, bt);
        wait_parked(&sb.tasks, ct);
        assert_eq!(a.lk(fa, F_SETLK, UN, 0, 0), OK);
        let deadline = Instant::now() + Duration::from_secs(20);
        let winner = loop {
            if let Some(w) = *first.lock().unwrap() {
                break w;
            }
            assert!(Instant::now() < deadline, "no waiter was granted the lock");
            thread::sleep(Duration::from_millis(1));
        };
        let (loser_task, loser_h) = if winner == bp { (ct, &hc) } else { (bt, &hb) };
        still_blocked(&sb.tasks, loser_task, loser_h);
        assert_eq!(a.blocker(fa, 0, 0).map(|g| g.3), Some(winner));
        release.store(true, Ordering::Release);
        assert_eq!(hb.join().unwrap(), OK);
        assert_eq!(
            hc.join().unwrap(),
            OK,
            "the winner's close granted the other writer"
        );
    });
}

#[test]
fn woken_waiter_is_not_a_deadlock_edge() {
    for _ in 0..200 {
        let sb = Sandbox::new();
        let arch = ArchKind::X86_64;
        let (mut a, mut b) = (sb.process(arch), sb.process(arch));
        let fa = a.open("/f", O_RDWR);
        let fb = b.open("/f", O_RDWR);
        let a_task = a.task;
        assert_eq!(a.lk(fa, F_SETLK, WR, 1, 1), OK);
        assert_eq!(b.lk(fb, F_SETLK, WR, 0, 1), OK);
        thread::scope(|s| {
            let h = s.spawn(|| {
                let r = a.lk(fa, F_SETLKW, WR, 0, 1);
                thread::sleep(Duration::from_millis(2));
                assert_eq!(a.lk(fa, F_SETLK, UN, 1, 1), OK);
                r
            });
            wait_parked(&sb.tasks, a_task);
            assert_eq!(b.lk(fb, F_SETLK, UN, 0, 1), OK);
            assert_eq!(b.lk(fb, F_SETLKW, WR, 1, 1), OK);
            assert_eq!(h.join().unwrap(), OK);
        });
    }
}

/// `F_SETLKW` on `want`; on `EDEADLK` give up `held` so the other side is granted.
fn lock_or_back_off(p: &mut Proc, fd: u64, want: i64, held: i64) -> SyscallOutcome {
    let r = p.lk(fd, F_SETLKW, WR, want, 1);
    if r == err(EDEADLK) {
        assert_eq!(p.lk(fd, F_SETLK, UN, held, 1), OK);
    }
    r
}

#[test]
fn a_cycle_through_a_woken_waiter_is_caught_by_whichever_side_blocks_second() {
    for _ in 0..50 {
        let sb = Sandbox::new();
        let arch = ArchKind::X86_64;
        let (mut a, mut b, mut c) = (sb.process(arch), sb.process(arch), sb.process(arch));
        let fa = a.open("/f", O_RDWR);
        let fb = b.open("/f", O_RDWR);
        let fc = c.open("/f", O_RDWR);
        let a_task = a.task;
        assert_eq!(a.lk(fa, F_SETLK, WR, 0, 1), OK);
        assert_eq!(b.lk(fb, F_SETLK, WR, 1, 1), OK);
        assert_eq!(c.lk(fc, F_SETLK, WR, 5, 1), OK);
        thread::scope(|s| {
            let ha = s.spawn(|| lock_or_back_off(&mut a, fa, 1, 0));
            wait_parked(&sb.tasks, a_task);
            assert_eq!(
                c.lk(fc, F_SETLK, UN, 5, 1),
                OK,
                "wakes a, which b still blocks"
            );
            let hb = s.spawn(|| lock_or_back_off(&mut b, fb, 0, 1));
            let (ra, rb) = (ha.join().unwrap(), hb.join().unwrap());
            let dl = err(EDEADLK);
            assert!(
                (ra == OK && rb == dl) || (ra == dl && rb == OK),
                "exactly one side of the cycle gets EDEADLK: {ra:?} {rb:?}"
            );
        });
    }
}

#[test]
fn lock_records_are_capped_with_enolck_and_freed_on_release() {
    let sb = Sandbox::new();
    let arch = ArchKind::X86_64;
    let (mut a, mut b) = (sb.process(arch), sb.process(arch));
    let fa = a.open("/f", O_RDWR);
    let fb = b.open("/f", O_RDWR);
    let gb = b.open("/g", O_RDWR);
    let pid = a.tgid;
    let cap = MAX_LOCK_RECORDS as i64;
    assert_eq!(a.lk(fa, F_SETLK, WR, 0, 10), OK);
    for i in 0..cap - 2 {
        assert_eq!(a.lk(fa, F_SETLK, WR, 20 + 2 * i, 1), OK);
    }
    assert_eq!(b.flock(gb, LOCK_EX), OK, "the last record");

    assert_eq!(a.lk(fa, F_SETLK, WR, 1 << 40, 1), err(ENOLCK));
    assert_eq!(b.lk(fb, F_OFD_SETLK, RD, 1 << 40, 1), err(ENOLCK));
    assert_eq!(a.lk(fa, F_SETLKW, WR, 1 << 40, 1), err(ENOLCK));
    assert_eq!(
        a.lk(fa, F_SETLK, UN, 4, 1),
        err(ENOLCK),
        "a splitting unlock"
    );
    let gb2 = b.open("/g", O_RDWR);
    assert_eq!(b.flock(gb2, LOCK_SH | LOCK_NB), err(Errno::EAGAIN));
    assert_eq!(b.flock(gb, LOCK_SH), OK, "a conversion reuses its record");
    assert_eq!(b.flock(gb2, LOCK_SH), err(ENOLCK));
    assert_eq!(b.blocker(fb, 0, 0), Some((WR, 0, 10, pid)), "nothing lost");
    assert_eq!(b.blocker(fb, 10, 0), Some((WR, 20, 1, pid)));
    assert_eq!(
        b.blocker(fb, 20 + 2 * (cap - 3), 0),
        Some((WR, 20 + 2 * (cap - 3), 1, pid))
    );

    assert_eq!(a.lk(fa, F_SETLK, UN, 0, 1), OK, "a trimming unlock");
    assert_eq!(a.lk(fa, F_SETLK, UN, 20, 1), OK, "frees one record");
    assert_eq!(a.lk(fa, F_SETLK, UN, 4, 1), OK, "now the split fits");
    assert_eq!(b.blocker(fb, 0, 5), Some((WR, 1, 3, pid)));
    assert_eq!(b.blocker(fb, 5, 5), Some((WR, 5, 5, pid)));
    assert_eq!(a.lk(fa, F_SETLK, WR, 1 << 40, 1), err(ENOLCK));

    a.close(fa);
    b.close(gb);
    b.close(gb2);
    for i in 0..cap {
        assert_eq!(b.lk(fb, F_SETLK, RD, 2 * i, 1), OK, "room for {i}");
    }
    assert_eq!(b.lk(fb, F_SETLK, RD, 2 * cap, 1), err(ENOLCK));
}

#[test]
fn ofd_getlk_with_unlck_reports_the_description_s_own_lock() {
    for arch in ARCHES {
        let sb = Sandbox::new();
        let (mut a, mut b) = (sb.process(arch), sb.process(arch));
        let fa = a.open("/f", O_RDWR);
        let fa2 = a.open("/f", O_RDWR);
        let fb = b.open("/f", O_RDWR);
        assert_eq!(a.getlk(fa, F_OFD_GETLK, UN, 0, 0).ty, UN, "nothing held");
        assert_eq!(a.lk(fa, F_OFD_SETLK, RD, 5, 5), OK);
        assert_eq!(b.lk(fb, F_SETLK, WR, 20, 1), OK);
        let g = a.getlk(fa, F_OFD_GETLK, UN, 0, 0);
        assert_eq!((g.ty, g.start, g.len, g.pid), (RD, 5, 5, -1));
        assert_eq!(
            a.getlk(fa, F_OFD_GETLK, UN, 10, 0).ty,
            UN,
            "another owner's lock is not reported"
        );
        assert_eq!(
            a.getlk(fa2, F_OFD_GETLK, UN, 0, 0).ty,
            UN,
            "nor another description's"
        );
        assert_eq!(a.lk(fa, F_GETLK, UN, 0, 0), err(Errno::EINVAL));
    }
}

#[test]
fn edeadlk_on_posix_ofd_posix_cycle() {
    for arch in ARCHES {
        let sb = Sandbox::new();
        let (mut a, mut b) = (sb.process(arch), sb.process(arch));
        let fa = a.open("/f", O_RDWR);
        let fb = b.open("/f", O_RDWR);
        let b_task = b.task;
        // `a` holds a POSIX write lock on [0, 1); `fb` holds an OFD write lock on [1, 2).
        assert_eq!(a.lk(fa, F_SETLK, WR, 0, 1), OK);
        assert_eq!(b.lk(fb, F_OFD_SETLK, WR, 1, 1), OK);
        thread::scope(|s| {
            // `fb` blocks in F_OFD_SETLKW on [0, 1), waiting on `a`'s POSIX lock.
            let h = s.spawn(|| b.lk(fb, F_OFD_SETLKW, WR, 0, 1));
            wait_parked(&sb.tasks, b_task);
            // `a` calls POSIX F_SETLKW on [1, 2), conflicting with `fb`'s OFD lock.
            // Linux follows POSIX -> OFD -> POSIX and returns EDEADLK to the POSIX caller.
            assert_eq!(a.lk(fa, F_SETLKW, WR, 1, 1), err(EDEADLK));
            // Unlocking [0, 1) lets `fb`'s blocked OFD lock succeed cleanly.
            assert_eq!(a.lk(fa, F_SETLK, UN, 0, 1), OK);
            assert_eq!(h.join().unwrap(), OK);
        });
    }
}
