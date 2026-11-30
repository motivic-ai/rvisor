#![forbid(unsafe_code)]

//! Integration tests for Issue #1001 (`msync`) and Issue #980 item 6
//! (`epoll_create`, `sendmmsg`, `recvmmsg`, `splice`, `unshare`) across both
//! `Arm64` and `X86_64` build-time generated syscall dispatch tables.

mod common;

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::fcntl::{AT_FDCWD, O_CREAT, O_NONBLOCK, O_RDWR};
use rvisor_kernel_abi::signal::{SIGUSR1, SigInfo};
use rvisor_kernel_abi::time::Timespec;
use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
use rvisor_kernel_arch::x86_64::X86_64_LAYOUT;
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs as PlatformRegs};
use rvisor_kernel_core::kind::{AddressSpace, FsContext, Task, ThreadGroup};
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot, SpaceId,
    VcpuConfig, VcpuId,
};
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_fs::{FdTable, FileContentHost, MemFs, MountFlags, TmpFs, TmpFsConfig, Vfs};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_net::abi::{AF_UNIX, MsgFlags, SOCK_DGRAM, SOCK_STREAM, net_errno};
use rvisor_kernel_net::addr::{SandboxId, SandboxNetworkIdentity};
use rvisor_kernel_net::sockabi::{LinuxIovec, LinuxMsgHdr, SOCK_NONBLOCK};
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::tcp::TcpConfig;
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_sys::process::{
    CLONE_FILES, CLONE_FS, CLONE_NEWCGROUP, CLONE_NEWIPC, CLONE_NEWNET, CLONE_NEWNS, CLONE_NEWPID,
    CLONE_NEWUSER, CLONE_NEWUTS, CLONE_SYSVSEM,
};
use rvisor_kernel_sys::{
    RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome, dispatch_syscall_arm64,
    dispatch_syscall_x86_64, lookup_syscall_arm64, lookup_syscall_x86_64, sys,
};
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{CAP_FULL_SET, CapSets, ClockId, SpawnedTask, TaskHandleSet, TaskTables};

const ARCHES: [ArchKind; 2] = [ArchKind::Arm64, ArchKind::X86_64];
const PAGE: u64 = 4096;
const SCRATCH_LEN: u64 = 32 * PAGE;

const PROT_READ: u64 = 1;
const PROT_WRITE: u64 = 2;
const MAP_SHARED: u64 = 1;
const MAP_PRIVATE: u64 = 2;
const MAP_ANONYMOUS: u64 = 0x20;

const MS_ASYNC: u64 = 1;
const MS_INVALIDATE: u64 = 2;
const MS_SYNC: u64 = 4;

const MMSGHDR_WIRE_LEN: usize = 64;
const MSG_LEN_OFFSET: u64 = LinuxMsgHdr::WIRE_LEN as u64;
const MSG_WAITFORONE: u64 = 0x10000;

const SPLICE_F_NONBLOCK: u64 = 2;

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
    tasks: Arc<TaskTables>,
    mm: Arc<MmManager<TestPlatform>>,
    vfs: Arc<Vfs>,
    _root: MemFs,
    _tmp: TmpFs,
    net: Arc<NetSubsystem>,
    fs_ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
    thread: RegisteredThread,
    as_handle: Handle<AddressSpace>,
    thread_group: Handle<ThreadGroup>,
    task_handle: Handle<Task>,
    owner: Option<PrivateOwner<Task>>,
    deferred: DeferredList,
    scratch: u64,
    bump: Cell<u64>,
    _quiescence: Arc<QuiescenceDomain>,
}

impl Env {
    fn new(arch: ArchKind) -> Self {
        common::ensure_test_host();
        let quiescence = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).expect("TaskTables"));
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
        let thread = quiescence.register();
        let root = MemFs::new(
            Arc::clone(&quiescence),
            &thread,
            Arc::clone(vfs.mem_store()),
        )
        .unwrap();
        vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        vfs.mkdir(&thread, fs_ctx, b"/tmp", 0o755).unwrap();
        let tmp = vfs
            .mount_tmpfs(&thread, fs_ctx, b"/tmp", TmpFsConfig::default())
            .unwrap();

        let id = SandboxNetworkIdentity::new_default(SandboxId::new(1, 1));
        let stack = Arc::new(NetStack::new(id, 4, TcpConfig::default()));
        let net = NetSubsystem::new(stack);
        net.register_with_vfs(&vfs);

        let fds = FdTable::with_default_limit();
        let as_handle = mm.create_address_space(&thread).unwrap();
        let scratch = mm
            .mmap_anonymous_abi(
                &thread,
                as_handle,
                0,
                SCRATCH_LEN,
                (PROT_READ | PROT_WRITE) as u32,
                (MAP_PRIVATE | MAP_ANONYMOUS) as u32,
            )
            .unwrap();

        let SpawnedTask {
            task,
            thread_group,
            owner,
            ..
        } = tasks
            .spawn_init_process(&thread, TaskHandleSet::default())
            .unwrap();

        Self {
            arch,
            tasks,
            mm,
            vfs,
            _root: root,
            _tmp: tmp,
            net,
            fs_ctx,
            fds,
            thread,
            as_handle,
            thread_group,
            task_handle: task,
            owner: Some(owner),
            deferred: DeferredList::new(),
            scratch,
            bump: Cell::new(0),
            _quiescence: quiescence,
        }
    }

    fn alloc(&self, len: usize) -> u64 {
        let cur = (self.bump.get() + 7) & !7;
        assert!(
            cur + len as u64 <= SCRATCH_LEN,
            "test scratch area exhausted"
        );
        self.bump.set(cur + len as u64);
        self.scratch + cur
    }

    fn put(&self, bytes: &[u8]) -> u64 {
        let addr = self.alloc(bytes.len());
        self.mm.copy_out(self.as_handle, addr, bytes).unwrap();
        addr
    }

    fn put_cstr(&self, s: &[u8]) -> u64 {
        let mut buf = Vec::with_capacity(s.len() + 1);
        buf.extend_from_slice(s);
        buf.push(0);
        self.put(&buf)
    }

    fn get(&self, addr: u64, len: usize) -> Vec<u8> {
        let mut buf = vec![0u8; len];
        self.mm.copy_in(self.as_handle, addr, &mut buf).unwrap();
        buf
    }

    fn get_u32(&self, addr: u64) -> u32 {
        u32::from_le_bytes(self.get(addr, 4).try_into().unwrap())
    }

    fn get_u64(&self, addr: u64) -> u64 {
        u64::from_le_bytes(self.get(addr, 8).try_into().unwrap())
    }

    fn call_nr(&mut self, nr: usize, args: [u64; 6]) -> SyscallOutcome {
        let mut owner = self.owner.take().unwrap();
        let mut ctx = SyscallCtx {
            mm: self.mm.as_ref(),
            tasks: &self.tasks,
            owner: &mut owner,
            thread_group: self.thread_group,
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
            net: Some(&self.net),
            kernel: None,
        };
        let sa = SyscallArgs { args };
        let out = match self.arch {
            ArchKind::Arm64 => dispatch_syscall_arm64(nr, &mut ctx, &sa),
            ArchKind::X86_64 => dispatch_syscall_x86_64(nr, &mut ctx, &sa),
        };
        self.owner = Some(owner);
        out
    }

    fn nr_by_name(&self, name: &str) -> usize {
        let table = match self.arch {
            ArchKind::Arm64 => &sys::SYSCALL_TABLE_ARM64,
            ArchKind::X86_64 => &sys::SYSCALL_TABLE_X86_64,
        };
        table
            .iter()
            .flatten()
            .find(|e| e.name == name)
            .unwrap_or_else(|| panic!("syscall `{name}` not registered for {:?}", self.arch))
            .nr
    }

    fn pipe2(&mut self, flags: u64) -> (u64, u64) {
        let fds_ptr = self.alloc(8);
        let nr = self.nr_by_name("pipe2");
        assert_eq!(
            self.call_nr(nr, [fds_ptr, flags, 0, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        let r = u64::from(self.get_u32(fds_ptr));
        let w = u64::from(self.get_u32(fds_ptr + 4));
        (r, w)
    }

    fn socketpair(&mut self, sock_type: i32) -> (u64, u64) {
        let sv_ptr = self.alloc(8);
        let nr = self.nr_by_name("socketpair");
        assert_eq!(
            self.call_nr(nr, [u64::from(AF_UNIX), sock_type as u64, 0, sv_ptr, 0, 0,],),
            SyscallOutcome::Return(0)
        );
        let a = u64::from(self.get_u32(sv_ptr));
        let b = u64::from(self.get_u32(sv_ptr + 4));
        (a, b)
    }

    fn open_tmp(&mut self, name: &[u8]) -> u64 {
        let p = self.put_cstr(name);
        let nr = self.nr_by_name("openat");
        match self.call_nr(
            nr,
            [
                AT_FDCWD as i64 as u64,
                p,
                u64::from(O_RDWR | O_CREAT),
                0o644,
                0,
                0,
            ],
        ) {
            SyscallOutcome::Return(fd) => fd,
            other => panic!("openat failed: {other:?}"),
        }
    }

    fn write_fd(&mut self, fd: u64, data: &[u8]) -> u64 {
        let ptr = self.put(data);
        let nr = self.nr_by_name("write");
        match self.call_nr(nr, [fd, ptr, data.len() as u64, 0, 0, 0]) {
            SyscallOutcome::Return(n) => n,
            other => panic!("write failed: {other:?}"),
        }
    }

    fn read_fd(&mut self, fd: u64, len: usize) -> Vec<u8> {
        let ptr = self.alloc(len);
        let nr = self.nr_by_name("read");
        match self.call_nr(nr, [fd, ptr, len as u64, 0, 0, 0]) {
            SyscallOutcome::Return(n) => self.get(ptr, n as usize),
            other => panic!("read failed: {other:?}"),
        }
    }

    fn close_fd(&mut self, fd: u64) {
        let nr = self.nr_by_name("close");
        assert_eq!(
            self.call_nr(nr, [fd, 0, 0, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
    }
}

// ============================================================================
// Table registration verification
// ============================================================================

#[test]
fn dispatch_tables_register_all_new_syscalls() {
    assert_eq!(lookup_syscall_arm64(227).unwrap().name, "msync");
    assert_eq!(lookup_syscall_x86_64(26).unwrap().name, "msync");

    assert_eq!(lookup_syscall_x86_64(213).unwrap().name, "epoll_create");
    assert!(
        !sys::SYSCALL_TABLE_ARM64
            .iter()
            .flatten()
            .any(|e| e.name == "epoll_create")
    );

    assert_eq!(lookup_syscall_arm64(269).unwrap().name, "sendmmsg");
    assert_eq!(lookup_syscall_x86_64(307).unwrap().name, "sendmmsg");

    assert_eq!(lookup_syscall_arm64(243).unwrap().name, "recvmmsg");
    assert_eq!(lookup_syscall_x86_64(299).unwrap().name, "recvmmsg");

    assert_eq!(lookup_syscall_arm64(76).unwrap().name, "splice");
    assert_eq!(lookup_syscall_x86_64(275).unwrap().name, "splice");

    assert_eq!(lookup_syscall_arm64(97).unwrap().name, "unshare");
    assert_eq!(lookup_syscall_x86_64(272).unwrap().name, "unshare");
}

// ============================================================================
// 1. msync(2)
// ============================================================================

#[test]
fn msync_validates_flags_alignment_holes_and_mappings() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let nr = env.nr_by_name("msync");
        let mmap_nr = env.nr_by_name("mmap");
        let munmap_nr = env.nr_by_name("munmap");

        let base = match env.call_nr(
            mmap_nr,
            [
                0,
                3 * PAGE,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
                u64::MAX,
                0,
            ],
        ) {
            SyscallOutcome::Return(a) => a,
            other => panic!("mmap failed: {other:?}"),
        };

        // Unaligned address -> EINVAL.
        assert_eq!(
            env.call_nr(nr, [base + 1, PAGE, MS_SYNC, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        // Unknown flag bit -> EINVAL.
        assert_eq!(
            env.call_nr(nr, [base, PAGE, 0x80, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        // Both MS_ASYNC and MS_SYNC -> EINVAL.
        assert_eq!(
            env.call_nr(nr, [base, PAGE, MS_ASYNC | MS_SYNC, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        // len == 0 -> 0 after alignment & flag checks.
        assert_eq!(
            env.call_nr(nr, [base, 0, MS_SYNC, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        // Overflow on addr + align_up(len) -> ENOMEM.
        assert_eq!(
            env.call_nr(nr, [base, u64::MAX, MS_SYNC, 0, 0, 0]),
            SyscallOutcome::Error(Errno::ENOMEM)
        );
        assert_eq!(
            env.call_nr(nr, [u64::MAX - PAGE + 1, 2 * PAGE, MS_SYNC, 0, 0, 0]),
            SyscallOutcome::Error(Errno::ENOMEM)
        );

        // Valid mapped anonymous region with each valid flag combination -> 0.
        for flags in [0, MS_SYNC, MS_ASYNC, MS_INVALIDATE, MS_SYNC | MS_INVALIDATE] {
            assert_eq!(
                env.call_nr(nr, [base, 3 * PAGE, flags, 0, 0, 0]),
                SyscallOutcome::Return(0)
            );
        }

        // Punch a hole in the middle page -> ENOMEM across [base, base + 3*PAGE).
        assert_eq!(
            env.call_nr(munmap_nr, [base + PAGE, PAGE, 0, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            env.call_nr(nr, [base, 3 * PAGE, MS_SYNC, 0, 0, 0]),
            SyscallOutcome::Error(Errno::ENOMEM)
        );
        assert_eq!(
            env.call_nr(nr, [base + PAGE, PAGE, MS_SYNC, 0, 0, 0]),
            SyscallOutcome::Error(Errno::ENOMEM)
        );
        // Still succeeds on the remaining mapped pages.
        assert_eq!(
            env.call_nr(nr, [base, PAGE, MS_SYNC, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );

        // Shared file-backed mapping -> MS_SYNC succeeds.
        let fd = env.open_tmp(b"/tmp/msync_file");
        env.write_fd(fd, &[0xAB; PAGE as usize]);
        let file_map = match env.call_nr(
            mmap_nr,
            [0, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0],
        ) {
            SyscallOutcome::Return(a) => a,
            other => panic!("file mmap failed: {other:?}"),
        };
        assert_eq!(
            env.call_nr(nr, [file_map, PAGE, MS_SYNC, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        env.close_fd(fd);
    }
}

// ============================================================================
// 2. epoll_create(2) (x86_64)
// ============================================================================

#[test]
fn epoll_create_x86_64_validates_size_and_creates_epoll_fd() {
    let mut env = Env::new(ArchKind::X86_64);
    let nr = env.nr_by_name("epoll_create");

    for bad in [0u64, (-1i32) as u32 as u64, (i32::MIN as u32) as u64] {
        assert_eq!(
            env.call_nr(nr, [bad, 0, 0, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
    }

    let epfd = match env.call_nr(nr, [16, 0, 0, 0, 0, 0]) {
        SyscallOutcome::Return(fd) => fd,
        other => panic!("epoll_create(16) failed: {other:?}"),
    };
    // Verify it is a real epoll descriptor by adding a pipe read end via epoll_ctl.
    let (rfd, wfd) = env.pipe2(0);
    let mut ev = [0u8; 12]; // x86_64 packed struct epoll_event
    ev[0..4].copy_from_slice(&1u32.to_le_bytes()); // EPOLLIN
    ev[4..12].copy_from_slice(&0xDEAD_BEEFu64.to_le_bytes());
    let ev_ptr = env.put(&ev);
    let ctl_nr = env.nr_by_name("epoll_ctl");
    assert_eq!(
        env.call_nr(ctl_nr, [epfd, 1 /* EPOLL_CTL_ADD */, rfd, ev_ptr, 0, 0]),
        SyscallOutcome::Return(0)
    );
    env.close_fd(rfd);
    env.close_fd(wfd);
    env.close_fd(epfd);
}

// ============================================================================
// 3. sendmmsg(2) and recvmmsg(2)
// ============================================================================

fn encode_mmsghdr(iov_ptr: u64, iovlen: u64) -> [u8; MMSGHDR_WIRE_LEN] {
    let hdr = LinuxMsgHdr {
        msg_name: 0,
        msg_namelen: 0,
        msg_iov: iov_ptr,
        msg_iovlen: iovlen,
        msg_control: 0,
        msg_controllen: 0,
        msg_flags: 0,
    };
    let mut out = [0u8; MMSGHDR_WIRE_LEN];
    out[..LinuxMsgHdr::WIRE_LEN].copy_from_slice(&hdr.encode());
    out
}

#[test]
fn sendmmsg_and_recvmmsg_batch_waitforone_validation_and_timeout() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let sendmmsg_nr = env.nr_by_name("sendmmsg");
        let recvmmsg_nr = env.nr_by_name("recvmmsg");

        // vlen == 0 still checks EBADF and ENOTSOCK.
        assert_eq!(
            env.call_nr(sendmmsg_nr, [999, 0, 0, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EBADF)
        );
        assert_eq!(
            env.call_nr(recvmmsg_nr, [999, 0, 0, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EBADF)
        );
        let (pr, pw) = env.pipe2(0);
        assert_eq!(
            env.call_nr(sendmmsg_nr, [pw, 0, 0, 0, 0, 0]),
            SyscallOutcome::Error(net_errno::ENOTSOCK)
        );
        assert_eq!(
            env.call_nr(recvmmsg_nr, [pr, 0, 0, 0, 0, 0]),
            SyscallOutcome::Error(net_errno::ENOTSOCK)
        );
        env.close_fd(pr);
        env.close_fd(pw);

        let (s0, s1) = env.socketpair(SOCK_DGRAM);
        assert_eq!(
            env.call_nr(sendmmsg_nr, [s0, 0, 0, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            env.call_nr(recvmmsg_nr, [s1, 0, 0, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );

        // Invalid timespec -> EINVAL.
        for bad_ts in [
            Timespec {
                tv_sec: -1,
                tv_nsec: 0,
            },
            Timespec {
                tv_sec: 0,
                tv_nsec: -1,
            },
            Timespec {
                tv_sec: 0,
                tv_nsec: 1_000_000_000,
            },
        ] {
            let mut raw = [0u8; 16];
            raw[0..8].copy_from_slice(&bad_ts.tv_sec.to_le_bytes());
            raw[8..16].copy_from_slice(&bad_ts.tv_nsec.to_le_bytes());
            let ts_ptr = env.put(&raw);
            assert_eq!(
                env.call_nr(recvmmsg_nr, [s1, 0, 0, 0, ts_ptr, 0]),
                SyscallOutcome::Error(Errno::EINVAL)
            );
        }

        // Batch send 2 datagrams via sendmmsg.
        let p0 = env.put(b"hello");
        let p1 = env.put(b"world!!");
        let iov0 = env.put(
            &LinuxIovec {
                iov_base: p0,
                iov_len: 5,
            }
            .encode(),
        );
        let iov1 = env.put(
            &LinuxIovec {
                iov_base: p1,
                iov_len: 7,
            }
            .encode(),
        );
        let mut send_vec = Vec::with_capacity(2 * MMSGHDR_WIRE_LEN);
        send_vec.extend_from_slice(&encode_mmsghdr(iov0, 1));
        send_vec.extend_from_slice(&encode_mmsghdr(iov1, 1));
        let send_vec_ptr = env.put(&send_vec);

        assert_eq!(
            env.call_nr(sendmmsg_nr, [s0, send_vec_ptr, 2, 0, 0, 0]),
            SyscallOutcome::Return(2)
        );
        assert_eq!(env.get_u32(send_vec_ptr + MSG_LEN_OFFSET), 5);
        assert_eq!(
            env.get_u32(send_vec_ptr + MMSGHDR_WIRE_LEN as u64 + MSG_LEN_OFFSET),
            7
        );

        // Batch recv with vlen = 3 and MSG_WAITFORONE: receives both queued datagrams
        // and returns 2 instead of blocking on the 3rd.
        let rbuf0 = env.alloc(16);
        let rbuf1 = env.alloc(16);
        let rbuf2 = env.alloc(16);
        let riov0 = env.put(
            &LinuxIovec {
                iov_base: rbuf0,
                iov_len: 16,
            }
            .encode(),
        );
        let riov1 = env.put(
            &LinuxIovec {
                iov_base: rbuf1,
                iov_len: 16,
            }
            .encode(),
        );
        let riov2 = env.put(
            &LinuxIovec {
                iov_base: rbuf2,
                iov_len: 16,
            }
            .encode(),
        );
        let mut recv_vec = Vec::with_capacity(3 * MMSGHDR_WIRE_LEN);
        recv_vec.extend_from_slice(&encode_mmsghdr(riov0, 1));
        recv_vec.extend_from_slice(&encode_mmsghdr(riov1, 1));
        recv_vec.extend_from_slice(&encode_mmsghdr(riov2, 1));
        let recv_vec_ptr = env.put(&recv_vec);

        assert_eq!(
            env.call_nr(recvmmsg_nr, [s1, recv_vec_ptr, 3, MSG_WAITFORONE, 0, 0]),
            SyscallOutcome::Return(2)
        );
        assert_eq!(env.get_u32(recv_vec_ptr + MSG_LEN_OFFSET), 5);
        assert_eq!(
            env.get_u32(recv_vec_ptr + MMSGHDR_WIRE_LEN as u64 + MSG_LEN_OFFSET),
            7
        );
        assert_eq!(&env.get(rbuf0, 5), b"hello");
        assert_eq!(&env.get(rbuf1, 7), b"world!!");

        // Zero timeout on empty socket -> EAGAIN.
        let zero_ts = env.put(&[0u8; 16]);
        assert_eq!(
            env.call_nr(recvmmsg_nr, [s1, recv_vec_ptr, 1, 0, zero_ts, 0]),
            SyscallOutcome::Error(Errno::EAGAIN)
        );

        // Partial success on EAGAIN with MSG_DONTWAIT.
        assert_eq!(
            env.call_nr(sendmmsg_nr, [s0, send_vec_ptr, 1, 0, 0, 0]),
            SyscallOutcome::Return(1)
        );
        assert_eq!(
            env.call_nr(
                recvmmsg_nr,
                [
                    s1,
                    recv_vec_ptr,
                    3,
                    u64::from(MsgFlags::DONTWAIT.bits()),
                    0,
                    0
                ],
            ),
            SyscallOutcome::Return(1)
        );
        assert_eq!(env.get_u32(recv_vec_ptr + MSG_LEN_OFFSET), 5);

        env.close_fd(s0);
        env.close_fd(s1);
    }
}

// ============================================================================
// 4. splice(2)
// ============================================================================

#[test]
fn splice_pipe_file_pipe_socket_and_error_cases() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let nr = env.nr_by_name("splice");

        let f1 = env.open_tmp(b"/tmp/splice_src");
        let f2 = env.open_tmp(b"/tmp/splice_dst");
        env.write_fd(f1, b"0123456789abcdef");

        let (p1r, p1w) = env.pipe2(0);
        let (p2r, p2w) = env.pipe2(0);

        // non-pipe <-> non-pipe -> EINVAL.
        assert_eq!(
            env.call_nr(nr, [f1, 0, f2, 0, 8, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );

        // Non-null offset on pipe -> ESPIPE.
        let off_zero = env.put(&0u64.to_le_bytes());
        assert_eq!(
            env.call_nr(nr, [p1r, off_zero, f2, 0, 4, 0]),
            SyscallOutcome::Error(Errno::ESPIPE)
        );
        assert_eq!(
            env.call_nr(nr, [f1, 0, p1w, off_zero, 4, 0]),
            SyscallOutcome::Error(Errno::ESPIPE)
        );

        // Same pipe -> EINVAL.
        assert_eq!(
            env.call_nr(nr, [p1r, 0, p1w, 0, 4, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );

        // len == 0 after validation -> 0.
        assert_eq!(
            env.call_nr(nr, [p1r, 0, f2, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );

        // SPLICE_F_NONBLOCK on empty pipe -> EAGAIN.
        assert_eq!(
            env.call_nr(nr, [p1r, 0, f2, 0, 8, SPLICE_F_NONBLOCK]),
            SyscallOutcome::Error(Errno::EAGAIN)
        );

        // file -> pipe with explicit off_in updated in guest memory.
        let in_off_ptr = env.put(&4u64.to_le_bytes());
        assert_eq!(
            env.call_nr(nr, [f1, in_off_ptr, p1w, 0, 6, 0]),
            SyscallOutcome::Return(6)
        );
        assert_eq!(env.get_u64(in_off_ptr), 10);

        // pipe -> pipe.
        assert_eq!(
            env.call_nr(nr, [p1r, 0, p2w, 0, 6, 0]),
            SyscallOutcome::Return(6)
        );

        // pipe -> file with explicit off_out updated in guest memory.
        let out_off_ptr = env.put(&2u64.to_le_bytes());
        assert_eq!(
            env.call_nr(nr, [p2r, 0, f2, out_off_ptr, 6, 0]),
            SyscallOutcome::Return(6)
        );
        assert_eq!(env.get_u64(out_off_ptr), 8);
        assert_eq!(&env.read_fd(f2, 8), b"\x00\x00456789");

        // pipe -> socket (AF_UNIX SOCK_STREAM).
        let (sa, sb) = env.socketpair(SOCK_STREAM | SOCK_NONBLOCK);
        env.write_fd(p1w, b"pipe2sock");
        // Non-null offset on non-seekable socket -> ESPIPE.
        assert_eq!(
            env.call_nr(nr, [p1r, 0, sa, off_zero, 9, 0]),
            SyscallOutcome::Error(Errno::ESPIPE)
        );
        assert_eq!(
            env.call_nr(nr, [p1r, 0, sa, 0, 9, 0]),
            SyscallOutcome::Return(9)
        );
        assert_eq!(&env.read_fd(sb, 9), b"pipe2sock");

        // Non-blocking pipe -> full/normal check via O_NONBLOCK.
        let (npr, npw) = env.pipe2(u64::from(O_NONBLOCK));
        assert_eq!(
            env.call_nr(nr, [npr, 0, f2, 0, 4, 0]),
            SyscallOutcome::Error(Errno::EAGAIN)
        );

        for fd in [f1, f2, p1r, p1w, p2r, p2w, sa, sb, npr, npw] {
            env.close_fd(fd);
        }
    }
}

// ============================================================================
// 5. unshare(2)
// ============================================================================

#[test]
fn unshare_flags_capabilities_and_user_namespace() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let nr = env.nr_by_name("unshare");

        // flags == 0 -> 0.
        assert_eq!(
            env.call_nr(nr, [0, 0, 0, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );

        // Unknown flag bit -> EINVAL.
        assert_eq!(
            env.call_nr(nr, [1u64 << 60, 0, 0, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );

        // Unprivileged context flags succeed.
        assert_eq!(
            env.call_nr(nr, [CLONE_FILES | CLONE_FS | CLONE_SYSVSEM, 0, 0, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );

        // Root task with CAP_SYS_ADMIN can unshare privileged namespaces.
        assert_eq!(
            env.call_nr(
                nr,
                [
                    CLONE_NEWNS
                        | CLONE_NEWUTS
                        | CLONE_NEWIPC
                        | CLONE_NEWNET
                        | CLONE_NEWPID
                        | CLONE_NEWCGROUP,
                    0,
                    0,
                    0,
                    0,
                    0,
                ],
            ),
            SyscallOutcome::Return(0)
        );

        // Drop all capabilities: privileged namespace flags without CLONE_NEWUSER -> EPERM.
        env.tasks
            .set_caps(env.task_handle, CapSets::default())
            .unwrap();
        assert_eq!(env.tasks.caps(env.task_handle).effective, 0);

        for flag in [
            CLONE_NEWNET,
            CLONE_NEWNS,
            CLONE_NEWUTS,
            CLONE_NEWIPC,
            CLONE_NEWPID,
            CLONE_NEWCGROUP,
        ] {
            assert_eq!(
                env.call_nr(nr, [flag, 0, 0, 0, 0, 0]),
                SyscallOutcome::Error(Errno::EPERM)
            );
        }

        // CLONE_NEWUSER succeeds for unprivileged task and grants full capabilities.
        assert_eq!(
            env.call_nr(nr, [CLONE_NEWUSER, 0, 0, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        let caps = env.tasks.caps(env.task_handle);
        assert_eq!(caps.effective, CAP_FULL_SET);
        assert_eq!(caps.permitted, CAP_FULL_SET);
        assert_eq!(caps.bounding, CAP_FULL_SET);

        // Drop capabilities again: CLONE_NEWUSER | CLONE_NEWNET succeeds in one call!
        env.tasks
            .set_caps(env.task_handle, CapSets::default())
            .unwrap();
        assert_eq!(
            env.call_nr(nr, [CLONE_NEWUSER | CLONE_NEWNET, 0, 0, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        assert_eq!(env.tasks.caps(env.task_handle).effective, CAP_FULL_SET);
    }
}

// ============================================================================
// 6. Regression tests: splice partial-space zero data loss & recvmmsg restart/STW
// ============================================================================

const F_SETPIPE_SZ: u64 = 1031;
const SEEK_SET: u64 = 0;
const SEEK_CUR: u64 = 1;

#[test]
fn splice_partial_space_pipe_to_pipe_zero_data_loss() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let splice_nr = env.nr_by_name("splice");
        let fcntl_nr = env.nr_by_name("fcntl");

        let (in_r, in_w) = env.pipe2(0);
        let (out_r, out_w) = env.pipe2(0);

        // Shrink output pipe to 4096 bytes and fill to capacity - 16 (4080 bytes).
        assert_eq!(
            env.call_nr(fcntl_nr, [out_w, F_SETPIPE_SZ, 4096, 0, 0, 0]),
            SyscallOutcome::Return(4096)
        );
        let filler = vec![0xAAu8; 4096 - 16];
        assert_eq!(env.write_fd(out_w, &filler), 4080);

        // Write 64 distinct bytes to the input pipe.
        let payload: Vec<u8> = (0u8..64).collect();
        assert_eq!(env.write_fd(in_w, &payload), 64);

        // Non-blocking splice of 64 bytes into an output pipe with 16 bytes free:
        // must transfer exactly 16 bytes and leave the remaining 48 bytes untouched in `in_r`.
        assert_eq!(
            env.call_nr(splice_nr, [in_r, 0, out_w, 0, 64, SPLICE_F_NONBLOCK]),
            SyscallOutcome::Return(16)
        );

        // Output pipe is now completely full: another non-blocking splice must return EAGAIN
        // without draining any bytes from `in_r`.
        assert_eq!(
            env.call_nr(splice_nr, [in_r, 0, out_w, 0, 48, SPLICE_F_NONBLOCK]),
            SyscallOutcome::Error(Errno::EAGAIN)
        );

        // Verify all 48 remaining bytes are still intact in `in_r`.
        assert_eq!(env.read_fd(in_r, 48), &payload[16..64]);

        // Verify the 16 spliced bytes arrived at the tail of `out_r`.
        let drained = env.read_fd(out_r, 4096);
        assert_eq!(drained.len(), 4096);
        assert_eq!(&drained[4080..4096], &payload[0..16]);

        for fd in [in_r, in_w, out_r, out_w] {
            env.close_fd(fd);
        }
    }
}

#[test]
fn splice_partial_space_file_to_pipe_advances_offset_by_written_only() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let splice_nr = env.nr_by_name("splice");
        let fcntl_nr = env.nr_by_name("fcntl");
        let lseek_nr = env.nr_by_name("lseek");

        let file_fd = env.open_tmp(b"/tmp/splice_partial_file");
        let payload: Vec<u8> = (0u8..64).collect();
        assert_eq!(env.write_fd(file_fd, &payload), 64);

        let (out_r, out_w) = env.pipe2(0);
        assert_eq!(
            env.call_nr(fcntl_nr, [out_w, F_SETPIPE_SZ, 4096, 0, 0, 0]),
            SyscallOutcome::Return(4096)
        );

        // 1. Explicit `off_in`: fill pipe to capacity - 16, splice 48 bytes from offset 4.
        let filler = vec![0xBBu8; 4096 - 16];
        assert_eq!(env.write_fd(out_w, &filler), 4080);
        let off_in_ptr = env.put(&4u64.to_le_bytes());
        assert_eq!(
            env.call_nr(
                splice_nr,
                [file_fd, off_in_ptr, out_w, 0, 48, SPLICE_F_NONBLOCK],
            ),
            SyscallOutcome::Return(16)
        );
        assert_eq!(env.get_u64(off_in_ptr), 20);
        let drained = env.read_fd(out_r, 4096);
        assert_eq!(&drained[4080..4096], &payload[4..20]);

        // 2. Implicit file offset (`off_in == NULL`): seek to 8, refill pipe to capacity - 16.
        assert_eq!(
            env.call_nr(lseek_nr, [file_fd, 8, SEEK_SET, 0, 0, 0]),
            SyscallOutcome::Return(8)
        );
        assert_eq!(env.write_fd(out_w, &filler), 4080);
        assert_eq!(
            env.call_nr(splice_nr, [file_fd, 0, out_w, 0, 48, SPLICE_F_NONBLOCK]),
            SyscallOutcome::Return(16)
        );
        assert_eq!(
            env.call_nr(lseek_nr, [file_fd, 0, SEEK_CUR, 0, 0, 0]),
            SyscallOutcome::Return(24)
        );
        let drained = env.read_fd(out_r, 4096);
        assert_eq!(&drained[4080..4096], &payload[8..24]);

        for fd in [file_fd, out_r, out_w] {
            env.close_fd(fd);
        }
    }
}

#[test]
fn recvmmsg_timeout_signal_uses_nohand_and_stw_preserves_guest_timespec() {
    for arch in ARCHES {
        // Part A: signal interrupt with non-NULL timeout must return RestartKind::NoHand.
        {
            let mut env = Env::new(arch);
            let recvmmsg_nr = env.nr_by_name("recvmmsg");
            let (s0, s1) = env.socketpair(SOCK_DGRAM);

            let rbuf = env.alloc(16);
            let riov = env.put(
                &LinuxIovec {
                    iov_base: rbuf,
                    iov_len: 16,
                }
                .encode(),
            );
            let recv_vec_ptr = env.put(&encode_mmsghdr(riov, 1));
            let mut ts_raw = [0u8; 16];
            ts_raw[0..8].copy_from_slice(&5i64.to_le_bytes());
            ts_raw[8..16].copy_from_slice(&123_456_789i64.to_le_bytes());
            let ts_ptr = env.put(&ts_raw);

            env.tasks
                .queue_task_signal(env.task_handle, SIGUSR1, SigInfo::default(), &env.thread)
                .unwrap();

            assert_eq!(
                env.call_nr(recvmmsg_nr, [s1, recv_vec_ptr, 1, 0, ts_ptr, 0]),
                SyscallOutcome::Restart(RestartKind::NoHand)
            );

            env.close_fd(s0);
            env.close_fd(s1);
        }

        // Part B: STW interrupt with non-NULL timeout must NOT mutate guest `*timeout`,
        // must persist the monotonic deadline in `RestartRecord`, and must resume cleanly.
        {
            let mut env = Env::new(arch);
            let recvmmsg_nr = env.nr_by_name("recvmmsg");
            let sendmmsg_nr = env.nr_by_name("sendmmsg");
            let (s0, s1) = env.socketpair(SOCK_DGRAM);

            let rbuf = env.alloc(16);
            let riov = env.put(
                &LinuxIovec {
                    iov_base: rbuf,
                    iov_len: 16,
                }
                .encode(),
            );
            let recv_vec_ptr = env.put(&encode_mmsghdr(riov, 1));
            let mut ts_raw = [0u8; 16];
            ts_raw[0..8].copy_from_slice(&5i64.to_le_bytes());
            ts_raw[8..16].copy_from_slice(&123_456_789i64.to_le_bytes());
            let ts_ptr = env.put(&ts_raw);

            // Set a deterministic PC for restart-record matching and request STW.
            {
                let owner = env.owner.as_mut().unwrap();
                env.tasks.general_regs_mut(owner).pc = 0x4000_1004;
            }
            env.tasks.request_stop_all();

            assert_eq!(
                env.call_nr(recvmmsg_nr, [s1, recv_vec_ptr, 1, 0, ts_ptr, 0]),
                SyscallOutcome::Restart(RestartKind::StopTheWorld)
            );

            // Guest `*timeout` must be completely untouched on STW!
            assert_eq!(env.get(ts_ptr, 16), ts_raw);

            // RestartRecord must be armed with the persisted monotonic deadline.
            {
                let owner = env.owner.as_ref().unwrap();
                let rec = *env.tasks.restart_record(owner);
                assert!(rec.is_active());
                assert!(rec.bypass_seccomp());
                let saved = rec.deadline().expect("STW must persist deadline");
                assert_eq!(saved.clock, ClockId::Monotonic);
            }

            // Unpark, overwrite guest `*timeout` with an invalid negative timespec to prove
            // resume uses the persisted deadline instead of re-reading guest memory, send a
            // datagram, and resume `recvmmsg` at the same PC.
            env.tasks.unpark_all();
            let mut bad_ts = [0u8; 16];
            bad_ts[0..8].copy_from_slice(&(-1i64).to_le_bytes());
            bad_ts[8..16].copy_from_slice(&(-1i64).to_le_bytes());
            env.mm.copy_out(env.as_handle, ts_ptr, &bad_ts).unwrap();

            let msg = env.put(b"ping");
            let siov = env.put(
                &LinuxIovec {
                    iov_base: msg,
                    iov_len: 4,
                }
                .encode(),
            );
            let send_vec_ptr = env.put(&encode_mmsghdr(siov, 1));
            assert_eq!(
                env.call_nr(sendmmsg_nr, [s0, send_vec_ptr, 1, 0, 0, 0]),
                SyscallOutcome::Return(1)
            );

            assert_eq!(
                env.call_nr(recvmmsg_nr, [s1, recv_vec_ptr, 1, 0, ts_ptr, 0]),
                SyscallOutcome::Return(1)
            );
            assert_eq!(&env.get(rbuf, 4), b"ping");
            {
                let owner = env.owner.as_ref().unwrap();
                assert!(!env.tasks.restart_record(owner).is_active());
            }

            env.close_fd(s0);
            env.close_fd(s1);
        }
    }
}
