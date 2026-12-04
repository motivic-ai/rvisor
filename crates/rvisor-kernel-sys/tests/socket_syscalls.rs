#![forbid(unsafe_code)]

//! Portable multi-architecture (`arm64` & `x86_64`) syscall-layer tests for
//! Part 2 of Issue #13:
//! - All 16 Linux socket syscalls (`socket`, `socketpair`, `bind`, `listen`,
//!   `accept`, `accept4`, `connect`, `getsockname`, `getpeername`, `sendto`,
//!   `recvfrom`, `setsockopt`, `getsockopt`, `shutdown`, `sendmsg`, `recvmsg`)
//! - Core FD / epoll / poll / procfs syscalls (`read`, `write`, `writev`,
//!   `close`, `ioctl`, `fcntl`, `openat`, `open`, `epoll_create1`, `epoll_ctl`,
//!   `epoll_pwait`, `epoll_wait`, `ppoll`, `poll`)
//! - Architecture-divergent `struct epoll_event` wire layouts: 16-byte aligned
//!   on `arm64` vs 12-byte packed on `x86_64`
//! - Blocking `wait_for_fd_readiness` wakeups (`recvfrom`, external TCP
//!   `connect` + `SO_ERROR` completion and `RST` -> `ECONNREFUSED`), signal
//!   interruption (`RestartKind::Sys`), and `O_NONBLOCK` / `MSG_DONTWAIT`.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::epoll::{
    EPOLL_CLOEXEC, EPOLL_CTL_ADD, EPOLL_CTL_DEL, EPOLL_CTL_MOD, EPOLLIN, EPOLLOUT,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::fcntl::{
    AT_FDCWD, F_DUPFD, F_DUPFD_CLOEXEC, F_GETFD, F_GETFL, F_SETFD, F_SETFL, FD_CLOEXEC, O_APPEND,
    O_CREAT, O_NONBLOCK, O_PATH, O_RDONLY, O_RDWR,
};
use rvisor_kernel_abi::signal::{SIGPIPE, SIGTERM, SigInfo, SigSet};
use rvisor_kernel_abi::time::Timespec;
use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
use rvisor_kernel_arch::arm64::syscall as arm64_sys;
use rvisor_kernel_arch::x86_64::X86_64_LAYOUT;
use rvisor_kernel_arch::x86_64::syscall as x86_sys;
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind};
use rvisor_kernel_core::kind::{AddressSpace, FsContext, Task, ThreadGroup};
use rvisor_kernel_core::{Access, Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_fs::{
    CreateInodeSpec, FdTable, MemFs, MountFlags, OpenFlags, ProcFsConfig, PtyIoctl, Vfs,
};
use rvisor_kernel_mm::{FaultError, FaultResolution, MmError};
use rvisor_kernel_net::abi::{
    AF_INET, AF_INET6, AF_NETLINK, AF_UNIX, IPPROTO_TCP, MsgFlags, PeerCredentials, SHUT_WR,
    SOCK_DGRAM, SOCK_STREAM, SOL_SOCKET, SandboxEpoch, net_errno,
};
use rvisor_kernel_net::addr::{
    DEFAULT_CONTROL_PREFIX, DEFAULT_PRIVATE_PREFIX, JobId, SandboxNetworkIdentity,
};
use rvisor_kernel_net::iface::{ETH0_IFINDEX, IFF_UP, LO_IFINDEX};
use rvisor_kernel_net::sockabi::{
    FIONBIO, FIONREAD, IFREQ_LEN, LinuxCmsg, LinuxIovec, LinuxMsgHdr, LinuxSockAddr, SIOCGIFADDR,
    SIOCGIFFLAGS, SIOCGIFHWADDR, SIOCGIFINDEX, SIOCGIFMTU, SIOCGIFNETMASK, SOCK_CLOEXEC,
    SOCK_NONBLOCK, TIOCOUTQ, decode_cmsgs, decode_sockaddr, encode_cmsgs, encode_sockaddr,
};
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::tcp::{SocketAddr, TcpConfig, TcpSocketId};
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_kernel_net::wire::nic::VecTxSink;
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{SpawnedTask, TaskHandleSet, TaskTables};

use rvisor_kernel_sys::{
    GuestMm, RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome, dispatch_syscall_arm64,
    dispatch_syscall_x86_64, lookup_syscall_arm64, lookup_syscall_x86_64, sys,
};

// Linux arm64 socket syscall numbers (`include/uapi/asm-generic/unistd.h`).
const ARM64_SOCKET: usize = 198;
const ARM64_SOCKETPAIR: usize = 199;
const ARM64_BIND: usize = 200;
const ARM64_LISTEN: usize = 201;
const ARM64_ACCEPT: usize = 202;
const ARM64_CONNECT: usize = 203;
const ARM64_GETSOCKNAME: usize = 204;
const ARM64_GETPEERNAME: usize = 205;
const ARM64_SENDTO: usize = 206;
const ARM64_RECVFROM: usize = 207;
const ARM64_SETSOCKOPT: usize = 208;
const ARM64_GETSOCKOPT: usize = 209;
const ARM64_SHUTDOWN: usize = 210;
const ARM64_SENDMSG: usize = 211;
const ARM64_RECVMSG: usize = 212;
const ARM64_ACCEPT4: usize = 242;

const SO_REUSEADDR: i32 = 2;
const SO_PASSCRED: i32 = 16;
const SO_PEERCRED: i32 = 17;
const SO_RCVTIMEO: i32 = 20;
const SO_SNDTIMEO: i32 = 21;
const MSG_ERRQUEUE: u32 = 0x2000;
const TCP_NODELAY: i32 = 1;

// ============================================================================
// 100% safe Rule-H1 TestHost (portable across Linux/macOS, arm64/x86_64)
// ============================================================================

#[repr(C, align(4096))]
#[derive(Clone)]
struct AlignedPage([u8; 4096]);

struct SafeTestHost {
    next_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
    start: Instant,
}

impl SafeTestHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
            start: Instant::now(),
        }
    }
}

impl Host for SafeTestHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let pages = len.div_ceil(4096);
        let actual_len = pages * 4096;
        let backing = vec![AlignedPage([0u8; 4096]); pages].into_boxed_slice();
        let base = backing.as_ptr() as usize;
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, backing);
        Ok(HostRegion {
            id,
            base,
            len: actual_len,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(
        &self,
        _source_id: u64,
        _offset: u64,
        _len: usize,
    ) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(HostError::NotFound)?;
        Ok(())
    }

    fn discard_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
    ) -> Result<(), HostError> {
        Ok(())
    }

    fn dirty_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
        _bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        Err(HostError::Unsupported)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(31).wrapping_add(7);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        1_750_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

fn ensure_host() {
    static HOST: OnceLock<SafeTestHost> = OnceLock::new();
    let h = HOST.get_or_init(SafeTestHost::new);
    let _ = init_host(h);
}

// ============================================================================
// Portable FlatGuestMm supporting BOTH ArchKind::Arm64 and ArchKind::X86_64
// ============================================================================

const GUEST_MEM_BASE: u64 = 0x0000_0000_1000_0000;
const GUEST_MEM_LEN: usize = 64 * 1024; // 16 pages

struct FlatGuestMm {
    arch: ArchKind,
    mem: RwLock<Vec<u8>>,
}

impl FlatGuestMm {
    fn new(arch: ArchKind) -> Self {
        Self {
            arch,
            mem: RwLock::new(vec![0u8; GUEST_MEM_LEN]),
        }
    }

    fn write_bytes(&self, addr: u64, data: &[u8]) {
        let off = usize::try_from(addr.checked_sub(GUEST_MEM_BASE).expect("valid addr")).unwrap();
        self.mem.write().unwrap()[off..off + data.len()].copy_from_slice(data);
    }

    fn read_bytes(&self, addr: u64, len: usize) -> Vec<u8> {
        let off = usize::try_from(addr.checked_sub(GUEST_MEM_BASE).expect("valid addr")).unwrap();
        self.mem.read().unwrap()[off..off + len].to_vec()
    }

    fn read_u32(&self, addr: u64) -> u32 {
        let b = self.read_bytes(addr, 4);
        u32::from_le_bytes(b.try_into().unwrap())
    }

    fn read_i32(&self, addr: u64) -> i32 {
        let b = self.read_bytes(addr, 4);
        i32::from_le_bytes(b.try_into().unwrap())
    }

    fn write_u32(&self, addr: u64, val: u32) {
        self.write_bytes(addr, &val.to_le_bytes());
    }

    fn write_i32(&self, addr: u64, val: i32) {
        self.write_bytes(addr, &val.to_le_bytes());
    }
}

impl GuestMm for FlatGuestMm {
    fn arch(&self) -> ArchKind {
        self.arch
    }

    fn layout(&self) -> AddressSpaceLayout {
        match self.arch {
            ArchKind::Arm64 => ARM64_LAYOUT,
            ArchKind::X86_64 => X86_64_LAYOUT,
        }
    }

    fn brk(
        &self,
        _thread: &RegisteredThread,
        _as_handle: Handle<AddressSpace>,
        _new_brk: u64,
    ) -> Result<u64, MmError> {
        Err(MmError::InvalidArgument)
    }

    fn current_brk(&self, _as_handle: Handle<AddressSpace>) -> Result<u64, MmError> {
        Err(MmError::InvalidArgument)
    }

    fn mmap_anonymous_abi(
        &self,
        _thread: &RegisteredThread,
        _as_handle: Handle<AddressSpace>,
        _addr: u64,
        _len: u64,
        _prot_bits: u32,
        _flags: u32,
    ) -> Result<u64, MmError> {
        Err(MmError::InvalidArgument)
    }

    fn munmap(
        &self,
        _thread: &RegisteredThread,
        _as_handle: Handle<AddressSpace>,
        _addr: u64,
        _len: u64,
    ) -> Result<(), MmError> {
        Err(MmError::InvalidArgument)
    }

    fn mprotect_abi(
        &self,
        _thread: &RegisteredThread,
        _as_handle: Handle<AddressSpace>,
        _addr: u64,
        _len: u64,
        _prot_bits: u32,
    ) -> Result<(), MmError> {
        Err(MmError::InvalidArgument)
    }

    fn copy_in(
        &self,
        _as_handle: Handle<AddressSpace>,
        guest_addr: u64,
        dst: &mut [u8],
    ) -> Result<(), MmError> {
        if dst.is_empty() {
            return Ok(());
        }
        let fault = || MmError::Fault {
            addr: guest_addr,
            copied: 0,
        };
        let rel = guest_addr.checked_sub(GUEST_MEM_BASE).ok_or_else(fault)?;
        let start = usize::try_from(rel).map_err(|_| fault())?;
        let end = start.checked_add(dst.len()).ok_or_else(fault)?;
        let mem = self.mem.read().unwrap();
        if end > mem.len() {
            return Err(fault());
        }
        dst.copy_from_slice(&mem[start..end]);
        Ok(())
    }

    fn copy_out(
        &self,
        _as_handle: Handle<AddressSpace>,
        guest_addr: u64,
        src: &[u8],
    ) -> Result<(), MmError> {
        if src.is_empty() {
            return Ok(());
        }
        let fault = || MmError::Fault {
            addr: guest_addr,
            copied: 0,
        };
        let rel = guest_addr.checked_sub(GUEST_MEM_BASE).ok_or_else(fault)?;
        let start = usize::try_from(rel).map_err(|_| fault())?;
        let end = start.checked_add(src.len()).ok_or_else(fault)?;
        let mut mem = self.mem.write().unwrap();
        if end > mem.len() {
            return Err(fault());
        }
        mem[start..end].copy_from_slice(src);
        Ok(())
    }

    fn zero_user(
        &self,
        as_handle: Handle<AddressSpace>,
        guest_addr: u64,
        len: usize,
    ) -> Result<(), MmError> {
        let zeros = vec![0u8; len];
        self.copy_out(as_handle, guest_addr, &zeros)
    }

    fn handle_fault(
        &self,
        _as_handle: Handle<AddressSpace>,
        addr: u64,
        _access: Access,
    ) -> Result<FaultResolution, FaultError> {
        Err(FaultError::SigSegv { code: 1, addr })
    }
}

struct SocketTestEnv {
    arch: ArchKind,
    _domain: Arc<QuiescenceDomain>,
    tasks: Arc<TaskTables>,
    vfs: Arc<Vfs>,
    _root_mem: MemFs,
    fs_ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
    net: Arc<NetSubsystem>,
    mm: FlatGuestMm,
    thread: RegisteredThread,
    thread_group: Handle<ThreadGroup>,
    task_handle: Handle<Task>,
    owner: Option<PrivateOwner<Task>>,
    deferred: DeferredList,
}

impl SocketTestEnv {
    fn new(arch: ArchKind, seq: u64) -> Self {
        let id = SandboxNetworkIdentity::new(
            JobId::new(1, seq),
            DEFAULT_PRIVATE_PREFIX,
            DEFAULT_CONTROL_PREFIX,
            Ipv4Addr::new(10, 0, 0, 1),
            SandboxEpoch(1),
        );
        Self::with_identity(arch, id)
    }

    fn with_identity(arch: ArchKind, identity: SandboxNetworkIdentity) -> Self {
        ensure_host();
        let domain = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).expect("TaskTables::new"));
        let vfs = Vfs::with_tasks(Arc::clone(&tasks)).expect("Vfs::with_tasks");
        let thread = domain.register();
        let root_mem =
            MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        let fds = FdTable::with_default_limit();
        let stack = Arc::new(NetStack::new(identity, 4, TcpConfig::default()));
        let net = NetSubsystem::new(stack);
        net.register_with_vfs(&vfs);
        let _ = net.mount_proc_net(&vfs, &thread, fs_ctx).unwrap();

        let SpawnedTask {
            task,
            thread_group,
            owner,
            ..
        } = tasks
            .spawn_init_process(&thread, TaskHandleSet::default())
            .expect("spawn_init_process");

        Self {
            arch,
            _domain: domain,
            tasks,
            vfs,
            _root_mem: root_mem,
            fs_ctx,
            fds,
            net,
            mm: FlatGuestMm::new(arch),
            thread,
            thread_group,
            task_handle: task,
            owner: Some(owner),
            deferred: DeferredList::new(),
        }
    }

    fn syscall(&mut self, nr: usize, a: [u64; 6]) -> SyscallOutcome {
        let mut ctx = SyscallCtx {
            mm: &self.mm,
            tasks: &self.tasks,
            owner: self.owner.as_mut().expect("owner active"),
            thread_group: self.thread_group,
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
            net: Some(&self.net),
            kernel: None,
        };
        let args = SyscallArgs { args: a };
        match self.arch {
            ArchKind::Arm64 => dispatch_syscall_arm64(nr, &mut ctx, &args),
            ArchKind::X86_64 => dispatch_syscall_x86_64(nr, &mut ctx, &args),
        }
    }

    fn teardown(mut self) {
        self.vfs.close_all_fds(&self.thread, &self.fds);
        self.vfs.unpin_fs_context(&self.thread, self.fs_ctx);
        if let Some(owner) = self.owner.take() {
            self.tasks.exit_task(owner, 0, &self.thread);
        }
        let _ = self
            .tasks
            .reap_thread_group(self.thread_group, &self.thread, &mut self.deferred);
        self.tasks
            .drain_deferred_list(&mut self.deferred, &self.thread, |_| {});
    }
}

fn expect_ok(outcome: SyscallOutcome, label: &str) -> u64 {
    match outcome {
        SyscallOutcome::Return(v) => v,
        other => panic!("{label}: expected Return, got {other:?}"),
    }
}

// ============================================================================
// 1. Multi-arch registration verification for all 28 new/extended syscalls
// ============================================================================

#[test]
fn all_socket_and_fd_syscalls_registered_on_arm64_and_x86_64() {
    // Underscore-prefixed helper `_sock.rs` MUST NOT be registered as a syscall.
    assert!(
        sys::REGISTERED_SYSCALLS.iter().all(|s| s.name != "_sock"),
        "_sock helper must not be registered"
    );

    let dual_arch: &[(&str, usize, usize)] = &[
        ("socket", ARM64_SOCKET, x86_sys::SYS_SOCKET as usize),
        (
            "socketpair",
            ARM64_SOCKETPAIR,
            x86_sys::SYS_SOCKETPAIR as usize,
        ),
        ("bind", ARM64_BIND, x86_sys::SYS_BIND as usize),
        ("listen", ARM64_LISTEN, x86_sys::SYS_LISTEN as usize),
        ("accept", ARM64_ACCEPT, x86_sys::SYS_ACCEPT as usize),
        ("accept4", ARM64_ACCEPT4, x86_sys::SYS_ACCEPT4 as usize),
        ("connect", ARM64_CONNECT, x86_sys::SYS_CONNECT as usize),
        (
            "getsockname",
            ARM64_GETSOCKNAME,
            x86_sys::SYS_GETSOCKNAME as usize,
        ),
        (
            "getpeername",
            ARM64_GETPEERNAME,
            x86_sys::SYS_GETPEERNAME as usize,
        ),
        ("sendto", ARM64_SENDTO, x86_sys::SYS_SENDTO as usize),
        ("recvfrom", ARM64_RECVFROM, x86_sys::SYS_RECVFROM as usize),
        (
            "setsockopt",
            ARM64_SETSOCKOPT,
            x86_sys::SYS_SETSOCKOPT as usize,
        ),
        (
            "getsockopt",
            ARM64_GETSOCKOPT,
            x86_sys::SYS_GETSOCKOPT as usize,
        ),
        ("shutdown", ARM64_SHUTDOWN, x86_sys::SYS_SHUTDOWN as usize),
        ("sendmsg", ARM64_SENDMSG, x86_sys::SYS_SENDMSG as usize),
        ("recvmsg", ARM64_RECVMSG, x86_sys::SYS_RECVMSG as usize),
        (
            "read",
            arm64_sys::SYS_READ as usize,
            x86_sys::SYS_READ as usize,
        ),
        (
            "write",
            arm64_sys::SYS_WRITE as usize,
            x86_sys::SYS_WRITE as usize,
        ),
        (
            "writev",
            arm64_sys::SYS_WRITEV as usize,
            x86_sys::SYS_WRITEV as usize,
        ),
        (
            "close",
            arm64_sys::SYS_CLOSE as usize,
            x86_sys::SYS_CLOSE as usize,
        ),
        (
            "ioctl",
            arm64_sys::SYS_IOCTL as usize,
            x86_sys::SYS_IOCTL as usize,
        ),
        (
            "fcntl",
            arm64_sys::SYS_FCNTL as usize,
            x86_sys::SYS_FCNTL as usize,
        ),
        (
            "openat",
            arm64_sys::SYS_OPENAT as usize,
            x86_sys::SYS_OPENAT as usize,
        ),
        (
            "epoll_create1",
            arm64_sys::SYS_EPOLL_CREATE1 as usize,
            x86_sys::SYS_EPOLL_CREATE1 as usize,
        ),
        (
            "epoll_ctl",
            arm64_sys::SYS_EPOLL_CTL as usize,
            x86_sys::SYS_EPOLL_CTL as usize,
        ),
        (
            "epoll_pwait",
            arm64_sys::SYS_EPOLL_PWAIT as usize,
            x86_sys::SYS_EPOLL_PWAIT as usize,
        ),
        (
            "ppoll",
            arm64_sys::SYS_PPOLL as usize,
            x86_sys::SYS_PPOLL as usize,
        ),
    ];

    for &(name, nr_arm64, nr_x86) in dual_arch {
        let e64 = lookup_syscall_arm64(nr_arm64)
            .unwrap_or_else(|| panic!("missing arm64 syscall `{name}` at {nr_arm64}"));
        assert_eq!(e64.name, name);
        let ex86 = lookup_syscall_x86_64(nr_x86)
            .unwrap_or_else(|| panic!("missing x86_64 syscall `{name}` at {nr_x86}"));
        assert_eq!(ex86.name, name);
    }

    // x86-64-only legacy wrappers.
    let x86_only: &[(&str, usize)] = &[
        ("open", x86_sys::SYS_OPEN as usize),
        ("epoll_wait", x86_sys::SYS_EPOLL_WAIT as usize),
        ("poll", x86_sys::SYS_POLL as usize),
    ];
    for &(name, nr_x86) in x86_only {
        let ex86 = lookup_syscall_x86_64(nr_x86)
            .unwrap_or_else(|| panic!("missing x86_64 syscall `{name}` at {nr_x86}"));
        assert_eq!(ex86.name, name);
        let spec = sys::REGISTERED_SYSCALLS
            .iter()
            .find(|s| s.name == name)
            .expect("present in REGISTERED_SYSCALLS");
        assert_eq!(spec.nr_arm64, None);
        assert_eq!(spec.nr_x86_64, Some(nr_x86));
    }
}

// ============================================================================
// 2. Full TCP IPv4/IPv6 + UDP + ioctl + fcntl + /proc/net over BOTH arm64 & x86_64
// ============================================================================

#[test]
fn tcp_udp_ioctl_fcntl_and_proc_net_on_both_arm64_and_x86_64() {
    for (idx, arch) in [ArchKind::Arm64, ArchKind::X86_64].into_iter().enumerate() {
        let mut env = SocketTestEnv::new(arch, 200 + idx as u64);

        let (
            nr_socket,
            nr_bind,
            nr_listen,
            nr_accept,
            nr_accept4,
            nr_connect,
            nr_getsockname,
            nr_getpeername,
            nr_sendto,
            nr_recvfrom,
            nr_setsockopt,
            nr_getsockopt,
            nr_shutdown,
            nr_read,
            nr_write,
            nr_writev,
            nr_close,
            nr_ioctl,
            nr_fcntl,
            nr_openat,
        ) = match arch {
            ArchKind::Arm64 => (
                ARM64_SOCKET,
                ARM64_BIND,
                ARM64_LISTEN,
                ARM64_ACCEPT,
                ARM64_ACCEPT4,
                ARM64_CONNECT,
                ARM64_GETSOCKNAME,
                ARM64_GETPEERNAME,
                ARM64_SENDTO,
                ARM64_RECVFROM,
                ARM64_SETSOCKOPT,
                ARM64_GETSOCKOPT,
                ARM64_SHUTDOWN,
                arm64_sys::SYS_READ as usize,
                arm64_sys::SYS_WRITE as usize,
                arm64_sys::SYS_WRITEV as usize,
                arm64_sys::SYS_CLOSE as usize,
                arm64_sys::SYS_IOCTL as usize,
                arm64_sys::SYS_FCNTL as usize,
                arm64_sys::SYS_OPENAT as usize,
            ),
            ArchKind::X86_64 => (
                x86_sys::SYS_SOCKET as usize,
                x86_sys::SYS_BIND as usize,
                x86_sys::SYS_LISTEN as usize,
                x86_sys::SYS_ACCEPT as usize,
                x86_sys::SYS_ACCEPT4 as usize,
                x86_sys::SYS_CONNECT as usize,
                x86_sys::SYS_GETSOCKNAME as usize,
                x86_sys::SYS_GETPEERNAME as usize,
                x86_sys::SYS_SENDTO as usize,
                x86_sys::SYS_RECVFROM as usize,
                x86_sys::SYS_SETSOCKOPT as usize,
                x86_sys::SYS_GETSOCKOPT as usize,
                x86_sys::SYS_SHUTDOWN as usize,
                x86_sys::SYS_READ as usize,
                x86_sys::SYS_WRITE as usize,
                x86_sys::SYS_WRITEV as usize,
                x86_sys::SYS_CLOSE as usize,
                x86_sys::SYS_IOCTL as usize,
                x86_sys::SYS_FCNTL as usize,
                x86_sys::SYS_OPENAT as usize,
            ),
        };

        // --- TCP IPv4 server + client ---
        let srv = expect_ok(
            env.syscall(
                nr_socket,
                [
                    AF_INET as u64,
                    (SOCK_STREAM | SOCK_CLOEXEC) as u64,
                    IPPROTO_TCP as u64,
                    0,
                    0,
                    0,
                ],
            ),
            "socket(AF_INET)",
        );

        // fcntl(F_GETFD) reports FD_CLOEXEC; F_SETFD clears it and re-sets it.
        assert_eq!(
            expect_ok(
                env.syscall(nr_fcntl, [srv, F_GETFD as u64, 0, 0, 0, 0]),
                "F_GETFD"
            ),
            u64::from(FD_CLOEXEC)
        );
        expect_ok(
            env.syscall(nr_fcntl, [srv, F_SETFD as u64, 0, 0, 0, 0]),
            "F_SETFD(0)",
        );
        assert_eq!(
            expect_ok(
                env.syscall(nr_fcntl, [srv, F_GETFD as u64, 0, 0, 0, 0]),
                "F_GETFD cleared"
            ),
            0
        );

        // setsockopt(SO_REUSEADDR = 1) + getsockopt round-trip.
        let opt_va = GUEST_MEM_BASE + 0x100;
        let optlen_va = GUEST_MEM_BASE + 0x110;
        env.mm.write_i32(opt_va, 1);
        expect_ok(
            env.syscall(
                nr_setsockopt,
                [srv, SOL_SOCKET as u64, SO_REUSEADDR as u64, opt_va, 4, 0],
            ),
            "setsockopt(SO_REUSEADDR)",
        );
        env.mm.write_i32(opt_va, 0);
        env.mm.write_u32(optlen_va, 4);
        expect_ok(
            env.syscall(
                nr_getsockopt,
                [
                    srv,
                    SOL_SOCKET as u64,
                    SO_REUSEADDR as u64,
                    opt_va,
                    optlen_va,
                    0,
                ],
            ),
            "getsockopt(SO_REUSEADDR)",
        );
        assert_eq!(env.mm.read_i32(opt_va), 1);
        assert_eq!(env.mm.read_u32(optlen_va), 4);

        // bind(127.0.0.1:0)
        let addr_va = GUEST_MEM_BASE + 0x200;
        let addrlen_va = GUEST_MEM_BASE + 0x280;
        let (bind_wire, bind_len) =
            encode_sockaddr(&LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0), 128);
        env.mm.write_bytes(addr_va, &bind_wire);
        expect_ok(
            env.syscall(nr_bind, [srv, addr_va, u64::from(bind_len), 0, 0, 0]),
            "bind",
        );

        // getsockname with POSIX truncation (buffer len = 4 -> writes 4B, reports full_len = 16).
        let out_addr_va = GUEST_MEM_BASE + 0x300;
        env.mm.write_bytes(out_addr_va, &[0xAA; 32]);
        env.mm.write_u32(addrlen_va, 4);
        expect_ok(
            env.syscall(nr_getsockname, [srv, out_addr_va, addrlen_va, 0, 0, 0]),
            "getsockname truncated",
        );
        assert_eq!(env.mm.read_u32(addrlen_va), 16);
        assert_eq!(env.mm.read_bytes(out_addr_va + 4, 4), vec![0xAA; 4]);

        // Full getsockname -> recover ephemeral port.
        env.mm.write_u32(addrlen_va, 32);
        expect_ok(
            env.syscall(nr_getsockname, [srv, out_addr_va, addrlen_va, 0, 0, 0]),
            "getsockname full",
        );
        let full_len = env.mm.read_u32(addrlen_va) as usize;
        let bound_addr = decode_sockaddr(&env.mm.read_bytes(out_addr_va, full_len)).unwrap();
        let LinuxSockAddr::Inet(bound_ip, port) = bound_addr else {
            panic!("expected AF_INET, got {bound_addr:?}");
        };
        assert_eq!(bound_ip, Ipv4Addr::LOCALHOST);
        assert_ne!(port, 0);

        // listen(srv, 16)
        expect_ok(env.syscall(nr_listen, [srv, 16, 0, 0, 0, 0]), "listen");

        // Non-blocking accept on empty queue -> EAGAIN.
        let fl = expect_ok(
            env.syscall(nr_fcntl, [srv, F_GETFL as u64, 0, 0, 0, 0]),
            "F_GETFL",
        );
        expect_ok(
            env.syscall(
                nr_fcntl,
                [srv, F_SETFL as u64, fl | u64::from(O_NONBLOCK), 0, 0, 0],
            ),
            "F_SETFL(O_NONBLOCK)",
        );
        assert_eq!(
            env.syscall(nr_accept, [srv, 0, 0, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EAGAIN)
        );
        // Clear O_NONBLOCK via ioctl(FIONBIO, &0).
        let ioctl_int_va = GUEST_MEM_BASE + 0x380;
        env.mm.write_i32(ioctl_int_va, 0);
        expect_ok(
            env.syscall(nr_ioctl, [srv, FIONBIO, ioctl_int_va, 0, 0, 0]),
            "ioctl(FIONBIO=0)",
        );
        let fl_after = expect_ok(
            env.syscall(nr_fcntl, [srv, F_GETFL as u64, 0, 0, 0, 0]),
            "F_GETFL after FIONBIO=0",
        );
        assert_eq!(fl_after & u64::from(O_NONBLOCK), 0);

        // Client connects over loopback (synchronous 3-way handshake).
        let cli = expect_ok(
            env.syscall(nr_socket, [AF_INET as u64, SOCK_STREAM as u64, 0, 0, 0, 0]),
            "client socket",
        );
        env.mm.write_i32(opt_va, 1);
        expect_ok(
            env.syscall(
                nr_setsockopt,
                [cli, IPPROTO_TCP as u64, TCP_NODELAY as u64, opt_va, 4, 0],
            ),
            "TCP_NODELAY",
        );
        let (conn_wire, conn_len) =
            encode_sockaddr(&LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, port), 128);
        env.mm.write_bytes(addr_va, &conn_wire);
        expect_ok(
            env.syscall(nr_connect, [cli, addr_va, u64::from(conn_len), 0, 0, 0]),
            "connect loopback",
        );

        // accept4 with SOCK_NONBLOCK | SOCK_CLOEXEC returns peer addr.
        env.mm.write_u32(addrlen_va, 32);
        let acc = expect_ok(
            env.syscall(
                nr_accept4,
                [
                    srv,
                    out_addr_va,
                    addrlen_va,
                    (SOCK_NONBLOCK | SOCK_CLOEXEC) as u64,
                    0,
                    0,
                ],
            ),
            "accept4",
        );
        assert_eq!(
            expect_ok(
                env.syscall(nr_fcntl, [acc, F_GETFD as u64, 0, 0, 0, 0]),
                "acc F_GETFD"
            ),
            u64::from(FD_CLOEXEC)
        );
        assert_ne!(
            expect_ok(
                env.syscall(nr_fcntl, [acc, F_GETFL as u64, 0, 0, 0, 0]),
                "acc F_GETFL"
            ) & u64::from(O_NONBLOCK),
            0
        );

        // getpeername on client matches bound server address.
        env.mm.write_u32(addrlen_va, 32);
        expect_ok(
            env.syscall(nr_getpeername, [cli, out_addr_va, addrlen_va, 0, 0, 0]),
            "getpeername",
        );
        let peer_len = env.mm.read_u32(addrlen_va) as usize;
        assert_eq!(
            decode_sockaddr(&env.mm.read_bytes(out_addr_va, peer_len)).unwrap(),
            LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, port)
        );

        // Client sends via writev (2 iovecs) -> server checks FIONREAD and reads via read(2).
        let buf_a = GUEST_MEM_BASE + 0x400;
        let buf_b = GUEST_MEM_BASE + 0x420;
        let iov_va = GUEST_MEM_BASE + 0x440;
        env.mm.write_bytes(buf_a, b"hello-");
        env.mm.write_bytes(buf_b, b"world!");
        let iov0 = LinuxIovec {
            iov_base: buf_a,
            iov_len: 6,
        };
        let iov1 = LinuxIovec {
            iov_base: buf_b,
            iov_len: 6,
        };
        env.mm.write_bytes(iov_va, &iov0.encode());
        env.mm.write_bytes(iov_va + 16, &iov1.encode());
        assert_eq!(
            expect_ok(env.syscall(nr_writev, [cli, iov_va, 2, 0, 0, 0]), "writev"),
            12
        );

        env.mm.write_i32(ioctl_int_va, -1);
        expect_ok(
            env.syscall(nr_ioctl, [acc, FIONREAD, ioctl_int_va, 0, 0, 0]),
            "ioctl(FIONREAD)",
        );
        assert_eq!(env.mm.read_i32(ioctl_int_va), 12);

        let rx_va = GUEST_MEM_BASE + 0x500;
        assert_eq!(
            expect_ok(env.syscall(nr_read, [acc, rx_va, 64, 0, 0, 0]), "read"),
            12
        );
        assert_eq!(&env.mm.read_bytes(rx_va, 12), b"hello-world!");

        // Server writes reply via write(2), shuts down write half -> client reads reply then EOF.
        let reply_va = GUEST_MEM_BASE + 0x580;
        env.mm.write_bytes(reply_va, b"ack-ok");
        assert_eq!(
            expect_ok(env.syscall(nr_write, [acc, reply_va, 6, 0, 0, 0]), "write"),
            6
        );
        expect_ok(
            env.syscall(nr_shutdown, [acc, SHUT_WR as u64, 0, 0, 0, 0]),
            "shutdown(SHUT_WR)",
        );
        assert_eq!(
            expect_ok(
                env.syscall(nr_recvfrom, [cli, rx_va, 64, 0, 0, 0]),
                "recvfrom"
            ),
            6
        );
        assert_eq!(&env.mm.read_bytes(rx_va, 6), b"ack-ok");
        assert_eq!(
            expect_ok(
                env.syscall(nr_read, [cli, rx_va, 64, 0, 0, 0]),
                "read EOF after SHUT_WR"
            ),
            0
        );

        // SIOCGIF* ioctls via NetSubsystem::socket_ifreq_ioctl (`eth0` & `lo`).
        let ifreq_va = GUEST_MEM_BASE + 0x600;
        let mut ifreq = [0u8; IFREQ_LEN];
        ifreq[0..4].copy_from_slice(b"eth0");
        env.mm.write_bytes(ifreq_va, &ifreq);
        expect_ok(
            env.syscall(nr_ioctl, [cli, SIOCGIFINDEX, ifreq_va, 0, 0, 0]),
            "SIOCGIFINDEX(eth0)",
        );
        assert_eq!(env.mm.read_i32(ifreq_va + 16), ETH0_IFINDEX as i32);

        env.mm.write_bytes(ifreq_va, &ifreq);
        expect_ok(
            env.syscall(nr_ioctl, [cli, SIOCGIFFLAGS, ifreq_va, 0, 0, 0]),
            "SIOCGIFFLAGS(eth0)",
        );
        let flags_u16 = u16::from_le_bytes(env.mm.read_bytes(ifreq_va + 16, 2).try_into().unwrap());
        assert_ne!(u32::from(flags_u16) & IFF_UP, 0);

        env.mm.write_bytes(ifreq_va, &ifreq);
        expect_ok(
            env.syscall(nr_ioctl, [cli, SIOCGIFADDR, ifreq_va, 0, 0, 0]),
            "SIOCGIFADDR(eth0)",
        );
        assert_eq!(
            decode_sockaddr(&env.mm.read_bytes(ifreq_va + 16, 16)).unwrap(),
            LinuxSockAddr::Inet(Ipv4Addr::new(10, 0, 0, 1), 0)
        );

        env.mm.write_bytes(ifreq_va, &ifreq);
        expect_ok(
            env.syscall(nr_ioctl, [cli, SIOCGIFNETMASK, ifreq_va, 0, 0, 0]),
            "SIOCGIFNETMASK(eth0)",
        );
        env.mm.write_bytes(ifreq_va, &ifreq);
        expect_ok(
            env.syscall(nr_ioctl, [cli, SIOCGIFMTU, ifreq_va, 0, 0, 0]),
            "SIOCGIFMTU(eth0)",
        );
        assert_eq!(env.mm.read_i32(ifreq_va + 16), 1500);

        env.mm.write_bytes(ifreq_va, &ifreq);
        expect_ok(
            env.syscall(nr_ioctl, [cli, SIOCGIFHWADDR, ifreq_va, 0, 0, 0]),
            "SIOCGIFHWADDR(eth0)",
        );
        let mut lo_ifreq = [0u8; IFREQ_LEN];
        lo_ifreq[0..2].copy_from_slice(b"lo");
        env.mm.write_bytes(ifreq_va, &lo_ifreq);
        expect_ok(
            env.syscall(nr_ioctl, [cli, SIOCGIFINDEX, ifreq_va, 0, 0, 0]),
            "SIOCGIFINDEX(lo)",
        );
        assert_eq!(env.mm.read_i32(ifreq_va + 16), LO_IFINDEX as i32);

        // openat("/proc/net/tcp") -> read live socket table!
        // Place path right at the end of a page boundary to verify page-safe `read_c_string`!
        let path_bytes = b"/proc/net/tcp\0";
        let page_edge_va = GUEST_MEM_BASE + GUEST_MEM_LEN as u64 - path_bytes.len() as u64;
        env.mm.write_bytes(page_edge_va, path_bytes);
        let proc_fd = expect_ok(
            env.syscall(
                nr_openat,
                [
                    AT_FDCWD as i64 as u64,
                    page_edge_va,
                    u64::from(O_RDONLY),
                    0,
                    0,
                    0,
                ],
            ),
            "openat(/proc/net/tcp)",
        );
        let proc_buf_va = GUEST_MEM_BASE + 0x1000;
        let proc_n = expect_ok(
            env.syscall(nr_read, [proc_fd, proc_buf_va, 4096, 0, 0, 0]),
            "read(/proc/net/tcp)",
        ) as usize;
        let proc_txt = String::from_utf8(env.mm.read_bytes(proc_buf_va, proc_n)).unwrap();
        assert!(
            proc_txt.contains("sl  local_address"),
            "unexpected /proc/net/tcp:\n{proc_txt}"
        );
        assert!(
            proc_txt.contains(&format!("0100007F:{port:04X}")),
            "expected listening loopback socket in /proc/net/tcp:\n{proc_txt}"
        );
        expect_ok(
            env.syscall(nr_close, [proc_fd, 0, 0, 0, 0, 0]),
            "close proc_fd",
        );

        // Relative openat(dirfd, "tcp", O_RDONLY) via directory FD!
        let dir_path_va = GUEST_MEM_BASE + 0x700;
        let rel_path_va = GUEST_MEM_BASE + 0x720;
        env.mm.write_bytes(dir_path_va, b"/proc/net\0");
        env.mm.write_bytes(rel_path_va, b"tcp\0");
        let dir_fd = expect_ok(
            env.syscall(
                nr_openat,
                [
                    AT_FDCWD as i64 as u64,
                    dir_path_va,
                    u64::from(O_RDONLY),
                    0,
                    0,
                    0,
                ],
            ),
            "openat(/proc/net)",
        );
        let rel_fd = expect_ok(
            env.syscall(
                nr_openat,
                [dir_fd, rel_path_va, u64::from(O_RDONLY), 0, 0, 0],
            ),
            "openat(dirfd, tcp)",
        );
        let rel_n = expect_ok(
            env.syscall(nr_read, [rel_fd, proc_buf_va, 4096, 0, 0, 0]),
            "read rel /proc/net/tcp",
        ) as usize;
        assert!(rel_n > 0);
        expect_ok(env.syscall(nr_close, [rel_fd, 0, 0, 0, 0, 0]), "close rel");
        expect_ok(env.syscall(nr_close, [dir_fd, 0, 0, 0, 0, 0]), "close dir");

        // fcntl(F_DUPFD) & fcntl(F_DUPFD_CLOEXEC)
        let dup1 = expect_ok(
            env.syscall(nr_fcntl, [cli, F_DUPFD as u64, 10, 0, 0, 0]),
            "F_DUPFD(10)",
        );
        assert!(dup1 >= 10);
        assert_eq!(
            expect_ok(
                env.syscall(nr_fcntl, [dup1, F_GETFD as u64, 0, 0, 0, 0]),
                "dup1 F_GETFD"
            ),
            0
        );
        let dup2 = expect_ok(
            env.syscall(nr_fcntl, [cli, F_DUPFD_CLOEXEC as u64, 20, 0, 0, 0]),
            "F_DUPFD_CLOEXEC(20)",
        );
        assert!(dup2 >= 20);
        assert_eq!(
            expect_ok(
                env.syscall(nr_fcntl, [dup2, F_GETFD as u64, 0, 0, 0, 0]),
                "dup2 F_GETFD"
            ),
            u64::from(FD_CLOEXEC)
        );
        for fd in [dup1, dup2, cli, acc, srv] {
            expect_ok(env.syscall(nr_close, [fd, 0, 0, 0, 0, 0]), "close");
        }

        // --- UDP IPv6 sendto / recvfrom with MSG_DONTWAIT ---
        let udp_rx = expect_ok(
            env.syscall(nr_socket, [AF_INET6 as u64, SOCK_DGRAM as u64, 0, 0, 0, 0]),
            "udp6 rx",
        );
        let udp_tx = expect_ok(
            env.syscall(nr_socket, [AF_INET6 as u64, SOCK_DGRAM as u64, 0, 0, 0, 0]),
            "udp6 tx",
        );
        let (u6_wire, u6_len) =
            encode_sockaddr(&LinuxSockAddr::Inet6(Ipv6Addr::LOCALHOST, 0, 0, 0), 128);
        env.mm.write_bytes(addr_va, &u6_wire);
        expect_ok(
            env.syscall(nr_bind, [udp_rx, addr_va, u64::from(u6_len), 0, 0, 0]),
            "bind udp6",
        );
        env.mm.write_u32(addrlen_va, 64);
        expect_ok(
            env.syscall(nr_getsockname, [udp_rx, out_addr_va, addrlen_va, 0, 0, 0]),
            "getsockname udp6",
        );
        let u6_bound_len = env.mm.read_u32(addrlen_va) as usize;
        let LinuxSockAddr::Inet6(_, udp_port, _, _) =
            decode_sockaddr(&env.mm.read_bytes(out_addr_va, u6_bound_len)).unwrap()
        else {
            panic!("expected AF_INET6");
        };

        // Empty non-blocking recvfrom via MSG_DONTWAIT -> EAGAIN.
        assert_eq!(
            env.syscall(
                nr_recvfrom,
                [
                    udp_rx,
                    rx_va,
                    64,
                    u64::from(MsgFlags::DONTWAIT.bits()),
                    0,
                    0
                ],
            ),
            SyscallOutcome::Error(Errno::EAGAIN)
        );

        let (dst6_wire, dst6_len) = encode_sockaddr(
            &LinuxSockAddr::Inet6(Ipv6Addr::LOCALHOST, udp_port, 0, 0),
            128,
        );
        env.mm.write_bytes(addr_va, &dst6_wire);
        env.mm.write_bytes(buf_a, b"udp6-dgram");
        assert_eq!(
            expect_ok(
                env.syscall(
                    nr_sendto,
                    [udp_tx, buf_a, 10, 0, addr_va, u64::from(dst6_len)],
                ),
                "sendto udp6"
            ),
            10
        );
        env.mm.write_u32(addrlen_va, 64);
        assert_eq!(
            expect_ok(
                env.syscall(nr_recvfrom, [udp_rx, rx_va, 64, 0, out_addr_va, addrlen_va]),
                "recvfrom udp6"
            ),
            10
        );
        assert_eq!(&env.mm.read_bytes(rx_va, 10), b"udp6-dgram");
        let src_len = env.mm.read_u32(addrlen_va) as usize;
        assert!(matches!(
            decode_sockaddr(&env.mm.read_bytes(out_addr_va, src_len)).unwrap(),
            LinuxSockAddr::Inet6(ip, p, 0, 0) if ip == Ipv6Addr::LOCALHOST && p != 0
        ));

        expect_ok(
            env.syscall(nr_close, [udp_rx, 0, 0, 0, 0, 0]),
            "close udp_rx",
        );
        expect_ok(
            env.syscall(nr_close, [udp_tx, 0, 0, 0, 0, 0]),
            "close udp_tx",
        );

        env.teardown();
    }
}

// ============================================================================
// 3. AF_UNIX socketpair + sendmsg/recvmsg + SCM_RIGHTS + SCM_CREDENTIALS
// ============================================================================

#[test]
fn snapshot_refuses_queued_pipe_until_last_close_collects_socket_cycle() {
    use rvisor_kernel_fs::{FileKind, VfsSnapshot, VfsSnapshotError};
    use rvisor_kernel_net::vfs_seam::SendMsgControl;

    let env = SocketTestEnv::new(ArchKind::X86_64, 1);
    let (r, _) = env.vfs.create_pipe(&env.thread, &env.fds, 0).unwrap();
    let (fd, pipe) = env.fds.list_open_fds()[0];
    assert_eq!(fd, r);
    let (tx, rx) = env
        .net
        .socketpair(
            &env.vfs,
            &env.thread,
            &env.fds,
            AF_UNIX as i32,
            SOCK_DGRAM,
            0,
        )
        .unwrap();
    assert_eq!(
        env.net.sendmsg(
            &env.vfs,
            &env.thread,
            &env.fds,
            tx,
            b"x",
            None,
            &SendMsgControl {
                rights_fds: vec![rx as i32, r as i32],
                ..Default::default()
            },
            MsgFlags::EMPTY,
            PeerCredentials::new(1, 0, 0),
        ),
        Ok(1)
    );
    env.vfs.close(&env.thread, &env.fds, tx).unwrap();
    let inflight = || {
        env.vfs
            .file_table()
            .pin_counts(&env.thread.pin(), pipe)
            .unwrap()
            .inflight_count
    };
    let capture =
        || VfsSnapshot::capture(&env.vfs, &env.thread, &[(1, env.fs_ctx)], &[(1, &env.fds)]);
    assert_eq!(inflight(), 1);
    assert_eq!(
        capture().unwrap_err(),
        VfsSnapshotError::UnsupportedFileKind {
            kind: FileKind::PIPE,
            fd: Some(r),
            detail: "open file description is in flight via SCM_RIGHTS".into(),
        }
    );
    env.vfs.close(&env.thread, &env.fds, rx).unwrap();
    assert_eq!(inflight(), 0);
    assert_eq!(capture().unwrap().pipes.len(), 1);
    env.teardown();
}

#[test]
fn unix_socketpair_sendmsg_recvmsg_scm_rights_and_credentials() {
    let mut env = SocketTestEnv::new(ArchKind::X86_64, 210);

    let sv_va = GUEST_MEM_BASE + 0x100;
    expect_ok(
        env.syscall(
            x86_sys::SYS_SOCKETPAIR as usize,
            [AF_UNIX as u64, SOCK_STREAM as u64, 0, sv_va, 0, 0],
        ),
        "socketpair",
    );
    let ux_a = env.mm.read_i32(sv_va) as u64;
    let ux_b = env.mm.read_i32(sv_va + 4) as u64;
    assert_ne!(ux_a, ux_b);

    // Enable SO_PASSCRED on receiver and verify SO_PEERCRED reports calling PID.
    let opt_va = GUEST_MEM_BASE + 0x140;
    let optlen_va = GUEST_MEM_BASE + 0x160;
    env.mm.write_i32(opt_va, 1);
    expect_ok(
        env.syscall(
            x86_sys::SYS_SETSOCKOPT as usize,
            [ux_b, SOL_SOCKET as u64, SO_PASSCRED as u64, opt_va, 4, 0],
        ),
        "SO_PASSCRED",
    );
    env.mm
        .write_u32(optlen_va, PeerCredentials::WIRE_LEN as u32);
    expect_ok(
        env.syscall(
            x86_sys::SYS_GETSOCKOPT as usize,
            [
                ux_b,
                SOL_SOCKET as u64,
                SO_PEERCRED as u64,
                opt_va,
                optlen_va,
                0,
            ],
        ),
        "SO_PEERCRED",
    );
    let peer_creds =
        PeerCredentials::from_le_bytes(&env.mm.read_bytes(opt_va, PeerCredentials::WIRE_LEN))
            .unwrap();
    assert_eq!(peer_creds.pid, 1);

    // Create a file via x86-64 `open("/passed.txt", O_RDWR|O_CREAT, 0644)` and write data to it.
    let path_va = GUEST_MEM_BASE + 0x180;
    env.mm.write_bytes(path_va, b"/passed.txt\0");
    let file_fd = expect_ok(
        env.syscall(
            x86_sys::SYS_OPEN as usize,
            [path_va, u64::from(O_RDWR | O_CREAT), 0o644, 0, 0, 0],
        ),
        "open(/passed.txt)",
    );
    let fdata_va = GUEST_MEM_BASE + 0x1a0;
    env.mm.write_bytes(fdata_va, b"secret-fd-data");
    assert_eq!(
        expect_ok(
            env.syscall(
                x86_sys::SYS_WRITE as usize,
                [file_fd, fdata_va, 14, 0, 0, 0]
            ),
            "write file"
        ),
        14
    );

    // Send 2-iovec payload + SCM_RIGHTS([file_fd]) via sendmsg!
    let p0_va = GUEST_MEM_BASE + 0x200;
    let p1_va = GUEST_MEM_BASE + 0x220;
    let iov_va = GUEST_MEM_BASE + 0x240;
    let ctrl_va = GUEST_MEM_BASE + 0x300;
    let mh_va = GUEST_MEM_BASE + 0x400;
    env.mm.write_bytes(p0_va, b"pass-");
    env.mm.write_bytes(p1_va, b"fd!");
    env.mm.write_bytes(
        iov_va,
        &LinuxIovec {
            iov_base: p0_va,
            iov_len: 5,
        }
        .encode(),
    );
    env.mm.write_bytes(
        iov_va + 16,
        &LinuxIovec {
            iov_base: p1_va,
            iov_len: 3,
        }
        .encode(),
    );
    let (ctrl_bytes, trunc) = encode_cmsgs(&[LinuxCmsg::Rights(vec![file_fd as i32])], 128);
    assert!(!trunc);
    env.mm.write_bytes(ctrl_va, &ctrl_bytes);
    let send_mh = LinuxMsgHdr {
        msg_name: 0,
        msg_namelen: 0,
        msg_iov: iov_va,
        msg_iovlen: 2,
        msg_control: ctrl_va,
        msg_controllen: ctrl_bytes.len() as u64,
        msg_flags: 0,
    };
    env.mm.write_bytes(mh_va, &send_mh.encode());
    assert_eq!(
        expect_ok(
            env.syscall(x86_sys::SYS_SENDMSG as usize, [ux_a, mh_va, 0, 0, 0, 0]),
            "sendmsg"
        ),
        8
    );

    // Close sender's copy of file_fd while it is still in flight!
    expect_ok(
        env.syscall(x86_sys::SYS_CLOSE as usize, [file_fd, 0, 0, 0, 0, 0]),
        "close sender file_fd",
    );

    // Receiver calls recvmsg with MSG_CMSG_CLOEXEC and scatter iovecs.
    let r0_va = GUEST_MEM_BASE + 0x500;
    let r1_va = GUEST_MEM_BASE + 0x520;
    let riov_va = GUEST_MEM_BASE + 0x540;
    let rctrl_va = GUEST_MEM_BASE + 0x600;
    let rmh_va = GUEST_MEM_BASE + 0x700;
    env.mm.write_bytes(
        riov_va,
        &LinuxIovec {
            iov_base: r0_va,
            iov_len: 4,
        }
        .encode(),
    );
    env.mm.write_bytes(
        riov_va + 16,
        &LinuxIovec {
            iov_base: r1_va,
            iov_len: 8,
        }
        .encode(),
    );
    let recv_mh = LinuxMsgHdr {
        msg_name: 0,
        msg_namelen: 0,
        msg_iov: riov_va,
        msg_iovlen: 2,
        msg_control: rctrl_va,
        msg_controllen: 128,
        msg_flags: 0,
    };
    env.mm.write_bytes(rmh_va, &recv_mh.encode());
    assert_eq!(
        expect_ok(
            env.syscall(
                x86_sys::SYS_RECVMSG as usize,
                [
                    ux_b,
                    rmh_va,
                    u64::from(MsgFlags::CMSG_CLOEXEC.bits()),
                    0,
                    0,
                    0,
                ],
            ),
            "recvmsg"
        ),
        8
    );
    assert_eq!(&env.mm.read_bytes(r0_va, 4), b"pass");
    assert_eq!(&env.mm.read_bytes(r1_va, 4), b"-fd!");

    let out_mh = LinuxMsgHdr::decode(&env.mm.read_bytes(rmh_va, LinuxMsgHdr::WIRE_LEN)).unwrap();
    assert_eq!(out_mh.msg_flags & MsgFlags::CTRUNC.bits(), 0);
    let cmsgs = decode_cmsgs(&env.mm.read_bytes(rctrl_va, out_mh.msg_controllen as usize)).unwrap();
    let mut got_creds = None;
    let mut got_fds = Vec::new();
    for c in cmsgs {
        match c {
            LinuxCmsg::Credentials(cr) => got_creds = Some(cr),
            LinuxCmsg::Rights(fds) => got_fds.extend(fds),
            _ => {}
        }
    }
    assert_eq!(got_creds, Some(PeerCredentials::new(1, 0, 0)));
    assert_eq!(got_fds.len(), 1);
    let recv_fd = got_fds[0] as u64;
    // MSG_CMSG_CLOEXEC set FD_CLOEXEC on the received FD!
    assert_eq!(
        expect_ok(
            env.syscall(
                x86_sys::SYS_FCNTL as usize,
                [recv_fd, F_GETFD as u64, 0, 0, 0, 0]
            ),
            "recv_fd F_GETFD"
        ),
        u64::from(FD_CLOEXEC)
    );

    expect_ok(
        env.syscall(x86_sys::SYS_CLOSE as usize, [recv_fd, 0, 0, 0, 0, 0]),
        "close recv_fd",
    );
    expect_ok(
        env.syscall(x86_sys::SYS_CLOSE as usize, [ux_a, 0, 0, 0, 0, 0]),
        "close ux_a",
    );
    expect_ok(
        env.syscall(x86_sys::SYS_CLOSE as usize, [ux_b, 0, 0, 0, 0, 0]),
        "close ux_b",
    );
    env.teardown();
}

// ============================================================================
// 4. Dual-arch EpollEvent layout (16B aligned arm64 vs 12B packed x86-64) + poll/ppoll
// ============================================================================

#[test]
fn epoll_wire_layout_16b_arm64_vs_12b_packed_x86_64_and_poll_ppoll() {
    // --- Part A: arm64 16-byte aligned struct epoll_event ---
    {
        let mut env = SocketTestEnv::new(ArchKind::Arm64, 220);
        let sv_va = GUEST_MEM_BASE + 0x100;
        expect_ok(
            env.syscall(
                ARM64_SOCKETPAIR,
                [AF_UNIX as u64, SOCK_STREAM as u64, 0, sv_va, 0, 0],
            ),
            "arm64 socketpair 1",
        );
        let a1 = env.mm.read_i32(sv_va) as u64;
        let b1 = env.mm.read_i32(sv_va + 4) as u64;
        expect_ok(
            env.syscall(
                ARM64_SOCKETPAIR,
                [AF_UNIX as u64, SOCK_STREAM as u64, 0, sv_va, 0, 0],
            ),
            "arm64 socketpair 2",
        );
        let a2 = env.mm.read_i32(sv_va) as u64;
        let b2 = env.mm.read_i32(sv_va + 4) as u64;

        let epfd = expect_ok(
            env.syscall(
                arm64_sys::SYS_EPOLL_CREATE1 as usize,
                [u64::from(EPOLL_CLOEXEC), 0, 0, 0, 0, 0],
            ),
            "arm64 epoll_create1",
        );

        let ev_in_va = GUEST_MEM_BASE + 0x200;
        let arm_ev1 = rvisor_kernel_abi::arm64::EpollEvent::new(EPOLLIN, 0x1122_3344_5566_7788);
        assert_eq!(rvisor_kernel_abi::arm64::EpollEvent::SIZE, 16);
        env.mm.write_bytes(ev_in_va, &arm_ev1.to_le_bytes());
        expect_ok(
            env.syscall(
                arm64_sys::SYS_EPOLL_CTL as usize,
                [epfd, EPOLL_CTL_ADD as u64, b1, ev_in_va, 0, 0],
            ),
            "arm64 epoll_ctl ADD b1",
        );
        let arm_ev2 = rvisor_kernel_abi::arm64::EpollEvent::new(EPOLLIN, 0xAABB_CCDD_EEFF_0011);
        env.mm.write_bytes(ev_in_va, &arm_ev2.to_le_bytes());
        expect_ok(
            env.syscall(
                arm64_sys::SYS_EPOLL_CTL as usize,
                [epfd, EPOLL_CTL_ADD as u64, b2, ev_in_va, 0, 0],
            ),
            "arm64 epoll_ctl ADD b2",
        );

        // Write to both peers so 2 events return simultaneously.
        let msg_va = GUEST_MEM_BASE + 0x300;
        env.mm.write_bytes(msg_va, b"X");
        expect_ok(
            env.syscall(arm64_sys::SYS_WRITE as usize, [a1, msg_va, 1, 0, 0, 0]),
            "write a1",
        );
        expect_ok(
            env.syscall(arm64_sys::SYS_WRITE as usize, [a2, msg_va, 1, 0, 0, 0]),
            "write a2",
        );

        let ev_out_va = GUEST_MEM_BASE + 0x400;
        env.mm.write_bytes(ev_out_va, &[0xCC; 64]);
        let n = expect_ok(
            env.syscall(
                arm64_sys::SYS_EPOLL_PWAIT as usize,
                [epfd, ev_out_va, 4, 0, 0, 8],
            ),
            "arm64 epoll_pwait",
        );
        assert_eq!(n, 2);

        // Verify 16-byte stride (events at [0..4], zero pad at [4..8], data at [8..16]).
        let raw0: [u8; 16] = env.mm.read_bytes(ev_out_va, 16).try_into().unwrap();
        let raw1: [u8; 16] = env.mm.read_bytes(ev_out_va + 16, 16).try_into().unwrap();
        assert_eq!(&raw0[4..8], &[0, 0, 0, 0]);
        assert_eq!(&raw1[4..8], &[0, 0, 0, 0]);
        let decoded0 = rvisor_kernel_abi::arm64::EpollEvent::from_le_bytes(raw0);
        let decoded1 = rvisor_kernel_abi::arm64::EpollEvent::from_le_bytes(raw1);
        assert_ne!(decoded0.events() & EPOLLIN, 0);
        assert_ne!(decoded1.events() & EPOLLIN, 0);
        let mut datas = [decoded0.data(), decoded1.data()];
        datas.sort_unstable();
        assert_eq!(datas, [0x1122_3344_5566_7788, 0xAABB_CCDD_EEFF_0011]);

        // Exercise EPOLL_CTL_MOD and EPOLL_CTL_DEL.
        let mod_ev = rvisor_kernel_abi::arm64::EpollEvent::new(EPOLLIN | EPOLLOUT, 0x9999);
        env.mm.write_bytes(ev_in_va, &mod_ev.to_le_bytes());
        expect_ok(
            env.syscall(
                arm64_sys::SYS_EPOLL_CTL as usize,
                [epfd, EPOLL_CTL_MOD as u64, b1, ev_in_va, 0, 0],
            ),
            "arm64 epoll_ctl MOD",
        );
        expect_ok(
            env.syscall(
                arm64_sys::SYS_EPOLL_CTL as usize,
                [epfd, EPOLL_CTL_DEL as u64, b2, 0, 0, 0],
            ),
            "arm64 epoll_ctl DEL",
        );

        // Exercise arm64 `ppoll` with zero timespec.
        let pfd_va = GUEST_MEM_BASE + 0x500;
        let ts_va = GUEST_MEM_BASE + 0x540;
        let mut pfds = [0u8; 16];
        pfds[0..4].copy_from_slice(&(b1 as i32).to_le_bytes());
        pfds[4..6].copy_from_slice(&(EPOLLIN as u16).to_le_bytes());
        pfds[8..12].copy_from_slice(&(a1 as i32).to_le_bytes());
        pfds[12..14].copy_from_slice(&(EPOLLOUT as u16).to_le_bytes());
        env.mm.write_bytes(pfd_va, &pfds);
        let zero_ts = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        env.mm.write_bytes(ts_va, &zero_ts.tv_sec.to_le_bytes());
        env.mm
            .write_bytes(ts_va + 8, &zero_ts.tv_nsec.to_le_bytes());
        assert_eq!(
            expect_ok(
                env.syscall(arm64_sys::SYS_PPOLL as usize, [pfd_va, 2, ts_va, 0, 8, 0]),
                "arm64 ppoll"
            ),
            2
        );
        let out_pfds = env.mm.read_bytes(pfd_va, 16);
        let rev0 = u16::from_le_bytes([out_pfds[6], out_pfds[7]]);
        let rev1 = u16::from_le_bytes([out_pfds[14], out_pfds[15]]);
        assert_ne!(rev0 & EPOLLIN as u16, 0);
        assert_ne!(rev1 & EPOLLOUT as u16, 0);

        env.teardown();
    }

    // --- Part B: x86-64 12-byte PACKED struct epoll_event + epoll_wait + poll ---
    {
        let mut env = SocketTestEnv::new(ArchKind::X86_64, 221);
        let sv_va = GUEST_MEM_BASE + 0x100;
        expect_ok(
            env.syscall(
                x86_sys::SYS_SOCKETPAIR as usize,
                [AF_UNIX as u64, SOCK_STREAM as u64, 0, sv_va, 0, 0],
            ),
            "x86 socketpair 1",
        );
        let a1 = env.mm.read_i32(sv_va) as u64;
        let b1 = env.mm.read_i32(sv_va + 4) as u64;
        expect_ok(
            env.syscall(
                x86_sys::SYS_SOCKETPAIR as usize,
                [AF_UNIX as u64, SOCK_STREAM as u64, 0, sv_va, 0, 0],
            ),
            "x86 socketpair 2",
        );
        let a2 = env.mm.read_i32(sv_va) as u64;
        let b2 = env.mm.read_i32(sv_va + 4) as u64;

        let epfd = expect_ok(
            env.syscall(
                x86_sys::SYS_EPOLL_CREATE1 as usize,
                [u64::from(EPOLL_CLOEXEC), 0, 0, 0, 0, 0],
            ),
            "x86 epoll_create1",
        );

        let ev_in_va = GUEST_MEM_BASE + 0x200;
        assert_eq!(rvisor_kernel_abi::x86_64::EpollEvent::SIZE, 12);
        let x86_ev1 = rvisor_kernel_abi::x86_64::EpollEvent::new(EPOLLIN, 0x0102_0304_0506_0708);
        env.mm.write_bytes(ev_in_va, &x86_ev1.to_le_bytes());
        expect_ok(
            env.syscall(
                x86_sys::SYS_EPOLL_CTL as usize,
                [epfd, EPOLL_CTL_ADD as u64, b1, ev_in_va, 0, 0],
            ),
            "x86 epoll_ctl ADD b1",
        );
        let x86_ev2 = rvisor_kernel_abi::x86_64::EpollEvent::new(EPOLLIN, 0xDEAD_BEEF_CAFE_BABE);
        env.mm.write_bytes(ev_in_va, &x86_ev2.to_le_bytes());
        expect_ok(
            env.syscall(
                x86_sys::SYS_EPOLL_CTL as usize,
                [epfd, EPOLL_CTL_ADD as u64, b2, ev_in_va, 0, 0],
            ),
            "x86 epoll_ctl ADD b2",
        );

        let msg_va = GUEST_MEM_BASE + 0x300;
        env.mm.write_bytes(msg_va, b"Y");
        expect_ok(
            env.syscall(x86_sys::SYS_WRITE as usize, [a1, msg_va, 1, 0, 0, 0]),
            "x86 write a1",
        );
        expect_ok(
            env.syscall(x86_sys::SYS_WRITE as usize, [a2, msg_va, 1, 0, 0, 0]),
            "x86 write a2",
        );

        let ev_out_va = GUEST_MEM_BASE + 0x400;
        env.mm.write_bytes(ev_out_va, &[0xDD; 48]);
        let n = expect_ok(
            env.syscall(
                x86_sys::SYS_EPOLL_WAIT as usize,
                [epfd, ev_out_va, 4, 0, 0, 0],
            ),
            "x86 epoll_wait",
        );
        assert_eq!(n, 2);

        // Verify exact 12-byte packed stride (event 0 at 0..12, event 1 at 12..24, bytes 24..32 untouched!).
        let raw0: [u8; 12] = env.mm.read_bytes(ev_out_va, 12).try_into().unwrap();
        let raw1: [u8; 12] = env.mm.read_bytes(ev_out_va + 12, 12).try_into().unwrap();
        assert_eq!(env.mm.read_bytes(ev_out_va + 24, 8), vec![0xDD; 8]);
        let decoded0 = rvisor_kernel_abi::x86_64::EpollEvent::from_le_bytes(raw0);
        let decoded1 = rvisor_kernel_abi::x86_64::EpollEvent::from_le_bytes(raw1);
        assert_ne!(decoded0.events() & EPOLLIN, 0);
        assert_ne!(decoded1.events() & EPOLLIN, 0);
        let mut datas = [decoded0.data(), decoded1.data()];
        datas.sort_unstable();
        assert_eq!(datas, [0x0102_0304_0506_0708, 0xDEAD_BEEF_CAFE_BABE]);

        // Exercise x86-64 `poll`.
        let pfd_va = GUEST_MEM_BASE + 0x500;
        let mut pfd = [0u8; 8];
        pfd[0..4].copy_from_slice(&(b1 as i32).to_le_bytes());
        pfd[4..6].copy_from_slice(&(EPOLLIN as u16).to_le_bytes());
        env.mm.write_bytes(pfd_va, &pfd);
        assert_eq!(
            expect_ok(
                env.syscall(x86_sys::SYS_POLL as usize, [pfd_va, 1, 0, 0, 0, 0]),
                "x86 poll"
            ),
            1
        );
        let out_pfd = env.mm.read_bytes(pfd_va, 8);
        assert_ne!(
            u16::from_le_bytes([out_pfd[6], out_pfd[7]]) & EPOLLIN as u16,
            0
        );

        // Verify epoll_pwait validates sigsetsize == 8 and restores blocked_mask after return.
        let sigmask_va = GUEST_MEM_BASE + 0x580;
        let orig_mask = env.tasks.blocked_mask(env.owner.as_ref().unwrap());
        env.mm
            .write_bytes(sigmask_va, &0x0000_0000_0000_4000u64.to_le_bytes());
        assert_eq!(
            env.syscall(
                x86_sys::SYS_EPOLL_PWAIT as usize,
                [epfd, ev_out_va, 4, 0, sigmask_va, 4],
            ),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            expect_ok(
                env.syscall(
                    x86_sys::SYS_EPOLL_PWAIT as usize,
                    [epfd, ev_out_va, 4, 0, sigmask_va, 8],
                ),
                "x86 epoll_pwait with sigmask"
            ),
            2
        );
        assert_eq!(
            env.tasks.blocked_mask(env.owner.as_ref().unwrap()),
            orig_mask,
            "epoll_pwait must restore task blocked_mask on normal return"
        );

        env.teardown();
    }
}

// ============================================================================
// 5. Blocking wait_for_fd_readiness: wakeup on RX, signal interrupt, and
//    blocking external TCP connect() (both success and RST -> ECONNREFUSED)
// ============================================================================

#[test]
fn blocking_recv_wakeup_signal_interrupt_and_external_connect_completion() {
    // --- 5a. Blocking recvfrom wakes on background write & signal interruption ---
    {
        let mut env = SocketTestEnv::new(ArchKind::X86_64, 230);
        let sv_va = GUEST_MEM_BASE + 0x100;
        expect_ok(
            env.syscall(
                x86_sys::SYS_SOCKETPAIR as usize,
                [AF_UNIX as u64, SOCK_STREAM as u64, 0, sv_va, 0, 0],
            ),
            "socketpair",
        );
        let ux_a = env.mm.read_i32(sv_va) as u32;
        let ux_b = env.mm.read_i32(sv_va + 4) as u64;

        let vfs_bg = Arc::clone(&env.vfs);
        let fds_bg = Arc::clone(&env.fds);
        let tasks_bg = Arc::clone(&env.tasks);
        let task_h = env.task_handle;
        let writer = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !tasks_bg.waiters().is_in_interruptible_wait(task_h) {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for reader to block"
                );
                thread::sleep(Duration::from_millis(1));
            }
            let bg_thread = vfs_bg.quiescence().register();
            vfs_bg
                .write(&bg_thread, &fds_bg, ux_a, b"woken-data")
                .expect("bg write");
        });

        let rx_va = GUEST_MEM_BASE + 0x200;
        let n = expect_ok(
            env.syscall(x86_sys::SYS_RECVFROM as usize, [ux_b, rx_va, 64, 0, 0, 0]),
            "blocking recvfrom",
        );
        writer.join().expect("join writer");
        assert_eq!(n, 10);
        assert_eq!(&env.mm.read_bytes(rx_va, 10), b"woken-data");

        // Now interrupt a blocking recvfrom with SIGTERM -> RestartKind::Sys!
        let tasks_sig = Arc::clone(&env.tasks);
        let tg = env.thread_group;
        let signaler = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !tasks_sig.waiters().is_in_interruptible_wait(task_h) {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for reader to block"
                );
                thread::sleep(Duration::from_millis(1));
            }
            let sig_thread = tasks_sig.quiescence().register();
            tasks_sig
                .queue_group_signal(tg, SIGTERM, SigInfo::default(), &sig_thread)
                .expect("queue SIGTERM");
        });

        let outcome = env.syscall(x86_sys::SYS_RECVFROM as usize, [ux_b, rx_va, 64, 0, 0, 0]);
        signaler.join().expect("join signaler");
        assert_eq!(outcome, SyscallOutcome::Restart(RestartKind::Sys));

        env.teardown();
    }

    // --- 5b. Blocking external TCP connect(): SYN -> SYN|ACK -> ACK -> SO_ERROR == 0,
    //         and refused port -> RST -> ECONNREFUSED! ---
    {
        let mut env = SocketTestEnv::new(ArchKind::X86_64, 231);

        // External peer NetStack at 10.0.0.2 with a TCP listener on port 9091.
        let peer_id = SandboxNetworkIdentity::new(
            JobId::new(1, 232),
            DEFAULT_PRIVATE_PREFIX,
            DEFAULT_CONTROL_PREFIX,
            Ipv4Addr::new(10, 0, 0, 2),
            SandboxEpoch(1),
        );
        let peer_stack = Arc::new(NetStack::new(peer_id, 4, TcpConfig::default()));
        let peer_listener = peer_stack.tcp_socket(AF_INET).unwrap();
        peer_stack
            .tcp_bind(
                peer_listener,
                SocketAddr::new(IpAddrBytes::v4(10, 0, 0, 2), 9091),
            )
            .unwrap();
        peer_stack.tcp_listen(peer_listener, 16).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let guest_net_bg = Arc::clone(&env.net);
        let peer_bg = Arc::clone(&peer_stack);
        let pump = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut g_tx = VecTxSink::new();
            let mut p_tx = VecTxSink::new();
            while !stop_bg.load(Ordering::Acquire) && Instant::now() < deadline {
                let now_us = guest_net_bg.now_us();
                g_tx.clear();
                guest_net_bg.drain_nic_tx(&mut g_tx);
                if !g_tx.is_empty() {
                    let batch: Vec<_> = g_tx
                        .frames
                        .iter()
                        .map(|f| (f.meta, f.bytes.as_slice()))
                        .collect();
                    let _ = peer_bg.process_rx_batch(&batch, now_us);
                }
                p_tx.clear();
                let _ = peer_bg.drain_tx_batch(&mut p_tx, now_us);
                if !p_tx.is_empty() {
                    let batch: Vec<_> = p_tx
                        .frames
                        .iter()
                        .map(|f| (f.meta, f.bytes.as_slice()))
                        .collect();
                    guest_net_bg.process_nic_rx(&batch);
                }
                if g_tx.is_empty() && p_tx.is_empty() {
                    thread::sleep(Duration::from_millis(1));
                }
            }
        });

        // Blocking connect to 10.0.0.2:9091 succeeds via wait_for_fd_readiness + SO_ERROR!
        let cli_ok = expect_ok(
            env.syscall(
                x86_sys::SYS_SOCKET as usize,
                [AF_INET as u64, SOCK_STREAM as u64, 0, 0, 0, 0],
            ),
            "cli_ok socket",
        );
        let addr_va = GUEST_MEM_BASE + 0x100;
        let (ok_wire, ok_len) =
            encode_sockaddr(&LinuxSockAddr::Inet(Ipv4Addr::new(10, 0, 0, 2), 9091), 128);
        env.mm.write_bytes(addr_va, &ok_wire);
        expect_ok(
            env.syscall(
                x86_sys::SYS_CONNECT as usize,
                [cli_ok, addr_va, u64::from(ok_len), 0, 0, 0],
            ),
            "blocking external connect",
        );

        // Verify peer accepted the connection.
        let accept_deadline = Instant::now() + Duration::from_secs(2);
        let mut accepted: Option<TcpSocketId> = None;
        while Instant::now() < accept_deadline {
            if let Ok((c, _)) = peer_stack.tcp_accept(peer_listener) {
                accepted = Some(c);
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert!(
            accepted.is_some(),
            "peer NetStack must accept external TCP connection"
        );

        // Blocking connect to closed port 9099 receives peer RST -> returns ECONNREFUSED!
        let cli_rst = expect_ok(
            env.syscall(
                x86_sys::SYS_SOCKET as usize,
                [AF_INET as u64, SOCK_STREAM as u64, 0, 0, 0, 0],
            ),
            "cli_rst socket",
        );
        let (rst_wire, rst_len) =
            encode_sockaddr(&LinuxSockAddr::Inet(Ipv4Addr::new(10, 0, 0, 2), 9099), 128);
        env.mm.write_bytes(addr_va, &rst_wire);
        assert_eq!(
            env.syscall(
                x86_sys::SYS_CONNECT as usize,
                [cli_rst, addr_va, u64::from(rst_len), 0, 0, 0],
            ),
            SyscallOutcome::Error(net_errno::ECONNREFUSED)
        );

        stop.store(true, Ordering::Release);
        pump.join().expect("join pump");
        env.teardown();
    }
}

// ============================================================================
// 6. PR #183 review regression tests:
//    - Critical: half-closed / noisy-readiness blocking send/write NEVER spins
//      and yields immediately to signal & transparent STW
//    - High: blocking connect(2) survives transparent STW (no EALREADY/EISCONN)
//      and returns EINTR on signal
//    - Medium #1: openat(dev_fd, "tty", ...) propagates controlling TTY
//    - Medium #2: EPIPE queues SIGPIPE on write/writev/sendto/sendmsg unless
//      MSG_NOSIGNAL is set
//    - Medium #3: transparent STW preserves relative deadlines on epoll_pwait,
//      epoll_wait, ppoll, and poll
//    - Low: sendto(dest_ptr != 0, addrlen = 0), writev(0) writability/O_PATH,
//      generic ioctl(FIONBIO) on pipes/files, fcntl(F_SETFL) rejecting O_PATH
// ============================================================================

#[test]
fn blocking_half_closed_write_and_sendto_no_busy_spin_yields_to_signal_and_stw() {
    // 6a. Half-closed AF_UNIX SOCK_STREAM (`shutdown(peer, SHUT_WR)` -> `RDHUP` set
    //     on local end, equivalent to TCP `CloseWait`) with full send buffer MUST
    //     block in `wait_with_ticket` rather than busy-spinning on `RDHUP`.
    {
        let mut env = SocketTestEnv::new(ArchKind::X86_64, 240);
        let pair_va = GUEST_MEM_BASE + 0x100;
        expect_ok(
            env.syscall(
                x86_sys::SYS_SOCKETPAIR as usize,
                [AF_UNIX as u64, SOCK_STREAM as u64, 0, pair_va, 0, 0],
            ),
            "socketpair stream",
        );
        let fd_a = u64::from(env.mm.read_u32(pair_va));
        let fd_b = u64::from(env.mm.read_u32(pair_va + 4));

        // Peer half-closes its write end -> `fd_a` now reports `POLLIN | POLLRDHUP`.
        expect_ok(
            env.syscall(
                x86_sys::SYS_SHUTDOWN as usize,
                [fd_b, SHUT_WR as u64, 0, 0, 0, 0],
            ),
            "shutdown(fd_b, SHUT_WR)",
        );

        // Fill `fd_b`'s receive queue using non-blocking sends on `fd_a` until `EAGAIN`.
        let tx_va = GUEST_MEM_BASE + 0x1000;
        let chunk = vec![0xABu8; 4096];
        env.mm.write_bytes(tx_va, &chunk);
        let mut filled = false;
        for _ in 0..512 {
            match env.syscall(
                x86_sys::SYS_SENDTO as usize,
                [
                    fd_a,
                    tx_va,
                    chunk.len() as u64,
                    u64::from(MsgFlags::DONTWAIT.bits()),
                    0,
                    0,
                ],
            ) {
                SyscallOutcome::Return(_) => continue,
                SyscallOutcome::Error(Errno::EAGAIN) => {
                    filled = true;
                    break;
                }
                other => panic!("unexpected sendto while filling buffer: {other:?}"),
            }
        }
        assert!(filled, "send buffer must fill up to EAGAIN");

        let task_h = env.task_handle;

        // Blocking `sendto` MUST enter interruptible wait and yield to transparent STW.
        let tasks_stw = Arc::clone(&env.tasks);
        let stw_thread = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !tasks_stw.waiters().is_in_interruptible_wait(task_h) {
                assert!(
                    Instant::now() < deadline,
                    "blocking sendto on half-closed socket busy-spun instead of parking"
                );
                thread::sleep(Duration::from_millis(1));
            }
            tasks_stw.request_stop_all();
        });
        let stw_out = env.syscall(
            x86_sys::SYS_SENDTO as usize,
            [fd_a, tx_va, chunk.len() as u64, 0, 0, 0],
        );
        stw_thread.join().expect("join stw thread");
        assert_eq!(stw_out, SyscallOutcome::Restart(RestartKind::StopTheWorld));
        env.tasks.unpark_all();

        // Blocking `write` MUST enter interruptible wait and yield `RestartKind::Sys` on signal.
        let tasks_sig = Arc::clone(&env.tasks);
        let tg = env.thread_group;
        let sig_thread = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !tasks_sig.waiters().is_in_interruptible_wait(task_h) {
                assert!(
                    Instant::now() < deadline,
                    "blocking write on half-closed socket busy-spun instead of parking"
                );
                thread::sleep(Duration::from_millis(1));
            }
            let reg = tasks_sig.quiescence().register();
            tasks_sig
                .queue_group_signal(tg, SIGTERM, SigInfo::default(), &reg)
                .expect("queue SIGTERM");
        });
        let sig_out = env.syscall(x86_sys::SYS_WRITE as usize, [fd_a, tx_va, 64, 0, 0, 0]);
        sig_thread.join().expect("join sig thread");
        assert_eq!(sig_out, SyscallOutcome::Restart(RestartKind::Sys));
        let _ = env
            .tasks
            .dequeue_deliverable_signal(env.owner.as_ref().unwrap(), &env.thread);

        // Blocking `sendto` wakes and completes once peer drains space from `fd_b`.
        let tasks_bg = Arc::clone(&env.tasks);
        let vfs_bg = Arc::clone(&env.vfs);
        let fds_bg = Arc::clone(&env.fds);
        let net_bg = Arc::clone(&env.net);
        let reader = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !tasks_bg.waiters().is_in_interruptible_wait(task_h) {
                assert!(Instant::now() < deadline, "timed out waiting for writer");
                thread::sleep(Duration::from_millis(1));
            }
            let reg = tasks_bg.quiescence().register();
            let mut drain = vec![0u8; 8192];
            let _ = net_bg.recvfrom(
                &vfs_bg,
                &reg,
                &fds_bg,
                fd_b as u32,
                &mut drain,
                MsgFlags::DONTWAIT,
            );
        });
        let sent = expect_ok(
            env.syscall(x86_sys::SYS_SENDTO as usize, [fd_a, tx_va, 64, 0, 0, 0]),
            "blocking sendto wakes on peer drain",
        );
        reader.join().expect("join reader");
        assert_eq!(sent, 64);

        env.teardown();
    }

    // 6b. AF_UNIX SOCK_DGRAM with noisy readiness (partial free space < datagram size)
    //     MUST still block in `wait_with_ticket` and yield to STW rather than spinning.
    {
        let mut env = SocketTestEnv::new(ArchKind::Arm64, 241);
        let pair_va = GUEST_MEM_BASE + 0x100;
        expect_ok(
            env.syscall(
                ARM64_SOCKETPAIR,
                [AF_UNIX as u64, SOCK_DGRAM as u64, 0, pair_va, 0, 0],
            ),
            "socketpair dgram",
        );
        let fd_a = u64::from(env.mm.read_u32(pair_va));

        let tx_va = GUEST_MEM_BASE + 0x1000;
        let dgram = vec![0xCDu8; 4096];
        env.mm.write_bytes(tx_va, &dgram);
        let mut filled = false;
        for _ in 0..512 {
            match env.syscall(
                ARM64_SENDTO,
                [
                    fd_a,
                    tx_va,
                    dgram.len() as u64,
                    u64::from(MsgFlags::DONTWAIT.bits()),
                    0,
                    0,
                ],
            ) {
                SyscallOutcome::Return(_) => continue,
                SyscallOutcome::Error(Errno::EAGAIN) => {
                    filled = true;
                    break;
                }
                other => panic!("unexpected dgram sendto while filling: {other:?}"),
            }
        }
        assert!(filled, "dgram queue must fill up to EAGAIN");

        let task_h = env.task_handle;
        let tasks_stw = Arc::clone(&env.tasks);
        let stw_thread = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !tasks_stw.waiters().is_in_interruptible_wait(task_h) {
                assert!(
                    Instant::now() < deadline,
                    "blocking dgram sendto busy-spun instead of parking"
                );
                thread::sleep(Duration::from_millis(1));
            }
            tasks_stw.request_stop_all();
        });
        let out = env.syscall(ARM64_SENDTO, [fd_a, tx_va, dgram.len() as u64, 0, 0, 0]);
        stw_thread.join().expect("join stw thread");
        assert_eq!(out, SyscallOutcome::Restart(RestartKind::StopTheWorld));
        env.tasks.unpark_all();

        env.teardown();
    }
}

#[test]
fn blocking_connect_survives_transparent_stw_and_signal_returns_eintr() {
    let mut env = SocketTestEnv::new(ArchKind::X86_64, 242);

    // External peer NetStack at 10.0.0.2 listening on TCP port 9095.
    let peer_id = SandboxNetworkIdentity::new(
        JobId::new(1, 243),
        DEFAULT_PRIVATE_PREFIX,
        DEFAULT_CONTROL_PREFIX,
        Ipv4Addr::new(10, 0, 0, 2),
        SandboxEpoch(1),
    );
    let peer_stack = Arc::new(NetStack::new(peer_id, 4, TcpConfig::default()));
    let peer_listener = peer_stack.tcp_socket(AF_INET).unwrap();
    peer_stack
        .tcp_bind(
            peer_listener,
            SocketAddr::new(IpAddrBytes::v4(10, 0, 0, 2), 9095),
        )
        .unwrap();
    peer_stack.tcp_listen(peer_listener, 16).unwrap();

    // Gate controlling whether the NIC pump forwards packets between guest & peer.
    // Protected by a Mutex so pausing (`*pump_gate.lock().unwrap() = false`)
    // synchronously waits for any in-flight pump tick to finish before `connect()`
    // runs (preventing the pump from completing the handshake before STW/signal).
    let pump_gate = Arc::new(Mutex::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let pump_gate_bg = Arc::clone(&pump_gate);
    let stop_bg = Arc::clone(&stop);
    let guest_net_bg = Arc::clone(&env.net);
    let peer_bg = Arc::clone(&peer_stack);
    let pump = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut g_tx = VecTxSink::new();
        let mut p_tx = VecTxSink::new();
        while !stop_bg.load(Ordering::Acquire) && Instant::now() < deadline {
            let idle = {
                let enabled = pump_gate_bg.lock().unwrap();
                if !*enabled {
                    true
                } else {
                    let now_us = guest_net_bg.now_us();
                    g_tx.clear();
                    guest_net_bg.drain_nic_tx(&mut g_tx);
                    if !g_tx.is_empty() {
                        let batch: Vec<_> = g_tx
                            .frames
                            .iter()
                            .map(|f| (f.meta, f.bytes.as_slice()))
                            .collect();
                        let _ = peer_bg.process_rx_batch(&batch, now_us);
                    }
                    p_tx.clear();
                    let _ = peer_bg.drain_tx_batch(&mut p_tx, now_us);
                    if !p_tx.is_empty() {
                        let batch: Vec<_> = p_tx
                            .frames
                            .iter()
                            .map(|f| (f.meta, f.bytes.as_slice()))
                            .collect();
                        guest_net_bg.process_nic_rx(&batch);
                    }
                    g_tx.is_empty() && p_tx.is_empty()
                }
            };
            if idle {
                thread::sleep(Duration::from_millis(1));
            }
        }
    });

    let addr_va = GUEST_MEM_BASE + 0x100;
    let (ok_wire, ok_len) =
        encode_sockaddr(&LinuxSockAddr::Inet(Ipv4Addr::new(10, 0, 0, 2), 9095), 128);
    let connect_pc = 0x0040_1004u64;
    env.tasks.general_regs_mut(env.owner.as_mut().unwrap()).pc = connect_pc;

    // 6c-1. STW during blocking connect: handshake completes AFTER STW resumes.
    {
        let cli = expect_ok(
            env.syscall(
                x86_sys::SYS_SOCKET as usize,
                [AF_INET as u64, SOCK_STREAM as u64, 0, 0, 0, 0],
            ),
            "cli1 socket",
        );
        env.mm.write_bytes(addr_va, &ok_wire);
        *pump_gate.lock().unwrap() = false;

        let task_h = env.task_handle;
        let tasks_stw = Arc::clone(&env.tasks);
        let stw_thread = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !tasks_stw.waiters().is_in_interruptible_wait(task_h) {
                assert!(Instant::now() < deadline, "timed out waiting for connect");
                thread::sleep(Duration::from_millis(1));
            }
            tasks_stw.request_stop_all();
        });

        let out1 = env.syscall(
            x86_sys::SYS_CONNECT as usize,
            [cli, addr_va, u64::from(ok_len), 0, 0, 0],
        );
        stw_thread.join().expect("join stw thread");
        assert_eq!(out1, SyscallOutcome::Restart(RestartKind::StopTheWorld));

        let rec = *env.tasks.restart_record(env.owner.as_ref().unwrap());
        assert!(rec.is_active(), "RestartRecord must be active after STW");
        assert!(rec.bypass_seccomp(), "STW restart must bypass seccomp");
        assert_eq!(rec.syscall_nr, x86_sys::SYS_CONNECT);
        assert_eq!(rec.pinned_aux, connect_pc);
        assert_eq!(rec.args[0], cli);

        // Unpark, corrupt guest sockaddr buffer to prove resume skips `read_sockaddr`
        // and `connect_with_creds`, and enable NIC pump so the handshake completes.
        env.tasks.unpark_all();
        env.mm.write_bytes(addr_va, &[0xFFu8; 16]);
        *pump_gate.lock().unwrap() = true;

        let out2 = env.syscall(
            x86_sys::SYS_CONNECT as usize,
            [cli, addr_va, u64::from(ok_len), 0, 0, 0],
        );
        assert_eq!(
            out2,
            SyscallOutcome::Return(0),
            "resumed connect after STW must complete with 0 (not EALREADY/EISCONN)"
        );
        assert!(
            !env.tasks
                .restart_record(env.owner.as_ref().unwrap())
                .is_active(),
            "RestartRecord must be cleared once connect completes"
        );
    }

    // 6c-2. STW during blocking connect where handshake completes WHILE parked:
    //       resuming MUST still return 0 (NOT EISCONN)!
    {
        let cli2 = expect_ok(
            env.syscall(
                x86_sys::SYS_SOCKET as usize,
                [AF_INET as u64, SOCK_STREAM as u64, 0, 0, 0, 0],
            ),
            "cli2 socket",
        );
        env.mm.write_bytes(addr_va, &ok_wire);
        *pump_gate.lock().unwrap() = false;

        let task_h = env.task_handle;
        let tasks_stw = Arc::clone(&env.tasks);
        let stw_thread = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !tasks_stw.waiters().is_in_interruptible_wait(task_h) {
                assert!(Instant::now() < deadline, "timed out waiting for connect2");
                thread::sleep(Duration::from_millis(1));
            }
            tasks_stw.request_stop_all();
        });

        let out1 = env.syscall(
            x86_sys::SYS_CONNECT as usize,
            [cli2, addr_va, u64::from(ok_len), 0, 0, 0],
        );
        stw_thread.join().expect("join stw thread");
        assert_eq!(out1, SyscallOutcome::Restart(RestartKind::StopTheWorld));

        // Let the handshake finish completely BEFORE resuming the connect syscall.
        *pump_gate.lock().unwrap() = true;
        let accept_dl = Instant::now() + Duration::from_secs(3);
        let mut peer_accepted = 0usize;
        while Instant::now() < accept_dl {
            if peer_stack.tcp_accept(peer_listener).is_ok() {
                peer_accepted += 1;
                if peer_accepted >= 2 {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(1));
        }
        // Give the guest NIC pump a moment to ingest SYN|ACK and transition to Established.
        thread::sleep(Duration::from_millis(10));

        env.tasks.unpark_all();
        env.mm.write_bytes(addr_va, &[0xEEu8; 16]);
        let out2 = env.syscall(
            x86_sys::SYS_CONNECT as usize,
            [cli2, addr_va, u64::from(ok_len), 0, 0, 0],
        );
        assert_eq!(
            out2,
            SyscallOutcome::Return(0),
            "resumed connect after handshake completed during STW must return 0 (not EISCONN)"
        );
    }

    // 6c-3. Signal interrupting blocking connect MUST return EINTR (not RestartKind::Sys)
    //       and clear any RestartRecord.
    {
        let cli3 = expect_ok(
            env.syscall(
                x86_sys::SYS_SOCKET as usize,
                [AF_INET as u64, SOCK_STREAM as u64, 0, 0, 0, 0],
            ),
            "cli3 socket",
        );
        env.mm.write_bytes(addr_va, &ok_wire);
        *pump_gate.lock().unwrap() = false;

        let task_h = env.task_handle;
        let tasks_sig = Arc::clone(&env.tasks);
        let tg = env.thread_group;
        let sig_thread = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !tasks_sig.waiters().is_in_interruptible_wait(task_h) {
                assert!(Instant::now() < deadline, "timed out waiting for connect3");
                thread::sleep(Duration::from_millis(1));
            }
            let reg = tasks_sig.quiescence().register();
            tasks_sig
                .queue_group_signal(tg, SIGTERM, SigInfo::default(), &reg)
                .expect("queue SIGTERM");
        });

        let out = env.syscall(
            x86_sys::SYS_CONNECT as usize,
            [cli3, addr_va, u64::from(ok_len), 0, 0, 0],
        );
        sig_thread.join().expect("join sig thread");
        assert_eq!(out, SyscallOutcome::Error(Errno::EINTR));
        assert!(
            !env.tasks
                .restart_record(env.owner.as_ref().unwrap())
                .is_active(),
            "RestartRecord must be cleared on EINTR"
        );
    }

    stop.store(true, Ordering::Release);
    pump.join().expect("join pump");
    env.teardown();
}

#[test]
fn epipe_queues_sigpipe_unless_msg_nosignal_and_openat_propagates_ctty() {
    let mut env = SocketTestEnv::new(ArchKind::X86_64, 244);

    // 6d. SIGPIPE queuing on EPIPE for write, writev, sendto, sendmsg (suppressed by MSG_NOSIGNAL).
    let pair_va = GUEST_MEM_BASE + 0x100;
    expect_ok(
        env.syscall(
            x86_sys::SYS_SOCKETPAIR as usize,
            [AF_UNIX as u64, SOCK_STREAM as u64, 0, pair_va, 0, 0],
        ),
        "socketpair",
    );
    let fd_a = u64::from(env.mm.read_u32(pair_va));
    let fd_b = u64::from(env.mm.read_u32(pair_va + 4));
    expect_ok(
        env.syscall(x86_sys::SYS_CLOSE as usize, [fd_b, 0, 0, 0, 0, 0]),
        "close peer",
    );

    let data_va = GUEST_MEM_BASE + 0x200;
    env.mm.write_bytes(data_va, b"ping");

    let has_sigpipe = |env: &SocketTestEnv| -> bool {
        env.tasks
            .pending_signals(env.owner.as_ref().unwrap(), &env.thread)
            .contains(SIGPIPE)
    };
    let drain_sigpipe = |env: &SocketTestEnv| {
        let sig = env
            .tasks
            .dequeue_deliverable_signal(env.owner.as_ref().unwrap(), &env.thread)
            .expect("SIGPIPE must be deliverable");
        assert_eq!(sig.signo, SIGPIPE);
    };

    // 1. write(2) -> EPIPE + SIGPIPE queued.
    assert_eq!(
        env.syscall(x86_sys::SYS_WRITE as usize, [fd_a, data_va, 4, 0, 0, 0]),
        SyscallOutcome::Error(Errno::EPIPE)
    );
    assert!(has_sigpipe(&env), "write EPIPE must queue SIGPIPE");
    drain_sigpipe(&env);
    assert!(!has_sigpipe(&env));

    // 2. writev(2) -> EPIPE + SIGPIPE queued.
    let iov_va = GUEST_MEM_BASE + 0x300;
    env.mm.write_bytes(
        iov_va,
        &LinuxIovec {
            iov_base: data_va,
            iov_len: 4,
        }
        .encode(),
    );
    assert_eq!(
        env.syscall(x86_sys::SYS_WRITEV as usize, [fd_a, iov_va, 1, 0, 0, 0]),
        SyscallOutcome::Error(Errno::EPIPE)
    );
    assert!(has_sigpipe(&env), "writev EPIPE must queue SIGPIPE");
    drain_sigpipe(&env);

    // 3. sendto(2) without MSG_NOSIGNAL -> EPIPE + SIGPIPE queued.
    assert_eq!(
        env.syscall(x86_sys::SYS_SENDTO as usize, [fd_a, data_va, 4, 0, 0, 0],),
        SyscallOutcome::Error(Errno::EPIPE)
    );
    assert!(has_sigpipe(&env), "sendto EPIPE must queue SIGPIPE");
    drain_sigpipe(&env);

    // 4. sendto(2) WITH MSG_NOSIGNAL -> EPIPE and NO SIGPIPE!
    assert_eq!(
        env.syscall(
            x86_sys::SYS_SENDTO as usize,
            [fd_a, data_va, 4, u64::from(MsgFlags::NOSIGNAL.bits()), 0, 0,],
        ),
        SyscallOutcome::Error(Errno::EPIPE)
    );
    assert!(
        !has_sigpipe(&env),
        "sendto with MSG_NOSIGNAL must NOT queue SIGPIPE"
    );

    // 5. sendmsg(2) without MSG_NOSIGNAL -> EPIPE + SIGPIPE queued.
    let msg_va = GUEST_MEM_BASE + 0x400;
    let mh = LinuxMsgHdr {
        msg_name: 0,
        msg_namelen: 0,
        msg_iov: iov_va,
        msg_iovlen: 1,
        msg_control: 0,
        msg_controllen: 0,
        msg_flags: 0,
    };
    env.mm.write_bytes(msg_va, &mh.encode());
    assert_eq!(
        env.syscall(x86_sys::SYS_SENDMSG as usize, [fd_a, msg_va, 0, 0, 0, 0]),
        SyscallOutcome::Error(Errno::EPIPE)
    );
    assert!(has_sigpipe(&env), "sendmsg EPIPE must queue SIGPIPE");
    drain_sigpipe(&env);

    // 6. sendmsg(2) WITH MSG_NOSIGNAL -> EPIPE and NO SIGPIPE!
    assert_eq!(
        env.syscall(
            x86_sys::SYS_SENDMSG as usize,
            [fd_a, msg_va, u64::from(MsgFlags::NOSIGNAL.bits()), 0, 0, 0,],
        ),
        SyscallOutcome::Error(Errno::EPIPE)
    );
    assert!(
        !has_sigpipe(&env),
        "sendmsg with MSG_NOSIGNAL must NOT queue SIGPIPE"
    );

    // 7. Pipe write with closed read end -> EPIPE + SIGPIPE queued.
    let (pr, pw) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, 0)
        .expect("create_pipe");
    env.vfs.close(&env.thread, &env.fds, pr).expect("close pr");
    assert_eq!(
        env.syscall(
            x86_sys::SYS_WRITE as usize,
            [u64::from(pw), data_va, 4, 0, 0, 0],
        ),
        SyscallOutcome::Error(Errno::EPIPE)
    );
    assert!(has_sigpipe(&env), "pipe write EPIPE must queue SIGPIPE");
    drain_sigpipe(&env);

    // 6e. Medium #1: `openat(dev_fd, "tty", O_RDWR, 0)` propagates controlling TTY.
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .expect("mkdir /dev");
    let (_devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .expect("mount_devfs");
    let master = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/ptmx",
            OpenFlags::RDWR,
            0,
        )
        .expect("open /dev/ptmx");
    env.vfs
        .pty_ioctl(&env.thread, &env.fds, master, PtyIoctl::TiocSPtlck(false))
        .expect("unlock pty slave");
    let pty_id = {
        let pf = env
            .fds
            .get_and_pin(&env.thread, env.vfs.file_table(), master)
            .expect("pin master");
        let pin = env.thread.pin();
        let id = env
            .vfs
            .file_table()
            .meta_lockfree(&pin, pf.handle())
            .expect("master meta")
            .backend_id;
        env.vfs.unpin_file(&env.thread, pf);
        id
    };
    env.vfs
        .set_controlling_tty(env.fs_ctx, Some(pty_id))
        .expect("set_controlling_tty");

    let dev_path_va = GUEST_MEM_BASE + 0x500;
    let tty_rel_va = GUEST_MEM_BASE + 0x520;
    env.mm.write_bytes(dev_path_va, b"/dev\0");
    env.mm.write_bytes(tty_rel_va, b"tty\0");
    let dev_fd = expect_ok(
        env.syscall(
            x86_sys::SYS_OPENAT as usize,
            [
                AT_FDCWD as i64 as u64,
                dev_path_va,
                u64::from(O_RDONLY | rvisor_kernel_abi::x86_64::O_DIRECTORY),
                0,
                0,
                0,
            ],
        ),
        "openat /dev",
    );
    let tty_fd = expect_ok(
        env.syscall(
            x86_sys::SYS_OPENAT as usize,
            [dev_fd, tty_rel_va, u64::from(O_RDWR), 0, 0, 0],
        ),
        "openat(dev_fd, \"tty\") must propagate controlling TTY",
    );
    env.vfs
        .write(&env.thread, &env.fds, master, b"ok\r")
        .expect("write master");
    let rx_va = GUEST_MEM_BASE + 0x600;
    let n = expect_ok(
        env.syscall(x86_sys::SYS_READ as usize, [tty_fd, rx_va, 16, 0, 0, 0]),
        "read from openat /dev/tty",
    );
    assert!(n >= 2);
    assert_eq!(&env.mm.read_bytes(rx_va, 2), b"ok");

    env.teardown();
}

#[test]
fn stw_preserves_relative_deadlines_on_epoll_pwait_epoll_wait_ppoll_and_poll() {
    let mut env = SocketTestEnv::new(ArchKind::X86_64, 245);

    let pair_va = GUEST_MEM_BASE + 0x100;
    expect_ok(
        env.syscall(
            x86_sys::SYS_SOCKETPAIR as usize,
            [AF_UNIX as u64, SOCK_STREAM as u64, 0, pair_va, 0, 0],
        ),
        "socketpair",
    );
    let fd_a = u64::from(env.mm.read_u32(pair_va));
    let epfd = expect_ok(
        env.syscall(x86_sys::SYS_EPOLL_CREATE1 as usize, [0, 0, 0, 0, 0, 0]),
        "epoll_create1",
    );

    // Register quiet `fd_a` for EPOLLIN (12-byte packed x86_64 epoll_event).
    let ev_va = GUEST_MEM_BASE + 0x200;
    let mut reg_ev = [0u8; 12];
    reg_ev[0..4].copy_from_slice(&EPOLLIN.to_le_bytes());
    reg_ev[4..12].copy_from_slice(&0x1234u64.to_le_bytes());
    env.mm.write_bytes(ev_va, &reg_ev);
    expect_ok(
        env.syscall(
            x86_sys::SYS_EPOLL_CTL as usize,
            [epfd, EPOLL_CTL_ADD as u64, fd_a, ev_va, 0, 0],
        ),
        "epoll_ctl ADD",
    );

    let out_va = GUEST_MEM_BASE + 0x300;
    let task_h = env.task_handle;

    // 6f-1. epoll_pwait preserves relative deadline across STW.
    {
        let ep_pc = 0x0050_1004u64;
        env.tasks.general_regs_mut(env.owner.as_mut().unwrap()).pc = ep_pc;
        let tasks_stw = Arc::clone(&env.tasks);
        let stw = thread::spawn(move || {
            let dl = Instant::now() + Duration::from_secs(5);
            while !tasks_stw.waiters().is_in_interruptible_wait(task_h) {
                assert!(Instant::now() < dl);
                thread::sleep(Duration::from_millis(1));
            }
            tasks_stw.request_stop_all();
        });
        let r1 = env.syscall(
            x86_sys::SYS_EPOLL_PWAIT as usize,
            [epfd, out_va, 4, 80, 0, 8],
        );
        stw.join().expect("join stw");
        assert_eq!(r1, SyscallOutcome::Restart(RestartKind::StopTheWorld));
        let rec = *env.tasks.restart_record(env.owner.as_ref().unwrap());
        assert!(rec.is_active());
        assert!(rec.bypass_seccomp());
        assert!(
            rec.deadline().is_some(),
            "epoll_pwait must persist deadline"
        );

        // Unpark and wait past the original 80ms deadline, then resume with a huge
        // 5000ms arg: it MUST reuse the persisted expired deadline and return 0 promptly!
        env.tasks.unpark_all();
        thread::sleep(Duration::from_millis(95));
        let t0 = Instant::now();
        let r2 = env.syscall(
            x86_sys::SYS_EPOLL_PWAIT as usize,
            [epfd, out_va, 4, 5_000, 0, 8],
        );
        let elapsed = t0.elapsed();
        assert_eq!(r2, SyscallOutcome::Return(0));
        assert!(
            elapsed < Duration::from_millis(500),
            "resumed epoll_pwait reset its timeout instead of reusing persisted deadline: {elapsed:?}"
        );
        assert!(
            !env.tasks
                .restart_record(env.owner.as_ref().unwrap())
                .is_active(),
            "RestartRecord must clear on TimedOut"
        );
    }

    // 6f-2. epoll_wait preserves relative deadline across STW and clears on signal.
    {
        let ep_pc = 0x0050_2004u64;
        env.tasks.general_regs_mut(env.owner.as_mut().unwrap()).pc = ep_pc;
        let tasks_stw = Arc::clone(&env.tasks);
        let stw = thread::spawn(move || {
            let dl = Instant::now() + Duration::from_secs(5);
            while !tasks_stw.waiters().is_in_interruptible_wait(task_h) {
                assert!(Instant::now() < dl);
                thread::sleep(Duration::from_millis(1));
            }
            tasks_stw.request_stop_all();
        });
        let r1 = env.syscall(
            x86_sys::SYS_EPOLL_WAIT as usize,
            [epfd, out_va, 4, 2_000, 0, 0],
        );
        stw.join().expect("join stw");
        assert_eq!(r1, SyscallOutcome::Restart(RestartKind::StopTheWorld));
        let saved_dl = env
            .tasks
            .restart_record(env.owner.as_ref().unwrap())
            .deadline()
            .expect("epoll_wait must persist deadline");
        env.tasks.unpark_all();

        // Interrupt resumed epoll_wait with SIGTERM -> Restart(NoHand) + cleared RestartRecord.
        let tasks_sig = Arc::clone(&env.tasks);
        let tg = env.thread_group;
        let sig = thread::spawn(move || {
            let dl = Instant::now() + Duration::from_secs(5);
            while !tasks_sig.waiters().is_in_interruptible_wait(task_h) {
                assert!(Instant::now() < dl);
                thread::sleep(Duration::from_millis(1));
            }
            let reg = tasks_sig.quiescence().register();
            tasks_sig
                .queue_group_signal(tg, SIGTERM, SigInfo::default(), &reg)
                .expect("queue SIGTERM");
        });
        let r2 = env.syscall(
            x86_sys::SYS_EPOLL_WAIT as usize,
            [epfd, out_va, 4, 2_000, 0, 0],
        );
        sig.join().expect("join sig");
        assert_eq!(r2, SyscallOutcome::Restart(RestartKind::NoHand));
        assert!(saved_dl.expiry_nanos > 0);
        assert!(
            !env.tasks
                .restart_record(env.owner.as_ref().unwrap())
                .is_active(),
            "RestartRecord must clear on InterruptedBySignal"
        );
        let _ = env
            .tasks
            .dequeue_deliverable_signal(env.owner.as_ref().unwrap(), &env.thread);
    }

    // 6f-3. ppoll preserves relative Timespec deadline across STW without re-reading `tmo_p`.
    {
        let pfd_va = GUEST_MEM_BASE + 0x400;
        let mut pfd = [0u8; 8];
        pfd[0..4].copy_from_slice(&(fd_a as i32).to_le_bytes());
        pfd[4..6].copy_from_slice(&(EPOLLIN as u16).to_le_bytes());
        env.mm.write_bytes(pfd_va, &pfd);

        let tmo_va = GUEST_MEM_BASE + 0x420;
        let mut ts = [0u8; 16];
        ts[0..8].copy_from_slice(&0i64.to_le_bytes());
        ts[8..16].copy_from_slice(&80_000_000i64.to_le_bytes()); // 80 ms
        env.mm.write_bytes(tmo_va, &ts);

        let ppoll_pc = 0x0050_3004u64;
        env.tasks.general_regs_mut(env.owner.as_mut().unwrap()).pc = ppoll_pc;

        let tasks_stw = Arc::clone(&env.tasks);
        let stw = thread::spawn(move || {
            let dl = Instant::now() + Duration::from_secs(5);
            while !tasks_stw.waiters().is_in_interruptible_wait(task_h) {
                assert!(Instant::now() < dl);
                thread::sleep(Duration::from_millis(1));
            }
            tasks_stw.request_stop_all();
        });
        let r1 = env.syscall(x86_sys::SYS_PPOLL as usize, [pfd_va, 1, tmo_va, 0, 8, 0]);
        stw.join().expect("join stw");
        assert_eq!(r1, SyscallOutcome::Restart(RestartKind::StopTheWorld));
        assert!(
            env.tasks
                .restart_record(env.owner.as_ref().unwrap())
                .deadline()
                .is_some(),
            "ppoll must persist deadline"
        );

        // Unpark, wait past 80ms, and overwrite `tmo_va` with an invalid negative timespec
        // to prove resumed ppoll reuses the saved deadline and never re-reads `tmo_p`.
        env.tasks.unpark_all();
        thread::sleep(Duration::from_millis(95));
        let mut bad_ts = [0u8; 16];
        bad_ts[0..8].copy_from_slice(&(-42i64).to_le_bytes());
        bad_ts[8..16].copy_from_slice(&(-1i64).to_le_bytes());
        env.mm.write_bytes(tmo_va, &bad_ts);

        let t0 = Instant::now();
        let r2 = env.syscall(x86_sys::SYS_PPOLL as usize, [pfd_va, 1, tmo_va, 0, 8, 0]);
        let elapsed = t0.elapsed();
        assert_eq!(r2, SyscallOutcome::Return(0));
        assert!(
            elapsed < Duration::from_millis(500),
            "resumed ppoll took too long: {elapsed:?}"
        );
        assert!(
            !env.tasks
                .restart_record(env.owner.as_ref().unwrap())
                .is_active()
        );
    }

    // 6f-4. poll preserves relative millisecond deadline across STW.
    {
        let pfd_va = GUEST_MEM_BASE + 0x400;
        let poll_pc = 0x0050_4004u64;
        env.tasks.general_regs_mut(env.owner.as_mut().unwrap()).pc = poll_pc;

        let tasks_stw = Arc::clone(&env.tasks);
        let stw = thread::spawn(move || {
            let dl = Instant::now() + Duration::from_secs(5);
            while !tasks_stw.waiters().is_in_interruptible_wait(task_h) {
                assert!(Instant::now() < dl);
                thread::sleep(Duration::from_millis(1));
            }
            tasks_stw.request_stop_all();
        });
        let r1 = env.syscall(x86_sys::SYS_POLL as usize, [pfd_va, 1, 80, 0, 0, 0]);
        stw.join().expect("join stw");
        assert_eq!(r1, SyscallOutcome::Restart(RestartKind::StopTheWorld));
        assert!(
            env.tasks
                .restart_record(env.owner.as_ref().unwrap())
                .deadline()
                .is_some(),
            "poll must persist deadline"
        );

        env.tasks.unpark_all();
        thread::sleep(Duration::from_millis(95));
        let t0 = Instant::now();
        let r2 = env.syscall(x86_sys::SYS_POLL as usize, [pfd_va, 1, 5_000, 0, 0, 0]);
        let elapsed = t0.elapsed();
        assert_eq!(r2, SyscallOutcome::Return(0));
        assert!(
            elapsed < Duration::from_millis(500),
            "resumed poll reset its timeout: {elapsed:?}"
        );
        assert!(
            !env.tasks
                .restart_record(env.owner.as_ref().unwrap())
                .is_active()
        );
    }

    env.teardown();
}

#[test]
fn low_edge_cases_sendto_addrlen0_writev_zero_fionbio_generic_and_fcntl_opath() {
    let mut env = SocketTestEnv::new(ArchKind::X86_64, 246);

    // 6g-1. sendto(dest_ptr != 0, addrlen = 0) treats dest as None on connected sockets;
    //       negative addrlen still returns EINVAL.
    let pair_va = GUEST_MEM_BASE + 0x100;
    expect_ok(
        env.syscall(
            x86_sys::SYS_SOCKETPAIR as usize,
            [AF_UNIX as u64, SOCK_STREAM as u64, 0, pair_va, 0, 0],
        ),
        "socketpair",
    );
    let fd_a = u64::from(env.mm.read_u32(pair_va));
    let fd_b = u64::from(env.mm.read_u32(pair_va + 4));

    let tx_va = GUEST_MEM_BASE + 0x200;
    let rx_va = GUEST_MEM_BASE + 0x240;
    let dummy_dest_va = GUEST_MEM_BASE + 0x280;
    env.mm.write_bytes(tx_va, b"hello");

    let sent = expect_ok(
        env.syscall(
            x86_sys::SYS_SENDTO as usize,
            [fd_a, tx_va, 5, 0, dummy_dest_va, 0],
        ),
        "sendto with non-null dest_ptr and addrlen == 0",
    );
    assert_eq!(sent, 5);
    let recvd = expect_ok(
        env.syscall(x86_sys::SYS_RECVFROM as usize, [fd_b, rx_va, 16, 0, 0, 0]),
        "recvfrom after sendto addrlen=0",
    );
    assert_eq!(recvd, 5);
    assert_eq!(&env.mm.read_bytes(rx_va, 5), b"hello");

    assert_eq!(
        env.syscall(
            x86_sys::SYS_SENDTO as usize,
            [fd_a, tx_va, 5, 0, dummy_dest_va, (-1i32) as u32 as u64],
        ),
        SyscallOutcome::Error(Errno::EINVAL)
    );

    // 6g-2. writev(iovcnt = 0) and writev(total_requested = 0) validate writability & O_PATH.
    let file_va = GUEST_MEM_BASE + 0x300;
    env.mm.write_bytes(file_va, b"/edge.txt\0");
    let rw_fd = expect_ok(
        env.syscall(
            x86_sys::SYS_OPENAT as usize,
            [
                AT_FDCWD as i64 as u64,
                file_va,
                u64::from(O_CREAT | O_RDWR | O_APPEND),
                0o644,
                0,
                0,
            ],
        ),
        "openat /edge.txt O_CREAT|O_RDWR|O_APPEND",
    );
    let ro_fd = expect_ok(
        env.syscall(
            x86_sys::SYS_OPENAT as usize,
            [
                AT_FDCWD as i64 as u64,
                file_va,
                u64::from(O_RDONLY),
                0,
                0,
                0,
            ],
        ),
        "openat /edge.txt O_RDONLY",
    );
    let path_fd = expect_ok(
        env.syscall(
            x86_sys::SYS_OPENAT as usize,
            [AT_FDCWD as i64 as u64, file_va, u64::from(O_PATH), 0, 0, 0],
        ),
        "openat /edge.txt O_PATH",
    );

    let zero_iov_va = GUEST_MEM_BASE + 0x340;
    env.mm.write_bytes(
        zero_iov_va,
        &LinuxIovec {
            iov_base: tx_va,
            iov_len: 0,
        }
        .encode(),
    );

    assert_eq!(
        env.syscall(x86_sys::SYS_WRITEV as usize, [ro_fd, 0, 0, 0, 0, 0]),
        SyscallOutcome::Error(Errno::EBADF)
    );
    assert_eq!(
        env.syscall(
            x86_sys::SYS_WRITEV as usize,
            [ro_fd, zero_iov_va, 1, 0, 0, 0],
        ),
        SyscallOutcome::Error(Errno::EBADF)
    );
    assert_eq!(
        env.syscall(x86_sys::SYS_WRITEV as usize, [path_fd, 0, 0, 0, 0, 0]),
        SyscallOutcome::Error(Errno::EBADF)
    );
    assert_eq!(
        env.syscall(
            x86_sys::SYS_WRITEV as usize,
            [path_fd, zero_iov_va, 1, 0, 0, 0],
        ),
        SyscallOutcome::Error(Errno::EBADF)
    );
    assert_eq!(
        env.syscall(x86_sys::SYS_WRITEV as usize, [rw_fd, 0, 0, 0, 0, 0]),
        SyscallOutcome::Return(0)
    );
    assert_eq!(
        env.syscall(
            x86_sys::SYS_WRITEV as usize,
            [rw_fd, zero_iov_va, 1, 0, 0, 0],
        ),
        SyscallOutcome::Return(0)
    );

    // 6g-3. ioctl(FIONBIO) works generically on pipes & regular files (preserving O_APPEND)
    //       and rejects O_PATH with EBADF.
    let (pr, _pw) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, 0)
        .expect("create_pipe");
    let one_va = GUEST_MEM_BASE + 0x380;
    let zero_va = GUEST_MEM_BASE + 0x384;
    env.mm.write_i32(one_va, 1);
    env.mm.write_i32(zero_va, 0);

    expect_ok(
        env.syscall(
            x86_sys::SYS_IOCTL as usize,
            [u64::from(pr), FIONBIO, one_va, 0, 0, 0],
        ),
        "ioctl(FIONBIO, 1) on pipe",
    );
    let pr_fl = expect_ok(
        env.syscall(
            x86_sys::SYS_FCNTL as usize,
            [u64::from(pr), F_GETFL as u64, 0, 0, 0, 0],
        ),
        "fcntl(F_GETFL) on pipe after FIONBIO=1",
    ) as u32;
    assert_ne!(
        pr_fl & O_NONBLOCK,
        0,
        "FIONBIO=1 must set O_NONBLOCK on pipe"
    );
    assert_eq!(
        env.syscall(
            x86_sys::SYS_READ as usize,
            [u64::from(pr), rx_va, 8, 0, 0, 0]
        ),
        SyscallOutcome::Error(Errno::EAGAIN),
        "non-blocking pipe read after FIONBIO=1 must return EAGAIN"
    );

    expect_ok(
        env.syscall(
            x86_sys::SYS_IOCTL as usize,
            [u64::from(pr), FIONBIO, zero_va, 0, 0, 0],
        ),
        "ioctl(FIONBIO, 0) on pipe",
    );
    let pr_fl2 = expect_ok(
        env.syscall(
            x86_sys::SYS_FCNTL as usize,
            [u64::from(pr), F_GETFL as u64, 0, 0, 0, 0],
        ),
        "fcntl(F_GETFL) on pipe after FIONBIO=0",
    ) as u32;
    assert_eq!(pr_fl2 & O_NONBLOCK, 0, "FIONBIO=0 must clear O_NONBLOCK");

    expect_ok(
        env.syscall(
            x86_sys::SYS_IOCTL as usize,
            [rw_fd, FIONBIO, one_va, 0, 0, 0],
        ),
        "ioctl(FIONBIO, 1) on regular file",
    );
    let rw_fl = expect_ok(
        env.syscall(
            x86_sys::SYS_FCNTL as usize,
            [rw_fd, F_GETFL as u64, 0, 0, 0, 0],
        ),
        "fcntl(F_GETFL) on regular file",
    ) as u32;
    assert_ne!(
        rw_fl & O_NONBLOCK,
        0,
        "FIONBIO=1 must set O_NONBLOCK on file"
    );
    assert_ne!(
        rw_fl & O_APPEND,
        0,
        "FIONBIO=1 must preserve O_APPEND on file"
    );

    assert_eq!(
        env.syscall(
            x86_sys::SYS_IOCTL as usize,
            [path_fd, FIONBIO, one_va, 0, 0, 0],
        ),
        SyscallOutcome::Error(Errno::EBADF),
        "ioctl(FIONBIO) on O_PATH must return EBADF"
    );

    // 6g-4. fcntl(F_SETFL) rejects O_PATH with EBADF while F_GETFL succeeds.
    let path_fl = expect_ok(
        env.syscall(
            x86_sys::SYS_FCNTL as usize,
            [path_fd, F_GETFL as u64, 0, 0, 0, 0],
        ),
        "fcntl(F_GETFL) on O_PATH",
    ) as u32;
    assert_ne!(path_fl & O_PATH, 0);
    assert_eq!(
        env.syscall(
            x86_sys::SYS_FCNTL as usize,
            [path_fd, F_SETFL as u64, u64::from(O_NONBLOCK), 0, 0, 0],
        ),
        SyscallOutcome::Error(Errno::EBADF),
        "fcntl(F_SETFL) on O_PATH must return EBADF"
    );

    env.teardown();
}

// ============================================================================
// Issue #980 items 2–5: SO_RCVTIMEO/SO_SNDTIMEO, MSG_ERRQUEUE, blocking
// SOCK_STREAM sendmsg loop, and ioctl(TIOCOUTQ)
// ============================================================================

#[test]
fn socket_so_rcvtimeo_and_so_sndtimeo_return_eagain_promptly() {
    let mut env = SocketTestEnv::new(ArchKind::X86_64, 247);

    let pair_va = GUEST_MEM_BASE + 0x100;
    expect_ok(
        env.syscall(
            x86_sys::SYS_SOCKETPAIR as usize,
            [AF_UNIX as u64, SOCK_STREAM as u64, 0, pair_va, 0, 0],
        ),
        "socketpair",
    );
    let fd_a = u64::from(env.mm.read_u32(pair_va));
    let fd_b = u64::from(env.mm.read_u32(pair_va + 4));

    // Encode a 50 ms Linux `struct timeval` (`tv_sec: i64, tv_usec: i64`).
    let tv_va = GUEST_MEM_BASE + 0x140;
    let mut tv = [0u8; 16];
    tv[0..8].copy_from_slice(&0i64.to_ne_bytes());
    tv[8..16].copy_from_slice(&50_000i64.to_ne_bytes());
    env.mm.write_bytes(tv_va, &tv);

    expect_ok(
        env.syscall(
            x86_sys::SYS_SETSOCKOPT as usize,
            [fd_b, SOL_SOCKET as u64, SO_RCVTIMEO as u64, tv_va, 16, 0],
        ),
        "setsockopt SO_RCVTIMEO",
    );

    // 1. Blocking `recvfrom` on empty socket times out with `EAGAIN`.
    let rx_va = GUEST_MEM_BASE + 0x200;
    let t0 = Instant::now();
    assert_eq!(
        env.syscall(x86_sys::SYS_RECVFROM as usize, [fd_b, rx_va, 32, 0, 0, 0]),
        SyscallOutcome::Error(Errno::EAGAIN),
        "blocking recvfrom with SO_RCVTIMEO must return EAGAIN on timeout"
    );
    let elapsed = t0.elapsed();
    assert!(
        elapsed >= Duration::from_millis(20) && elapsed < Duration::from_secs(2),
        "SO_RCVTIMEO recvfrom elapsed out of bounds: {elapsed:?}"
    );

    // 2. Blocking `read` on socket with `SO_RCVTIMEO` also times out with `EAGAIN`.
    let t0 = Instant::now();
    assert_eq!(
        env.syscall(x86_sys::SYS_READ as usize, [fd_b, rx_va, 32, 0, 0, 0]),
        SyscallOutcome::Error(Errno::EAGAIN),
        "blocking read on socket with SO_RCVTIMEO must return EAGAIN on timeout"
    );
    let elapsed = t0.elapsed();
    assert!(
        elapsed >= Duration::from_millis(20) && elapsed < Duration::from_secs(2),
        "SO_RCVTIMEO read elapsed out of bounds: {elapsed:?}"
    );

    // 3. Blocking `accept` on listening socket with `SO_RCVTIMEO` times out with `EAGAIN`.
    let srv = expect_ok(
        env.syscall(
            x86_sys::SYS_SOCKET as usize,
            [AF_UNIX as u64, SOCK_STREAM as u64, 0, 0, 0, 0],
        ),
        "socket AF_UNIX listener",
    );
    let bind_va = GUEST_MEM_BASE + 0x280;
    let bind_addr = LinuxSockAddr::Unix(rvisor_kernel_net::unix::types::UnixAddr::Abstract(
        b"rcvtimeo-accept".to_vec(),
    ));
    let (bind_bytes, bind_len) = encode_sockaddr(&bind_addr, 110);
    env.mm.write_bytes(bind_va, &bind_bytes);
    expect_ok(
        env.syscall(
            x86_sys::SYS_BIND as usize,
            [srv, bind_va, u64::from(bind_len), 0, 0, 0],
        ),
        "bind listener",
    );
    expect_ok(
        env.syscall(x86_sys::SYS_LISTEN as usize, [srv, 4, 0, 0, 0, 0]),
        "listen",
    );
    expect_ok(
        env.syscall(
            x86_sys::SYS_SETSOCKOPT as usize,
            [srv, SOL_SOCKET as u64, SO_RCVTIMEO as u64, tv_va, 16, 0],
        ),
        "setsockopt SO_RCVTIMEO on listener",
    );
    let t0 = Instant::now();
    assert_eq!(
        env.syscall(x86_sys::SYS_ACCEPT as usize, [srv, 0, 0, 0, 0, 0]),
        SyscallOutcome::Error(Errno::EAGAIN),
        "blocking accept with SO_RCVTIMEO must return EAGAIN on timeout"
    );
    let elapsed = t0.elapsed();
    assert!(
        elapsed >= Duration::from_millis(20) && elapsed < Duration::from_secs(2),
        "SO_RCVTIMEO accept elapsed out of bounds: {elapsed:?}"
    );

    // 4. Fill `fd_a`'s send buffer, then set `SO_SNDTIMEO = 50ms` and verify blocking
    //    `sendto` and `write` both time out with `EAGAIN`.
    let tx_va = GUEST_MEM_BASE + 0x1000;
    env.mm.write_bytes(tx_va, &vec![0xABu8; 4096]);
    loop {
        match env.syscall(
            x86_sys::SYS_SENDTO as usize,
            [
                fd_a,
                tx_va,
                4096,
                u64::from(MsgFlags::DONTWAIT.bits()),
                0,
                0,
            ],
        ) {
            SyscallOutcome::Return(_) => continue,
            SyscallOutcome::Error(Errno::EAGAIN) => break,
            other => panic!("unexpected sendto while filling buffer: {other:?}"),
        }
    }

    expect_ok(
        env.syscall(
            x86_sys::SYS_SETSOCKOPT as usize,
            [fd_a, SOL_SOCKET as u64, SO_SNDTIMEO as u64, tv_va, 16, 0],
        ),
        "setsockopt SO_SNDTIMEO",
    );
    let t0 = Instant::now();
    assert_eq!(
        env.syscall(x86_sys::SYS_SENDTO as usize, [fd_a, tx_va, 64, 0, 0, 0]),
        SyscallOutcome::Error(Errno::EAGAIN),
        "blocking sendto with SO_SNDTIMEO must return EAGAIN on timeout"
    );
    let elapsed = t0.elapsed();
    assert!(
        elapsed >= Duration::from_millis(20) && elapsed < Duration::from_secs(2),
        "SO_SNDTIMEO sendto elapsed out of bounds: {elapsed:?}"
    );

    let t0 = Instant::now();
    assert_eq!(
        env.syscall(x86_sys::SYS_WRITE as usize, [fd_a, tx_va, 64, 0, 0, 0]),
        SyscallOutcome::Error(Errno::EAGAIN),
        "blocking write on socket with SO_SNDTIMEO must return EAGAIN on timeout"
    );
    let elapsed = t0.elapsed();
    assert!(
        elapsed >= Duration::from_millis(20) && elapsed < Duration::from_secs(2),
        "SO_SNDTIMEO write elapsed out of bounds: {elapsed:?}"
    );

    // 5. Signal interruption with a non-zero `SO_RCVTIMEO` returns `RestartKind::NoHand`
    //    (Linux `signal(7)`: timed socket ops are never restarted even with `SA_RESTART`).
    let mut long_tv = [0u8; 16];
    long_tv[0..8].copy_from_slice(&5i64.to_ne_bytes());
    env.mm.write_bytes(tv_va, &long_tv);
    expect_ok(
        env.syscall(
            x86_sys::SYS_SETSOCKOPT as usize,
            [fd_b, SOL_SOCKET as u64, SO_RCVTIMEO as u64, tv_va, 16, 0],
        ),
        "setsockopt SO_RCVTIMEO 5s",
    );
    // Drain `fd_b` so it is empty again before blocking.
    loop {
        match env.syscall(
            x86_sys::SYS_RECVFROM as usize,
            [
                fd_b,
                tx_va,
                4096,
                u64::from(MsgFlags::DONTWAIT.bits()),
                0,
                0,
            ],
        ) {
            SyscallOutcome::Return(_) => continue,
            SyscallOutcome::Error(Errno::EAGAIN) => break,
            other => panic!("unexpected recvfrom while draining: {other:?}"),
        }
    }
    let task_h = env.owner.as_ref().unwrap().handle();
    let tasks_bg = Arc::clone(&env.tasks);
    let sig_thread = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !tasks_bg.waiters().is_in_interruptible_wait(task_h) {
            assert!(Instant::now() < deadline, "timed out waiting for recvfrom");
            thread::sleep(Duration::from_millis(1));
        }
        let reg = tasks_bg.quiescence().register();
        let _ = tasks_bg.queue_task_signal(task_h, SIGTERM, SigInfo::default(), &reg);
    });
    let sig_out = env.syscall(x86_sys::SYS_RECVFROM as usize, [fd_b, rx_va, 32, 0, 0, 0]);
    sig_thread.join().expect("join sig_thread");
    assert_eq!(
        sig_out,
        SyscallOutcome::Restart(RestartKind::NoHand),
        "signal during timed socket recvfrom must return RestartKind::NoHand"
    );

    env.teardown();
}

#[test]
fn recvmsg_and_recvfrom_msg_errqueue_are_implicitly_nonblocking() {
    let mut env = SocketTestEnv::new(ArchKind::X86_64, 248);

    // Blocking UDP socket (no O_NONBLOCK, no SO_RCVTIMEO).
    let udp_fd = expect_ok(
        env.syscall(
            x86_sys::SYS_SOCKET as usize,
            [AF_INET as u64, SOCK_DGRAM as u64, 0, 0, 0, 0],
        ),
        "socket AF_INET SOCK_DGRAM",
    );

    let buf_va = GUEST_MEM_BASE + 0x200;
    let iov_va = GUEST_MEM_BASE + 0x300;
    let mh_va = GUEST_MEM_BASE + 0x340;

    env.mm.write_bytes(
        iov_va,
        &LinuxIovec {
            iov_base: buf_va,
            iov_len: 64,
        }
        .encode(),
    );
    let mh = LinuxMsgHdr {
        msg_name: 0,
        msg_namelen: 0,
        msg_iov: iov_va,
        msg_iovlen: 1,
        msg_control: 0,
        msg_controllen: 0,
        msg_flags: 0,
    };
    env.mm.write_bytes(mh_va, &mh.encode());

    // `recvmsg(..., MSG_ERRQUEUE)` without `MSG_DONTWAIT` must return `EAGAIN` immediately.
    let t0 = Instant::now();
    assert_eq!(
        env.syscall(
            x86_sys::SYS_RECVMSG as usize,
            [udp_fd, mh_va, u64::from(MSG_ERRQUEUE), 0, 0, 0],
        ),
        SyscallOutcome::Error(Errno::EAGAIN),
        "recvmsg(MSG_ERRQUEUE) on blocking UDP socket must return EAGAIN immediately"
    );
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "recvmsg(MSG_ERRQUEUE) must not block"
    );

    // `recvfrom(..., MSG_ERRQUEUE)` without `MSG_DONTWAIT` must also return `EAGAIN` immediately.
    let t0 = Instant::now();
    assert_eq!(
        env.syscall(
            x86_sys::SYS_RECVFROM as usize,
            [udp_fd, buf_va, 64, u64::from(MSG_ERRQUEUE), 0, 0],
        ),
        SyscallOutcome::Error(Errno::EAGAIN),
        "recvfrom(MSG_ERRQUEUE) on blocking UDP socket must return EAGAIN immediately"
    );
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "recvfrom(MSG_ERRQUEUE) must not block"
    );

    env.teardown();
}

#[test]
fn blocking_sendmsg_stream_loops_all_bytes_and_passes_scm_rights_once() {
    let mut env = SocketTestEnv::new(ArchKind::X86_64, 249);

    let pair_va = GUEST_MEM_BASE + 0x100;
    expect_ok(
        env.syscall(
            x86_sys::SYS_SOCKETPAIR as usize,
            [AF_UNIX as u64, SOCK_STREAM as u64, 0, pair_va, 0, 0],
        ),
        "socketpair AF_UNIX SOCK_STREAM",
    );
    let fd_a = u64::from(env.mm.read_u32(pair_va));
    let fd_b = u64::from(env.mm.read_u32(pair_va + 4));

    // Create a pipe whose read end will be passed via `SCM_RIGHTS`.
    let (pr, pw) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, 0)
        .expect("create_pipe");
    env.vfs
        .write(&env.thread, &env.fds, pw, b"rights-once")
        .expect("write pipe");

    // Prepare 16 iovecs of 32 KiB each (= 512 KiB total, well above the ~208 KiB
    // default Unix stream socket buffer) all referencing a 32 KiB pattern buffer
    // in guest memory so we exercise multi-chunk blocking `sendmsg`.
    const CHUNK_LEN: usize = 32 * 1024;
    const NUM_CHUNKS: usize = 16;
    const TOTAL_LEN: usize = CHUNK_LEN * NUM_CHUNKS;

    let pattern_va = GUEST_MEM_BASE + 0x4000; // 32 KiB at offset 16 KiB..48 KiB
    let pattern: Vec<u8> = (0..CHUNK_LEN)
        .map(|i| ((i * 31 + 7) & 0xff) as u8)
        .collect();
    env.mm.write_bytes(pattern_va, &pattern);

    let iov_va = GUEST_MEM_BASE + 0x1000;
    for i in 0..NUM_CHUNKS {
        let iov = LinuxIovec {
            iov_base: pattern_va,
            iov_len: CHUNK_LEN as u64,
        };
        env.mm
            .write_bytes(iov_va + (i * LinuxIovec::WIRE_LEN) as u64, &iov.encode());
    }

    let cmsg_va = GUEST_MEM_BASE + 0x2000;
    let (cmsg_bytes, truncated) = encode_cmsgs(&[LinuxCmsg::Rights(vec![pr as i32])], 256);
    assert!(!truncated);
    env.mm.write_bytes(cmsg_va, &cmsg_bytes);

    let mh_va = GUEST_MEM_BASE + 0x2400;
    let mh = LinuxMsgHdr {
        msg_name: 0,
        msg_namelen: 0,
        msg_iov: iov_va,
        msg_iovlen: NUM_CHUNKS as u64,
        msg_control: cmsg_va,
        msg_controllen: cmsg_bytes.len() as u64,
        msg_flags: 0,
    };
    env.mm.write_bytes(mh_va, &mh.encode());

    // Spawn a background reader that drains `fd_b` via `NetSubsystem::recvmsg`
    // while `sendmsg` blocks on the full buffer across multiple chunks.
    let tasks_bg = Arc::clone(&env.tasks);
    let vfs_bg = Arc::clone(&env.vfs);
    let fds_bg = Arc::clone(&env.fds);
    let net_bg = Arc::clone(&env.net);
    let reader = thread::spawn(move || {
        let reg = tasks_bg.quiescence().register();
        let mut received = Vec::with_capacity(TOTAL_LEN);
        let mut rights_fds: Vec<i32> = Vec::new();
        let mut chunk_buf = vec![0u8; 16 * 1024];
        let deadline = Instant::now() + Duration::from_secs(5);
        while received.len() < TOTAL_LEN {
            assert!(
                Instant::now() < deadline,
                "timed out draining stream (got {}/{TOTAL_LEN} bytes)",
                received.len()
            );
            match net_bg.recvmsg(
                &vfs_bg,
                &reg,
                &fds_bg,
                fd_b as u32,
                &mut chunk_buf,
                MsgFlags::DONTWAIT,
                4,
            ) {
                Ok(out) => {
                    assert!(out.bytes > 0, "unexpected EOF before full payload");
                    received.extend_from_slice(&chunk_buf[..out.bytes]);
                    rights_fds.extend_from_slice(&out.rights_fds);
                }
                Err(Errno::EAGAIN) => thread::sleep(Duration::from_millis(1)),
                Err(err) => panic!("unexpected recvmsg error: {err:?}"),
            }
        }
        (received, rights_fds)
    });

    let sent = expect_ok(
        env.syscall(x86_sys::SYS_SENDMSG as usize, [fd_a, mh_va, 0, 0, 0, 0]),
        "blocking SOCK_STREAM sendmsg must transmit full 512 KiB payload",
    );
    assert_eq!(sent as usize, TOTAL_LEN);

    let (received, rights_fds) = reader.join().expect("join reader");
    assert_eq!(received.len(), TOTAL_LEN);
    for (idx, chunk) in received.as_chunks::<CHUNK_LEN>().0.iter().enumerate() {
        assert_eq!(
            chunk.as_slice(),
            pattern.as_slice(),
            "payload mismatch in chunk {idx}"
        );
    }
    assert_eq!(
        rights_fds.len(),
        1,
        "SCM_RIGHTS FD must be delivered exactly once across multi-chunk sendmsg"
    );

    // Verify the received FD points to the original pipe.
    let mut pipe_buf = [0u8; 32];
    let pn = env
        .vfs
        .read(&env.thread, &env.fds, rights_fds[0] as u32, &mut pipe_buf)
        .expect("read received SCM_RIGHTS pipe fd");
    assert_eq!(&pipe_buf[..pn], b"rights-once");

    env.teardown();
}

#[test]
fn ioctl_tiocoutq_writes_queued_bytes_to_guest_memory() {
    let mut env = SocketTestEnv::new(ArchKind::X86_64, 250);

    let pair_va = GUEST_MEM_BASE + 0x100;
    expect_ok(
        env.syscall(
            x86_sys::SYS_SOCKETPAIR as usize,
            [AF_UNIX as u64, SOCK_STREAM as u64, 0, pair_va, 0, 0],
        ),
        "socketpair",
    );
    let fd_a = u64::from(env.mm.read_u32(pair_va));
    let fd_b = u64::from(env.mm.read_u32(pair_va + 4));

    let outq_va = GUEST_MEM_BASE + 0x140;
    let tx_va = GUEST_MEM_BASE + 0x200;
    let rx_va = GUEST_MEM_BASE + 0x240;

    // Initially 0 bytes queued.
    env.mm.write_i32(outq_va, -1);
    expect_ok(
        env.syscall(
            x86_sys::SYS_IOCTL as usize,
            [fd_a, TIOCOUTQ, outq_va, 0, 0, 0],
        ),
        "ioctl(TIOCOUTQ) initially",
    );
    assert_eq!(env.mm.read_i32(outq_va), 0);

    // Send 14 bytes on `fd_a` -> `TIOCOUTQ` reports 14.
    let msg = b"hello-tiocoutq";
    env.mm.write_bytes(tx_va, msg);
    assert_eq!(
        expect_ok(
            env.syscall(
                x86_sys::SYS_SENDTO as usize,
                [fd_a, tx_va, msg.len() as u64, 0, 0, 0],
            ),
            "sendto"
        ),
        msg.len() as u64
    );
    expect_ok(
        env.syscall(
            x86_sys::SYS_IOCTL as usize,
            [fd_a, TIOCOUTQ, outq_va, 0, 0, 0],
        ),
        "ioctl(TIOCOUTQ) after send",
    );
    assert_eq!(env.mm.read_i32(outq_va), msg.len() as i32);

    // Drain on `fd_b` -> `TIOCOUTQ` returns to 0.
    assert_eq!(
        expect_ok(
            env.syscall(
                x86_sys::SYS_RECVFROM as usize,
                [fd_b, rx_va, msg.len() as u64, 0, 0, 0],
            ),
            "recvfrom"
        ),
        msg.len() as u64
    );
    expect_ok(
        env.syscall(
            x86_sys::SYS_IOCTL as usize,
            [fd_a, TIOCOUTQ, outq_va, 0, 0, 0],
        ),
        "ioctl(TIOCOUTQ) after drain",
    );
    assert_eq!(env.mm.read_i32(outq_va), 0);

    // Null guest pointer returns `EFAULT`.
    assert_eq!(
        env.syscall(x86_sys::SYS_IOCTL as usize, [fd_a, TIOCOUTQ, 0, 0, 0, 0]),
        SyscallOutcome::Error(Errno::EFAULT)
    );

    env.teardown();
}

#[test]
fn stw_preserves_socket_so_rcvtimeo_and_clears_restart_on_partial_sendmsg() {
    let mut env = SocketTestEnv::new(ArchKind::X86_64, 251);

    let pair_va = GUEST_MEM_BASE + 0x100;
    expect_ok(
        env.syscall(
            x86_sys::SYS_SOCKETPAIR as usize,
            [AF_UNIX as u64, SOCK_STREAM as u64, 0, pair_va, 0, 0],
        ),
        "socketpair",
    );
    let fd_a = u64::from(env.mm.read_u32(pair_va));
    let fd_b = u64::from(env.mm.read_u32(pair_va + 4));
    let task_h = env.task_handle;

    // 1. `retry_fd_blocking` persists `SO_RCVTIMEO` deadline across STW and clears on exit.
    let tv_va = GUEST_MEM_BASE + 0x140;
    let mut tv = [0u8; 16];
    tv[0..8].copy_from_slice(&0i64.to_ne_bytes());
    tv[8..16].copy_from_slice(&80_000i64.to_ne_bytes()); // 80 ms
    env.mm.write_bytes(tv_va, &tv);
    expect_ok(
        env.syscall(
            x86_sys::SYS_SETSOCKOPT as usize,
            [fd_b, SOL_SOCKET as u64, SO_RCVTIMEO as u64, tv_va, 16, 0],
        ),
        "setsockopt SO_RCVTIMEO 80ms",
    );

    let rx_va = GUEST_MEM_BASE + 0x200;
    let recv_pc = 0x0051_1004u64;
    env.tasks.general_regs_mut(env.owner.as_mut().unwrap()).pc = recv_pc;
    let tasks_stw = Arc::clone(&env.tasks);
    let stw = thread::spawn(move || {
        let dl = Instant::now() + Duration::from_secs(5);
        while !tasks_stw.waiters().is_in_interruptible_wait(task_h) {
            assert!(Instant::now() < dl);
            thread::sleep(Duration::from_millis(1));
        }
        tasks_stw.request_stop_all();
    });
    let r1 = env.syscall(x86_sys::SYS_RECVFROM as usize, [fd_b, rx_va, 32, 0, 0, 0]);
    stw.join().expect("join stw");
    assert_eq!(r1, SyscallOutcome::Restart(RestartKind::StopTheWorld));
    let rec = *env.tasks.restart_record(env.owner.as_ref().unwrap());
    assert!(rec.is_active(), "retry_fd_blocking must arm RestartRecord");
    assert!(
        rec.bypass_seccomp(),
        "STW RestartRecord must bypass seccomp"
    );
    assert!(
        rec.deadline().is_some(),
        "retry_fd_blocking must persist SO_RCVTIMEO deadline"
    );

    // Raise `SO_RCVTIMEO` to 5 s (at a different PC so we don't touch the armed record)
    // and sleep past the original 80 ms deadline. Resuming `recvfrom` at `recv_pc` MUST
    // reuse the persisted expired deadline and return `EAGAIN` promptly without resetting it.
    env.tasks.unpark_all();
    env.tasks.general_regs_mut(env.owner.as_mut().unwrap()).pc = 0x0051_1008;
    tv[0..8].copy_from_slice(&5i64.to_ne_bytes());
    tv[8..16].copy_from_slice(&0i64.to_ne_bytes());
    env.mm.write_bytes(tv_va, &tv);
    expect_ok(
        env.syscall(
            x86_sys::SYS_SETSOCKOPT as usize,
            [fd_b, SOL_SOCKET as u64, SO_RCVTIMEO as u64, tv_va, 16, 0],
        ),
        "setsockopt SO_RCVTIMEO 5s",
    );
    thread::sleep(Duration::from_millis(95));
    env.tasks.general_regs_mut(env.owner.as_mut().unwrap()).pc = recv_pc;
    let t0 = Instant::now();
    let r2 = env.syscall(x86_sys::SYS_RECVFROM as usize, [fd_b, rx_va, 32, 0, 0, 0]);
    let elapsed = t0.elapsed();
    assert_eq!(r2, SyscallOutcome::Error(Errno::EAGAIN));
    assert!(
        elapsed < Duration::from_millis(500),
        "resumed recvfrom reset SO_RCVTIMEO instead of reusing persisted deadline: {elapsed:?}"
    );
    assert!(
        !env.tasks
            .restart_record(env.owner.as_ref().unwrap())
            .is_active(),
        "RestartRecord must be cleared when recvfrom times out"
    );

    // 2. Blocking `SOCK_STREAM` `sendmsg` interrupted by STW on a secondary chunk
    //    returns the partial byte count AND clears the armed `RestartRecord`.
    const CHUNK_LEN: usize = 32 * 1024;
    const NUM_CHUNKS: usize = 16; // 512 KiB > default Unix stream buffer
    let pattern_va = GUEST_MEM_BASE + 0x4000;
    env.mm.write_bytes(pattern_va, &vec![0x5au8; CHUNK_LEN]);
    let iov_va = GUEST_MEM_BASE + 0x1000;
    for i in 0..NUM_CHUNKS {
        let iov = LinuxIovec {
            iov_base: pattern_va,
            iov_len: CHUNK_LEN as u64,
        };
        env.mm
            .write_bytes(iov_va + (i * LinuxIovec::WIRE_LEN) as u64, &iov.encode());
    }
    let mh_va = GUEST_MEM_BASE + 0x2400;
    let mh = LinuxMsgHdr {
        msg_name: 0,
        msg_namelen: 0,
        msg_iov: iov_va,
        msg_iovlen: NUM_CHUNKS as u64,
        msg_control: 0,
        msg_controllen: 0,
        msg_flags: 0,
    };
    env.mm.write_bytes(mh_va, &mh.encode());

    let send_pc = 0x0051_2004u64;
    env.tasks.general_regs_mut(env.owner.as_mut().unwrap()).pc = send_pc;
    let tasks_stw2 = Arc::clone(&env.tasks);
    let stw2 = thread::spawn(move || {
        let dl = Instant::now() + Duration::from_secs(5);
        while !tasks_stw2.waiters().is_in_interruptible_wait(task_h) {
            assert!(Instant::now() < dl);
            thread::sleep(Duration::from_millis(1));
        }
        tasks_stw2.request_stop_all();
    });
    let r3 = env.syscall(x86_sys::SYS_SENDMSG as usize, [fd_a, mh_va, 0, 0, 0, 0]);
    stw2.join().expect("join stw2");
    env.tasks.unpark_all();
    match r3 {
        SyscallOutcome::Return(n) => {
            assert!(
                n > 0 && (n as usize) < CHUNK_LEN * NUM_CHUNKS,
                "expected partial sendmsg byte count on STW, got {n}"
            );
        }
        other => panic!("expected partial Return on secondary-chunk STW, got {other:?}"),
    }
    assert!(
        !env.tasks
            .restart_record(env.owner.as_ref().unwrap())
            .is_active(),
        "sendmsg partial return must clear STW RestartRecord"
    );

    env.teardown();
}

#[test]
fn sendmmsg_validates_fd_and_sends_multiple_messages() {
    const X86_SYS_SENDMMSG: usize = 307;
    const MMSGHDR_LEN: usize = 64;

    let mut env = SocketTestEnv::new(ArchKind::X86_64, 247);
    let base = GUEST_MEM_BASE + 0x100;

    // 1. vlen == 0 still validates fd (EBADF on closed/bad fd, ENOTSOCK on regular file).
    assert_eq!(
        env.syscall(X86_SYS_SENDMMSG, [999, base, 0, 0, 0, 0]),
        SyscallOutcome::Error(Errno::EBADF),
        "sendmmsg(bad_fd, vlen=0) must return EBADF"
    );
    let path_va = base;
    env.mm.write_bytes(path_va, b"/sendmmsg_file\0");
    let file_fd = expect_ok(
        env.syscall(
            x86_sys::SYS_OPENAT as usize,
            [
                AT_FDCWD as i64 as u64,
                path_va,
                u64::from(O_CREAT | O_RDWR),
                0o644,
                0,
                0,
            ],
        ),
        "openat regular file",
    );
    assert_eq!(
        env.syscall(X86_SYS_SENDMMSG, [file_fd, base, 0, 0, 0, 0]),
        SyscallOutcome::Error(net_errno::ENOTSOCK),
        "sendmmsg(regular_file, vlen=0) must return ENOTSOCK"
    );

    // 2. Create AF_UNIX SOCK_DGRAM socketpair; vlen == 0 succeeds with 0.
    let sv_va = base + 64;
    expect_ok(
        env.syscall(
            x86_sys::SYS_SOCKETPAIR as usize,
            [u64::from(AF_UNIX), SOCK_DGRAM as u64, 0, sv_va, 0, 0],
        ),
        "socketpair(AF_UNIX, SOCK_DGRAM)",
    );
    let sv = env.mm.read_bytes(sv_va, 8);
    let tx_fd = u64::from(i32::from_le_bytes(sv[0..4].try_into().unwrap()) as u32);
    let rx_fd = u64::from(i32::from_le_bytes(sv[4..8].try_into().unwrap()) as u32);

    assert_eq!(
        env.syscall(X86_SYS_SENDMMSG, [tx_fd, 0, 0, 0, 0, 0]),
        SyscallOutcome::Return(0),
        "sendmmsg(valid_socket, vlen=0) must return 0"
    );

    // 3. Send two datagrams in one sendmmsg call and check msg_len writeback + peer recv.
    let p0_va = base + 128;
    let p1_va = base + 160;
    env.mm.write_bytes(p0_va, b"alpha");
    env.mm.write_bytes(p1_va, b"beta-two");

    let iov0_va = base + 192;
    let iov1_va = base + 224;
    env.mm.write_bytes(
        iov0_va,
        &LinuxIovec {
            iov_base: p0_va,
            iov_len: 5,
        }
        .encode(),
    );
    env.mm.write_bytes(
        iov1_va,
        &LinuxIovec {
            iov_base: p1_va,
            iov_len: 8,
        }
        .encode(),
    );

    let mmsg_va = base + 256;
    let mh0 = LinuxMsgHdr {
        msg_name: 0,
        msg_namelen: 0,
        msg_iov: iov0_va,
        msg_iovlen: 1,
        msg_control: 0,
        msg_controllen: 0,
        msg_flags: 0,
    };
    let mh1 = LinuxMsgHdr {
        msg_name: 0,
        msg_namelen: 0,
        msg_iov: iov1_va,
        msg_iovlen: 1,
        msg_control: 0,
        msg_controllen: 0,
        msg_flags: 0,
    };
    env.mm.write_bytes(mmsg_va, &mh0.encode());
    env.mm
        .write_bytes(mmsg_va + LinuxMsgHdr::WIRE_LEN as u64, &[0u8; 8]);
    env.mm
        .write_bytes(mmsg_va + MMSGHDR_LEN as u64, &mh1.encode());
    env.mm.write_bytes(
        mmsg_va + MMSGHDR_LEN as u64 + LinuxMsgHdr::WIRE_LEN as u64,
        &[0u8; 8],
    );

    let sent = expect_ok(
        env.syscall(X86_SYS_SENDMMSG, [tx_fd, mmsg_va, 2, 0, 0, 0]),
        "sendmmsg(vlen=2)",
    );
    assert_eq!(sent, 2);
    let len0 = u32::from_le_bytes(
        env.mm
            .read_bytes(mmsg_va + LinuxMsgHdr::WIRE_LEN as u64, 4)
            .try_into()
            .unwrap(),
    );
    let len1 = u32::from_le_bytes(
        env.mm
            .read_bytes(
                mmsg_va + MMSGHDR_LEN as u64 + LinuxMsgHdr::WIRE_LEN as u64,
                4,
            )
            .try_into()
            .unwrap(),
    );
    assert_eq!(len0, 5);
    assert_eq!(len1, 8);

    let rx_va = base + 512;
    let r0 = expect_ok(
        env.syscall(x86_sys::SYS_RECVFROM as usize, [rx_fd, rx_va, 32, 0, 0, 0]),
        "recvfrom #1",
    ) as usize;
    assert_eq!(&env.mm.read_bytes(rx_va, r0), b"alpha");
    let r1 = expect_ok(
        env.syscall(x86_sys::SYS_RECVFROM as usize, [rx_fd, rx_va, 32, 0, 0, 0]),
        "recvfrom #2",
    ) as usize;
    assert_eq!(&env.mm.read_bytes(rx_va, r1), b"beta-two");

    // 4. Partial success: valid first entry followed by an unmapped second entry returns 1.
    let partial_va = base + 640;
    env.mm.write_bytes(partial_va, &mh0.encode());
    env.mm
        .write_bytes(partial_va + LinuxMsgHdr::WIRE_LEN as u64, &[0u8; 8]);
    let bad_mh = LinuxMsgHdr {
        msg_name: 0,
        msg_namelen: 0,
        msg_iov: 0xdead_beef,
        msg_iovlen: 1,
        msg_control: 0,
        msg_controllen: 0,
        msg_flags: 0,
    };
    env.mm
        .write_bytes(partial_va + MMSGHDR_LEN as u64, &bad_mh.encode());
    let partial_sent = expect_ok(
        env.syscall(X86_SYS_SENDMMSG, [tx_fd, partial_va, 2, 0, 0, 0]),
        "sendmmsg partial success",
    );
    assert_eq!(partial_sent, 1);

    env.teardown();
}

#[test]
fn epoll_pwait2_timespec_sigmask_stw_and_dual_arch() {
    // 1. Dual-arch dispatch table registration check (nr 441 on both arm64 and x86_64).
    const SYS_EPOLL_PWAIT2_NR: usize = 441;
    assert_eq!(
        lookup_syscall_arm64(SYS_EPOLL_PWAIT2_NR).map(|e| e.name),
        Some("epoll_pwait2")
    );
    assert_eq!(
        lookup_syscall_x86_64(SYS_EPOLL_PWAIT2_NR).map(|e| e.name),
        Some("epoll_pwait2")
    );

    for (idx, arch) in [ArchKind::Arm64, ArchKind::X86_64].into_iter().enumerate() {
        let mut env = SocketTestEnv::new(arch, 248 + idx as u64);
        let (nr_socketpair, nr_epoll_create1, nr_epoll_ctl, nr_write) = match arch {
            ArchKind::Arm64 => (
                ARM64_SOCKETPAIR,
                arm64_sys::SYS_EPOLL_CREATE1 as usize,
                arm64_sys::SYS_EPOLL_CTL as usize,
                arm64_sys::SYS_WRITE as usize,
            ),
            ArchKind::X86_64 => (
                x86_sys::SYS_SOCKETPAIR as usize,
                x86_sys::SYS_EPOLL_CREATE1 as usize,
                x86_sys::SYS_EPOLL_CTL as usize,
                x86_sys::SYS_WRITE as usize,
            ),
        };

        let pair_va = GUEST_MEM_BASE + 0x100;
        expect_ok(
            env.syscall(
                nr_socketpair,
                [AF_UNIX as u64, SOCK_STREAM as u64, 0, pair_va, 0, 0],
            ),
            "socketpair",
        );
        let fd_a = u64::from(env.mm.read_u32(pair_va));
        let fd_b = u64::from(env.mm.read_u32(pair_va + 4));
        let epfd = expect_ok(env.syscall(nr_epoll_create1, [0; 6]), "epoll_create1");

        // Register fd_a for EPOLLIN with arch-specific epoll_event layout.
        let ev_va = GUEST_MEM_BASE + 0x200;
        let out_va = GUEST_MEM_BASE + 0x300;
        let ts_va = GUEST_MEM_BASE + 0x400;
        let mask_va = GUEST_MEM_BASE + 0x440;
        match arch {
            ArchKind::Arm64 => {
                let mut reg = [0u8; 16];
                reg[0..4].copy_from_slice(&EPOLLIN.to_le_bytes());
                reg[8..16].copy_from_slice(&0xCAFE_BABEu64.to_le_bytes());
                env.mm.write_bytes(ev_va, &reg);
            }
            ArchKind::X86_64 => {
                let mut reg = [0u8; 12];
                reg[0..4].copy_from_slice(&EPOLLIN.to_le_bytes());
                reg[4..12].copy_from_slice(&0xCAFE_BABEu64.to_le_bytes());
                env.mm.write_bytes(ev_va, &reg);
            }
        }
        expect_ok(
            env.syscall(
                nr_epoll_ctl,
                [epfd, EPOLL_CTL_ADD as u64, fd_a, ev_va, 0, 0],
            ),
            "epoll_ctl ADD",
        );

        let write_ts = |env: &SocketTestEnv, tv_sec: i64, tv_nsec: i64| {
            let mut raw = [0u8; 16];
            raw[0..8].copy_from_slice(&tv_sec.to_le_bytes());
            raw[8..16].copy_from_slice(&tv_nsec.to_le_bytes());
            env.mm.write_bytes(ts_va, &raw);
        };

        // 2. Zero timeout on quiet fd returns 0 immediately.
        write_ts(&env, 0, 0);
        assert_eq!(
            env.syscall(SYS_EPOLL_PWAIT2_NR, [epfd, out_va, 4, ts_va, 0, 8]),
            SyscallOutcome::Return(0),
            "{arch:?}: zero timespec timeout"
        );

        // 3. Relative timespec (20ms) on quiet fd times out cleanly and returns 0.
        write_ts(&env, 0, 20_000_000);
        let t0 = Instant::now();
        assert_eq!(
            env.syscall(SYS_EPOLL_PWAIT2_NR, [epfd, out_va, 4, ts_va, 0, 8]),
            SyscallOutcome::Return(0),
            "{arch:?}: 20ms relative timespec timeout"
        );
        assert!(
            t0.elapsed() >= Duration::from_millis(10),
            "{arch:?}: 20ms timeout returned too early: {:?}",
            t0.elapsed()
        );

        // 4. Invalid timespec values -> EINVAL; bad timeout pointer -> EFAULT.
        for &(sec, nsec) in &[(-1i64, 0i64), (0, -1), (0, 1_000_000_000)] {
            write_ts(&env, sec, nsec);
            assert_eq!(
                env.syscall(SYS_EPOLL_PWAIT2_NR, [epfd, out_va, 4, ts_va, 0, 8]),
                SyscallOutcome::Error(Errno::EINVAL),
                "{arch:?}: invalid timespec ({sec}, {nsec})"
            );
        }
        assert_eq!(
            env.syscall(SYS_EPOLL_PWAIT2_NR, [epfd, out_va, 4, 0x10, 0, 8]),
            SyscallOutcome::Error(Errno::EFAULT),
            "{arch:?}: bad timeout pointer"
        );

        // 5. Invalid sigsetsize with non-null sigmask -> EINVAL.
        env.mm.write_bytes(mask_va, &0u64.to_le_bytes());
        write_ts(&env, 0, 0);
        assert_eq!(
            env.syscall(SYS_EPOLL_PWAIT2_NR, [epfd, out_va, 4, ts_va, mask_va, 4]),
            SyscallOutcome::Error(Errno::EINVAL),
            "{arch:?}: invalid sigsetsize"
        );

        // 6. sigmask temporarily installed during wait and restored on normal return,
        //    and unblocking a pending signal via sigmask interrupts with RestartKind::NoHand.
        let blocked = SigSet::of(SIGTERM);
        env.tasks
            .set_blocked_mask(env.owner.as_mut().unwrap(), blocked);
        // Normal timed-out return restores original blocked mask.
        env.mm.write_bytes(mask_va, &0u64.to_le_bytes());
        write_ts(&env, 0, 0);
        assert_eq!(
            env.syscall(SYS_EPOLL_PWAIT2_NR, [epfd, out_va, 4, ts_va, mask_va, 8]),
            SyscallOutcome::Return(0),
            "{arch:?}: sigmask normal return"
        );
        assert_eq!(
            env.tasks.blocked_mask(env.owner.as_ref().unwrap()),
            blocked,
            "{arch:?}: original sigmask must be restored after return"
        );
        assert_eq!(
            env.tasks.restore_saved_sigmask(env.owner.as_mut().unwrap()),
            None,
            "{arch:?}: saved_sigmask must be cleared after normal return"
        );

        // Queue SIGTERM (currently blocked), then call epoll_pwait2 with empty sigmask:
        // must wake with RestartKind::NoHand and keep saved_sigmask for signal delivery.
        let info = SigInfo {
            signo: SIGTERM,
            ..Default::default()
        };
        env.tasks
            .queue_task_signal(env.task_handle, SIGTERM, info, &env.thread)
            .expect("queue SIGTERM");
        write_ts(&env, 1, 0);
        assert_eq!(
            env.syscall(SYS_EPOLL_PWAIT2_NR, [epfd, out_va, 4, ts_va, mask_va, 8]),
            SyscallOutcome::Restart(RestartKind::NoHand),
            "{arch:?}: pending signal unblocked by sigmask must interrupt epoll_pwait2"
        );
        // Restore mask (verifying saved_sigmask was preserved) and drain pending SIGTERM.
        assert_eq!(
            env.tasks.restore_saved_sigmask(env.owner.as_mut().unwrap()),
            Some(blocked),
            "{arch:?}: saved_sigmask must be preserved for signal delivery"
        );
        env.tasks
            .set_blocked_mask(env.owner.as_mut().unwrap(), SigSet::EMPTY);
        let _ = env
            .tasks
            .dequeue_deliverable_signal(env.owner.as_ref().unwrap(), &env.thread);

        // 7. STW RestartRecord preserves absolute deadline across StopTheWorld.
        {
            let task_h = env.task_handle;
            let ep_pc = 0x0052_1004u64;
            env.tasks.general_regs_mut(env.owner.as_mut().unwrap()).pc = ep_pc;
            write_ts(&env, 0, 80_000_000); // 80ms
            let tasks_stw = Arc::clone(&env.tasks);
            let stw = thread::spawn(move || {
                let dl = Instant::now() + Duration::from_secs(5);
                while !tasks_stw.waiters().is_in_interruptible_wait(task_h) {
                    assert!(Instant::now() < dl);
                    thread::sleep(Duration::from_millis(1));
                }
                tasks_stw.request_stop_all();
            });
            let r1 = env.syscall(SYS_EPOLL_PWAIT2_NR, [epfd, out_va, 4, ts_va, 0, 8]);
            stw.join().expect("join stw");
            assert_eq!(
                r1,
                SyscallOutcome::Restart(RestartKind::StopTheWorld),
                "{arch:?}: STW interrupt"
            );
            let rec = *env.tasks.restart_record(env.owner.as_ref().unwrap());
            assert!(rec.is_active());
            assert!(rec.bypass_seccomp());
            let saved_dl = rec
                .deadline()
                .expect("epoll_pwait2 must persist absolute deadline in RestartRecord");

            // Unpark, sleep past 80ms, and overwrite timespec with a huge 5s timeout:
            // resume MUST reuse the persisted deadline and return 0 promptly!
            env.tasks.unpark_all();
            thread::sleep(Duration::from_millis(95));
            write_ts(&env, 5, 0);
            let t_resume = Instant::now();
            let r2 = env.syscall(SYS_EPOLL_PWAIT2_NR, [epfd, out_va, 4, ts_va, 0, 8]);
            assert_eq!(r2, SyscallOutcome::Return(0));
            assert!(
                t_resume.elapsed() < Duration::from_millis(500),
                "{arch:?}: resumed epoll_pwait2 reset timeout instead of reusing {saved_dl:?}"
            );
            assert!(
                !env.tasks
                    .restart_record(env.owner.as_ref().unwrap())
                    .is_active(),
                "{arch:?}: RestartRecord must clear on TimedOut"
            );
        }

        // 8. Null timeout (0) with a ready fd returns 1 immediately with valid wire event.
        let msg_va = GUEST_MEM_BASE + 0x500;
        env.mm.write_bytes(msg_va, b"hi");
        expect_ok(env.syscall(nr_write, [fd_b, msg_va, 2, 0, 0, 0]), "write");
        assert_eq!(
            env.syscall(SYS_EPOLL_PWAIT2_NR, [epfd, out_va, 4, 0, 0, 8]),
            SyscallOutcome::Return(1),
            "{arch:?}: null timeout with ready fd"
        );
        let (got_events, got_data) = match arch {
            ArchKind::Arm64 => {
                let raw = env.mm.read_bytes(out_va, 16);
                (
                    u32::from_le_bytes(raw[0..4].try_into().unwrap()),
                    u64::from_le_bytes(raw[8..16].try_into().unwrap()),
                )
            }
            ArchKind::X86_64 => {
                let raw = env.mm.read_bytes(out_va, 12);
                (
                    u32::from_le_bytes(raw[0..4].try_into().unwrap()),
                    u64::from_le_bytes(raw[4..12].try_into().unwrap()),
                )
            }
        };
        assert_ne!(got_events & EPOLLIN, 0);
        assert_eq!(got_data, 0xCAFE_BABE);

        env.teardown();
    }
}

#[test]
fn proc_fd_socket_symlink_matches_fstat_and_proc_net() {
    ensure_host();
    let domain = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).expect("TaskTables::new"));
    let vfs = Vfs::with_tasks(Arc::clone(&tasks)).expect("Vfs::with_tasks");
    let thread = domain.register();
    let root_mem = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
    vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
        .unwrap();
    let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
    let fds = FdTable::with_default_limit();

    // Mount real /proc first, then /proc/net over it (matching warden setup).
    vfs.mkdir(&thread, fs_ctx, b"/proc", 0o555).unwrap();
    let procfs = vfs
        .mount_procfs(&thread, fs_ctx, b"/proc", ProcFsConfig::default())
        .unwrap();
    let proc = procfs.filesystem();
    let dir = CreateInodeSpec::directory(0o555);
    let (sys_dir, pinned_sys) =
        match proc.create_entry(&thread, proc.root_dentry(), b"sys", &dir, false) {
            Ok((d, _)) => (d, false),
            Err(Errno::EEXIST) => (
                proc.lookup_child_pinned(&thread, proc.root_dentry(), b"sys")
                    .unwrap(),
                true,
            ),
            Err(e) => panic!("create /proc/sys: {e:?}"),
        };
    proc.create_entry(&thread, proc.root_dentry(), b"net", &dir, false)
        .unwrap();
    proc.create_entry(&thread, sys_dir, b"net", &dir, false)
        .unwrap();
    if pinned_sys {
        proc.unpin_dentry(&thread, sys_dir);
    }
    let init = tasks
        .spawn_init_process(&thread, TaskHandleSet::default())
        .expect("spawn_init_process");
    assert_eq!(init.tgid, 1);
    let registry = procfs.process_registry().expect("default registry");
    registry.set_fd_table(1, Arc::clone(&fds));

    let id = SandboxNetworkIdentity::new(
        JobId::new(1, 2820),
        DEFAULT_PRIVATE_PREFIX,
        DEFAULT_CONTROL_PREFIX,
        Ipv4Addr::new(10, 0, 0, 1),
        SandboxEpoch(1),
    );
    let stack = Arc::new(NetStack::new(id, 4, TcpConfig::default()));
    let net = NetSubsystem::new(stack);
    net.register_with_vfs(&vfs);
    let _proc_net = net.mount_proc_net(&vfs, &thread, fs_ctx).unwrap();

    // Create TCP, UDP, UNIX, and NETLINK sockets and bind them so they appear in /proc/net/*.
    let tcp_fd = net
        .socket(&vfs, &thread, &fds, i32::from(AF_INET), SOCK_STREAM, 0)
        .unwrap();
    net.bind(
        &vfs,
        &thread,
        &fds,
        tcp_fd,
        &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0),
    )
    .unwrap();
    net.listen(&vfs, &thread, &fds, tcp_fd, 8).unwrap();

    let udp_fd = net
        .socket(&vfs, &thread, &fds, i32::from(AF_INET), SOCK_DGRAM, 0)
        .unwrap();
    net.bind(
        &vfs,
        &thread,
        &fds,
        udp_fd,
        &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0),
    )
    .unwrap();

    let unix_fd = net
        .socket(&vfs, &thread, &fds, i32::from(AF_UNIX), SOCK_STREAM, 0)
        .unwrap();
    net.bind(
        &vfs,
        &thread,
        &fds,
        unix_fd,
        &LinuxSockAddr::Unix(rvisor_kernel_net::unix::types::UnixAddr::Abstract(
            b"proc_fd_ino_test".to_vec(),
        )),
    )
    .unwrap();

    let nl_fd = net
        .socket(&vfs, &thread, &fds, i32::from(AF_NETLINK), SOCK_DGRAM, 0)
        .unwrap();

    let read_proc = |path: &[u8]| -> String {
        let fd = vfs
            .open(&thread, fs_ctx, &fds, path, OpenFlags::RDONLY, 0)
            .unwrap();
        let mut buf = vec![0u8; 8192];
        let n = vfs.read(&thread, &fds, fd, &mut buf).unwrap();
        vfs.close(&thread, &fds, fd).unwrap();
        String::from_utf8(buf[..n].to_vec()).unwrap()
    };

    let check_fd_matches_fstat = |fd: u32, label: &str| -> u64 {
        let st = vfs.fstat(&thread, &fds, fd).unwrap();
        let link = String::from_utf8(
            vfs.readlink(&thread, fs_ctx, format!("/proc/1/fd/{fd}").as_bytes())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            link,
            format!("socket:[{}]", st.ino),
            "{label}: /proc/1/fd/{fd} symlink must match fstat st_ino"
        );
        st.ino
    };

    let tcp_ino = check_fd_matches_fstat(tcp_fd, "tcp");
    let udp_ino = check_fd_matches_fstat(udp_fd, "udp");
    let unix_ino = check_fd_matches_fstat(unix_fd, "unix");
    let _nl_ino = check_fd_matches_fstat(nl_fd, "netlink");

    // Verify /proc/net/{tcp,udp,unix} report the exact same inode as fstat and /proc/1/fd/*.
    let proc_tcp = read_proc(b"/proc/net/tcp");
    let tcp_inodes: Vec<u64> = proc_tcp
        .lines()
        .skip(1)
        .filter_map(|l| l.split_whitespace().nth(9)?.parse::<u64>().ok())
        .collect();
    assert!(
        tcp_inodes.contains(&tcp_ino),
        "tcp inode {tcp_ino} missing from /proc/net/tcp:\n{proc_tcp}"
    );

    let proc_udp = read_proc(b"/proc/net/udp");
    let udp_inodes: Vec<u64> = proc_udp
        .lines()
        .skip(1)
        .filter_map(|l| l.split_whitespace().nth(9)?.parse::<u64>().ok())
        .collect();
    assert!(
        udp_inodes.contains(&udp_ino),
        "udp inode {udp_ino} missing from /proc/net/udp:\n{proc_udp}"
    );

    let proc_unix = read_proc(b"/proc/net/unix");
    let unix_inodes: Vec<u64> = proc_unix
        .lines()
        .skip(1)
        .filter_map(|l| l.split_whitespace().nth(6)?.parse::<u64>().ok())
        .collect();
    assert!(
        unix_inodes.contains(&unix_ino),
        "unix inode {unix_ino} missing from /proc/net/unix:\n{proc_unix}"
    );

    for fd in [tcp_fd, udp_fd, unix_fd, nl_fd] {
        vfs.close(&thread, &fds, fd).unwrap();
    }
    let _ = tasks.exit_task(init.owner, 0, &thread);
}

#[test]
fn unix_so_peercred_reports_non_root_euid_egid() {
    let mut env = SocketTestEnv::new(ArchKind::X86_64, 1378);
    expect_ok(
        env.syscall(x86_sys::SYS_SETGID as usize, [2050, 0, 0, 0, 0, 0]),
        "setgid(2050)",
    );
    expect_ok(
        env.syscall(x86_sys::SYS_SETUID as usize, [1050, 0, 0, 0, 0, 0]),
        "setuid(1050)",
    );

    let sv_va = GUEST_MEM_BASE + 0x100;
    expect_ok(
        env.syscall(
            x86_sys::SYS_SOCKETPAIR as usize,
            [AF_UNIX as u64, SOCK_STREAM as u64, 0, sv_va, 0, 0],
        ),
        "socketpair",
    );
    let ux_a = env.mm.read_i32(sv_va) as u64;
    let ux_b = env.mm.read_i32(sv_va + 4) as u64;

    let opt_va = GUEST_MEM_BASE + 0x140;
    let optlen_va = GUEST_MEM_BASE + 0x160;
    env.mm
        .write_u32(optlen_va, PeerCredentials::WIRE_LEN as u32);
    expect_ok(
        env.syscall(
            x86_sys::SYS_GETSOCKOPT as usize,
            [
                ux_b,
                SOL_SOCKET as u64,
                SO_PEERCRED as u64,
                opt_va,
                optlen_va,
                0,
            ],
        ),
        "SO_PEERCRED",
    );
    let peer_creds =
        PeerCredentials::from_le_bytes(&env.mm.read_bytes(opt_va, PeerCredentials::WIRE_LEN))
            .unwrap();
    assert_eq!(peer_creds.pid, 1);
    assert_eq!(peer_creds.uid, 1050);
    assert_eq!(peer_creds.gid, 2050);

    let _ = env.syscall(x86_sys::SYS_CLOSE as usize, [ux_a, 0, 0, 0, 0, 0]);
    let _ = env.syscall(x86_sys::SYS_CLOSE as usize, [ux_b, 0, 0, 0, 0, 0]);
}
