#![forbid(unsafe_code)]

//! Dual-arch (`Arm64` + `X86_64`) regression tests for Tier 2 PTY, termios,
//! controlling-TTY, `/proc/<pid>/stat` TTY fields, pipe `POLLERR|POLLOUT`, and
//! `epoll_ctl` validation / `EPOLLEXCLUSIVE` conformance fixes.

mod common;

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_abi::epoll::{
    EPOLL_CTL_ADD, EPOLL_CTL_MOD, EPOLLERR, EPOLLET, EPOLLEXCLUSIVE, EPOLLHUP, EPOLLIN,
    EPOLLONESHOT, EPOLLOUT, EPOLLPRI, EPOLLWAKEUP,
};
use rvisor_kernel_abi::errno::Errno;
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
    B38400, CREAD, CS8, DevFs, DevPtsFs, EFD_NONBLOCK, FdTable, FileContentHost, HUPCL, ICANON,
    IUTF8, MemFs, MountFlags, ONOCR, PTY_CANON_LINE_MAX, PollEvents, ProcFs, ProcFsConfig, TCFLSH,
    TCGETS, TCSETS, TIOCGPKT, TIOCGPTN, TIOCGWINSZ, TIOCNOTTY, TIOCPKT, TIOCPKT_DATA,
    TIOCPKT_FLUSHREAD, TIOCPKT_FLUSHWRITE, TIOCSPTLCK, Termios, UNIX98_PTY_SLAVE_MAJOR, Vfs,
    Winsize,
};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_sys::{
    SyscallArgs, SyscallCtx, SyscallOutcome, dispatch_syscall_arm64, dispatch_syscall_x86_64, sys,
};
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{SpawnedTask, TaskHandleSet, TaskTables};

const ARCHES: [ArchKind; 2] = [ArchKind::Arm64, ArchKind::X86_64];
const PAGE: u64 = 4096;
const SCRATCH_LEN: u64 = 32 * PAGE;

const AT_FDCWD: u64 = -100i64 as u64;
const O_RDONLY: u64 = 0;
const O_RDWR: u64 = 2;
const O_CREAT: u64 = 0o100;
const O_NOCTTY: u64 = 0o400;
const O_TRUNC: u64 = 0o1000;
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
    _domain: Arc<QuiescenceDomain>,
    tasks: Arc<TaskTables>,
    mm: Arc<MmManager<TestPlatform>>,
    vfs: Arc<Vfs>,
    _root: MemFs,
    _dev: (DevFs, DevPtsFs),
    _proc: ProcFs,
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
        vfs.mkdir(&thread, fs_ctx, b"/proc", 0o555).unwrap();
        let dev = vfs.mount_devfs(&thread, fs_ctx, b"/dev").unwrap();
        let proc = vfs
            .mount_procfs(&thread, fs_ctx, b"/proc", ProcFsConfig::default())
            .unwrap();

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
                    fs_context: fs_ctx,
                    ..TaskHandleSet::default()
                },
            )
            .unwrap();

        Self {
            arch,
            _domain: domain,
            tasks,
            mm,
            vfs,
            _root: root,
            _dev: dev,
            _proc: proc,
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

    fn put_bytes(&self, data: &[u8]) -> u64 {
        let ptr = self.alloc(data.len().max(1));
        self.mm.copy_out(self.as_handle, ptr, data).unwrap();
        ptr
    }

    fn put_cstr(&self, s: &[u8]) -> u64 {
        let mut buf = s.to_vec();
        buf.push(0);
        self.put_bytes(&buf)
    }

    fn read_bytes(&self, addr: u64, len: usize) -> Vec<u8> {
        let mut buf = vec![0u8; len];
        self.mm.copy_in(self.as_handle, addr, &mut buf).unwrap();
        buf
    }

    fn read_i32(&self, addr: u64) -> i32 {
        i32::from_le_bytes(self.read_bytes(addr, 4).try_into().unwrap())
    }

    fn put_i32(&self, v: i32) -> u64 {
        self.put_bytes(&v.to_le_bytes())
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

    fn call(&mut self, name: &str, a: &[u64]) -> SyscallOutcome {
        let nr = self.nr(name);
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

    fn openat(&mut self, path: &[u8], flags: u64, mode: u64) -> Result<u32, Errno> {
        let p = self.put_cstr(path);
        match self.call("openat", &[AT_FDCWD, p, flags, mode]) {
            SyscallOutcome::Return(fd) => Ok(fd as u32),
            SyscallOutcome::Error(e) => Err(e),
            other => panic!("unexpected openat outcome: {other:?}"),
        }
    }

    fn close(&mut self, fd: u32) {
        assert_eq!(
            self.call("close", &[u64::from(fd)]),
            SyscallOutcome::Return(0)
        );
    }

    fn ioctl(&mut self, fd: u32, cmd: u64, arg: u64) -> Result<u64, Errno> {
        match self.call("ioctl", &[u64::from(fd), cmd, arg]) {
            SyscallOutcome::Return(v) => Ok(v),
            SyscallOutcome::Error(e) => Err(e),
            other => panic!("unexpected ioctl outcome: {other:?}"),
        }
    }

    fn write_fd(&mut self, fd: u32, data: &[u8]) -> Result<usize, Errno> {
        let p = self.put_bytes(data);
        match self.call("write", &[u64::from(fd), p, data.len() as u64]) {
            SyscallOutcome::Return(n) => Ok(n as usize),
            SyscallOutcome::Error(e) => Err(e),
            other => panic!("unexpected write outcome: {other:?}"),
        }
    }

    fn read_fd(&mut self, fd: u32, max: usize) -> Result<Vec<u8>, Errno> {
        let p = self.alloc(max.max(1));
        match self.call("read", &[u64::from(fd), p, max as u64]) {
            SyscallOutcome::Return(n) => Ok(self.read_bytes(p, n as usize)),
            SyscallOutcome::Error(e) => Err(e),
            other => panic!("unexpected read outcome: {other:?}"),
        }
    }

    fn poll_one(&mut self, fd: u32, events: i16) -> i16 {
        let mut pfd = [0u8; 8];
        pfd[0..4].copy_from_slice(&(fd as i32).to_le_bytes());
        pfd[4..6].copy_from_slice(&events.to_le_bytes());
        let p = self.put_bytes(&pfd);
        let ts = self.put_bytes(&[0u8; 16]); // 0ns immediate timeout
        let out = self.call("ppoll", &[p, 1, ts, 0, 8]);
        assert!(matches!(out, SyscallOutcome::Return(_)));
        let raw = self.read_bytes(p, 8);
        i16::from_le_bytes([raw[6], raw[7]])
    }

    /// Open `/dev/ptmx`, unlock it, and open `/dev/pts/<n>` with `replica_flags`.
    fn open_pty_pair(&mut self, replica_flags: u64) -> (u32, u32, u32) {
        let master = self.openat(b"/dev/ptmx", O_RDWR | O_NONBLOCK, 0).unwrap();
        let unlock = self.put_i32(0);
        self.ioctl(master, TIOCSPTLCK, unlock).unwrap();
        let ptn_ptr = self.alloc(4);
        self.ioctl(master, TIOCGPTN, ptn_ptr).unwrap();
        let ptn = self.read_i32(ptn_ptr) as u32;
        let path = format!("/dev/pts/{ptn}");
        let replica = self
            .openat(path.as_bytes(), replica_flags | O_NONBLOCK, 0)
            .unwrap();
        (master, replica, ptn)
    }

    fn get_termios(&mut self, fd: u32) -> Termios {
        let ptr = self.alloc(36);
        self.ioctl(fd, TCGETS, ptr).unwrap();
        let raw: [u8; 36] = self.read_bytes(ptr, 36).try_into().unwrap();
        Termios::from_linux_bytes(&raw)
    }

    fn set_termios(&mut self, fd: u32, t: Termios) {
        let ptr = self.put_bytes(&t.to_linux_bytes());
        self.ioctl(fd, TCSETS, ptr).unwrap();
    }
}

#[test]
fn pty_default_termios_winsize_and_truncate_einval() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let (master, replica, ptn) = env.open_pty_pair(O_RDWR | O_TRUNC);

        // Default termios has B38400|CS8|CREAD and NO HUPCL.
        let t = env.get_termios(replica);
        assert_eq!(t.c_cflag, B38400 | CS8 | CREAD);
        assert_eq!(t.c_cflag & HUPCL, 0);

        // Default winsize is 0x0.
        let ws_ptr = env.alloc(8);
        env.ioctl(replica, TIOCGWINSZ, ws_ptr).unwrap();
        let ws = Winsize::from_linux_bytes(&env.read_bytes(ws_ptr, 8).try_into().unwrap());
        assert_eq!(ws, Winsize::default());
        assert_eq!((ws.ws_row, ws.ws_col), (0, 0));

        // truncate and ftruncate on /dev/ptmx (on RO /dev mount) and /dev/pts/<n> return EINVAL.
        let ptmx_p = env.put_cstr(b"/dev/ptmx");
        let pts_p = env.put_cstr(format!("/dev/pts/{ptn}").as_bytes());
        assert_eq!(
            env.call("truncate", &[ptmx_p, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            env.call("truncate", &[pts_p, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            env.call("ftruncate", &[u64::from(master), 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            env.call("ftruncate", &[u64::from(replica), 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );

        env.close(replica);
        env.close(master);
    }
}

#[test]
fn pty_open_controlling_tty_noctty_tiocnotty_and_proc_stat() {
    for arch in ARCHES {
        let mut env = Env::new(arch);

        // Before any controlling TTY, /proc/1/stat has tty_nr=0, tpgid=-1.
        let stat_fd = env.openat(b"/proc/1/stat", O_RDONLY, 0).unwrap();
        let stat_str = String::from_utf8(env.read_fd(stat_fd, 1024).unwrap()).unwrap();
        env.close(stat_fd);
        let fields: Vec<&str> = stat_str.split_whitespace().collect();
        assert_eq!(fields[6], "0");
        assert_eq!(fields[7], "-1");

        // Opening with O_NOCTTY must NOT attach controlling TTY.
        let (m1, r1, _) = env.open_pty_pair(O_RDWR | O_NOCTTY);
        assert_eq!(env.ioctl(r1, TIOCNOTTY, 0), Err(Errno::ENOTTY));
        env.close(r1);
        env.close(m1);

        // Opening without O_NOCTTY attaches controlling TTY for session leader.
        let (m2, r2, ptn) = env.open_pty_pair(O_RDWR);

        // /proc/1/stat must report new_encode_dev(makedev(136, ptn)) and tpgid == 1.
        let stat_fd = env.openat(b"/proc/1/stat", O_RDONLY, 0).unwrap();
        let stat_str = String::from_utf8(env.read_fd(stat_fd, 1024).unwrap()).unwrap();
        env.close(stat_fd);
        let fields: Vec<&str> = stat_str.split_whitespace().collect();
        let want_tty =
            ((UNIX98_PTY_SLAVE_MAJOR & 0xfff) << 8) | (ptn & 0xff) | ((ptn & !0xff) << 12);
        assert_eq!(fields[6], want_tty.to_string());
        assert_eq!(fields[7], "1");

        // TIOCNOTTY on master must fail with ENOTTY, while replica succeeds.
        assert_eq!(env.ioctl(m2, TIOCNOTTY, 0), Err(Errno::ENOTTY));
        env.ioctl(r2, TIOCNOTTY, 0).unwrap();
        assert_eq!(env.ioctl(r2, TIOCNOTTY, 0), Err(Errno::ENOTTY));

        env.close(r2);
        env.close(m2);
    }
}

#[test]
fn pty_master_hangup_poll_and_eio_after_replica_close() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let (master, replica, _) = env.open_pty_pair(O_RDWR | O_NOCTTY);

        env.write_fd(replica, b"hi").unwrap();
        env.close(replica);

        // Buffered data is still readable from master after replica closes.
        assert_eq!(env.read_fd(master, 8).unwrap(), b"hi");

        // Once drained, master read returns EIO and poll reports POLLHUP|POLLOUT|POLLWRNORM.
        assert_eq!(env.read_fd(master, 8), Err(Errno::EIO));
        let mask = (PollEvents::IN | PollEvents::OUT | PollEvents::RDNORM | PollEvents::WRNORM)
            .bits() as i16;
        let rev = env.poll_one(master, mask);
        let want = (PollEvents::HUP | PollEvents::OUT | PollEvents::WRNORM).bits() as i16;
        assert_eq!(rev, want);

        env.close(master);
    }
}

#[test]
fn pty_packet_mode_and_tcflsh_status() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let (master, replica, _) = env.open_pty_pair(O_RDWR | O_NOCTTY);

        let one = env.put_i32(1);
        assert_eq!(env.ioctl(replica, TIOCPKT, one), Err(Errno::ENOTTY));
        assert_eq!(env.ioctl(replica, TIOCGPKT, one), Err(Errno::ENOTTY));
        env.ioctl(master, TIOCPKT, one).unwrap();

        let gpkt = env.alloc(4);
        env.ioctl(master, TIOCGPKT, gpkt).unwrap();
        assert_eq!(env.read_i32(gpkt), 1);

        // Data written to replica is prefixed with TIOCPKT_DATA (0) on master read.
        env.write_fd(replica, b"x").unwrap();
        assert_eq!(env.read_fd(master, 4).unwrap(), vec![TIOCPKT_DATA, b'x']);

        // Replica-side TCFLSH reports status byte + POLLIN|POLLPRI.
        let pri_mask = (PollEvents::IN | PollEvents::PRI).bits() as i16;
        env.ioctl(replica, TCFLSH, 0).unwrap();
        assert_eq!(env.poll_one(master, pri_mask) & pri_mask, pri_mask);
        assert_eq!(env.read_fd(master, 4).unwrap(), vec![TIOCPKT_FLUSHREAD]);

        env.ioctl(replica, TCFLSH, 1).unwrap();
        assert_eq!(env.read_fd(master, 4).unwrap(), vec![TIOCPKT_FLUSHWRITE]);

        env.ioctl(replica, TCFLSH, 2).unwrap();
        assert_eq!(
            env.read_fd(master, 4).unwrap(),
            vec![TIOCPKT_FLUSHREAD | TIOCPKT_FLUSHWRITE]
        );

        // Master-side TCFLSH does NOT generate packet status bytes.
        env.ioctl(master, TCFLSH, 2).unwrap();
        assert_eq!(env.poll_one(master, pri_mask), 0);

        env.close(replica);
        env.close(master);
    }
}

#[test]
fn pty_line_discipline_onocr_iutf8_vwerase_and_canon_cap() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let (master, replica, _) = env.open_pty_pair(O_RDWR | O_NOCTTY);

        // 1. ONOCR suppresses CR at column 0, allows CR at column > 0, resets column to 0.
        let mut t = env.get_termios(replica);
        t.c_oflag |= ONOCR;
        env.set_termios(replica, t);
        env.write_fd(replica, b"\r").unwrap();
        assert_eq!(env.read_fd(master, 4), Err(Errno::EAGAIN));
        env.write_fd(replica, b"ab\r").unwrap();
        assert_eq!(env.read_fd(master, 8).unwrap(), b"ab\r");
        env.write_fd(replica, b"\r").unwrap();
        assert_eq!(env.read_fd(master, 4), Err(Errno::EAGAIN));

        // 2. IUTF8 multibyte backspace and orphan continuation byte preservation.
        let mut t = Termios::default();
        t.c_iflag |= IUTF8;
        env.set_termios(replica, t);
        env.write_fd(master, b"gviso\xc6\xa9\x7f\n").unwrap();
        assert_eq!(env.read_fd(replica, 32).unwrap(), b"gviso\n");
        assert_eq!(
            env.read_fd(master, 32).unwrap(),
            b"gviso\xc6\xa9\x08 \x08\r\n"
        );

        env.write_fd(master, b"\x80\x7f\n").unwrap();
        assert_eq!(env.read_fd(replica, 32).unwrap(), b"\x80\n");
        assert_eq!(env.read_fd(master, 32).unwrap(), b"\x80\r\n");

        // 3. VWERASE (^W, 0x17) erases one word.
        env.write_fd(master, b"hello hi\x17\n").unwrap();
        assert_eq!(env.read_fd(replica, 32).unwrap(), b"hello \n");
        assert_eq!(
            env.read_fd(master, 64).unwrap(),
            b"hello hi\x08 \x08\x08 \x08\r\n"
        );

        // 4. Canonical line capped at 4095 non-delimiter bytes + '\n' = 4096.
        let mut big = vec![b'M'; PTY_CANON_LINE_MAX + 4];
        big.push(b'\n');
        env.write_fd(master, &big).unwrap();
        let line = env.read_fd(replica, PTY_CANON_LINE_MAX + 8).unwrap();
        assert_eq!(line.len(), PTY_CANON_LINE_MAX);
        assert_eq!(line[PTY_CANON_LINE_MAX - 2], b'M');
        assert_eq!(line[PTY_CANON_LINE_MAX - 1], b'\n');
        assert_eq!(env.read_fd(replica, 8), Err(Errno::EAGAIN));
        // Drain echo.
        while env.read_fd(master, 4096).is_ok() {}

        // 5. Switch !ICANON -> ICANON with >4095 bytes without newline.
        let mut raw = Termios::default();
        raw.c_lflag &= !ICANON;
        env.set_termios(replica, raw);
        let chunk = vec![b'X'; 4100];
        env.write_fd(master, &chunk).unwrap();
        env.set_termios(replica, Termios::default());
        let got = env.read_fd(replica, 4096).unwrap();
        assert_eq!(got.len(), PTY_CANON_LINE_MAX - 1);
        assert_eq!(env.read_fd(replica, 8), Err(Errno::EAGAIN));

        env.close(replica);
        env.close(master);
    }
}

#[test]
fn pipe_closed_reader_poll_reports_err_and_out_and_epoll_ctl_validation() {
    for arch in ARCHES {
        let mut env = Env::new(arch);

        // 1. Pipe write end with closed read end reports POLLERR | POLLOUT | POLLWRNORM.
        let pipe_ptr = env.alloc(8);
        assert_eq!(env.call("pipe2", &[pipe_ptr, 0]), SyscallOutcome::Return(0));
        let rfd = env.read_i32(pipe_ptr) as u32;
        let wfd = env.read_i32(pipe_ptr + 4) as u32;
        env.close(rfd);
        let rev = env.poll_one(wfd, PollEvents::OUT.bits() as i16);
        assert_ne!(rev & PollEvents::ERR.bits() as i16, 0);
        assert_ne!(rev & PollEvents::OUT.bits() as i16, 0);
        env.close(wfd);

        // 2. epoll_ctl validation order & EPOLLEXCLUSIVE rules.
        let SyscallOutcome::Return(ep1) = env.call("epoll_create1", &[0]) else {
            panic!("epoll_create1 failed");
        };
        let SyscallOutcome::Return(ep2) = env.call("epoll_create1", &[0]) else {
            panic!("epoll_create1 failed");
        };
        let SyscallOutcome::Return(efd) = env.call("eventfd2", &[0, u64::from(EFD_NONBLOCK)])
        else {
            panic!("eventfd2 failed");
        };
        let reg = env.openat(b"/regfile", O_RDWR | O_CREAT, 0o644).unwrap();

        let make_ev = |env: &Env, events: u32| -> u64 {
            let mut raw = [0u8; 16];
            raw[0..4].copy_from_slice(&events.to_le_bytes());
            if env.arch == ArchKind::Arm64 {
                env.put_bytes(&raw)
            } else {
                env.put_bytes(&raw[..12])
            }
        };

        // Null event pointer checked BEFORE epfd/fd/op.
        assert_eq!(
            env.call("epoll_ctl", &[u64::MAX, EPOLL_CTL_ADD as u64, u64::MAX, 0]),
            SyscallOutcome::Error(Errno::EFAULT)
        );
        assert_eq!(
            env.call("epoll_ctl", &[ep1, u64::MAX, u64::from(reg), 0]),
            SyscallOutcome::Error(Errno::EFAULT)
        );

        // Non-epollable target returns EPERM BEFORE invalid op or non-epoll epfd.
        let ev_in = make_ev(&env, EPOLLIN);
        assert_eq!(
            env.call("epoll_ctl", &[ep1, u64::MAX, u64::from(reg), ev_in]),
            SyscallOutcome::Error(Errno::EPERM)
        );
        assert_eq!(
            env.call(
                "epoll_ctl",
                &[efd, EPOLL_CTL_ADD as u64, u64::from(reg), ev_in]
            ),
            SyscallOutcome::Error(Errno::EPERM)
        );

        // EPOLLEXCLUSIVE rejected on epoll target, invalid bits, and MOD.
        let ev_excl = make_ev(&env, EPOLLIN | EPOLLEXCLUSIVE);
        let ev_excl_bad = make_ev(&env, EPOLLIN | EPOLLEXCLUSIVE | EPOLLONESHOT);
        let ev_excl_pri = make_ev(&env, EPOLLIN | EPOLLEXCLUSIVE | EPOLLPRI);
        let ev_excl_ok = make_ev(
            &env,
            EPOLLIN | EPOLLOUT | EPOLLERR | EPOLLHUP | EPOLLWAKEUP | EPOLLET | EPOLLEXCLUSIVE,
        );
        assert_eq!(
            env.call("epoll_ctl", &[ep1, EPOLL_CTL_ADD as u64, ep2, ev_excl]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            env.call("epoll_ctl", &[ep1, EPOLL_CTL_ADD as u64, efd, ev_excl_bad]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            env.call("epoll_ctl", &[ep1, EPOLL_CTL_ADD as u64, efd, ev_excl_pri]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            env.call("epoll_ctl", &[ep1, EPOLL_CTL_MOD as u64, efd, ev_excl]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        // Valid EPOLLEXCLUSIVE add succeeds, and subsequent MOD fails with EINVAL.
        assert_eq!(
            env.call("epoll_ctl", &[ep1, EPOLL_CTL_ADD as u64, efd, ev_excl_ok]),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            env.call("epoll_ctl", &[ep1, EPOLL_CTL_MOD as u64, efd, ev_in]),
            SyscallOutcome::Error(Errno::EINVAL)
        );

        env.close(reg);
        env.close(efd as u32);
        env.close(ep2 as u32);
        env.close(ep1 as u32);
    }
}
