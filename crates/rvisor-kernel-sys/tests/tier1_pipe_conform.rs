#![forbid(unsafe_code)]

//! Dual-arch (`ArchKind::Arm64` + `ArchKind::X86_64`) regression tests for
//! Tier 1 pipe/FIFO conformance:
//! - `pipe2(O_DIRECT)` packet mode & arch-specific flag translation
//! - `fcntl(F_GETFL / F_SETFL / F_GETPIPE_SZ / F_SETPIPE_SZ)`
//! - `ioctl(FIONREAD)` on both ends
//! - `tee(2)` (non-destructive pipe-to-pipe copy, errors, `EAGAIN`, `EPIPE` + `SIGPIPE`)
//! - `splice(2)` (`RLIMIT_FSIZE` `EFBIG` without draining pipe, offset overflow, `PIPE_BUF` atomicity)
//! - `vmsplice(2)` (user `iovec`s to/from pipe, errors)
//! - `EOF` / `EPIPE` / `SIGPIPE` / `POLLHUP` / `POLLERR` / zero-length I/O.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::fcntl::{F_GETFL, F_SETFL, O_CLOEXEC, O_CREAT, O_NONBLOCK, O_RDWR, O_TRUNC};
use rvisor_kernel_abi::signal::{SIGPIPE, SIGXFSZ};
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
    F_GETPIPE_SZ, F_SETPIPE_SZ, FdTable, MemFs, MountFlags, PIPE_BUF, PollEvents, Vfs,
};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_net::sockabi::FIONREAD;
use rvisor_kernel_sys::{
    SyscallArgs, SyscallCtx, SyscallOutcome, dispatch_syscall_arm64, dispatch_syscall_x86_64, sys,
};
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{RLIMIT_FSIZE, RLimit, SpawnedTask, TaskHandleSet, TaskTables};

const ARCHES: [ArchKind; 2] = [ArchKind::Arm64, ArchKind::X86_64];
const AT_FDCWD: u64 = -100i64 as u64;
const SPLICE_F_NONBLOCK: u64 = 2;
const PROT_READ: u32 = 1;
const PROT_WRITE: u32 = 2;
const MAP_PRIVATE: u32 = 2;
const MAP_ANONYMOUS: u32 = 0x20;

struct TestPlatform {
    arch: ArchKind,
    next_space: AtomicU64,
}

impl Platform for TestPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: self.arch,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: false,
            device_mapping: false,
            vcpu_thread_movable: false,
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

    fn destroy_address_space(&self, _: SpaceId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn new_vcpu(&self, _: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn destroy_vcpu(&self, _: VcpuId) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn map(&self, _: SpaceId, _: GuestRange, _: MapSource, _: Prot) -> Result<(), PlatformError> {
        Ok(())
    }

    fn protect(&self, _: SpaceId, _: GuestRange, _: Prot) -> Result<(), PlatformError> {
        Ok(())
    }

    fn unmap(&self, _: SpaceId, _: GuestRange) -> Result<(), PlatformError> {
        Ok(())
    }

    fn run(&self, _: VcpuId, _: SpaceId, _: &mut PlatformRegs) -> Result<Exit, PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn get_fp_state(&self, _: VcpuId, _: &mut [u8]) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn set_fp_state(&self, _: VcpuId, _: &[u8]) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn kick(&self, _: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn set_dirty_tracking(&self, _: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

struct PipeHarness {
    arch: ArchKind,
    tasks: Arc<TaskTables>,
    mm: Arc<MmManager<TestPlatform>>,
    vfs: Arc<Vfs>,
    _root: MemFs,
    fs_ctx: Handle<FsContext>,
    fd_table: Arc<FdTable>,
    thread: RegisteredThread,
    as_handle: Handle<AddressSpace>,
    thread_group: Handle<ThreadGroup>,
    owner: Option<PrivateOwner<Task>>,
    deferred: DeferredList,
    scratch: u64,
    _quiescence: Arc<QuiescenceDomain>,
}

impl PipeHarness {
    fn new(arch: ArchKind) -> Self {
        common::ensure_test_host();
        let quiescence = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).expect("TaskTables"));
        let mm = Arc::new(
            MmManager::new(
                tasks.table_set(),
                Arc::new(ExtentPool::new()),
                Arc::new(TestPlatform {
                    arch,
                    next_space: AtomicU64::new(1),
                }),
                MmConfig::default(),
            )
            .expect("MmManager"),
        );
        let vfs = Vfs::with_tasks(Arc::clone(&tasks)).expect("Vfs");
        let thread = quiescence.register();
        let root = MemFs::new(
            Arc::clone(&quiescence),
            &thread,
            Arc::clone(vfs.mem_store()),
        )
        .expect("MemFs");
        vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
            .expect("mount_root");
        let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).expect("fs_ctx");
        let as_handle = mm.create_address_space(&thread).expect("as");
        let scratch = mm
            .mmap_anonymous_abi(
                &thread,
                as_handle,
                0,
                32 * 4096,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
            )
            .expect("mmap scratch");
        let SpawnedTask {
            thread_group,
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
            .expect("spawn_init_process");
        let fd_table = FdTable::with_default_limit();
        Self {
            arch,
            tasks,
            mm,
            vfs,
            _root: root,
            fs_ctx,
            fd_table,
            thread,
            as_handle,
            thread_group,
            owner: Some(owner),
            deferred: DeferredList::new(),
            scratch,
            _quiescence: quiescence,
        }
    }

    fn nr(&self, name: &str) -> usize {
        let spec = sys::REGISTERED_SYSCALLS
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("{name} not registered"));
        match self.arch {
            ArchKind::Arm64 => spec.nr_arm64.expect("arm64 nr"),
            ArchKind::X86_64 => spec.nr_x86_64.expect("x86_64 nr"),
        }
    }

    fn arch_o_direct(&self) -> u32 {
        match self.arch {
            ArchKind::Arm64 => rvisor_kernel_abi::arm64::O_DIRECT,
            ArchKind::X86_64 => rvisor_kernel_abi::x86_64::O_DIRECT,
        }
    }

    fn other_arch_o_direct(&self) -> u32 {
        match self.arch {
            ArchKind::Arm64 => rvisor_kernel_abi::x86_64::O_DIRECT,
            ArchKind::X86_64 => rvisor_kernel_abi::arm64::O_DIRECT,
        }
    }

    fn call(&mut self, name: &str, args: [u64; 6]) -> SyscallOutcome {
        let nr = self.nr(name);
        let mut ctx = SyscallCtx {
            mm: &*self.mm,
            tasks: &self.tasks,
            owner: self.owner.as_mut().expect("owner"),
            thread_group: self.thread_group,
            address_space: self.as_handle,
            thread: &mut self.thread,
            deferred: &mut self.deferred,
            syscall_nr: nr as u64,
            orig_arg0: args[0],
            fp_restored: false,
            fp_xstate: None,
            vfs: Some(&self.vfs),
            fd_table: Some(&self.fd_table),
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

    fn write_mem(&self, addr: u64, data: &[u8]) {
        self.mm
            .copy_out(self.as_handle, addr, data)
            .expect("copy_out");
    }

    fn read_mem(&self, addr: u64, len: usize) -> Vec<u8> {
        let mut buf = vec![0u8; len];
        self.mm
            .copy_in(self.as_handle, addr, &mut buf)
            .expect("copy_in");
        buf
    }

    fn pipe2(&mut self, flags: u32) -> Result<(u32, u32), Errno> {
        let fds_ptr = self.scratch;
        match self.call("pipe2", [fds_ptr, u64::from(flags), 0, 0, 0, 0]) {
            SyscallOutcome::Return(0) => {
                let raw = self.read_mem(fds_ptr, 8);
                let rfd = u32::from_le_bytes(raw[0..4].try_into().unwrap());
                let wfd = u32::from_le_bytes(raw[4..8].try_into().unwrap());
                Ok((rfd, wfd))
            }
            SyscallOutcome::Error(e) => Err(e),
            other => panic!("unexpected pipe2 outcome: {other:?}"),
        }
    }

    fn close(&mut self, fd: u32) {
        assert_eq!(
            self.call("close", [u64::from(fd), 0, 0, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
    }

    fn write_fd(&mut self, fd: u32, data: &[u8]) -> SyscallOutcome {
        let ptr = self.scratch + 4096;
        self.write_mem(ptr, data);
        self.call("write", [u64::from(fd), ptr, data.len() as u64, 0, 0, 0])
    }

    fn read_fd(&mut self, fd: u32, len: usize) -> Result<Vec<u8>, Errno> {
        let ptr = self.scratch + 16384;
        match self.call("read", [u64::from(fd), ptr, len as u64, 0, 0, 0]) {
            SyscallOutcome::Return(n) => Ok(self.read_mem(ptr, n as usize)),
            SyscallOutcome::Error(e) => Err(e),
            other => panic!("unexpected read outcome: {other:?}"),
        }
    }

    fn fcntl(&mut self, fd: u32, cmd: i32, arg: u64) -> SyscallOutcome {
        self.call("fcntl", [u64::from(fd), cmd as u64, arg, 0, 0, 0])
    }

    fn ioctl_fionread(&mut self, fd: u32) -> Result<i32, Errno> {
        let ptr = self.scratch + 64;
        match self.call("ioctl", [u64::from(fd), FIONREAD, ptr, 0, 0, 0]) {
            SyscallOutcome::Return(0) => {
                let raw = self.read_mem(ptr, 4);
                Ok(i32::from_le_bytes(raw.try_into().unwrap()))
            }
            SyscallOutcome::Error(e) => Err(e),
            other => panic!("unexpected ioctl outcome: {other:?}"),
        }
    }

    fn open_file(&mut self, path: &str) -> u32 {
        let ptr = self.scratch + 128;
        let mut bytes = path.as_bytes().to_vec();
        bytes.push(0);
        self.write_mem(ptr, &bytes);
        let flags = u64::from(O_RDWR | O_CREAT | O_TRUNC);
        match self.call("openat", [AT_FDCWD, ptr, flags, 0o644, 0, 0]) {
            SyscallOutcome::Return(fd) => fd as u32,
            other => panic!("openat failed: {other:?}"),
        }
    }

    fn take_pending_signal(&mut self) -> Option<i32> {
        self.tasks
            .dequeue_deliverable_signal(self.owner.as_ref().expect("owner"), &self.thread)
            .map(|s| s.signo)
    }
}

impl Drop for PipeHarness {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.take() {
            self.tasks.exit_task(owner, 0, &self.thread);
        }
        let _ = self
            .tasks
            .reap_thread_group(self.thread_group, &self.thread, &mut self.deferred);
        self.tasks
            .drain_deferred_list(&mut self.deferred, &self.thread, |_| {});
        let _ = self.mm.destroy_address_space(&self.thread, self.as_handle);
    }
}

#[test]
fn pipe2_direct_packet_mode_and_arch_flags_dual_arch() {
    for arch in ARCHES {
        let mut h = PipeHarness::new(arch);

        // Wrong-arch O_DIRECT bit must be rejected with EINVAL.
        let wrong_direct = h.other_arch_o_direct();
        assert_eq!(h.pipe2(wrong_direct), Err(Errno::EINVAL), "arch={arch:?}");

        // Valid arch O_DIRECT | O_NONBLOCK | O_CLOEXEC succeeds and reflects in F_GETFL.
        let direct = h.arch_o_direct();
        let (rfd, wfd) = h
            .pipe2(direct | O_NONBLOCK | O_CLOEXEC)
            .expect("pipe2(O_DIRECT)");

        let SyscallOutcome::Return(rfl) = h.fcntl(rfd, F_GETFL, 0) else {
            panic!("F_GETFL failed");
        };
        assert_ne!(rfl as u32 & direct, 0, "read end O_DIRECT arch={arch:?}");
        assert_ne!(
            rfl as u32 & O_NONBLOCK,
            0,
            "read end O_NONBLOCK arch={arch:?}"
        );

        // Zero-length write creates no packet; non-blocking read still sees EAGAIN.
        assert_eq!(h.write_fd(wfd, b""), SyscallOutcome::Return(0));
        assert_eq!(h.read_fd(rfd, 16), Err(Errno::EAGAIN));

        // Two distinct packets: short read on first discards remainder.
        assert_eq!(h.write_fd(wfd, b"hello"), SyscallOutcome::Return(5));
        assert_eq!(h.write_fd(wfd, b"world!"), SyscallOutcome::Return(6));
        assert_eq!(h.ioctl_fionread(rfd), Ok(11));
        assert_eq!(h.ioctl_fionread(wfd), Ok(11));

        assert_eq!(h.read_fd(rfd, 3), Ok(b"hel".to_vec()));
        // "lo" was discarded; next read gets the second packet intact.
        assert_eq!(h.read_fd(rfd, 32), Ok(b"world!".to_vec()));
        assert_eq!(h.read_fd(rfd, 16), Err(Errno::EAGAIN));

        // Write larger than PIPE_BUF splits into PIPE_BUF-sized packets.
        let big = vec![0xABu8; PIPE_BUF + 100];
        assert_eq!(
            h.write_fd(wfd, &big),
            SyscallOutcome::Return((PIPE_BUF + 100) as u64)
        );
        assert_eq!(h.read_fd(rfd, PIPE_BUF + 512).unwrap().len(), PIPE_BUF);
        assert_eq!(h.read_fd(rfd, PIPE_BUF + 512).unwrap().len(), 100);

        // Clearing O_DIRECT via F_SETFL restores stream semantics on both arches.
        assert_eq!(
            h.fcntl(wfd, F_SETFL, u64::from(O_NONBLOCK)),
            SyscallOutcome::Return(0)
        );
        let SyscallOutcome::Return(wfl) = h.fcntl(wfd, F_GETFL, 0) else {
            panic!("F_GETFL failed");
        };
        assert_eq!(wfl as u32 & direct, 0, "O_DIRECT cleared arch={arch:?}");
        assert_eq!(h.write_fd(wfd, b"ab"), SyscallOutcome::Return(2));
        assert_eq!(h.write_fd(wfd, b"cd"), SyscallOutcome::Return(2));
        assert_eq!(h.read_fd(rfd, 10), Ok(b"abcd".to_vec()));

        // Mixed stream -> F_SETFL(O_DIRECT) -> direct -> F_SETFL(stream) -> stream must preserve
        // preceding streaming bytes without losing or misaligning packet boundaries.
        assert_eq!(h.write_fd(wfd, b"hello"), SyscallOutcome::Return(5));
        assert_eq!(
            h.fcntl(wfd, F_SETFL, u64::from(O_NONBLOCK | direct)),
            SyscallOutcome::Return(0)
        );
        assert_eq!(h.write_fd(wfd, b"ab"), SyscallOutcome::Return(2));
        assert_eq!(
            h.fcntl(wfd, F_SETFL, u64::from(O_NONBLOCK)),
            SyscallOutcome::Return(0)
        );
        assert_eq!(h.write_fd(wfd, b"xyz"), SyscallOutcome::Return(3));

        // Short read on preceding stream chunk must NOT discard its tail.
        assert_eq!(h.read_fd(rfd, 2), Ok(b"he".to_vec()));
        assert_eq!(h.read_fd(rfd, 10), Ok(b"llo".to_vec()));
        // Short read on the direct packet discards only the packet's remainder ("b").
        assert_eq!(h.read_fd(rfd, 1), Ok(b"a".to_vec()));
        // Following stream bytes remain intact.
        assert_eq!(h.read_fd(rfd, 10), Ok(b"xyz".to_vec()));
        assert_eq!(h.read_fd(rfd, 10), Err(Errno::EAGAIN));

        h.close(rfd);
        h.close(wfd);
    }
}

#[test]
fn pipe_size_fionread_eof_epipe_and_poll_dual_arch() {
    for arch in ARCHES {
        let mut h = PipeHarness::new(arch);
        let (rfd, wfd) = h.pipe2(O_NONBLOCK).expect("pipe2");

        // F_SETPIPE_SZ rounds 0 up to 4096, rejects > MAX_PIPE_CAPACITY with EINVAL,
        // and rejects shrink below buffered bytes with EBUSY.
        assert_eq!(h.fcntl(rfd, F_SETPIPE_SZ, 0), SyscallOutcome::Return(4096));
        assert_eq!(h.fcntl(wfd, F_GETPIPE_SZ, 0), SyscallOutcome::Return(4096));
        assert_eq!(
            h.fcntl(wfd, F_SETPIPE_SZ, 8192),
            SyscallOutcome::Return(8192)
        );
        assert_eq!(
            h.fcntl(rfd, F_SETPIPE_SZ, 0x7fff_ffff_ffff_ffff),
            SyscallOutcome::Error(Errno::EINVAL)
        );

        let full = vec![0x55u8; 8192];
        assert_eq!(h.write_fd(wfd, &full), SyscallOutcome::Return(8192));
        assert_eq!(
            h.fcntl(wfd, F_SETPIPE_SZ, 4096),
            SyscallOutcome::Error(Errno::EBUSY)
        );
        assert_eq!(h.ioctl_fionread(rfd), Ok(8192));
        assert_eq!(h.read_fd(rfd, 8192).unwrap().len(), 8192);

        // Zero-length read/write succeed immediately.
        assert_eq!(h.write_fd(wfd, b""), SyscallOutcome::Return(0));
        assert_eq!(h.read_fd(rfd, 0), Ok(Vec::new()));

        // Closing read end -> POLLERR on write end, write returns EPIPE + queues SIGPIPE.
        h.close(rfd);
        let pinned_w = h
            .fd_table
            .get_and_pin(&h.thread, h.vfs.file_table(), wfd)
            .expect("pin wfd");
        let w_ev = h
            .vfs
            .with_pinned_file_ops(&h.thread, pinned_w.handle(), |ops, fctx| {
                Ok(ops.poll_readiness(fctx))
            })
            .expect("poll");
        h.vfs.unpin_file(&h.thread, pinned_w);
        assert!(w_ev.contains(PollEvents::ERR), "arch={arch:?}");

        assert_eq!(
            h.write_fd(wfd, b"x"),
            SyscallOutcome::Error(Errno::EPIPE),
            "arch={arch:?}"
        );
        assert_eq!(h.take_pending_signal(), Some(SIGPIPE));
        h.close(wfd);

        // Closing write end -> POLLHUP on read end, read returns 0 (EOF).
        let (rfd2, wfd2) = h.pipe2(O_NONBLOCK).expect("pipe2");
        h.close(wfd2);
        let pinned_r = h
            .fd_table
            .get_and_pin(&h.thread, h.vfs.file_table(), rfd2)
            .expect("pin rfd2");
        let r_ev = h
            .vfs
            .with_pinned_file_ops(&h.thread, pinned_r.handle(), |ops, fctx| {
                Ok(ops.poll_readiness(fctx))
            })
            .expect("poll");
        h.vfs.unpin_file(&h.thread, pinned_r);
        assert!(r_ev.contains(PollEvents::HUP), "arch={arch:?}");
        assert_eq!(h.read_fd(rfd2, 16), Ok(Vec::new()));
        h.close(rfd2);
    }
}

#[test]
fn tee_syscall_dual_arch() {
    for arch in ARCHES {
        let mut h = PipeHarness::new(arch);

        let (r1, w1) = h.pipe2(0).expect("pipe1");
        let (r2, w2) = h.pipe2(0).expect("pipe2");
        let reg = h.open_file("/tee_reg");

        // Same pipe -> EINVAL.
        assert_eq!(
            h.call("tee", [u64::from(r1), u64::from(w1), 4096, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        // Non-pipe -> EINVAL.
        assert_eq!(
            h.call("tee", [u64::from(reg), u64::from(w2), 4096, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            h.call("tee", [u64::from(r1), u64::from(reg), 4096, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        // Non-blocking empty source -> EAGAIN.
        assert_eq!(
            h.call(
                "tee",
                [u64::from(r1), u64::from(w2), 4096, SPLICE_F_NONBLOCK, 0, 0]
            ),
            SyscallOutcome::Error(Errno::EAGAIN)
        );

        // Partial read: source has 2048 bytes, request 4096 -> returns 2048 and preserves source.
        let payload = vec![0x3Cu8; 2048];
        assert_eq!(h.write_fd(w1, &payload), SyscallOutcome::Return(2048));
        assert_eq!(
            h.call("tee", [u64::from(r1), u64::from(w2), 4096, 0, 0, 0]),
            SyscallOutcome::Return(2048)
        );
        assert_eq!(h.read_fd(r2, 2048), Ok(payload.clone()));
        assert_eq!(h.read_fd(r1, 2048), Ok(payload));

        // Partial write: destination capacity 8192 with 4096 already buffered -> tee copies 4096.
        assert_eq!(
            h.fcntl(w2, F_SETPIPE_SZ, 8192),
            SyscallOutcome::Return(8192)
        );
        let big = vec![0x7Au8; 8192];
        assert_eq!(h.write_fd(w1, &big), SyscallOutcome::Return(8192));
        assert_eq!(h.write_fd(w2, &big[..4096]), SyscallOutcome::Return(4096));
        assert_eq!(
            h.call("tee", [u64::from(r1), u64::from(w2), 8192, 0, 0, 0]),
            SyscallOutcome::Return(4096)
        );

        // Broken destination pipe -> EPIPE + SIGPIPE.
        h.close(r2);
        assert_eq!(
            h.call("tee", [u64::from(r1), u64::from(w2), 4096, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EPIPE)
        );
        assert_eq!(h.take_pending_signal(), Some(SIGPIPE));

        h.close(r1);
        h.close(w1);
        h.close(w2);
        h.close(reg);
    }
}

#[test]
fn splice_rlimit_fsize_overflow_and_pipe_buf_atomicity_dual_arch() {
    for arch in ARCHES {
        let mut h = PipeHarness::new(arch);

        // 1. Offset + len overflow past i64::MAX -> EINVAL (without draining pipe).
        let (rfd, wfd) = h.pipe2(0).expect("pipe");
        let reg = h.open_file("/splice_overflow");
        assert_eq!(h.write_fd(wfd, b"keep-me"), SyscallOutcome::Return(7));
        let off_ptr = h.scratch + 256;
        let overflow_off: i64 = i64::MAX - 1;
        h.write_mem(off_ptr, &overflow_off.to_le_bytes());
        assert_eq!(
            h.call("splice", [u64::from(rfd), 0, u64::from(reg), off_ptr, 3, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(h.ioctl_fionread(rfd), Ok(7));

        // 2. RLIMIT_FSIZE hit -> EFBIG + SIGXFSZ, and source pipe is NOT drained.
        let limit = 4096u64;
        assert_eq!(
            h.call("ftruncate", [u64::from(reg), limit, 0, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            h.call("lseek", [u64::from(reg), limit, 0, 0, 0, 0]),
            SyscallOutcome::Return(limit)
        );
        h.tasks
            .set_rlimit(
                h.thread_group,
                RLIMIT_FSIZE,
                RLimit {
                    cur: limit,
                    max: limit,
                },
            )
            .expect("set_rlimit");

        assert_eq!(
            h.call("splice", [u64::from(rfd), 0, u64::from(reg), 0, 7, 0]),
            SyscallOutcome::Error(Errno::EFBIG)
        );
        assert_eq!(h.take_pending_signal(), Some(SIGXFSZ));
        assert_eq!(h.read_fd(rfd, 7), Ok(b"keep-me".to_vec()));

        // 3. PIPE_BUF atomicity on write(2): pipe with 128 bytes free, non-blocking write of
        // PIPE_BUF bytes must return EAGAIN (all-or-nothing), while splice transfers 128 bytes
        // without losing any remaining file data.
        assert_eq!(
            h.fcntl(wfd, F_SETPIPE_SZ, 4096),
            SyscallOutcome::Return(4096)
        );
        assert_eq!(
            h.fcntl(wfd, F_SETFL, u64::from(O_NONBLOCK)),
            SyscallOutcome::Return(0)
        );
        let fill = vec![0x11u8; 4096 - 128];
        assert_eq!(
            h.write_fd(wfd, &fill),
            SyscallOutcome::Return((4096 - 128) as u64)
        );
        let atomic_payload = vec![0x22u8; PIPE_BUF];
        assert_eq!(
            h.write_fd(wfd, &atomic_payload),
            SyscallOutcome::Error(Errno::EAGAIN)
        );
        assert_eq!(h.ioctl_fionread(rfd), Ok(4096 - 128));

        assert_eq!(
            h.call("lseek", [u64::from(reg), 0, 0, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            h.call(
                "splice",
                [
                    u64::from(reg),
                    0,
                    u64::from(wfd),
                    0,
                    PIPE_BUF as u64,
                    SPLICE_F_NONBLOCK,
                ]
            ),
            SyscallOutcome::Return(128)
        );
        assert_eq!(h.ioctl_fionread(rfd), Ok(4096));

        h.close(rfd);
        h.close(wfd);
        h.close(reg);
    }
}

#[test]
fn vmsplice_syscall_dual_arch() {
    for arch in ARCHES {
        let mut h = PipeHarness::new(arch);

        let (rfd, wfd) = h.pipe2(O_NONBLOCK).expect("pipe");
        let reg = h.open_file("/vmsplice_reg");

        // Non-pipe fd -> EBADF.
        assert_eq!(
            h.call("vmsplice", [u64::from(reg), h.scratch, 0, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EBADF)
        );

        // Write two iovecs into pipe via vmsplice.
        let b1 = h.scratch + 512;
        let b2 = h.scratch + 1024;
        h.write_mem(b1, b"hello ");
        h.write_mem(b2, b"vmsplice");
        let iov_ptr = h.scratch + 2048;
        let mut iov = Vec::with_capacity(32);
        iov.extend_from_slice(&b1.to_le_bytes());
        iov.extend_from_slice(&6u64.to_le_bytes());
        iov.extend_from_slice(&b2.to_le_bytes());
        iov.extend_from_slice(&8u64.to_le_bytes());
        h.write_mem(iov_ptr, &iov);

        assert_eq!(
            h.call("vmsplice", [u64::from(wfd), iov_ptr, 2, 0, 0, 0]),
            SyscallOutcome::Return(14)
        );

        // Read back via vmsplice on read end into two destination iovecs.
        let d1 = h.scratch + 3072;
        let d2 = h.scratch + 3584;
        let dst_iov_ptr = h.scratch + 2560;
        let mut dst_iov = Vec::with_capacity(32);
        dst_iov.extend_from_slice(&d1.to_le_bytes());
        dst_iov.extend_from_slice(&5u64.to_le_bytes());
        dst_iov.extend_from_slice(&d2.to_le_bytes());
        dst_iov.extend_from_slice(&9u64.to_le_bytes());
        h.write_mem(dst_iov_ptr, &dst_iov);

        assert_eq!(
            h.call("vmsplice", [u64::from(rfd), dst_iov_ptr, 2, 0, 0, 0]),
            SyscallOutcome::Return(14)
        );
        assert_eq!(h.read_mem(d1, 5), b"hello");
        assert_eq!(h.read_mem(d2, 9), b" vmsplice");

        // Closed read end -> EPIPE + SIGPIPE.
        h.close(rfd);
        assert_eq!(
            h.call("vmsplice", [u64::from(wfd), iov_ptr, 2, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EPIPE)
        );
        assert_eq!(h.take_pending_signal(), Some(SIGPIPE));

        h.close(wfd);
        h.close(reg);
    }
}
