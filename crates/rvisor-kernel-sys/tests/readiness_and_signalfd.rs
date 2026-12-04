#![forbid(unsafe_code)]

//! Dual-arch (`Arm64` + `X86_64`) tests for Tier 2 readiness fixes
//! (`POLLRDNORM`/`POLLWRNORM`, `ppoll` null-fds + timeout writeback + sigmask,
//! `/dev/random` epoll support, `eventfd` `EPOLLET` `NotifyNonZero`) and
//! `signalfd4` (`arm64=74`, `x86_64=289`) / `signalfd` (`x86_64=282`).

mod common;

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use rvisor_kernel_abi::epoll::{
    EPOLL_CTL_ADD, EPOLLERR, EPOLLET, EPOLLIN, EPOLLOUT, EPOLLRDNORM, EPOLLWRNORM,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    SI_USER, SIG_BLOCK, SIGKILL, SIGSTOP, SIGUSR1, SIGUSR2, SigInfo, SigSet,
};
use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
use rvisor_kernel_arch::x86_64::X86_64_LAYOUT;
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs as PlatformRegs};
use rvisor_kernel_core::kind::{AddressSpace, FsContext, Task, ThreadGroup};
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot, SpaceId,
    VcpuConfig, VcpuId,
};
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_fs::{
    DevFs, DevPtsFs, EFD_NONBLOCK, FdTable, FileContentHost, MemFs, MountFlags, PollEvents,
    SFD_CLOEXEC, SFD_NONBLOCK, SIGNALFD_SIGINFO_SIZE, Vfs,
};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_sys::{
    RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome, dispatch_syscall_arm64,
    dispatch_syscall_x86_64, sys,
};
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{ForkOptions, SpawnedTask, TaskHandleSet, TaskTables};

const ARCHES: [ArchKind; 2] = [ArchKind::Arm64, ArchKind::X86_64];
const PAGE: u64 = 4096;
const SCRATCH_LEN: u64 = 32 * PAGE;

const AT_FDCWD: u64 = -100i64 as u64;
const O_RDONLY: u64 = 0;
const O_RDWR: u64 = 2;
const O_CREAT: u64 = 0o100;
const F_GETFD: u64 = 1;
const F_GETFL: u64 = 3;
const FD_CLOEXEC: u64 = 1;
const O_NONBLOCK: u64 = 0o4000;
const PROT_READ: u32 = 1;
const PROT_WRITE: u32 = 2;
const MAP_PRIVATE: u32 = 2;
const MAP_ANONYMOUS: u32 = 0x20;

struct TestPlatform {
    arch: ArchKind,
    next_space: AtomicU64,
}

impl TestPlatform {
    fn new(arch: ArchKind) -> Arc<Self> {
        Arc::new(Self {
            arch,
            next_space: AtomicU64::new(1),
        })
    }
}

impl Platform for TestPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: self.arch,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: false,
            device_mapping: false,
            vcpu_thread_movable: true,
            fp_state: match self.arch {
                ArchKind::Arm64 => rvisor_kernel_arch::arm64::DEFAULT_FP_LAYOUT,
                ArchKind::X86_64 => rvisor_kernel_arch::x86_64::DEFAULT_FP_LAYOUT,
            },
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        match self.arch {
            ArchKind::Arm64 => ARM64_LAYOUT,
            ArchKind::X86_64 => X86_64_LAYOUT,
        }
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        Ok(SpaceId(self.next_space.fetch_add(1, Ordering::Relaxed)))
    }

    fn destroy_address_space(&self, _space: SpaceId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn new_vcpu(&self, _cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn destroy_vcpu(&self, _vcpu: VcpuId) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn map(
        &self,
        _space: SpaceId,
        _at: GuestRange,
        _src: MapSource,
        _prot: Prot,
    ) -> Result<(), PlatformError> {
        Ok(())
    }

    fn protect(&self, _space: SpaceId, _at: GuestRange, _prot: Prot) -> Result<(), PlatformError> {
        Ok(())
    }

    fn unmap(&self, _space: SpaceId, _at: GuestRange) -> Result<(), PlatformError> {
        Ok(())
    }

    fn run(
        &self,
        _vcpu: VcpuId,
        _space: SpaceId,
        _regs: &mut PlatformRegs,
    ) -> Result<Exit, PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn get_fp_state(&self, _vcpu: VcpuId, _out: &mut [u8]) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn set_fp_state(&self, _vcpu: VcpuId, _data: &[u8]) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn kick(&self, _vcpu: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn set_dirty_tracking(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

struct Env {
    arch: ArchKind,
    domain: Arc<QuiescenceDomain>,
    tasks: Arc<TaskTables>,
    mm: Arc<MmManager<TestPlatform>>,
    vfs: Arc<Vfs>,
    _root: MemFs,
    _dev: (DevFs, DevPtsFs),
    fds: Arc<FdTable>,
    fs_ctx: Handle<FsContext>,
    as_handle: Handle<AddressSpace>,
    tg: Handle<ThreadGroup>,
    owner: PrivateOwner<Task>,
    thread: RegisteredThread,
    deferred: DeferredList,
    scratch: u64,
    cursor: Cell<u64>,
}

impl Env {
    fn new(arch: ArchKind) -> Self {
        common::ensure_test_host();
        let domain = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).expect("TaskTables"));
        let mm = Arc::new(
            MmManager::new(
                tasks.table_set(),
                Arc::new(ExtentPool::new()),
                TestPlatform::new(arch),
                MmConfig::default(),
            )
            .expect("MmManager"),
        );
        let vfs = Vfs::with_content_host(
            Arc::clone(&tasks),
            Arc::clone(&mm) as Arc<dyn FileContentHost>,
        )
        .expect("Vfs");
        let thread = domain.register();
        let root = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        vfs.mkdir(&thread, fs_ctx, b"/dev", 0o755).unwrap();
        let dev = vfs.mount_devfs(&thread, fs_ctx, b"/dev").unwrap();

        let as_handle = mm.create_address_space(&thread).unwrap();
        let scratch = mm
            .mmap_anonymous_abi(
                &thread,
                as_handle,
                0,
                SCRATCH_LEN,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
            )
            .unwrap();

        let SpawnedTask {
            thread_group: tg,
            owner,
            ..
        } = tasks
            .spawn_init_process(
                &thread,
                TaskHandleSet {
                    address_space: as_handle,
                    ..TaskHandleSet::default()
                },
            )
            .unwrap();

        Self {
            arch,
            domain,
            tasks,
            mm,
            vfs,
            _root: root,
            _dev: dev,
            fds: FdTable::with_default_limit(),
            fs_ctx,
            as_handle,
            tg,
            owner,
            thread,
            deferred: DeferredList::new(),
            scratch,
            cursor: Cell::new(scratch),
        }
    }

    fn alloc(&self, len: usize) -> u64 {
        let cur = (self.cursor.get() + 7) & !7;
        let end = cur + len as u64;
        assert!(end <= self.scratch + SCRATCH_LEN, "scratch exhausted");
        self.cursor.set(end);
        cur
    }

    fn put(&self, bytes: &[u8]) -> u64 {
        let addr = self.alloc(bytes.len().max(1));
        self.mm.copy_out(self.as_handle, addr, bytes).unwrap();
        addr
    }

    fn put_cstr(&self, s: &[u8]) -> u64 {
        let mut buf = s.to_vec();
        buf.push(0);
        self.put(&buf)
    }

    fn get(&self, addr: u64, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        self.mm.copy_in(self.as_handle, addr, &mut out).unwrap();
        out
    }

    fn nr(&self, name: &str) -> usize {
        let spec = sys::REGISTERED_SYSCALLS
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("{name} not registered"));
        match self.arch {
            ArchKind::Arm64 => spec.nr_arm64,
            ArchKind::X86_64 => spec.nr_x86_64,
        }
        .unwrap_or_else(|| panic!("{name} not registered on {:?}", self.arch))
    }

    fn call_nr(&mut self, nr: usize, a: &[u64]) -> SyscallOutcome {
        let mut args = [0u64; 6];
        args[..a.len()].copy_from_slice(a);
        let mut ctx = SyscallCtx {
            mm: &*self.mm,
            tasks: &self.tasks,
            owner: &mut self.owner,
            thread_group: self.tg,
            address_space: self.as_handle,
            thread: &mut self.thread,
            deferred: &mut self.deferred,
            syscall_nr: nr as u64,
            orig_arg0: args[0],
            fp_restored: false,
            fp_xstate: None,
            vfs: Some(&self.vfs),
            fd_table: Some(&self.fds),
            fs_ctx: Some(self.fs_ctx),
            net: None,
            kernel: None,
        };
        let sa = SyscallArgs { args };
        match self.arch {
            ArchKind::Arm64 => dispatch_syscall_arm64(nr, &mut ctx, &sa),
            ArchKind::X86_64 => dispatch_syscall_x86_64(nr, &mut ctx, &sa),
        }
    }

    fn call(&mut self, name: &str, a: &[u64]) -> SyscallOutcome {
        let nr = self.nr(name);
        self.call_nr(nr, a)
    }

    #[track_caller]
    fn ok(&mut self, name: &str, a: &[u64]) -> u64 {
        match self.call(name, a) {
            SyscallOutcome::Return(v) => v,
            other => panic!(
                "expected Return, got {other:?} for {name} on {:?}",
                self.arch
            ),
        }
    }

    #[track_caller]
    fn err(&mut self, name: &str, a: &[u64]) -> Errno {
        match self.call(name, a) {
            SyscallOutcome::Error(e) => e,
            other => panic!(
                "expected Error, got {other:?} for {name} on {:?}",
                self.arch
            ),
        }
    }

    fn encode_epoll_event(&self, events: u32, data: u64) -> Vec<u8> {
        match self.arch {
            ArchKind::Arm64 => {
                let mut b = vec![0u8; 16];
                b[0..4].copy_from_slice(&events.to_le_bytes());
                b[8..16].copy_from_slice(&data.to_le_bytes());
                b
            }
            ArchKind::X86_64 => {
                let mut b = vec![0u8; 12];
                b[0..4].copy_from_slice(&events.to_le_bytes());
                b[4..12].copy_from_slice(&data.to_le_bytes());
                b
            }
        }
    }

    fn decode_epoll_event(&self, raw: &[u8]) -> (u32, u64) {
        let events = u32::from_le_bytes(raw[0..4].try_into().unwrap());
        let data = match self.arch {
            ArchKind::Arm64 => u64::from_le_bytes(raw[8..16].try_into().unwrap()),
            ArchKind::X86_64 => u64::from_le_bytes(raw[4..12].try_into().unwrap()),
        };
        (events, data)
    }

    fn epoll_ev_size(&self) -> usize {
        match self.arch {
            ArchKind::Arm64 => 16,
            ArchKind::X86_64 => 12,
        }
    }

    fn pipe2(&mut self, flags: u64) -> (u32, u32) {
        let ptr = self.alloc(8);
        self.ok("pipe2", &[ptr, flags]);
        let b = self.get(ptr, 8);
        (
            i32::from_le_bytes(b[0..4].try_into().unwrap()) as u32,
            i32::from_le_bytes(b[4..8].try_into().unwrap()) as u32,
        )
    }

    fn epoll_create1(&mut self, flags: u64) -> u32 {
        self.ok("epoll_create1", &[flags]) as u32
    }

    fn epoll_ctl(&mut self, epfd: u32, op: i32, fd: u32, events: u32, data: u64) -> SyscallOutcome {
        let ev_bytes = self.encode_epoll_event(events, data);
        let ptr = self.put(&ev_bytes);
        self.call("epoll_ctl", &[epfd as u64, op as u64, fd as u64, ptr])
    }

    fn epoll_pwait(&mut self, epfd: u32, maxevents: usize, timeout_ms: i32) -> Vec<(u32, u64)> {
        let sz = self.epoll_ev_size();
        let buf = self.alloc(sz * maxevents);
        let n = self.ok(
            "epoll_pwait",
            &[
                epfd as u64,
                buf,
                maxevents as u64,
                timeout_ms as i64 as u64,
                0,
                8,
            ],
        ) as usize;
        let raw = self.get(buf, n * sz);
        (0..n)
            .map(|i| self.decode_epoll_event(&raw[i * sz..(i + 1) * sz]))
            .collect()
    }

    fn write_fd(&mut self, fd: u32, data: &[u8]) -> SyscallOutcome {
        let ptr = self.put(data);
        self.call("write", &[fd as u64, ptr, data.len() as u64])
    }

    fn read_fd(&mut self, fd: u32, len: usize) -> Result<Vec<u8>, Errno> {
        let ptr = self.alloc(len.max(1));
        match self.call("read", &[fd as u64, ptr, len as u64]) {
            SyscallOutcome::Return(n) => Ok(self.get(ptr, n as usize)),
            SyscallOutcome::Error(e) => Err(e),
            other => panic!("unexpected read outcome: {other:?}"),
        }
    }

    fn close_fd(&mut self, fd: u32) {
        self.ok("close", &[fd as u64]);
    }
}

fn encode_pollfd(fd: i32, events: u16) -> [u8; 8] {
    let mut b = [0u8; 8];
    b[0..4].copy_from_slice(&fd.to_le_bytes());
    b[4..6].copy_from_slice(&events.to_le_bytes());
    b
}

fn decode_pollfd_revents(raw: &[u8]) -> u16 {
    u16::from_le_bytes([raw[6], raw[7]])
}

fn encode_timespec(sec: i64, nsec: i64) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[0..8].copy_from_slice(&sec.to_le_bytes());
    b[8..16].copy_from_slice(&nsec.to_le_bytes());
    b
}

#[test]
fn poll_and_epoll_rdnorm_wrnorm_nonblocking_and_blocking_dual_arch() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let (rfd, wfd) = env.pipe2(0);

        // 1. Non-blocking POLLWRNORM on write end.
        let pfd_w = env.put(&encode_pollfd(wfd as i32, PollEvents::WRNORM.bits() as u16));
        let zero_ts = env.put(&encode_timespec(0, 0));
        assert_eq!(env.ok("ppoll", &[pfd_w, 1, zero_ts, 0, 8]), 1);
        assert_eq!(
            decode_pollfd_revents(&env.get(pfd_w, 8)),
            PollEvents::WRNORM.bits() as u16
        );

        // 2. Non-blocking POLLRDNORM and POLLRDNORM|POLLIN on readable pipe.
        assert_eq!(env.write_fd(wfd, b"hi"), SyscallOutcome::Return(2));
        let pfd_r = env.put(&encode_pollfd(rfd as i32, PollEvents::RDNORM.bits() as u16));
        assert_eq!(env.ok("ppoll", &[pfd_r, 1, zero_ts, 0, 8]), 1);
        assert_eq!(
            decode_pollfd_revents(&env.get(pfd_r, 8)),
            PollEvents::RDNORM.bits() as u16
        );

        let both = (PollEvents::IN | PollEvents::RDNORM).bits() as u16;
        let pfd_both = env.put(&encode_pollfd(rfd as i32, both));
        assert_eq!(env.ok("ppoll", &[pfd_both, 1, zero_ts, 0, 8]), 1);
        assert_eq!(decode_pollfd_revents(&env.get(pfd_both, 8)), both);

        // Drain pipe so read end is empty again.
        assert_eq!(env.read_fd(rfd, 2).unwrap(), b"hi");

        // 3. Blocking ppoll waiting ONLY for POLLRDNORM wakes when writer writes!
        let domain = Arc::clone(&env.domain);
        let vfs = Arc::clone(&env.vfs);
        let fds = Arc::clone(&env.fds);
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            let reg = domain.register();
            vfs.write(&reg, &fds, wfd, b"x").unwrap();
        });
        let pfd_blk = env.put(&encode_pollfd(rfd as i32, PollEvents::RDNORM.bits() as u16));
        let tmo = env.put(&encode_timespec(2, 0));
        assert_eq!(env.ok("ppoll", &[pfd_blk, 1, tmo, 0, 8]), 1);
        assert_eq!(
            decode_pollfd_revents(&env.get(pfd_blk, 8)),
            PollEvents::RDNORM.bits() as u16
        );
        writer.join().unwrap();
        assert_eq!(env.read_fd(rfd, 1).unwrap(), b"x");

        // 4. epoll watching ONLY EPOLLRDNORM | EPOLLET wakes on write!
        let ep = env.epoll_create1(0);
        assert_eq!(
            env.epoll_ctl(ep, EPOLL_CTL_ADD, rfd, EPOLLRDNORM | EPOLLET, 42),
            SyscallOutcome::Return(0)
        );
        assert!(env.epoll_pwait(ep, 4, 0).is_empty());
        assert_eq!(env.write_fd(wfd, b"z"), SyscallOutcome::Return(1));
        let evs = env.epoll_pwait(ep, 4, 0);
        assert_eq!(evs, vec![(EPOLLRDNORM, 42)]);
        assert!(env.epoll_pwait(ep, 4, 0).is_empty());

        env.close_fd(ep);
        env.close_fd(rfd);
        env.close_fd(wfd);
    }
}

#[test]
fn ppoll_reports_emfile_at_external_pin_limit() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let (rfd, wfd) = env.pipe2(0);
        let entries = env.put(
            &[
                encode_pollfd(rfd as i32, PollEvents::IN.bits() as u16),
                encode_pollfd(wfd as i32, PollEvents::OUT.bits() as u16),
            ]
            .concat(),
        );
        let timeout = env.put(&encode_timespec(0, 0));
        let pinned = env
            .fds
            .get_and_pin(&env.thread, env.vfs.file_table(), wfd)
            .unwrap();
        env.vfs.file_table().set_external_pins_for_test(
            &env.thread.pin(),
            pinned.handle(),
            (1 << 31) - 1,
        );
        let result = env.call("ppoll", &[entries, 2, timeout, 0, 8]);
        env.vfs
            .file_table()
            .set_external_pins_for_test(&env.thread.pin(), pinned.handle(), 2);
        env.vfs.unpin_file(&env.thread, pinned);
        assert_eq!(result, SyscallOutcome::Error(Errno::EMFILE));

        let reader = env
            .fds
            .get_and_pin(&env.thread, env.vfs.file_table(), rfd)
            .unwrap();
        assert_eq!(
            env.vfs
                .file_table()
                .pin_counts(&env.thread.pin(), reader.handle())
                .unwrap()
                .external_pins,
            2
        );
        env.vfs.unpin_file(&env.thread, reader);
        env.close_fd(wfd);
        assert_eq!(env.ok("ppoll", &[entries + 8, 1, timeout, 0, 8]), 1);
        assert_eq!(
            decode_pollfd_revents(&env.get(entries + 8, 8)),
            PollEvents::NVAL.bits() as u16
        );
        env.close_fd(rfd);
    }
}

#[test]
fn ppoll_null_fds_timeout_writeback_and_sigmask_blocks_signal_dual_arch() {
    for arch in ARCHES {
        let mut env = Env::new(arch);

        // 1. ppoll(NULL, 0, &timeout, NULL, 8) sleeps, returns 0, writes back remaining {0, 0}.
        let tmo = env.put(&encode_timespec(0, 15_000_000)); // 15ms
        assert_eq!(env.ok("ppoll", &[0, 0, tmo, 0, 8]), 0);
        let after = env.get(tmo, 16);
        let sec = i64::from_le_bytes(after[0..8].try_into().unwrap());
        let nsec = i64::from_le_bytes(after[8..16].try_into().unwrap());
        assert_eq!((sec, nsec), (0, 0));

        // 2. ppoll(NULL, 1, &zero_ts, NULL, 8) -> EFAULT.
        let zero_ts = env.put(&encode_timespec(0, 0));
        assert_eq!(env.err("ppoll", &[0, 1, zero_ts, 0, 8]), Errno::EFAULT);

        // 3. SignalMaskBlocksSignal: SIGUSR1 is initially unblocked; ppoll installs
        //    temp_mask blocking SIGUSR1; a background thread queues SIGUSR1 while ppoll
        //    sleeps -> ppoll must NOT be interrupted (returns 0 on timeout) and must
        //    restore the original unblocked mask on return!
        let mask_usr1 = SigSet::of(SIGUSR1).0;
        let mask_ptr = env.put(&mask_usr1.to_le_bytes());
        let tmo2 = env.put(&encode_timespec(0, 40_000_000)); // 40ms
        let domain = Arc::clone(&env.domain);
        let tasks = Arc::clone(&env.tasks);
        let task_h = env.owner.handle();
        let sender = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            let reg = domain.register();
            tasks
                .queue_task_signal(task_h, SIGUSR1, SigInfo::default(), &reg)
                .unwrap();
        });
        assert_eq!(env.ok("ppoll", &[0, 0, tmo2, mask_ptr, 8]), 0);
        sender.join().unwrap();
        assert_eq!(env.tasks.blocked_mask(&env.owner), SigSet::EMPTY);
        assert!(env.tasks.has_deliverable_signal(&env.owner, &env.thread));
        let _ = env
            .tasks
            .dequeue_signal_in_set(&env.owner, &env.thread, SigSet::of(SIGUSR1));

        // 4. SignalMaskUnblocksSignal: SIGUSR2 is blocked; ppoll passes empty temp_mask
        //    -> interrupted by signal (RestartKind::NoHand) and preserves saved_sigmask.
        env.tasks
            .sigprocmask(&mut env.owner, SIG_BLOCK, Some(SigSet::of(SIGUSR2)))
            .unwrap();
        env.tasks
            .queue_task_signal(env.owner.handle(), SIGUSR2, SigInfo::default(), &env.thread)
            .unwrap();
        let empty_mask_ptr = env.put(&0u64.to_le_bytes());
        let tmo3 = env.put(&encode_timespec(1, 0));
        assert_eq!(
            env.call("ppoll", &[0, 0, tmo3, empty_mask_ptr, 8]),
            SyscallOutcome::Restart(RestartKind::NoHand)
        );
        assert_eq!(env.tasks.private_state(&env.owner).has_saved_sigmask, 1);
        let restored = env.tasks.restore_saved_sigmask(&mut env.owner).unwrap();
        assert_eq!(restored, SigSet::of(SIGUSR2));
    }
}

#[test]
fn epoll_random_device_and_eventfd_notify_non_zero_dual_arch() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let ep = env.epoll_create1(0);

        // 1. /dev/random and /dev/urandom ARE epollable and report IN|RDNORM|OUT|WRNORM.
        for path in [&b"/dev/random"[..], &b"/dev/urandom"[..]] {
            let p = env.put_cstr(path);
            let fd = env.ok("openat", &[AT_FDCWD, p, O_RDONLY, 0]) as u32;
            assert_eq!(
                env.epoll_ctl(
                    ep,
                    EPOLL_CTL_ADD,
                    fd,
                    EPOLLIN | EPOLLRDNORM | EPOLLOUT | EPOLLWRNORM,
                    fd as u64,
                ),
                SyscallOutcome::Return(0)
            );
            let evs = env.epoll_pwait(ep, 4, 0);
            assert_eq!(
                evs,
                vec![(EPOLLIN | EPOLLRDNORM | EPOLLOUT | EPOLLWRNORM, fd as u64)]
            );
            env.close_fd(fd);
        }

        // 2. /dev/null and regular files return EPERM on epoll_ctl(ADD).
        let null_p = env.put_cstr(b"/dev/null");
        let null_fd = env.ok("openat", &[AT_FDCWD, null_p, O_RDONLY, 0]) as u32;
        assert_eq!(
            env.epoll_ctl(ep, EPOLL_CTL_ADD, null_fd, EPOLLIN, 1),
            SyscallOutcome::Error(Errno::EPERM)
        );
        env.close_fd(null_fd);

        let reg_p = env.put_cstr(b"/regular.txt");
        let reg_fd = env.ok("openat", &[AT_FDCWD, reg_p, O_CREAT | O_RDWR, 0o644]) as u32;
        assert_eq!(
            env.epoll_ctl(ep, EPOLL_CTL_ADD, reg_fd, EPOLLIN, 2),
            SyscallOutcome::Error(Errno::EPERM)
        );
        env.close_fd(reg_fd);

        // 3. EventfdTest.NotifyNonZero: EPOLLET wakes on write even when counter is already > 0.
        let efd = env.ok("eventfd2", &[0, EFD_NONBLOCK as u64]) as u32;
        assert_eq!(
            env.epoll_ctl(ep, EPOLL_CTL_ADD, efd, EPOLLIN | EPOLLRDNORM | EPOLLET, 99),
            SyscallOutcome::Return(0)
        );
        assert!(env.epoll_pwait(ep, 4, 0).is_empty());

        // First write (0 -> 1): wakes EPOLLET.
        assert_eq!(
            env.write_fd(efd, &1u64.to_le_bytes()),
            SyscallOutcome::Return(8)
        );
        assert_eq!(env.epoll_pwait(ep, 4, 0), vec![(EPOLLIN | EPOLLRDNORM, 99)]);
        assert!(env.epoll_pwait(ep, 4, 0).is_empty());

        // Second write while counter is ALREADY non-zero (1 -> 2): MUST wake EPOLLET again!
        assert_eq!(
            env.write_fd(efd, &1u64.to_le_bytes()),
            SyscallOutcome::Return(8)
        );
        assert_eq!(env.epoll_pwait(ep, 4, 0), vec![(EPOLLIN | EPOLLRDNORM, 99)]);

        // Drain counter -> 2.
        let val = u64::from_le_bytes(env.read_fd(efd, 8).unwrap().try_into().unwrap());
        assert_eq!(val, 2);

        // 4. AllWritable / LastReadable / LastNonWritable / Timeout on multiple pipes.
        let mut pipes = Vec::new();
        for i in 0..4u64 {
            let (r, w) = env.pipe2(0);
            assert_eq!(
                env.epoll_ctl(ep, EPOLL_CTL_ADD, w, EPOLLOUT, 100 + i),
                SyscallOutcome::Return(0)
            );
            pipes.push((r, w));
        }
        let all_w = env.epoll_pwait(ep, 8, 0);
        assert_eq!(all_w.len(), 4);
        for &(ev, _) in &all_w {
            assert_eq!(ev, EPOLLOUT);
        }
        // Close read end of last pipe -> write end reports EPOLLERR.
        env.close_fd(pipes[3].0);
        let after_err = env.epoll_pwait(ep, 8, 0);
        assert!(
            after_err
                .iter()
                .any(|&(ev, data)| data == 103 && (ev & EPOLLERR) != 0)
        );

        for (i, (r, w)) in pipes.into_iter().enumerate() {
            if i != 3 {
                env.close_fd(r);
            }
            env.close_fd(w);
        }
        env.close_fd(efd);
        env.close_fd(ep);
    }
}

#[test]
fn signalfd4_and_signalfd_full_lifecycle_dual_arch() {
    for arch in ARCHES {
        let mut env = Env::new(arch);

        // Verify exact Linux syscall numbers for signalfd4 (arm64=74, x86_64=289).
        assert_eq!(
            env.nr("signalfd4"),
            match arch {
                ArchKind::Arm64 => 74,
                ArchKind::X86_64 => 289,
            }
        );

        // Block SIGUSR1, SIGUSR2, and RT signal 35.
        let rt_sig = 35;
        let full_mask = SigSet::of(SIGUSR1)
            .union(SigSet::of(SIGUSR2))
            .union(SigSet::of(rt_sig));
        env.tasks
            .sigprocmask(&mut env.owner, SIG_BLOCK, Some(full_mask))
            .unwrap();

        // Error cases: bad sizemask, unknown flags, bad fd, non-signalfd.
        let m_usr1 = env.put(&SigSet::of(SIGUSR1).0.to_le_bytes());
        assert_eq!(
            env.err("signalfd4", &[-1i64 as u64, m_usr1, 4, 0]),
            Errno::EINVAL
        );
        assert_eq!(
            env.err("signalfd4", &[-1i64 as u64, m_usr1, 8, 0x1]),
            Errno::EINVAL
        );
        assert_eq!(env.err("signalfd4", &[999, m_usr1, 8, 0]), Errno::EBADF);
        let (rfd, wfd) = env.pipe2(0);
        assert_eq!(
            env.err("signalfd4", &[rfd as u64, m_usr1, 8, 0]),
            Errno::EINVAL
        );
        env.close_fd(rfd);
        env.close_fd(wfd);

        // Create signalfd with SIGUSR1 | SIGKILL | SIGSTOP + SFD_NONBLOCK | SFD_CLOEXEC.
        let mask_with_uncatchable = SigSet::of(SIGUSR1)
            .union(SigSet::of(SIGKILL))
            .union(SigSet::of(SIGSTOP));
        let m_ptr = env.put(&mask_with_uncatchable.0.to_le_bytes());
        let sfd = env.ok(
            "signalfd4",
            &[-1i64 as u64, m_ptr, 8, (SFD_NONBLOCK | SFD_CLOEXEC) as u64],
        ) as u32;

        // Verify FD_CLOEXEC and O_NONBLOCK flags.
        assert_eq!(env.ok("fcntl", &[sfd as u64, F_GETFD, 0]), FD_CLOEXEC);
        assert_ne!(env.ok("fcntl", &[sfd as u64, F_GETFL, 0]) & O_NONBLOCK, 0);

        // Verify SIGKILL/SIGSTOP stripped from stored mask.
        let sfd_id = {
            let pf = env
                .fds
                .get_and_pin(&env.thread, env.vfs.file_table(), sfd)
                .unwrap();
            let pin = env.thread.pin();
            let id = env
                .vfs
                .file_table()
                .meta_lockfree(&pin, pf.handle())
                .unwrap()
                .backend_id;
            env.vfs.unpin_file(&env.thread, pf);
            id
        };
        assert_eq!(
            env.vfs.signalfd_store().get(sfd_id).unwrap().mask(),
            SigSet::of(SIGUSR1)
        );

        // write(2) -> EINVAL; pread64/pwrite64 -> ESPIPE; read(2) with < 128 bytes -> EINVAL;
        // empty nonblock read -> EAGAIN.
        assert_eq!(
            env.write_fd(sfd, b"x"),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        let pread_buf = env.alloc(SIGNALFD_SIGINFO_SIZE);
        assert_eq!(
            env.err(
                "pread64",
                &[sfd as u64, pread_buf, SIGNALFD_SIGINFO_SIZE as u64, 0]
            ),
            Errno::ESPIPE
        );
        let pwrite_buf = env.put(b"x");
        assert_eq!(
            env.err("pwrite64", &[sfd as u64, pwrite_buf, 1, 0]),
            Errno::ESPIPE
        );
        assert_eq!(env.read_fd(sfd, 64), Err(Errno::EINVAL));
        assert_eq!(env.read_fd(sfd, SIGNALFD_SIGINFO_SIZE), Err(Errno::EAGAIN));

        // Attach to epoll with EPOLLIN | EPOLLRDNORM | EPOLLET.
        let ep = env.epoll_create1(0);
        assert_eq!(
            env.epoll_ctl(ep, EPOLL_CTL_ADD, sfd, EPOLLIN | EPOLLRDNORM | EPOLLET, 77),
            SyscallOutcome::Return(0)
        );
        assert!(env.epoll_pwait(ep, 4, 0).is_empty());

        // Queue SIGUSR1 with custom SI_USER pid/uid -> wakes epoll!
        let mut info = SigInfo {
            signo: SIGUSR1,
            errno: 0,
            code: SI_USER,
            _pad: 0,
            fields: [0u8; 112],
        };
        info.fields[0..4].copy_from_slice(&1234u32.to_le_bytes());
        info.fields[4..8].copy_from_slice(&1000u32.to_le_bytes());
        env.tasks
            .queue_group_signal(env.tg, SIGUSR1, info, &env.thread)
            .unwrap();

        assert_eq!(env.epoll_pwait(ep, 4, 0), vec![(EPOLLIN | EPOLLRDNORM, 77)]);
        let raw = env.read_fd(sfd, SIGNALFD_SIGINFO_SIZE).unwrap();
        assert_eq!(raw.len(), SIGNALFD_SIGINFO_SIZE);
        assert_eq!(
            u32::from_le_bytes(raw[0..4].try_into().unwrap()),
            SIGUSR1 as u32
        );
        assert_eq!(i32::from_le_bytes(raw[8..12].try_into().unwrap()), SI_USER);
        assert_eq!(u32::from_le_bytes(raw[12..16].try_into().unwrap()), 1234);
        assert_eq!(u32::from_le_bytes(raw[16..20].try_into().unwrap()), 1000);
        assert!(env.epoll_pwait(ep, 4, 0).is_empty());

        // Queue SIGUSR2 (not yet in mask) -> epoll stays quiet; then update mask -> wakes epoll!
        env.tasks
            .queue_group_signal(env.tg, SIGUSR2, SigInfo::default(), &env.thread)
            .unwrap();
        assert!(env.epoll_pwait(ep, 4, 0).is_empty());

        let m_usr2_rt = env.put(
            &SigSet::of(SIGUSR2)
                .union(SigSet::of(rt_sig))
                .0
                .to_le_bytes(),
        );
        assert_eq!(
            env.ok("signalfd4", &[sfd as u64, m_usr2_rt, 8, 0]),
            sfd as u64
        );
        assert_eq!(env.epoll_pwait(ep, 4, 0), vec![(EPOLLIN | EPOLLRDNORM, 77)]);

        // Also queue RT signal 35 -> single 256-byte read drains BOTH signals in one call!
        env.tasks
            .queue_task_signal(env.owner.handle(), rt_sig, SigInfo::default(), &env.thread)
            .unwrap();
        let batch = env.read_fd(sfd, 2 * SIGNALFD_SIGINFO_SIZE).unwrap();
        assert_eq!(batch.len(), 2 * SIGNALFD_SIGINFO_SIZE);
        let s1 = u32::from_le_bytes(batch[0..4].try_into().unwrap()) as i32;
        let s2 = u32::from_le_bytes(batch[128..132].try_into().unwrap()) as i32;
        assert_eq!((s1, s2), (rt_sig, SIGUSR2));

        // Blocking read on a blocking signalfd wakes when background thread queues signal.
        let sfd_blk = env.ok("signalfd4", &[-1i64 as u64, m_usr1, 8, 0]) as u32;
        let domain = Arc::clone(&env.domain);
        let tasks = Arc::clone(&env.tasks);
        let tg = env.tg;
        let sender = thread::spawn(move || {
            thread::sleep(Duration::from_millis(15));
            let reg = domain.register();
            tasks
                .queue_group_signal(tg, SIGUSR1, SigInfo::default(), &reg)
                .unwrap();
        });
        let blk_raw = env.read_fd(sfd_blk, SIGNALFD_SIGINFO_SIZE).unwrap();
        sender.join().unwrap();
        assert_eq!(
            u32::from_le_bytes(blk_raw[0..4].try_into().unwrap()),
            SIGUSR1 as u32
        );

        // On X86_64, also verify legacy `signalfd` (nr = 282).
        if arch == ArchKind::X86_64 {
            assert_eq!(env.nr("signalfd"), 282);
            let legacy_fd = match env.call_nr(282, &[-1i64 as u64, m_usr1, 8]) {
                SyscallOutcome::Return(fd) => fd as u32,
                other => panic!("expected legacy signalfd fd, got {other:?}"),
            };
            assert_eq!(
                env.call_nr(282, &[legacy_fd as u64, m_usr2_rt, 8]),
                SyscallOutcome::Return(legacy_fd as u64)
            );
            env.close_fd(legacy_fd);
        }

        env.close_fd(sfd_blk);
        env.close_fd(ep);
        env.close_fd(sfd);
    }
}

#[test]
fn signalfd_multithread_tgkill_and_fork_inheritance() {
    for arch in ARCHES {
        let mut env = Env::new(arch);

        // Block SIGUSR1 in thread A (creator) so cloned/forked tasks inherit the blocked mask.
        let m_usr1 = env.put(&SigSet::of(SIGUSR1).0.to_le_bytes());
        env.ok("rt_sigprocmask", &[SIG_BLOCK as u64, m_usr1, 0, 8]);

        // Thread A creates a non-blocking signalfd for SIGUSR1.
        let sfd = env.ok("signalfd4", &[-1i64 as u64, m_usr1, 8, SFD_NONBLOCK as u64]) as u32;

        // Helper to run a syscall as an arbitrary (owner, tg, fd_table, thread) in `env`.
        let dispatch_as = |env: &Env,
                           owner: &mut PrivateOwner<Task>,
                           tg: Handle<ThreadGroup>,
                           fds: &Arc<FdTable>,
                           thread: &mut RegisteredThread,
                           name: &str,
                           a: &[u64]|
         -> SyscallOutcome {
            let nr = env.nr(name);
            let mut raw = [0u64; 6];
            raw[..a.len()].copy_from_slice(a);
            let sa = SyscallArgs { args: raw };
            let mut deferred = DeferredList::new();
            let mut ctx = SyscallCtx {
                mm: &*env.mm,
                tasks: &env.tasks,
                owner,
                thread_group: tg,
                address_space: env.as_handle,
                thread,
                deferred: &mut deferred,
                syscall_nr: nr as u64,
                orig_arg0: raw[0],
                fp_restored: false,
                fp_xstate: None,
                vfs: Some(&env.vfs),
                fd_table: Some(fds),
                fs_ctx: Some(env.fs_ctx),
                net: None,
                kernel: None,
            };
            match env.arch {
                ArchKind::Arm64 => dispatch_syscall_arm64(nr, &mut ctx, &sa),
                ArchKind::X86_64 => dispatch_syscall_x86_64(nr, &mut ctx, &sa),
            }
        };

        // --- (a) Multi-thread: thread B (same thread group) receives tgkill(SIGUSR1) ---
        let SpawnedTask {
            task: task_b,
            owner: mut owner_b,
            ..
        } = env
            .tasks
            .clone_thread(
                env.tg,
                SigSet::of(SIGUSR1),
                &env.thread,
                TaskHandleSet {
                    address_space: env.as_handle,
                    ..TaskHandleSet::default()
                },
            )
            .unwrap();
        let mut thread_b = env.domain.register();

        // Queue task-directed signal (`tgkill`) strictly to thread B.
        env.tasks
            .queue_task_signal(task_b, SIGUSR1, SigInfo::default(), &env.thread)
            .unwrap();

        // Thread A must NOT see readiness for thread B's task-directed signal.
        let pfd_a = env.alloc(8);
        let mut pfd_bytes = [0u8; 8];
        pfd_bytes[0..4].copy_from_slice(&(sfd as i32).to_le_bytes());
        pfd_bytes[4..6]
            .copy_from_slice(&((PollEvents::IN | PollEvents::RDNORM).bits() as i16).to_le_bytes());
        env.mm.copy_out(env.as_handle, pfd_a, &pfd_bytes).unwrap();
        let zero_ts = env.put(&[0u8; 16]);
        assert_eq!(env.ok("ppoll", &[pfd_a, 1, zero_ts, 0, 8]), 0);

        // Thread B polls the signalfd created by thread A -> observes POLLIN | POLLRDNORM!
        let pfd_b = env.alloc(8);
        env.mm.copy_out(env.as_handle, pfd_b, &pfd_bytes).unwrap();
        assert_eq!(
            dispatch_as(
                &env,
                &mut owner_b,
                env.tg,
                &env.fds,
                &mut thread_b,
                "ppoll",
                &[pfd_b, 1, zero_ts, 0, 8]
            ),
            SyscallOutcome::Return(1)
        );
        let got_revents = i16::from_le_bytes(env.get(pfd_b + 6, 2).try_into().unwrap());
        assert_eq!(
            got_revents,
            (PollEvents::IN | PollEvents::RDNORM).bits() as i16
        );

        // Thread B registers the signalfd in epoll AFTER the signal is already pending ->
        // `epoll_ctl_for_task` evaluates initial readiness against thread B and delivers it!
        let ep_b = match dispatch_as(
            &env,
            &mut owner_b,
            env.tg,
            &env.fds,
            &mut thread_b,
            "epoll_create1",
            &[0],
        ) {
            SyscallOutcome::Return(fd) => fd as u32,
            other => panic!("epoll_create1 failed: {other:?}"),
        };
        let ev_b = env.put(&env.encode_epoll_event(EPOLLIN | EPOLLRDNORM, 0xB00B));
        assert_eq!(
            dispatch_as(
                &env,
                &mut owner_b,
                env.tg,
                &env.fds,
                &mut thread_b,
                "epoll_ctl",
                &[ep_b as u64, EPOLL_CTL_ADD as u64, sfd as u64, ev_b]
            ),
            SyscallOutcome::Return(0)
        );
        let out_b = env.alloc(16);
        assert_eq!(
            dispatch_as(
                &env,
                &mut owner_b,
                env.tg,
                &env.fds,
                &mut thread_b,
                "epoll_pwait",
                &[ep_b as u64, out_b, 1, 0, 0, 8]
            ),
            SyscallOutcome::Return(1)
        );
        let ep_ev_b = u32::from_le_bytes(env.get(out_b, 4).try_into().unwrap());
        assert_eq!(ep_ev_b, EPOLLIN | EPOLLRDNORM);

        // Thread B reads the 128-byte signalfd_siginfo.
        let rbuf_b = env.alloc(SIGNALFD_SIGINFO_SIZE);
        assert_eq!(
            dispatch_as(
                &env,
                &mut owner_b,
                env.tg,
                &env.fds,
                &mut thread_b,
                "read",
                &[sfd as u64, rbuf_b, SIGNALFD_SIGINFO_SIZE as u64]
            ),
            SyscallOutcome::Return(SIGNALFD_SIGINFO_SIZE as u64)
        );
        let got_sig_b = u32::from_le_bytes(env.get(rbuf_b, 4).try_into().unwrap());
        assert_eq!(got_sig_b, SIGUSR1 as u32);
        let _ = dispatch_as(
            &env,
            &mut owner_b,
            env.tg,
            &env.fds,
            &mut thread_b,
            "close",
            &[ep_b as u64],
        );

        // --- (b) Fork-like second thread group inherits `sfd` and wakes on signal ---
        let SpawnedTask {
            thread_group: child_tg,
            owner: mut child_owner,
            ..
        } = env
            .tasks
            .fork_process(
                &env.owner,
                ForkOptions {
                    handles: TaskHandleSet {
                        address_space: env.as_handle,
                        ..TaskHandleSet::default()
                    },
                    ..ForkOptions::default()
                },
                &env.thread,
            )
            .unwrap();
        assert_ne!(child_tg, env.tg);
        let child_fds = env
            .fds
            .clone_table(&env.thread, env.vfs.file_table())
            .unwrap();
        let mut child_thread = env.domain.register();

        // Child creates its own epoll and adds the inherited `sfd`.
        let ep_c = match dispatch_as(
            &env,
            &mut child_owner,
            child_tg,
            &child_fds,
            &mut child_thread,
            "epoll_create1",
            &[0],
        ) {
            SyscallOutcome::Return(fd) => fd as u32,
            other => panic!("child epoll_create1 failed: {other:?}"),
        };
        assert_eq!(
            dispatch_as(
                &env,
                &mut child_owner,
                child_tg,
                &child_fds,
                &mut child_thread,
                "epoll_ctl",
                &[ep_c as u64, EPOLL_CTL_ADD as u64, sfd as u64, ev_b]
            ),
            SyscallOutcome::Return(0)
        );

        // Background thread queues SIGUSR1 to `child_tg` while child blocks in `epoll_pwait`.
        let domain = Arc::clone(&env.domain);
        let tasks = Arc::clone(&env.tasks);
        let sender = thread::spawn(move || {
            thread::sleep(Duration::from_millis(15));
            let reg = domain.register();
            tasks
                .queue_group_signal(child_tg, SIGUSR1, SigInfo::default(), &reg)
                .unwrap();
        });
        let out_c = env.alloc(16);
        assert_eq!(
            dispatch_as(
                &env,
                &mut child_owner,
                child_tg,
                &child_fds,
                &mut child_thread,
                "epoll_pwait",
                &[ep_c as u64, out_c, 1, 2000, 0, 8]
            ),
            SyscallOutcome::Return(1)
        );
        sender.join().unwrap();
        let ep_ev_c = u32::from_le_bytes(env.get(out_c, 4).try_into().unwrap());
        assert_eq!(ep_ev_c, EPOLLIN | EPOLLRDNORM);

        // Child also observes readiness via `ppoll` and drains `SIGUSR1` via `read`.
        assert_eq!(
            dispatch_as(
                &env,
                &mut child_owner,
                child_tg,
                &child_fds,
                &mut child_thread,
                "ppoll",
                &[pfd_b, 1, zero_ts, 0, 8]
            ),
            SyscallOutcome::Return(1)
        );
        let rbuf_c = env.alloc(SIGNALFD_SIGINFO_SIZE);
        assert_eq!(
            dispatch_as(
                &env,
                &mut child_owner,
                child_tg,
                &child_fds,
                &mut child_thread,
                "read",
                &[sfd as u64, rbuf_c, SIGNALFD_SIGINFO_SIZE as u64]
            ),
            SyscallOutcome::Return(SIGNALFD_SIGINFO_SIZE as u64)
        );
        let got_sig_c = u32::from_le_bytes(env.get(rbuf_c, 4).try_into().unwrap());
        assert_eq!(got_sig_c, SIGUSR1 as u32);

        let _ = dispatch_as(
            &env,
            &mut child_owner,
            child_tg,
            &child_fds,
            &mut child_thread,
            "close",
            &[ep_c as u64],
        );
        let _ = dispatch_as(
            &env,
            &mut child_owner,
            child_tg,
            &child_fds,
            &mut child_thread,
            "close",
            &[sfd as u64],
        );
        env.close_fd(sfd);
    }
}

fn dispatch_as_task(
    env: &Env,
    owner: &mut PrivateOwner<Task>,
    tg: Handle<ThreadGroup>,
    fds: &Arc<FdTable>,
    thread: &mut RegisteredThread,
    name: &str,
    a: &[u64],
) -> SyscallOutcome {
    let nr = env.nr(name);
    let mut raw = [0u64; 6];
    raw[..a.len()].copy_from_slice(a);
    let sa = SyscallArgs { args: raw };
    let mut deferred = DeferredList::new();
    let mut ctx = SyscallCtx {
        mm: &*env.mm,
        tasks: &env.tasks,
        owner,
        thread_group: tg,
        address_space: env.as_handle,
        thread,
        deferred: &mut deferred,
        syscall_nr: nr as u64,
        orig_arg0: raw[0],
        fp_restored: false,
        fp_xstate: None,
        vfs: Some(&env.vfs),
        fd_table: Some(fds),
        fs_ctx: Some(env.fs_ctx),
        net: None,
        kernel: None,
    };
    let outcome = match env.arch {
        ArchKind::Arm64 => dispatch_syscall_arm64(nr, &mut ctx, &sa),
        ArchKind::X86_64 => dispatch_syscall_x86_64(nr, &mut ctx, &sa),
    };
    env.tasks.drain_deferred_list(&mut deferred, thread, |_| {});
    outcome
}

/// Issue #2400 row 1: a forked child inherits a signalfd and has its own `SignalHandlers`.
/// Queueing a signal to the parent must NOT trigger a spurious `EPOLLET` event on the child's
/// watch (and vice versa); updating the mask from the child DOES trigger the child's watch
/// (`1, 0, 0, 1` matching Linux 7.0).
#[test]
fn signalfd_fork_epoll_no_spurious_event() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let m_usr1 = env.put(&SigSet::of(SIGUSR1).0.to_le_bytes());
        env.ok("rt_sigprocmask", &[SIG_BLOCK as u64, m_usr1, 0, 8]);

        let sfd = env.ok("signalfd4", &[-1i64 as u64, m_usr1, 8, SFD_NONBLOCK as u64]) as u32;

        // Parent watches `sfd` with `EPOLLIN | EPOLLET`.
        let ep_p = env.epoll_create1(0);
        assert_eq!(
            env.epoll_ctl(ep_p, EPOLL_CTL_ADD, sfd, EPOLLIN | EPOLLET, 11),
            SyscallOutcome::Return(0)
        );

        // Fork child (independent SignalHandlers, inherited `sfd`).
        let SpawnedTask {
            thread_group: child_tg,
            owner: mut child_owner,
            ..
        } = env
            .tasks
            .fork_process(
                &env.owner,
                ForkOptions {
                    handles: TaskHandleSet {
                        address_space: env.as_handle,
                        ..TaskHandleSet::default()
                    },
                    ..ForkOptions::default()
                },
                &env.thread,
            )
            .unwrap();
        let child_fds = env
            .fds
            .clone_table(&env.thread, env.vfs.file_table())
            .unwrap();
        let mut child_thread = env.domain.register();

        let ep_c = match dispatch_as_task(
            &env,
            &mut child_owner,
            child_tg,
            &child_fds,
            &mut child_thread,
            "epoll_create1",
            &[0],
        ) {
            SyscallOutcome::Return(fd) => fd as u32,
            other => panic!("child epoll_create1 failed: {other:?}"),
        };
        let ev_c = env.put(&env.encode_epoll_event(EPOLLIN | EPOLLET, 22));
        assert_eq!(
            dispatch_as_task(
                &env,
                &mut child_owner,
                child_tg,
                &child_fds,
                &mut child_thread,
                "epoll_ctl",
                &[ep_c as u64, EPOLL_CTL_ADD as u64, sfd as u64, ev_c]
            ),
            SyscallOutcome::Return(0)
        );

        let out_c = env.alloc(32);

        // Queue SIGUSR1 to parent and take parent's edge (leave unread).
        env.tasks
            .queue_group_signal(env.tg, SIGUSR1, SigInfo::default(), &env.thread)
            .unwrap();
        assert_eq!(env.epoll_pwait(ep_p, 4, 0).len(), 1);
        assert_eq!(env.epoll_pwait(ep_p, 4, 0).len(), 0);

        // Queue SIGUSR1 to child -> child takes edge (`1`), parent MUST stay `0`!
        env.tasks
            .queue_group_signal(child_tg, SIGUSR1, SigInfo::default(), &env.thread)
            .unwrap();
        assert_eq!(
            env.epoll_pwait(ep_p, 4, 0).len(),
            0,
            "child signal must not produce a spurious EPOLLET event on parent"
        );
        assert_eq!(
            dispatch_as_task(
                &env,
                &mut child_owner,
                child_tg,
                &child_fds,
                &mut child_thread,
                "epoll_pwait",
                &[ep_c as u64, out_c, 2, 0, 0, 8]
            ),
            SyscallOutcome::Return(1)
        );
        // Edge taken (signal left unread) -> next poll is `0`.
        assert_eq!(
            dispatch_as_task(
                &env,
                &mut child_owner,
                child_tg,
                &child_fds,
                &mut child_thread,
                "epoll_pwait",
                &[ep_c as u64, out_c, 2, 0, 0, 8]
            ),
            SyscallOutcome::Return(0)
        );

        // Queue a signal to parent (SIGUSR2 / RT 35 or another SIGUSR1 after draining) ->
        // child MUST stay `0`!
        let m_both = env.put(
            &SigSet::of(SIGUSR1)
                .union(SigSet::of(SIGUSR2))
                .0
                .to_le_bytes(),
        );
        env.ok("rt_sigprocmask", &[SIG_BLOCK as u64, m_both, 0, 8]);
        env.tasks
            .queue_group_signal(env.tg, SIGUSR2, SigInfo::default(), &env.thread)
            .unwrap();
        assert_eq!(
            dispatch_as_task(
                &env,
                &mut child_owner,
                child_tg,
                &child_fds,
                &mut child_thread,
                "epoll_pwait",
                &[ep_c as u64, out_c, 2, 0, 0, 8]
            ),
            SyscallOutcome::Return(0),
            "parent signal must not produce a spurious EPOLLET event on child"
        );

        // Child updates mask itself -> wakes child's sighand queue -> `1`!
        assert_eq!(
            dispatch_as_task(
                &env,
                &mut child_owner,
                child_tg,
                &child_fds,
                &mut child_thread,
                "signalfd4",
                &[sfd as u64, m_usr1, 8, 0]
            ),
            SyscallOutcome::Return(sfd as u64)
        );
        assert_eq!(
            dispatch_as_task(
                &env,
                &mut child_owner,
                child_tg,
                &child_fds,
                &mut child_thread,
                "epoll_pwait",
                &[ep_c as u64, out_c, 2, 0, 0, 8]
            ),
            SyscallOutcome::Return(1)
        );

        let _ = dispatch_as_task(
            &env,
            &mut child_owner,
            child_tg,
            &child_fds,
            &mut child_thread,
            "close",
            &[ep_c as u64],
        );
        let _ = dispatch_as_task(
            &env,
            &mut child_owner,
            child_tg,
            &child_fds,
            &mut child_thread,
            "close",
            &[sfd as u64],
        );
        env.close_fd(ep_p);
        env.close_fd(sfd);
    }
}

/// Issue #2400 row 2: one process, signalfd A watched `EPOLLIN | EPOLLET`, edge taken with
/// signal unread. Updating a second signalfd B OR queueing a blocked signal outside A's mask
/// wakes the shared `sighand->signalfd_wqh` and delivers `1, 0, 1`.
#[test]
fn signalfd_shared_sighand_wqh_second_fd_and_unrelated_signal() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let m_usr1 = env.put(&SigSet::of(SIGUSR1).0.to_le_bytes());
        let m_usr2 = env.put(&SigSet::of(SIGUSR2).0.to_le_bytes());
        let m_both = env.put(
            &SigSet::of(SIGUSR1)
                .union(SigSet::of(SIGUSR2))
                .0
                .to_le_bytes(),
        );
        env.ok("rt_sigprocmask", &[SIG_BLOCK as u64, m_both, 0, 8]);

        let sfd_a = env.ok("signalfd4", &[-1i64 as u64, m_usr1, 8, SFD_NONBLOCK as u64]) as u32;
        let sfd_b = env.ok("signalfd4", &[-1i64 as u64, m_usr2, 8, SFD_NONBLOCK as u64]) as u32;
        let ep = env.epoll_create1(0);
        assert_eq!(
            env.epoll_ctl(ep, EPOLL_CTL_ADD, sfd_a, EPOLLIN | EPOLLET, 101),
            SyscallOutcome::Return(0)
        );

        // Queue SIGUSR1 -> take edge (1), leave unread -> 0.
        env.tasks
            .queue_group_signal(env.tg, SIGUSR1, SigInfo::default(), &env.thread)
            .unwrap();
        assert_eq!(env.epoll_pwait(ep, 4, 0).len(), 1);
        assert_eq!(env.epoll_pwait(ep, 4, 0).len(), 0);

        // Update second signalfd B's mask -> wakes shared sighand queue -> epoll on A gets 1!
        assert_eq!(
            env.ok("signalfd4", &[sfd_b as u64, m_usr2, 8, 0]),
            sfd_b as u64
        );
        assert_eq!(env.epoll_pwait(ep, 4, 0).len(), 1);
        assert_eq!(env.epoll_pwait(ep, 4, 0).len(), 0);

        // Queue blocked SIGUSR2 (outside A's mask) -> wakes shared sighand queue -> A gets 1!
        env.tasks
            .queue_group_signal(env.tg, SIGUSR2, SigInfo::default(), &env.thread)
            .unwrap();
        assert_eq!(env.epoll_pwait(ep, 4, 0).len(), 1);
        assert_eq!(env.epoll_pwait(ep, 4, 0).len(), 0);

        env.close_fd(ep);
        env.close_fd(sfd_b);
        env.close_fd(sfd_a);
    }
}

/// Issue #2400 row 3: a child registers a watch in an epoll instance shared with its parent
/// and exits; after reap (`wake_up_pollfree`), the parent queues itself a signal and sees
/// `0, 1, 0` while the child's wait queue is cleanly destroyed.
#[test]
fn signalfd_child_watch_teardown_pollfree_wake() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let m_both = env.put(
            &SigSet::of(SIGUSR1)
                .union(SigSet::of(SIGUSR2))
                .0
                .to_le_bytes(),
        );
        env.ok("rt_sigprocmask", &[SIG_BLOCK as u64, m_both, 0, 8]);

        let ep = env.epoll_create1(0);
        let sfd = env.ok("signalfd4", &[-1i64 as u64, m_both, 8, SFD_NONBLOCK as u64]) as u32;

        // Fork child sharing `ep` and `sfd` file descriptions, with its own SignalHandlers.
        let SpawnedTask {
            thread_group: child_tg,
            owner: mut child_owner,
            ..
        } = env
            .tasks
            .fork_process(
                &env.owner,
                ForkOptions {
                    handles: TaskHandleSet {
                        address_space: env.as_handle,
                        ..TaskHandleSet::default()
                    },
                    ..ForkOptions::default()
                },
                &env.thread,
            )
            .unwrap();
        let child_fds = env
            .fds
            .clone_table(&env.thread, env.vfs.file_table())
            .unwrap();
        let mut child_thread = env.domain.register();

        let child_sh = env.tasks.thread_group_signal_handlers(child_tg).unwrap();
        assert_eq!(env.tasks.signalfd_wait_queue_if_present(child_sh), None);

        // Child registers `sfd` on the shared `ep` -> attaches to child's `sh_signalfd_wq`.
        let ev_c = env.put(&env.encode_epoll_event(EPOLLIN | EPOLLET, 303));
        assert_eq!(
            dispatch_as_task(
                &env,
                &mut child_owner,
                child_tg,
                &child_fds,
                &mut child_thread,
                "epoll_ctl",
                &[ep as u64, EPOLL_CTL_ADD as u64, sfd as u64, ev_c]
            ),
            SyscallOutcome::Return(0)
        );
        let child_wq = env
            .tasks
            .signalfd_wait_queue_if_present(child_sh)
            .expect("child watch must lazily allocate child sighand wait queue");
        assert_eq!(env.tasks.wait_table().queue_len(child_wq), Some(1));

        // 1st epoll_wait (before child exits): 0.
        assert_eq!(env.epoll_pwait(ep, 4, 0).len(), 0);

        // Child closes its inherited fds, exits, and is reaped -> triggers `wake_up_pollfree`.
        let _ = dispatch_as_task(
            &env,
            &mut child_owner,
            child_tg,
            &child_fds,
            &mut child_thread,
            "close",
            &[ep as u64],
        );
        let _ = dispatch_as_task(
            &env,
            &mut child_owner,
            child_tg,
            &child_fds,
            &mut child_thread,
            "close",
            &[sfd as u64],
        );
        assert!(env.tasks.exit_task(child_owner, 0, &child_thread));
        let mut deferred = DeferredList::new();
        assert!(
            env.tasks
                .reap_thread_group(child_tg, &env.thread, &mut deferred)
                .unwrap()
        );
        env.tasks
            .drain_deferred_list(&mut deferred, &env.thread, |_| {});

        // Child's wait queue is destroyed cleanly with no dangling queue.
        assert_eq!(env.tasks.wait_table().queue_len(child_wq), None);

        // After reap, parent queues itself SIGUSR1 -> 2nd epoll_wait returns 1 (from pollfree wake!).
        env.tasks
            .queue_group_signal(env.tg, SIGUSR1, SigInfo::default(), &env.thread)
            .unwrap();
        assert_eq!(env.epoll_pwait(ep, 4, 0).len(), 1);

        // 3rd epoll_wait: 0, even after queueing another signal (watch is detached from freed queue).
        env.tasks
            .queue_group_signal(env.tg, SIGUSR2, SigInfo::default(), &env.thread)
            .unwrap();
        assert_eq!(env.epoll_pwait(ep, 4, 0).len(), 0);

        env.close_fd(ep);
        env.close_fd(sfd);
    }
}

/// Issue #2400 row 4: thread A watches a signalfd and has a thread-directed signal pending
/// outside the mask; thread B (with no matching signal pending) widens the mask -> thread A's
/// epoll watch gets its event.
#[test]
fn signalfd_thread_mask_update_wakes_sibling_epoll() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let m_empty = env.put(&SigSet::EMPTY.0.to_le_bytes());
        let m_usr1 = env.put(&SigSet::of(SIGUSR1).0.to_le_bytes());
        env.ok("rt_sigprocmask", &[SIG_BLOCK as u64, m_usr1, 0, 8]);

        let sfd = env.ok(
            "signalfd4",
            &[-1i64 as u64, m_empty, 8, SFD_NONBLOCK as u64],
        ) as u32;
        let ep = env.epoll_create1(0);
        assert_eq!(
            env.epoll_ctl(ep, EPOLL_CTL_ADD, sfd, EPOLLIN | EPOLLET, 404),
            SyscallOutcome::Return(0)
        );

        let SpawnedTask {
            owner: mut owner_b, ..
        } = env
            .tasks
            .clone_thread(
                env.tg,
                SigSet::of(SIGUSR1),
                &env.thread,
                TaskHandleSet {
                    address_space: env.as_handle,
                    ..TaskHandleSet::default()
                },
            )
            .unwrap();
        let mut thread_b = env.domain.register();

        // Thread A gets a thread-directed SIGUSR1 (not in mask yet).
        env.tasks
            .queue_task_signal(env.owner.handle(), SIGUSR1, SigInfo::default(), &env.thread)
            .unwrap();
        assert!(env.epoll_pwait(ep, 4, 0).is_empty());

        // Thread B (no pending signal of its own) widens `sfd` mask -> wakes shared sighand queue.
        assert_eq!(
            dispatch_as_task(
                &env,
                &mut owner_b,
                env.tg,
                &env.fds,
                &mut thread_b,
                "signalfd4",
                &[sfd as u64, m_usr1, 8, 0]
            ),
            SyscallOutcome::Return(sfd as u64)
        );
        assert_eq!(env.epoll_pwait(ep, 4, 0), vec![(EPOLLIN, 404)]);

        env.close_fd(ep);
        env.close_fd(sfd);
    }
}

/// Issue #2400 row 5 + `CLONE_SIGHAND` without `CLONE_THREAD`:
/// A reader in process P2 (sharing `SignalHandlers` with P1 via `CLONE_SIGHAND`) sleeps in
/// `read` on signalfd B with a blocked signal pending that B's mask lacks.
/// Process P3 (independent `SignalHandlers`) widens B -> P2 stays asleep.
/// Process P1 (same `SignalHandlers`, different `ThreadGroup`) updates a *different* signalfd A
/// -> P2 wakes and returns the signal!
#[test]
fn signalfd_clone_sighand_reader_and_second_sfd_wake() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let m_empty = env.put(&SigSet::EMPTY.0.to_le_bytes());
        let m_usr1 = env.put(&SigSet::of(SIGUSR1).0.to_le_bytes());
        env.ok("rt_sigprocmask", &[SIG_BLOCK as u64, m_usr1, 0, 8]);

        let sfd_a = env.ok("signalfd4", &[-1i64 as u64, m_empty, 8, 0]) as u32;
        let sfd_b = env.ok("signalfd4", &[-1i64 as u64, m_empty, 8, 0]) as u32;

        // P2: `CLONE_SIGHAND` without `CLONE_THREAD` (distinct ThreadGroup, same SignalHandlers).
        let SpawnedTask {
            thread_group: tg2,
            owner: owner2,
            ..
        } = env
            .tasks
            .fork_process(
                &env.owner,
                ForkOptions {
                    share_sighand: true,
                    handles: TaskHandleSet {
                        address_space: env.as_handle,
                        ..TaskHandleSet::default()
                    },
                    ..ForkOptions::default()
                },
                &env.thread,
            )
            .unwrap();
        assert_ne!(tg2, env.tg);
        assert_eq!(
            env.tasks.thread_group_signal_handlers(tg2),
            env.tasks.thread_group_signal_handlers(env.tg)
        );
        let fds2 = env
            .fds
            .clone_table(&env.thread, env.vfs.file_table())
            .unwrap();

        // P3: independent `SignalHandlers`.
        let SpawnedTask {
            thread_group: tg3,
            owner: mut owner3,
            ..
        } = env
            .tasks
            .fork_process(
                &env.owner,
                ForkOptions {
                    share_sighand: false,
                    handles: TaskHandleSet {
                        address_space: env.as_handle,
                        ..TaskHandleSet::default()
                    },
                    ..ForkOptions::default()
                },
                &env.thread,
            )
            .unwrap();
        assert_ne!(
            env.tasks.thread_group_signal_handlers(tg3),
            env.tasks.thread_group_signal_handlers(env.tg)
        );
        let fds3 = env
            .fds
            .clone_table(&env.thread, env.vfs.file_table())
            .unwrap();
        let mut thread3 = env.domain.register();

        // Queue blocked SIGUSR1 to P2 (not yet in sfd_b's mask).
        env.tasks
            .queue_group_signal(tg2, SIGUSR1, SigInfo::default(), &env.thread)
            .unwrap();

        // Spawn P2 blocked in `read(sfd_b)`.
        let domain_r = Arc::clone(&env.domain);
        let vfs_r = Arc::clone(&env.vfs);
        let fds2_r = Arc::clone(&fds2);
        let done_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_r = Arc::clone(&done_flag);
        let reader = thread::spawn(move || {
            let mut reg = domain_r.register();
            let mut buf = [0u8; SIGNALFD_SIGINFO_SIZE];
            let n = vfs_r
                .read_blocking(&fds2_r, sfd_b, &mut buf, &owner2, &mut reg)
                .unwrap();
            done_r.store(true, Ordering::Release);
            let _ = vfs_r.close(&reg, &fds2_r, sfd_a);
            let _ = vfs_r.close(&reg, &fds2_r, sfd_b);
            (n, u32::from_le_bytes(buf[0..4].try_into().unwrap()))
        });

        // Wait until P2 is attached to the shared sighand wait queue.
        let sh = env.tasks.thread_group_signal_handlers(env.tg).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(wq) = env.tasks.signalfd_wait_queue_if_present(sh)
                && env.tasks.wait_table().queue_len(wq) == Some(1)
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "reader did not attach to shared sighand wait queue"
            );
            thread::sleep(Duration::from_millis(2));
        }

        // P3 (foreign handler table) widens sfd_b to SIGUSR1 -> P2 must stay asleep!
        assert_eq!(
            dispatch_as_task(
                &env,
                &mut owner3,
                tg3,
                &fds3,
                &mut thread3,
                "signalfd4",
                &[sfd_b as u64, m_usr1, 8, 0]
            ),
            SyscallOutcome::Return(sfd_b as u64)
        );
        thread::sleep(Duration::from_millis(25));
        assert!(
            !done_flag.load(Ordering::Acquire),
            "foreign handler table mask update must not wake P2"
        );

        // P1 (same SignalHandlers, different ThreadGroup) updates *sfd_a* -> wakes P2 on sfd_b!
        assert_eq!(
            env.ok("signalfd4", &[sfd_a as u64, m_empty, 8, 0]),
            sfd_a as u64
        );
        let (n, signo) = reader.join().unwrap();
        assert_eq!(n, SIGNALFD_SIGINFO_SIZE);
        assert_eq!(signo, SIGUSR1 as u32);

        let _ = dispatch_as_task(
            &env,
            &mut owner3,
            tg3,
            &fds3,
            &mut thread3,
            "close",
            &[sfd_a as u64],
        );
        let _ = dispatch_as_task(
            &env,
            &mut owner3,
            tg3,
            &fds3,
            &mut thread3,
            "close",
            &[sfd_b as u64],
        );
        env.close_fd(sfd_b);
        env.close_fd(sfd_a);
    }
}

/// Issue #2400 companion: `splice` with a signalfd as input or output returns `EINVAL`
/// immediately rather than hanging in the generic readiness wait loop.
#[test]
fn signalfd_splice_returns_einval() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let m_usr1 = env.put(&SigSet::of(SIGUSR1).0.to_le_bytes());
        env.ok("rt_sigprocmask", &[SIG_BLOCK as u64, m_usr1, 0, 8]);
        let sfd = env.ok("signalfd4", &[-1i64 as u64, m_usr1, 8, 0]) as u32;
        let (rfd, wfd) = env.pipe2(0);

        // Make both pipe and signalfd ready so any broken blocking loop would be exercised.
        assert_eq!(env.write_fd(wfd, b"hello"), SyscallOutcome::Return(5));
        env.tasks
            .queue_group_signal(env.tg, SIGUSR1, SigInfo::default(), &env.thread)
            .unwrap();

        // signalfd -> pipe: EINVAL
        assert_eq!(
            env.err(
                "splice",
                &[
                    sfd as u64,
                    0,
                    wfd as u64,
                    0,
                    SIGNALFD_SIGINFO_SIZE as u64,
                    0
                ]
            ),
            Errno::EINVAL
        );
        // pipe -> signalfd: EINVAL
        assert_eq!(
            env.err("splice", &[rfd as u64, 0, sfd as u64, 0, 5, 0]),
            Errno::EINVAL
        );

        env.close_fd(rfd);
        env.close_fd(wfd);
        env.close_fd(sfd);
    }
}
