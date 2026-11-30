//! Acceptance tests for live stub descriptor handover on x86-64
//! `SeccompTrapPlatform` (Issue #953).
//!
//! Covers:
//! 1. In-process Blue -> Green live handover over `UnixStream::pair` (`SCM_RIGHTS`),
//!    preserving guest memory mappings (including `MapSource::Device` under
//!    `--features test-device`), `/proc/<stub_pid>/maps` inode/offset continuity,
//!    continuous syscall sequence, XMM/FP state continuity, and exact-ID
//!    `BackingRegistry` / `LinuxHost` region & device descriptor transfer.
//! 2. Multi-vCPU concurrent live handover preserving multiple vCPU slots.
//! 3. Pre-`Commit` rollback: fencing (`EBUSY`), dropping `StagedLiveSpace` without
//!    activating, `abort_space_handoff`, resuming cleanly on Blue, then committing to Green.
//! 4. `Usertrap` syscall-site patching (`patch_threshold = 1`) across abort & commit:
//!    patch on Blue -> export (unpatches) -> abort -> re-patch on Blue -> export ->
//!    commit -> re-patch and execute patched syscalls on Green.
//! 5. Cross-process Blue exit survival, lifeline orphan auto-exit on Blue `SIGKILL`
//!    and post-commit `StagedLiveSpace` drop, plus validation/security rejections
//!    (digest/arch/version/magic/fd-count mismatch, `handover_lifeline_ns == 0`,
//!    duplicate export, active-vCPU export).
//! 6. Zero `/proc/self/fd` or stub process leaks after handover + teardown.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use core::ffi::{c_int, c_void};
use std::collections::BTreeMap;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command};
use std::sync::{Arc, Barrier, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Instant;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::Arch;
use rvisor_kernel_arch::x86_64::X86_64;
use rvisor_kernel_core::{
    Exit, ExtentRun, GuestRange, Host, HostError, MapSource, Platform, PlatformError, Prot,
    RegionId, SpaceId, VcpuConfig, VcpuId,
};
use rvisor_kernel_platform::{
    BackingRegistry, ExportedRegion, LIVE_STUB_ARCH_X86_64, LIVE_STUB_FD_COUNT, LinuxHost,
    LiveStubExportV1, RegionKind, SeccompTrapConfig, SeccompTrapPlatform,
};

const PAGE: u64 = 4096;
const CODE_VA: u64 = 0x0040_0000;
const DATA_VA: u64 = 0x0050_0000;
#[cfg(feature = "test-device")]
const DEV_VA: u64 = 0x1000_0000;
const RW: Prot = Prot::READ.union(Prot::WRITE);
const RX: Prot = Prot::READ.union(Prot::EXEC);

const CANARY_A: u64 = 0xDEAD_BEEF_CAFE_0001;
const CANARY_B: u64 = 0x1122_3344_5566_7788;
const LIFELINE_NS: u64 = 100_000_000; // 100 ms
const ORPHAN_LIFELINE_NS: u64 = 50_000_000; // 50 ms

/// Verified x86-64 guest payload:
/// - Trap 1 (on Blue):
///   `mov [rdi], rsi`        (48 89 37)             -> writes CANARY_A to [DATA_VA]
///   `movq xmm0, rsi`        (66 48 0f 6e c6)       -> loads CANARY_A into xmm0[63:0]
///   `inc r12`               (49 ff c4)             -> r12 += 1
///   `mov eax, 39; syscall`  (b8 27 00 00 00 0f 05) -> SYS_GETPID (7-byte patchable site)
/// - Trap 2 (on Green or Blue after rollback):
///   `mov r13, [rdi]`        (4c 8b 2f)             -> reads [DATA_VA] into r13
///   `mov [rdi + 8], r14`    (4c 89 77 08)          -> writes CANARY_B to [DATA_VA + 8]
///   `movq r15, xmm0`        (66 49 0f 7e c7)       -> reads xmm0[63:0] into r15
///   `inc r12`               (49 ff c4)             -> r12 += 1
///   `mov eax, 39; syscall`  (b8 27 00 00 00 0f 05) -> SYS_GETPID
/// - Trap 3:
///   `inc r12`               (49 ff c4)             -> r12 += 1
///   `mov eax, 39; syscall`  (b8 27 00 00 00 0f 05) -> SYS_GETPID
const GUEST_PAYLOAD: &[u8] = &[
    // Trap 1
    0x48, 0x89, 0x37, // mov [rdi], rsi
    0x66, 0x48, 0x0f, 0x6e, 0xc6, // movq xmm0, rsi
    0x49, 0xff, 0xc4, // inc r12
    0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
    0x0f, 0x05, // syscall
    // Trap 2
    0x4c, 0x8b, 0x2f, // mov r13, [rdi]
    0x4c, 0x89, 0x77, 0x08, // mov [rdi + 8], r14
    0x66, 0x49, 0x0f, 0x7e, 0xc7, // movq r15, xmm0
    0x49, 0xff, 0xc4, // inc r12
    0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
    0x0f, 0x05, // syscall
    // Trap 3
    0x49, 0xff, 0xc4, // inc r12
    0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
    0x0f, 0x05, // syscall
];

/// Patchable loop payload for usertrap testing:
///   loop:
///     inc r12                 (49 ff c4)
///     mov eax, 39; syscall    (b8 27 00 00 00 0f 05)
///     jmp loop                (eb f4)  ; -12 bytes
const LOOP_SYSCALL_PAYLOAD: &[u8] = &[
    0x49, 0xff, 0xc4, // inc r12
    0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
    0x0f, 0x05, // syscall
    0xeb, 0xf4, // jmp -12
];

/// Tight spin loop (`jmp .`) for testing active-vCPU export refusal.
const SPIN_PAYLOAD: &[u8] = &[0xeb, 0xfe];

/// File-local RwLock preventing parallel tests from racing with `/proc/self/fd` leak checks.
static FD_TABLE: RwLock<()> = RwLock::new(());

fn fd_shared() -> RwLockReadGuard<'static, ()> {
    FD_TABLE.read().unwrap_or_else(PoisonError::into_inner)
}

fn fd_exclusive() -> RwLockWriteGuard<'static, ()> {
    FD_TABLE.write().unwrap_or_else(PoisonError::into_inner)
}

fn open_fds() -> BTreeMap<u32, String> {
    fs::read_dir("/proc/self/fd")
        .expect("read /proc/self/fd")
        .filter_map(|e| {
            let e = e.ok()?;
            let fd = e.file_name().to_str()?.parse().ok()?;
            let target = fs::read_link(e.path()).ok()?;
            Some((fd, target.to_string_lossy().into_owned()))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Raw Linux x86-64 SCM_RIGHTS, pidfd, ppoll, dup, and memfd helpers
// ---------------------------------------------------------------------------

const SYS_SENDMSG: usize = 46;
const SYS_RECVMSG: usize = 47;
const SYS_FCNTL: usize = 72;
const SYS_PPOLL: usize = 271;
#[cfg(feature = "test-device")]
const SYS_MEMFD_CREATE: usize = 319;
const SYS_PIDFD_OPEN: usize = 434;

const F_DUPFD: usize = 0;
const F_DUPFD_CLOEXEC: usize = 1030;
const SOL_SOCKET: c_int = 1;
const SCM_RIGHTS: c_int = 1;
const MSG_NOSIGNAL: usize = 0x4000;
const MSG_CMSG_CLOEXEC: usize = 0x4000_0000;
const MAX_SCM_FDS: usize = 16;

#[repr(C)]
struct IoVec {
    iov_base: *mut c_void,
    iov_len: usize,
}

#[repr(C)]
struct MsgHdr {
    msg_name: *mut c_void,
    msg_namelen: u32,
    _pad0: u32,
    msg_iov: *mut IoVec,
    msg_iovlen: usize,
    msg_control: *mut c_void,
    msg_controllen: usize,
    msg_flags: c_int,
    _pad1: c_int,
}

#[repr(C, align(8))]
struct CmsgHeader {
    cmsg_len: usize,
    cmsg_level: c_int,
    cmsg_type: c_int,
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

fn raw_syscall3(nr: usize, a0: usize, a1: usize, a2: usize) -> isize {
    let ret: isize;
    // SAFETY: Raw Linux x86-64 syscall with caller-validated arguments.
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") nr as isize => ret,
            in("rdi") a0,
            in("rsi") a1,
            in("rdx") a2,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

fn raw_syscall5(nr: usize, a0: usize, a1: usize, a2: usize, a3: usize, a4: usize) -> isize {
    let ret: isize;
    // SAFETY: Raw Linux x86-64 syscall with caller-validated arguments.
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") nr as isize => ret,
            in("rdi") a0,
            in("rsi") a1,
            in("rdx") a2,
            in("r10") a3,
            in("r8") a4,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

fn cmsg_align(len: usize) -> usize {
    (len + 7) & !7
}

fn send_msg_with_fds(sock: &UnixStream, payload: &[u8], fds: &[RawFd]) {
    assert!(!payload.is_empty() && fds.len() <= MAX_SCM_FDS);
    let len_bytes = (payload.len() as u32).to_le_bytes();
    let mut framed = Vec::with_capacity(4 + payload.len());
    framed.extend_from_slice(&len_bytes);
    framed.extend_from_slice(payload);

    let hdr_len = core::mem::size_of::<CmsgHeader>();
    let data_len = core::mem::size_of_val(fds);
    let cmsg_len = hdr_len + data_len;
    let cmsg_space = cmsg_align(cmsg_len);
    let mut cmsg_buf = vec![0u64; cmsg_space.div_ceil(8)];

    let mut iov = IoVec {
        iov_base: framed.as_mut_ptr().cast::<c_void>(),
        iov_len: framed.len(),
    };
    let (msg_control, msg_controllen) = if fds.is_empty() {
        (core::ptr::null_mut(), 0)
    } else {
        let ptr = cmsg_buf.as_mut_ptr().cast::<u8>();
        // SAFETY: `cmsg_buf` is 8-byte aligned and sized for `CmsgHeader + fds`.
        unsafe {
            ptr.cast::<CmsgHeader>().write(CmsgHeader {
                cmsg_len,
                cmsg_level: SOL_SOCKET,
                cmsg_type: SCM_RIGHTS,
            });
            let fds_dst = ptr.add(hdr_len).cast::<c_int>();
            for (i, &fd) in fds.iter().enumerate() {
                fds_dst.add(i).write(fd);
            }
        }
        (ptr.cast::<c_void>(), cmsg_space)
    };

    let msg = MsgHdr {
        msg_name: core::ptr::null_mut(),
        msg_namelen: 0,
        _pad0: 0,
        msg_iov: &raw mut iov,
        msg_iovlen: 1,
        msg_control,
        msg_controllen,
        msg_flags: 0,
        _pad1: 0,
    };

    loop {
        let rc = raw_syscall3(
            SYS_SENDMSG,
            sock.as_raw_fd() as isize as usize,
            (&raw const msg) as usize,
            MSG_NOSIGNAL,
        );
        if rc == -(Errno::EINTR.raw() as isize) {
            continue;
        }
        assert_eq!(
            rc,
            framed.len() as isize,
            "sendmsg failed: rc={rc} (expected {})",
            framed.len()
        );
        return;
    }
}

fn recv_msg_with_fds(sock: &UnixStream, expected_fds: usize) -> (Vec<u8>, Vec<OwnedFd>) {
    assert!(expected_fds <= MAX_SCM_FDS);
    let mut buf = vec![0u8; 64 * 1024];
    let hdr_len = core::mem::size_of::<CmsgHeader>();
    let cmsg_space = cmsg_align(hdr_len + MAX_SCM_FDS * core::mem::size_of::<c_int>());
    let mut cmsg_buf = vec![0u64; cmsg_space.div_ceil(8)];

    let mut iov = IoVec {
        iov_base: buf.as_mut_ptr().cast::<c_void>(),
        iov_len: buf.len(),
    };
    let mut msg = MsgHdr {
        msg_name: core::ptr::null_mut(),
        msg_namelen: 0,
        _pad0: 0,
        msg_iov: &raw mut iov,
        msg_iovlen: 1,
        msg_control: cmsg_buf.as_mut_ptr().cast::<c_void>(),
        msg_controllen: cmsg_space,
        msg_flags: 0,
        _pad1: 0,
    };

    let n = loop {
        let rc = raw_syscall3(
            SYS_RECVMSG,
            sock.as_raw_fd() as isize as usize,
            (&raw mut msg) as usize,
            MSG_CMSG_CLOEXEC,
        );
        if rc == -(Errno::EINTR.raw() as isize) {
            continue;
        }
        assert!(rc >= 4, "recvmsg failed or short read: rc={rc}");
        break rc as usize;
    };

    let expected_payload_len = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
    assert_eq!(n, 4 + expected_payload_len, "payload length mismatch");

    const MSG_CTRUNC: c_int = 0x8;
    assert_eq!(
        msg.msg_flags & MSG_CTRUNC,
        0,
        "recvmsg control data truncated (MSG_CTRUNC set): msg_flags={:#x}",
        msg.msg_flags
    );

    let mut received_fds = Vec::new();
    if msg.msg_controllen >= hdr_len {
        let ptr = cmsg_buf.as_ptr().cast::<u8>();
        // SAFETY: Kernel populated `cmsg_buf` up to `msg.msg_controllen`.
        let hdr = unsafe { ptr.cast::<CmsgHeader>().read() };
        if hdr.cmsg_level == SOL_SOCKET && hdr.cmsg_type == SCM_RIGHTS && hdr.cmsg_len >= hdr_len {
            let count = (hdr.cmsg_len - hdr_len) / core::mem::size_of::<c_int>();
            let fds_src = unsafe { ptr.add(hdr_len).cast::<c_int>() };
            for i in 0..count {
                let raw = unsafe { fds_src.add(i).read() };
                // SAFETY: `recvmsg(MSG_CMSG_CLOEXEC)` installed a fresh owned fd.
                received_fds.push(unsafe { OwnedFd::from_raw_fd(raw) });
            }
        }
    }
    assert_eq!(
        received_fds.len(),
        expected_fds,
        "expected {expected_fds} SCM_RIGHTS fds, got {}",
        received_fds.len()
    );
    (buf[4..n].to_vec(), received_fds)
}

fn pidfd_open(pid: i32) -> OwnedFd {
    let rc = raw_syscall3(SYS_PIDFD_OPEN, pid as isize as usize, 0, 0);
    assert!(rc >= 0, "pidfd_open({pid}) failed: {rc}");
    // SAFETY: `pidfd_open` returned a fresh owned fd.
    unsafe { OwnedFd::from_raw_fd(rc as i32) }
}

fn dup_cloexec(fd: RawFd) -> OwnedFd {
    let rc = raw_syscall3(SYS_FCNTL, fd as isize as usize, F_DUPFD_CLOEXEC, 0);
    assert!(rc >= 0, "fcntl(F_DUPFD_CLOEXEC) failed: {rc}");
    // SAFETY: `fcntl` returned a fresh owned fd.
    unsafe { OwnedFd::from_raw_fd(rc as i32) }
}

fn dup_inheritable(fd: RawFd) -> OwnedFd {
    let rc = raw_syscall3(SYS_FCNTL, fd as isize as usize, F_DUPFD, 3);
    assert!(rc >= 0, "fcntl(F_DUPFD) failed: {rc}");
    // SAFETY: `fcntl` returned a fresh owned fd without FD_CLOEXEC.
    unsafe { OwnedFd::from_raw_fd(rc as i32) }
}

fn poll_in(fd: RawFd, timeout_ns: u64) -> bool {
    const POLLIN: i16 = 1;
    let deadline = Instant::now() + std::time::Duration::from_nanos(timeout_ns);
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        let mut pfd = PollFd {
            fd,
            events: POLLIN,
            revents: 0,
        };
        let ts = Timespec {
            tv_sec: rem.as_secs() as i64,
            tv_nsec: rem.subsec_nanos() as i64,
        };
        let rc = raw_syscall5(
            SYS_PPOLL,
            (&raw mut pfd) as usize,
            1,
            (&raw const ts) as usize,
            0,
            8,
        );
        if rc == -(Errno::EINTR.raw() as isize) {
            if Instant::now() >= deadline {
                return false;
            }
            continue;
        }
        return rc > 0 && (pfd.revents & POLLIN) != 0;
    }
}

#[cfg(feature = "test-device")]
fn create_memfd_sized(name: &core::ffi::CStr, len: u64) -> OwnedFd {
    let rc = raw_syscall3(
        SYS_MEMFD_CREATE,
        name.as_ptr() as usize,
        1, /* MFD_CLOEXEC */
        0,
    );
    assert!(rc >= 0, "memfd_create failed: {rc}");
    // SAFETY: `memfd_create` returned a fresh owned fd.
    let file = unsafe { fs::File::from_raw_fd(rc as i32) };
    file.set_len(len).expect("ftruncate memfd");
    file.into()
}

fn proc_maps_entry(pid: i32, va: u64) -> Option<(u64, u64)> {
    let maps = fs::read_to_string(format!("/proc/{pid}/maps")).ok()?;
    for line in maps.lines() {
        let mut fields = line.split_whitespace();
        let range = fields.next()?;
        let _perms = fields.next()?;
        let off_hex = fields.next()?;
        let _dev = fields.next()?;
        let ino_str = fields.next()?;
        let (s_hex, _) = range.split_once('-')?;
        let start = u64::from_str_radix(s_hex, 16).ok()?;
        if start == va {
            let off = u64::from_str_radix(off_hex, 16).ok()?;
            let ino = ino_str.parse::<u64>().ok()?;
            return Some((off, ino));
        }
    }
    None
}

fn write_bytes(base: usize, code: &[u8]) {
    // SAFETY: Caller provides a valid writable `HostRegion` of at least `code.len()` bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(code.as_ptr(), base as *mut u8, code.len());
    }
}

fn read_u64(base: usize, offset: usize) -> u64 {
    // SAFETY: Caller provides a valid readable `HostRegion` with sufficient length.
    unsafe { core::ptr::read_volatile((base + offset) as *const u64) }
}

fn map_region(plat: &dyn Platform, space: SpaceId, guest_va: u64, region: RegionId, prot: Prot) {
    plat.map(
        space,
        GuestRange::new(guest_va, PAGE),
        MapSource::Extents(ExtentRun {
            region,
            offset: 0,
            len: PAGE,
        }),
        prot,
    )
    .expect("map_region");
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn kill_and_wait(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn wait_success(&mut self) {
        if let Some(mut child) = self.0.take() {
            let status = child.wait().expect("wait for Blue child");
            assert!(status.success(), "Blue child exited with {status}");
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

// ---------------------------------------------------------------------------
// Test 1A: In-process live handover (SharedMemfd + LinuxHost + XMM continuity)
// ---------------------------------------------------------------------------

#[test]
fn in_process_live_handover_shared_mem_and_xmm_continuity() {
    let _guard = fd_shared();

    let reg_blue = Arc::new(BackingRegistry::new());
    let host_blue = LinuxHost::with_registry(Arc::clone(&reg_blue));
    let plat_blue = SeccompTrapPlatform::with_registry_and_config(
        Arc::clone(&reg_blue),
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("create Blue platform");

    let code_region = host_blue
        .alloc_backing(PAGE as usize)
        .expect("code backing");
    let data_region = host_blue
        .alloc_backing(PAGE as usize)
        .expect("data backing");
    write_bytes(code_region.base, GUEST_PAYLOAD);

    let space_blue = plat_blue.new_address_space().expect("new_address_space");
    let stub_pid = plat_blue.stub_pid(space_blue).expect("stub_pid");
    map_region(&plat_blue, space_blue, CODE_VA, code_region.id, RX);
    map_region(&plat_blue, space_blue, DATA_VA, data_region.id, RW);

    let vcpu_blue = plat_blue
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let mut regs = X86_64::init_user_regs(CODE_VA, DATA_VA + PAGE);
    regs.rdi = DATA_VA;
    regs.rsi = CANARY_A;
    regs.r12 = 0;
    regs.r14 = CANARY_B;

    // Trap 1 on Blue: guest writes CANARY_A to [DATA_VA], loads CANARY_A into xmm0, r12 = 1.
    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 1);
    assert_eq!(regs.orig_rax, 39);
    assert_eq!(read_u64(data_region.base, 0), CANARY_A);
    let data_map_before = proc_maps_entry(stub_pid, DATA_VA).expect("data mapping before handover");

    // Capture live FP/XMM state on Blue before export (warden-level FP transfer).
    let mut fp_buf = vec![0u8; plat_blue.caps().fp_state.size as usize];
    plat_blue
        .get_fp_state(vcpu_blue, &mut fp_buf)
        .expect("get_fp_state on Blue");

    // Export space and regions from Blue and send over UnixStream::pair (SCM_RIGHTS).
    let (export, export_fds) = plat_blue
        .export_space_live(space_blue)
        .expect("export_space_live");
    assert_eq!(export_fds.len(), LIVE_STUB_FD_COUNT);
    assert_eq!(export.arch, LIVE_STUB_ARCH_X86_64);
    let export_bytes = export.to_bytes();

    let exported_regions = host_blue.export_regions().expect("export_regions");
    assert_eq!(exported_regions.len(), 2);

    let (tx, rx) = UnixStream::pair().expect("UnixStream::pair");
    let raw_fds: Vec<RawFd> = export_fds.iter().map(AsRawFd::as_raw_fd).collect();
    send_msg_with_fds(&tx, &export_bytes, &raw_fds);
    drop(export_fds);

    let (recv_bytes, recv_fds) = recv_msg_with_fds(&rx, LIVE_STUB_FD_COUNT);
    let decoded = LiveStubExportV1::from_bytes(&recv_bytes).expect("from_bytes");
    assert_eq!(decoded, export);

    // Import regions into Green's isolated BackingRegistry + LinuxHost under exact RegionIds.
    let reg_green = Arc::new(BackingRegistry::new());
    let host_green = LinuxHost::with_registry(Arc::clone(&reg_green));
    let mut green_data_base = 0usize;
    for er in exported_regions {
        let rid = er.region_id;
        let kind = er.kind;
        let len = er.len;
        let dup_for_collision = dup_cloexec(er.fd.as_raw_fd());
        let imported = host_green.import_region(er).expect("import_region");
        assert_eq!(imported.id, rid);
        if rid == data_region.id {
            green_data_base = imported.base;
        }
        // Collision on same RegionId must fail closed with EEXIST.
        let dup_err = host_green.import_region(ExportedRegion {
            region_id: rid,
            kind,
            fd_offset: 0,
            len,
            source_id: None,
            fd: dup_for_collision,
        });
        assert_eq!(dup_err, Err(HostError::Io(Errno::EEXIST.raw())));
    }
    assert_ne!(green_data_base, 0);
    // Fresh allocation on Green must never collide with imported RegionIds.
    let fresh_green = host_green
        .alloc_backing(PAGE as usize)
        .expect("fresh alloc");
    assert!(fresh_green.id.0 > data_region.id.0.max(code_region.id.0));
    host_green
        .release_region(fresh_green.id)
        .expect("release fresh");

    // Stage on Green -> Commit on Blue -> Activate on Green -> Drop Blue!
    let plat_green = SeccompTrapPlatform::with_registry_and_config(
        Arc::clone(&reg_green),
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("create Green platform");

    let staged = plat_green
        .import_space_live(&decoded, recv_fds)
        .expect("import_space_live");
    assert_eq!(staged.stub_pid(), stub_pid);

    plat_blue
        .commit_space_handoff(space_blue)
        .expect("commit_space_handoff");
    let space_green = staged.activate(&plat_green).expect("activate_live_space");

    // Dropping Blue completely must NOT kill the live stub!
    drop(plat_blue);
    drop(host_blue);

    // Resume on Green: restore FP/XMM state and run Trap 2.
    let vcpu_green = plat_green
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu on Green");
    plat_green
        .set_fp_state(vcpu_green, &fp_buf)
        .expect("set_fp_state on Green");

    assert_eq!(
        plat_green.run(vcpu_green, space_green, &mut regs),
        Ok(Exit::Syscall),
        "zero spurious exits across Blue -> Green handover"
    );
    assert_eq!(regs.r12, 2, "syscall sequence must be continuous");
    assert_eq!(regs.r13, CANARY_A, "guest must read CANARY_A intact");
    assert_eq!(
        regs.r15, CANARY_A,
        "guest must observe preserved XMM0 state across handover"
    );
    assert_eq!(
        read_u64(green_data_base, 8),
        CANARY_B,
        "Green's shared mapping must observe CANARY_B written by guest"
    );

    let data_map_after = proc_maps_entry(stub_pid, DATA_VA).expect("data mapping after handover");
    assert_eq!(
        data_map_after, data_map_before,
        "stub data VMA inode & offset must be unchanged across handover"
    );

    // Trap 3 on Green.
    assert_eq!(
        plat_green.run(vcpu_green, space_green, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 3);

    plat_green.destroy_vcpu(vcpu_green).expect("destroy_vcpu");
    plat_green
        .destroy_address_space(space_green)
        .expect("destroy_address_space");
}

// ---------------------------------------------------------------------------
// Test 1B: In-process live handover with MapSource::Device VMA continuity
// ---------------------------------------------------------------------------

#[cfg(feature = "test-device")]
#[test]
fn in_process_live_handover_device_mmio_continuity() {
    use rvisor_kernel_core::{CacheMode, DeviceRange};

    let _guard = fd_shared();

    let reg_blue = Arc::new(BackingRegistry::new());
    let host_blue = LinuxHost::with_registry(Arc::clone(&reg_blue));
    let plat_blue = SeccompTrapPlatform::with_registry_and_config(
        Arc::clone(&reg_blue),
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("create Blue platform");

    let code_region = host_blue
        .alloc_backing(PAGE as usize)
        .expect("code backing");
    write_bytes(code_region.base, GUEST_PAYLOAD);

    let dev_fd = create_memfd_sized(c"rvisor-handover-dev", DEV_VA + PAGE);
    let dev_fd_check = dup_cloexec(dev_fd.as_raw_fd());
    let device_id = reg_blue.register_device_for_test(dev_fd);

    let space_blue = plat_blue.new_address_space().expect("new_address_space");
    let stub_pid = plat_blue.stub_pid(space_blue).expect("stub_pid");
    map_region(&plat_blue, space_blue, CODE_VA, code_region.id, RX);
    plat_blue
        .map(
            space_blue,
            GuestRange::new(DEV_VA, PAGE),
            MapSource::Device(DeviceRange {
                device_id,
                offset: DEV_VA,
                len: PAGE,
                cache_mode: CacheMode::WriteBack,
            }),
            RW,
        )
        .expect("map MapSource::Device");

    let vcpu_blue = plat_blue
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let mut regs = X86_64::init_user_regs(CODE_VA, DEV_VA + PAGE);
    regs.rdi = DEV_VA;
    regs.rsi = CANARY_A;
    regs.r12 = 0;
    regs.r14 = CANARY_B;

    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 1);
    let dev_map_before = proc_maps_entry(stub_pid, DEV_VA).expect("device VMA before handover");
    assert_eq!(dev_map_before.0, DEV_VA);

    let (export, export_fds) = plat_blue
        .export_space_live(space_blue)
        .expect("export_space_live");
    let exported_devices = reg_blue.export_devices().expect("export_devices");
    assert_eq!(exported_devices.len(), 1);
    assert_eq!(exported_devices[0].0, device_id);

    let (tx, rx) = UnixStream::pair().expect("UnixStream::pair");
    let mut all_fds: Vec<RawFd> = export_fds.iter().map(AsRawFd::as_raw_fd).collect();
    all_fds.push(exported_devices[0].1.as_raw_fd());
    send_msg_with_fds(&tx, &export.to_bytes(), &all_fds);
    drop(export_fds);
    drop(exported_devices);

    let (recv_bytes, mut recv_fds) = recv_msg_with_fds(&rx, LIVE_STUB_FD_COUNT + 1);
    let dev_fd_green = recv_fds.pop().unwrap();
    let decoded = LiveStubExportV1::from_bytes(&recv_bytes).expect("from_bytes");

    let reg_green = Arc::new(BackingRegistry::new());
    let dup_non_char = dup_cloexec(dev_fd_green.as_raw_fd());
    assert_eq!(
        reg_green
            .import_device(device_id, dup_non_char)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
    let dup_dev = dup_cloexec(dev_fd_green.as_raw_fd());
    let dup_zero = dup_cloexec(dev_fd_green.as_raw_fd());
    assert_eq!(
        reg_green
            .import_device_for_test(0, dup_zero)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
    reg_green
        .import_device_for_test(device_id, dev_fd_green)
        .expect("import_device_for_test");
    assert_eq!(
        reg_green
            .import_device_for_test(device_id, dup_dev)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::AlreadyExists
    );

    let plat_green = SeccompTrapPlatform::with_registry_and_config(
        Arc::clone(&reg_green),
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("create Green platform");

    let staged = plat_green
        .import_space_live(&decoded, recv_fds)
        .expect("import_space_live");
    plat_blue
        .commit_space_handoff(space_blue)
        .expect("commit_space_handoff");
    let space_green = staged.activate(&plat_green).expect("activate_live_space");
    drop(plat_blue);
    drop(host_blue);

    let vcpu_green = plat_green
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu on Green");

    assert_eq!(
        plat_green.run(vcpu_green, space_green, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 2);
    assert_eq!(regs.r13, CANARY_A);

    use std::os::unix::fs::FileExt;
    let dev_file = fs::File::from(dev_fd_check);
    let mut word = [0u8; 8];
    dev_file
        .read_exact_at(&mut word, DEV_VA + 8)
        .expect("read device memfd");
    assert_eq!(u64::from_le_bytes(word), CANARY_B);

    let dev_map_after = proc_maps_entry(stub_pid, DEV_VA).expect("device VMA after handover");
    assert_eq!(dev_map_after, dev_map_before);

    plat_green.destroy_vcpu(vcpu_green).expect("destroy_vcpu");
    plat_green
        .destroy_address_space(space_green)
        .expect("destroy_address_space");
}

// ---------------------------------------------------------------------------
// Test 2: Multi-vCPU concurrent live handover preserving all slots
// ---------------------------------------------------------------------------

#[test]
fn multi_vcpu_live_handover_preserves_all_slots_and_runs_concurrently() {
    let _guard = fd_shared();
    const NUM_VCPUS: usize = 4;

    let reg_blue = Arc::new(BackingRegistry::new());
    let host_blue = LinuxHost::with_registry(Arc::clone(&reg_blue));
    let plat_blue = SeccompTrapPlatform::with_registry_and_config(
        Arc::clone(&reg_blue),
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("Blue platform");

    let code_region = host_blue.alloc_backing(PAGE as usize).expect("code");
    let data_region = host_blue.alloc_backing(PAGE as usize).expect("data");
    write_bytes(code_region.base, GUEST_PAYLOAD);

    let space_blue = plat_blue.new_address_space().expect("space");
    map_region(&plat_blue, space_blue, CODE_VA, code_region.id, RX);
    map_region(&plat_blue, space_blue, DATA_VA, data_region.id, RW);

    let vcpus_blue: Vec<VcpuId> = (0..NUM_VCPUS)
        .map(|i| {
            plat_blue
                .new_vcpu(&VcpuConfig {
                    id: VcpuId((i + 1) as u32),
                    cpu_features: Default::default(),
                })
                .expect("new_vcpu")
        })
        .collect();

    let mut all_regs: Vec<_> = (0..NUM_VCPUS)
        .map(|i| {
            let slot_va = DATA_VA + (i as u64) * 64;
            let mut r = X86_64::init_user_regs(CODE_VA, DATA_VA + PAGE);
            r.rdi = slot_va;
            r.rsi = CANARY_A + i as u64;
            r.r12 = 0;
            r.r14 = CANARY_B + i as u64;
            r
        })
        .collect();

    // Run all 4 vCPUs concurrently on Blue to populate multiple vCPU thread slots.
    let barrier = Barrier::new(NUM_VCPUS);
    std::thread::scope(|s| {
        for (idx, (&vcpu, regs)) in vcpus_blue.iter().zip(all_regs.iter_mut()).enumerate() {
            let plat = &plat_blue;
            let b = &barrier;
            s.spawn(move || {
                b.wait();
                assert_eq!(plat.run(vcpu, space_blue, regs), Ok(Exit::Syscall));
                assert_eq!(regs.r12, 1);
                assert_eq!(read_u64(data_region.base, idx * 64), CANARY_A + idx as u64);
            });
        }
    });

    let threads_before = plat_blue.debug_vcpu_threads(space_blue);
    assert!(!threads_before.is_empty());

    let (export, export_fds) = plat_blue
        .export_space_live(space_blue)
        .expect("export_space_live");
    assert_eq!(export.slots.len(), threads_before.len());

    let reg_green = Arc::new(BackingRegistry::new());
    let host_green = LinuxHost::with_registry(Arc::clone(&reg_green));
    let mut green_data_base = 0usize;
    for er in host_blue.export_regions().expect("export_regions") {
        let rid = er.region_id;
        let imported = host_green.import_region(er).expect("import_region");
        if rid == data_region.id {
            green_data_base = imported.base;
        }
    }

    let plat_green = SeccompTrapPlatform::with_registry_and_config(
        Arc::clone(&reg_green),
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("Green platform");

    let staged = plat_green
        .import_space_live(&export, export_fds)
        .expect("import_space_live");
    plat_blue
        .commit_space_handoff(space_blue)
        .expect("commit_space_handoff");
    let space_green = staged.activate(&plat_green).expect("activate_live_space");
    drop(plat_blue);
    drop(host_blue);

    assert_eq!(
        plat_green.debug_vcpu_threads(space_green),
        threads_before,
        "all vCPU thread slots must be preserved across handover"
    );

    let vcpus_green: Vec<VcpuId> = (0..NUM_VCPUS)
        .map(|i| {
            plat_green
                .new_vcpu(&VcpuConfig {
                    id: VcpuId((i + 1) as u32),
                    cpu_features: Default::default(),
                })
                .expect("Green vcpu")
        })
        .collect();

    let barrier2 = Barrier::new(NUM_VCPUS);
    std::thread::scope(|s| {
        for (idx, (&vcpu, regs)) in vcpus_green.iter().zip(all_regs.iter_mut()).enumerate() {
            let plat = &plat_green;
            let b = &barrier2;
            s.spawn(move || {
                b.wait();
                assert_eq!(plat.run(vcpu, space_green, regs), Ok(Exit::Syscall));
                assert_eq!(regs.r12, 2);
                assert_eq!(regs.r13, CANARY_A + idx as u64);
                assert_eq!(
                    read_u64(green_data_base, idx * 64 + 8),
                    CANARY_B + idx as u64
                );
            });
        }
    });

    for v in vcpus_green {
        plat_green.destroy_vcpu(v).expect("destroy_vcpu");
    }
    plat_green
        .destroy_address_space(space_green)
        .expect("destroy_address_space");
}

// ---------------------------------------------------------------------------
// Test 3: Pre-Commit abort rolls back cleanly on Blue, then commits to Green
// ---------------------------------------------------------------------------

#[test]
fn pre_commit_abort_rolls_back_cleanly_on_blue() {
    let _guard = fd_shared();

    let reg_blue = Arc::new(BackingRegistry::new());
    let host_blue = LinuxHost::with_registry(Arc::clone(&reg_blue));
    let plat_blue = SeccompTrapPlatform::with_registry_and_config(
        Arc::clone(&reg_blue),
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("create Blue platform");

    let code_region = host_blue.alloc_backing(PAGE as usize).expect("code");
    let data_region = host_blue.alloc_backing(PAGE as usize).expect("data");
    write_bytes(code_region.base, GUEST_PAYLOAD);

    let space_blue = plat_blue.new_address_space().expect("space");
    map_region(&plat_blue, space_blue, CODE_VA, code_region.id, RX);
    map_region(&plat_blue, space_blue, DATA_VA, data_region.id, RW);

    let vcpu_blue = plat_blue
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("vcpu");

    let mut regs = X86_64::init_user_regs(CODE_VA, DATA_VA + PAGE);
    regs.rdi = DATA_VA;
    regs.rsi = CANARY_A;
    regs.r12 = 0;
    regs.r14 = CANARY_B;

    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 1);

    // Export on Blue -> space is now fenced.
    let (export, export_fds) = plat_blue
        .export_space_live(space_blue)
        .expect("export_space_live");

    // Verify fence rejects run/map/protect/unmap/destroy/get_fp_state/duplicate export with EBUSY.
    let ebusy = PlatformError::Backend(Errno::EBUSY.raw());
    assert_eq!(plat_blue.run(vcpu_blue, space_blue, &mut regs), Err(ebusy));
    assert_eq!(
        plat_blue.protect(space_blue, GuestRange::new(DATA_VA, PAGE), Prot::READ),
        Err(ebusy)
    );
    assert_eq!(
        plat_blue.unmap(space_blue, GuestRange::new(DATA_VA, PAGE)),
        Err(ebusy)
    );
    assert_eq!(
        plat_blue.map(
            space_blue,
            GuestRange::new(DATA_VA + PAGE, PAGE),
            MapSource::Extents(ExtentRun {
                region: data_region.id,
                offset: 0,
                len: PAGE,
            }),
            RW,
        ),
        Err(ebusy)
    );
    assert_eq!(plat_blue.destroy_address_space(space_blue), Err(ebusy));
    assert_eq!(plat_blue.export_space_live(space_blue).err(), Some(ebusy));
    let mut fp_buf = vec![0u8; plat_blue.caps().fp_state.size as usize];
    assert_eq!(plat_blue.get_fp_state(vcpu_blue, &mut fp_buf), Err(ebusy));

    // Stage on Green, then drop StagedLiveSpace WITHOUT activating.
    let plat_green_aborted = SeccompTrapPlatform::with_registry_and_config(
        Arc::new(BackingRegistry::new()),
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("Green platform");
    let staged = plat_green_aborted
        .import_space_live(&export, export_fds)
        .expect("import_space_live");
    drop(staged);
    drop(plat_green_aborted);

    // Roll back on Blue and resume Trap 2 cleanly.
    plat_blue
        .abort_space_handoff(space_blue)
        .expect("abort_space_handoff");

    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 2);
    assert_eq!(regs.r13, CANARY_A);
    assert_eq!(regs.r15, CANARY_A);
    assert_eq!(read_u64(data_region.base, 8), CANARY_B);

    // Second export -> commit -> activate on Green -> Trap 3 completes cleanly.
    let (export2, export_fds2) = plat_blue
        .export_space_live(space_blue)
        .expect("second export_space_live");
    let plat_green = SeccompTrapPlatform::with_registry_and_config(
        Arc::new(BackingRegistry::new()),
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("second Green platform");
    let staged2 = plat_green
        .import_space_live(&export2, export_fds2)
        .expect("second import_space_live");
    plat_blue
        .commit_space_handoff(space_blue)
        .expect("commit_space_handoff");
    let space_green = staged2.activate(&plat_green).expect("activate_live_space");
    drop(plat_blue);
    drop(host_blue);

    let vcpu_green = plat_green
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("Green vcpu");
    assert_eq!(
        plat_green.run(vcpu_green, space_green, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 3);

    plat_green.destroy_vcpu(vcpu_green).expect("destroy_vcpu");
    plat_green
        .destroy_address_space(space_green)
        .expect("destroy_address_space");
}

// ---------------------------------------------------------------------------
// Test 4: Usertrap syscall-site patching across abort and commit
// ---------------------------------------------------------------------------

#[test]
fn usertrap_syscall_patching_survives_abort_and_repatches_on_green() {
    let _guard = fd_shared();

    let cfg = SeccompTrapConfig::default()
        .with_patch_threshold(1)
        .with_handover_lifeline_ns(LIFELINE_NS);

    let reg_blue = Arc::new(BackingRegistry::new());
    let host_blue = LinuxHost::with_registry(Arc::clone(&reg_blue));
    let plat_blue =
        SeccompTrapPlatform::with_registry_and_config(Arc::clone(&reg_blue), cfg).expect("Blue");

    let code_region = host_blue.alloc_backing(PAGE as usize).expect("code");
    let data_region = host_blue.alloc_backing(PAGE as usize).expect("data");
    write_bytes(code_region.base, LOOP_SYSCALL_PAYLOAD);

    let space_blue = plat_blue.new_address_space().expect("space");
    map_region(&plat_blue, space_blue, CODE_VA, code_region.id, RX);
    map_region(&plat_blue, space_blue, DATA_VA, data_region.id, RW);

    let has_fsgsbase = plat_blue
        .debug_stub_layout(space_blue)
        .expect("layout")
        .has_fsgsbase;

    let vcpu_blue = plat_blue
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("vcpu");
    let mut regs = X86_64::init_user_regs(CODE_VA, DATA_VA + PAGE);
    regs.r12 = 0;

    // Trap 1 on Blue: SIGSYS -> patches site (if host has FSGSBASE).
    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 1);
    assert_eq!(regs.orig_rax, 39);
    // Trap 2 on Blue: hits patched trampoline!
    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 2);
    assert_eq!(regs.orig_rax, 39);
    if has_fsgsbase {
        let st = plat_blue.debug_usertrap_stats(space_blue).expect("stats");
        assert_eq!(st.patched_sites, 1, "site must be patched on Blue");
        assert!(st.patched_exits >= 1, "patched trampoline must run on Blue");
    }

    // Export unpatches the site cleanly; abort lets Blue continue & re-patch!
    let (_exp1, fds1) = plat_blue
        .export_space_live(space_blue)
        .expect("export 1 on Blue");
    drop(fds1);
    if has_fsgsbase {
        let st = plat_blue.debug_usertrap_stats(space_blue).expect("stats");
        assert_eq!(
            st.patched_sites, 0,
            "export must restore original bytes and clear patched sites"
        );
    }

    plat_blue
        .abort_space_handoff(space_blue)
        .expect("abort on Blue");

    // Trap 3 & 4 on Blue after abort: re-patches and hits patched trampoline again.
    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 3);
    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 4);
    if has_fsgsbase {
        let st = plat_blue.debug_usertrap_stats(space_blue).expect("stats");
        assert_eq!(
            st.patched_sites, 1,
            "site must re-patch on Blue after abort"
        );
        assert!(
            st.patched_exits >= 2,
            "patched trampoline must execute again on Blue after abort"
        );
    }

    // Export -> commit -> import regions & space on Green -> activate -> re-patch on Green!
    let (export, export_fds) = plat_blue
        .export_space_live(space_blue)
        .expect("export 2 on Blue");
    let exported_regions = host_blue.export_regions().expect("export_regions");

    let reg_green = Arc::new(BackingRegistry::new());
    let host_green = LinuxHost::with_registry(Arc::clone(&reg_green));
    for er in exported_regions {
        host_green.import_region(er).expect("import_region");
    }

    let plat_green =
        SeccompTrapPlatform::with_registry_and_config(Arc::clone(&reg_green), cfg).expect("Green");
    let staged = plat_green
        .import_space_live(&export, export_fds)
        .expect("import_space_live");
    plat_blue
        .commit_space_handoff(space_blue)
        .expect("commit_space_handoff");
    let space_green = staged.activate(&plat_green).expect("activate_live_space");
    drop(plat_blue);
    drop(host_blue);

    let vcpu_green = plat_green
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("Green vcpu");

    // Trap 5 on Green: SIGSYS -> re-patches site using exported `ut_maps`!
    assert_eq!(
        plat_green.run(vcpu_green, space_green, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 5);
    assert_eq!(regs.orig_rax, 39);
    // Trap 6 on Green: hits Green's freshly patched trampoline!
    assert_eq!(
        plat_green.run(vcpu_green, space_green, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 6);
    assert_eq!(regs.orig_rax, 39);

    if has_fsgsbase {
        let st = plat_green.debug_usertrap_stats(space_green).expect("stats");
        assert_eq!(st.patched_sites, 1, "site must be patched on Green");
        assert!(
            st.patched_exits >= 1,
            "patched trampoline must execute on Green"
        );
    }

    plat_green.destroy_vcpu(vcpu_green).expect("destroy_vcpu");
    plat_green
        .destroy_address_space(space_green)
        .expect("destroy_address_space");
}

// ---------------------------------------------------------------------------
// Test 5: Cross-process Blue exit survival, lifeline EOF auto-exit, validation
// ---------------------------------------------------------------------------

const ENV_CHILD_MODE: &str = "RVISOR_LIVE_HANDOVER_X86_CHILD";
const ENV_CHILD_SOCK: &str = "RVISOR_LIVE_HANDOVER_X86_SOCK_FD";

fn run_blue_child_survive(sock: UnixStream) -> ! {
    let reg = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&reg));
    let plat = SeccompTrapPlatform::with_registry_and_config(
        Arc::clone(&reg),
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("child Blue platform");

    let code_region = host.alloc_backing(PAGE as usize).expect("child code");
    let data_region = host.alloc_backing(PAGE as usize).expect("child data");
    write_bytes(code_region.base, GUEST_PAYLOAD);

    let space = plat.new_address_space().expect("child space");
    map_region(&plat, space, CODE_VA, code_region.id, RX);
    map_region(&plat, space, DATA_VA, data_region.id, RW);

    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("child vcpu");

    let mut regs = X86_64::init_user_regs(CODE_VA, DATA_VA + PAGE);
    regs.rdi = DATA_VA;
    regs.rsi = CANARY_A;
    regs.r12 = 0;
    regs.r14 = CANARY_B;

    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.r12, 1);

    let (export, export_fds) = plat.export_space_live(space).expect("child export");
    let export_bytes = export.to_bytes();

    let regions = host.export_regions().expect("child export_regions");
    let data_er = regions
        .into_iter()
        .find(|r| r.region_id == data_region.id)
        .expect("data exported region");

    let mut payload = Vec::with_capacity(4 + export_bytes.len() + 16);
    payload.extend_from_slice(&(export_bytes.len() as u32).to_le_bytes());
    payload.extend_from_slice(&export_bytes);
    payload.extend_from_slice(&regs.rip.to_le_bytes());
    payload.extend_from_slice(&regs.rsp.to_le_bytes());

    let mut raw_fds: Vec<RawFd> = export_fds.iter().map(AsRawFd::as_raw_fd).collect();
    raw_fds.push(data_er.fd.as_raw_fd());
    send_msg_with_fds(&sock, &payload, &raw_fds);
    drop(export_fds);
    drop(data_er);

    // Wait for Green's 1-byte COMMIT signal, then commit and exit immediately.
    let (ack, _) = recv_msg_with_fds(&sock, 0);
    assert_eq!(ack, b"C");
    plat.commit_space_handoff(space)
        .expect("child commit_space_handoff");
    drop(plat);
    drop(host);
    std::process::exit(0);
}

fn run_blue_child_orphan(sock: UnixStream) -> ! {
    let reg = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&reg));
    let plat = SeccompTrapPlatform::with_registry_and_config(
        Arc::clone(&reg),
        SeccompTrapConfig::default().with_handover_lifeline_ns(ORPHAN_LIFELINE_NS),
    )
    .expect("orphan child Blue platform");

    let code_region = host.alloc_backing(PAGE as usize).expect("orphan code");
    let data_region = host.alloc_backing(PAGE as usize).expect("orphan data");
    write_bytes(code_region.base, GUEST_PAYLOAD);

    let space = plat.new_address_space().expect("orphan space");
    let stub_pid = plat.stub_pid(space).expect("orphan stub_pid");
    map_region(&plat, space, CODE_VA, code_region.id, RX);
    map_region(&plat, space, DATA_VA, data_region.id, RW);

    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("orphan vcpu");
    let mut regs = X86_64::init_user_regs(CODE_VA, DATA_VA + PAGE);
    regs.rdi = DATA_VA;
    regs.rsi = CANARY_A;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));

    // Send ONLY the stub's pidfd (NOT parent_sock!) to parent, then wait to be SIGKILLed.
    let stub_pidfd = pidfd_open(stub_pid);
    send_msg_with_fds(&sock, &stub_pid.to_le_bytes(), &[stub_pidfd.as_raw_fd()]);
    drop(stub_pidfd);
    let _ = recv_msg_with_fds(&sock, 0);
    std::process::exit(0);
}

fn spawn_blue_child(mode: &str) -> (UnixStream, ChildGuard) {
    let (parent_sock, child_sock) = UnixStream::pair().expect("UnixStream::pair");
    let inheritable = dup_inheritable(child_sock.as_raw_fd());
    let exe = std::env::current_exe().expect("current_exe");
    let child = Command::new(exe)
        .arg("--exact")
        .arg("cross_process_blue_exit_survives_lifeline_kills_orphan_and_validation_rejects")
        .arg("--nocapture")
        .env(ENV_CHILD_MODE, mode)
        .env(ENV_CHILD_SOCK, inheritable.as_raw_fd().to_string())
        .spawn()
        .expect("spawn Blue child");
    drop(inheritable);
    drop(child_sock);
    (parent_sock, ChildGuard::new(child))
}

#[test]
fn cross_process_blue_exit_survives_lifeline_kills_orphan_and_validation_rejects() {
    if let Ok(mode) = std::env::var(ENV_CHILD_MODE) {
        let fd: RawFd = std::env::var(ENV_CHILD_SOCK)
            .expect("child sock env")
            .parse()
            .expect("parse sock fd");
        // SAFETY: Parent passed this open inheritable UnixStream fd in `ENV_CHILD_SOCK`.
        let sock = unsafe { UnixStream::from_raw_fd(fd) };
        match mode.as_str() {
            "survive" => run_blue_child_survive(sock),
            "orphan" => run_blue_child_orphan(sock),
            other => panic!("unexpected child mode: {other}"),
        }
    }

    let _guard = fd_shared();

    // --- Sub-case A: Cross-process Blue exit survival ---
    {
        let (sock, mut child) = spawn_blue_child("survive");
        let (payload, mut recv_fds) = recv_msg_with_fds(&sock, LIVE_STUB_FD_COUNT + 1);
        let data_fd = recv_fds.pop().unwrap();

        let export_len = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
        let export =
            LiveStubExportV1::from_bytes(&payload[4..4 + export_len]).expect("decode child export");
        let rip = u64::from_le_bytes(payload[4 + export_len..12 + export_len].try_into().unwrap());
        let rsp = u64::from_le_bytes(
            payload[12 + export_len..20 + export_len]
                .try_into()
                .unwrap(),
        );

        let reg_green = Arc::new(BackingRegistry::new());
        let host_green = LinuxHost::with_registry(Arc::clone(&reg_green));
        let data_imported = host_green
            .import_region(ExportedRegion {
                region_id: RegionId(9001),
                kind: RegionKind::SharedMemfd,
                fd_offset: 0,
                len: PAGE,
                source_id: None,
                fd: data_fd,
            })
            .expect("import data region");

        let plat_green = SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&reg_green),
            SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
        )
        .expect("Green platform");

        let staged = plat_green
            .import_space_live(&export, recv_fds)
            .expect("import_space_live from Blue child");

        // Tell Blue child to Commit and exit, then wait for Blue child to exit completely!
        send_msg_with_fds(&sock, b"C", &[]);
        child.wait_success();

        // Activate on Green after Blue process is completely gone.
        let space_green = staged.activate(&plat_green).expect("activate on Green");
        let vcpu_green = plat_green
            .new_vcpu(&VcpuConfig {
                id: VcpuId(1),
                cpu_features: Default::default(),
            })
            .expect("Green vcpu");

        let mut regs = X86_64::init_user_regs(rip, rsp);
        regs.rdi = DATA_VA;
        regs.r12 = 1;
        regs.r14 = CANARY_B;

        assert_eq!(
            plat_green.run(vcpu_green, space_green, &mut regs),
            Ok(Exit::Syscall)
        );
        assert_eq!(regs.r12, 2);
        assert_eq!(regs.r13, CANARY_A);
        assert_eq!(read_u64(data_imported.base, 8), CANARY_B);

        plat_green.destroy_vcpu(vcpu_green).expect("destroy_vcpu");
        plat_green
            .destroy_address_space(space_green)
            .expect("destroy_address_space");
    }

    // --- Sub-case B: Lifeline kills orphaned stub promptly when Blue is SIGKILLed ---
    {
        let (sock, mut child) = spawn_blue_child("orphan");
        let (pid_bytes, mut fds) = recv_msg_with_fds(&sock, 1);
        let stub_pid = i32::from_le_bytes(pid_bytes.try_into().unwrap());
        let stub_pidfd = fds.pop().unwrap();

        assert!(
            !poll_in(stub_pidfd.as_raw_fd(), 0),
            "stub {stub_pid} must be alive before Blue is killed"
        );

        child.kill_and_wait();
        let exited = poll_in(stub_pidfd.as_raw_fd(), 2_000_000_000);
        assert!(
            exited,
            "orphaned stub {stub_pid} must exit via lifeline within 2s after Blue SIGKILL"
        );
    }

    // --- Sub-case C: Post-commit drop of StagedLiveSpace triggers lifeline EOF auto-exit ---
    {
        let plat_blue = SeccompTrapPlatform::with_registry_and_config(
            Arc::new(BackingRegistry::new()),
            SeccompTrapConfig::default().with_handover_lifeline_ns(ORPHAN_LIFELINE_NS),
        )
        .expect("Blue");
        let space_blue = plat_blue.new_address_space().expect("space");
        let stub_pid = plat_blue.stub_pid(space_blue).expect("stub_pid");
        let stub_pidfd = pidfd_open(stub_pid);

        let (export, export_fds) = plat_blue
            .export_space_live(space_blue)
            .expect("export_space_live");
        let plat_green = SeccompTrapPlatform::with_registry_and_config(
            Arc::new(BackingRegistry::new()),
            SeccompTrapConfig::default().with_handover_lifeline_ns(ORPHAN_LIFELINE_NS),
        )
        .expect("Green");
        let staged = plat_green
            .import_space_live(&export, export_fds)
            .expect("import_space_live");

        // Commit on Blue (drops Blue's copy of parent_sock without killing the stub).
        plat_blue
            .commit_space_handoff(space_blue)
            .expect("commit_space_handoff");
        drop(plat_blue);
        assert!(
            !poll_in(stub_pidfd.as_raw_fd(), 0),
            "stub must stay alive while Green holds StagedLiveSpace"
        );

        // Dropping StagedLiveSpace closes the last copy of parent_sock -> stub exits on EOF!
        drop(staged);
        drop(plat_green);
        assert!(
            poll_in(stub_pidfd.as_raw_fd(), 2_000_000_000),
            "stub must exit automatically on socket EOF after last parent_sock closes"
        );
    }

    // --- Sub-case D: Validation & security rejections ---
    {
        // 1. `handover_lifeline_ns == 0` refuses export with Unsupported.
        let plat_nolife = SeccompTrapPlatform::with_registry_and_config(
            Arc::new(BackingRegistry::new()),
            SeccompTrapConfig::default(),
        )
        .expect("no-lifeline platform");
        let space_nolife = plat_nolife.new_address_space().expect("space");
        assert_eq!(
            plat_nolife.export_space_live(space_nolife).err(),
            Some(PlatformError::Unsupported)
        );
        plat_nolife
            .destroy_address_space(space_nolife)
            .expect("destroy");

        // 2. Active-vCPU export refusal (EBUSY).
        let reg_act = Arc::new(BackingRegistry::new());
        let host_act = LinuxHost::with_registry(Arc::clone(&reg_act));
        let plat_act = Arc::new(
            SeccompTrapPlatform::with_registry_and_config(
                Arc::clone(&reg_act),
                SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
            )
            .expect("active-vcpu platform"),
        );
        let spin_region = host_act.alloc_backing(PAGE as usize).expect("spin");
        write_bytes(spin_region.base, SPIN_PAYLOAD);
        let space_act = plat_act.new_address_space().expect("space");
        map_region(&*plat_act, space_act, CODE_VA, spin_region.id, RX);
        let vcpu_act = plat_act
            .new_vcpu(&VcpuConfig {
                id: VcpuId(1),
                cpu_features: Default::default(),
            })
            .expect("vcpu");

        let plat_runner = Arc::clone(&plat_act);
        let started = Arc::new(Barrier::new(2));
        let started_bg = Arc::clone(&started);
        let handle = std::thread::spawn(move || {
            let mut regs = X86_64::init_user_regs(CODE_VA, CODE_VA + PAGE);
            started_bg.wait();
            plat_runner.run(vcpu_act, space_act, &mut regs)
        });

        started.wait();
        // Give the runner thread a moment to enter the guest spin loop before exporting.
        std::thread::sleep(std::time::Duration::from_millis(10));
        let exp_err = plat_act.export_space_live(space_act).err();
        plat_act.kick(vcpu_act).expect("kick spinning vCPU");
        assert_eq!(handle.join().expect("join"), Ok(Exit::Kicked));
        assert_eq!(
            exp_err,
            Some(PlatformError::Backend(Errno::EBUSY.raw())),
            "export must return EBUSY while a vCPU is active"
        );
        plat_act.destroy_vcpu(vcpu_act).expect("destroy_vcpu");
        plat_act
            .destroy_address_space(space_act)
            .expect("destroy_address_space");

        // 3. Import rejections: wrong version/arch/digest/fd-count/empty-slots.
        let plat_blue = SeccompTrapPlatform::with_registry_and_config(
            Arc::new(BackingRegistry::new()),
            SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
        )
        .expect("Blue");
        let space_blue = plat_blue.new_address_space().expect("space");
        let (export, export_fds) = plat_blue
            .export_space_live(space_blue)
            .expect("export_space_live");

        let plat_green = SeccompTrapPlatform::with_registry_and_config(
            Arc::new(BackingRegistry::new()),
            SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
        )
        .expect("Green");

        let dup_all = |src: &[OwnedFd]| -> Vec<OwnedFd> {
            src.iter().map(|fd| dup_cloexec(fd.as_raw_fd())).collect()
        };

        // Wrong FD count.
        let mut short_fds = dup_all(&export_fds);
        short_fds.pop();
        assert_eq!(
            plat_green.import_space_live(&export, short_fds).err(),
            Some(PlatformError::InvalidArgument)
        );

        // Wrong version.
        let mut bad_ver = export.clone();
        bad_ver.version = 99;
        assert_eq!(
            plat_green
                .import_space_live(&bad_ver, dup_all(&export_fds))
                .err(),
            Some(PlatformError::InvalidArgument)
        );

        // Wrong arch (arm64 tag = 1).
        let mut bad_arch = export.clone();
        bad_arch.arch = 1;
        assert_eq!(
            plat_green
                .import_space_live(&bad_arch, dup_all(&export_fds))
                .err(),
            Some(PlatformError::InvalidArgument)
        );

        // Empty slots.
        let mut bad_slots = export.clone();
        bad_slots.slots.clear();
        assert_eq!(
            plat_green
                .import_space_live(&bad_slots, dup_all(&export_fds))
                .err(),
            Some(PlatformError::InvalidArgument)
        );

        // Wrong ABI digest.
        let mut bad_digest = export;
        bad_digest.stub_abi_digest[0] ^= 0xFF;
        assert_eq!(
            plat_green.import_space_live(&bad_digest, export_fds).err(),
            Some(PlatformError::InvalidArgument)
        );

        plat_blue
            .abort_space_handoff(space_blue)
            .expect("abort_space_handoff");
        plat_blue
            .destroy_address_space(space_blue)
            .expect("destroy_address_space");
    }
}

// ---------------------------------------------------------------------------
// Test 6: Zero fd or process leaks after handover + teardown
// ---------------------------------------------------------------------------

#[test]
fn no_fd_or_process_leaks_after_handover_teardown() {
    let _guard = fd_exclusive();

    // Warm up process-global spawner + sealed code memfd before taking the fd baseline.
    {
        let warmup = SeccompTrapPlatform::with_registry(Arc::new(BackingRegistry::new()))
            .expect("warmup platform");
        let s = warmup.new_address_space().expect("warmup space");
        warmup.destroy_address_space(s).expect("destroy warmup");
    }

    let before = open_fds();

    let stub_pidfd = {
        let reg_blue = Arc::new(BackingRegistry::new());
        let host_blue = LinuxHost::with_registry(Arc::clone(&reg_blue));
        let plat_blue = SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&reg_blue),
            SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
        )
        .expect("Blue platform");

        let code_region = host_blue.alloc_backing(PAGE as usize).expect("code");
        let data_region = host_blue.alloc_backing(PAGE as usize).expect("data");
        write_bytes(code_region.base, GUEST_PAYLOAD);

        let space_blue = plat_blue.new_address_space().expect("space");
        let stub_pid = plat_blue.stub_pid(space_blue).expect("stub_pid");
        map_region(&plat_blue, space_blue, CODE_VA, code_region.id, RX);
        map_region(&plat_blue, space_blue, DATA_VA, data_region.id, RW);

        let vcpu_blue = plat_blue
            .new_vcpu(&VcpuConfig {
                id: VcpuId(1),
                cpu_features: Default::default(),
            })
            .expect("vcpu");
        let mut regs = X86_64::init_user_regs(CODE_VA, DATA_VA + PAGE);
        regs.rdi = DATA_VA;
        regs.rsi = CANARY_A;
        regs.r14 = CANARY_B;
        assert_eq!(
            plat_blue.run(vcpu_blue, space_blue, &mut regs),
            Ok(Exit::Syscall)
        );

        let (export, export_fds) = plat_blue
            .export_space_live(space_blue)
            .expect("export_space_live");
        let stub_pidfd = pidfd_open(stub_pid);

        let plat_green = SeccompTrapPlatform::with_registry_and_config(
            Arc::new(BackingRegistry::new()),
            SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
        )
        .expect("Green platform");
        let staged = plat_green
            .import_space_live(&export, export_fds)
            .expect("import_space_live");
        plat_blue
            .commit_space_handoff(space_blue)
            .expect("commit_space_handoff");
        let space_green = staged.activate(&plat_green).expect("activate");
        drop(plat_blue);

        let vcpu_green = plat_green
            .new_vcpu(&VcpuConfig {
                id: VcpuId(1),
                cpu_features: Default::default(),
            })
            .expect("Green vcpu");
        assert_eq!(
            plat_green.run(vcpu_green, space_green, &mut regs),
            Ok(Exit::Syscall)
        );
        assert_eq!(regs.r13, CANARY_A);

        plat_green.destroy_vcpu(vcpu_green).expect("destroy_vcpu");
        plat_green
            .destroy_address_space(space_green)
            .expect("destroy_address_space");
        drop(plat_green);
        drop(host_blue);
        stub_pidfd
    };

    assert!(
        poll_in(stub_pidfd.as_raw_fd(), 2_000_000_000),
        "stub pidfd must report POLLIN after teardown"
    );
    drop(stub_pidfd);

    let after = open_fds();
    assert_eq!(
        after.len(),
        before.len(),
        "fd leak detected: before={before:?} after={after:?}"
    );
}
