//! Acceptance tests for Phase 2B Step 8: live stub descriptor handover on arm64
//! `SeccompTrapPlatform` (M8/U3, M10/D12a/D12b).
//!
//! Covers:
//! 1. In-process Blue -> Green live handover over `UnixStream::pair` (`SCM_RIGHTS`),
//!    preserving guest memory mappings (including `MapSource::Device` under
//!    `--features test-device`), `/proc/<stub_pid>/maps` inode/offset continuity,
//!    continuous syscall sequence with zero spurious exits, `USER_NOTIF` slow-path
//!    (`x0 = 0x0000_7EFD_FFFF_FDFC`) continuity on Green, and exact-ID
//!    `BackingRegistry` / `LinuxHost` region & device descriptor transfer.
//! 2. Pre-`Commit` rollback: fencing (`EBUSY`), dropping `StagedLiveSpace` without
//!    activating, `abort_space_handoff`, and resuming cleanly on Blue.
//! 3. Cross-process Blue exit survival, lifeline orphan kill on Blue `SIGKILL`, and
//!    `stub_abi_digest` mismatch rejection.
//! 4. Zero `/proc/self/fd` or stub/slot process leaks after handover + teardown.

#![cfg(all(target_os = "linux", target_arch = "aarch64"))]

use core::ffi::{c_int, c_void};
use std::collections::BTreeMap;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Instant;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::Arch;
use rvisor_kernel_arch::arm64::Arm64;
use rvisor_kernel_core::{
    Exit, ExtentRun, GuestRange, Host, HostError, MapSource, Platform, PlatformError, Prot,
    RegionId, SpaceId, VcpuConfig, VcpuId,
};
use rvisor_kernel_platform::{
    BackingRegistry, ExportedRegion, LIVE_STUB_FD_COUNT, LinuxHost, LiveStubExportV1, RegionKind,
    SeccompTrapConfig, SeccompTrapPlatform,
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
const NOTIF_X0: u64 = 0x0000_7EFD_FFFF_FDFC;
const LIFELINE_NS: u64 = 100_000_000; // 100 ms
const ORPHAN_LIFELINE_NS: u64 = 50_000_000; // 50 ms

/// Verified AArch64 guest payload:
/// - Trap 1 (on Blue): writes `x1` (CANARY_A) to `[x0]`, `x2 += 1`, `svc #0`
/// - Trap 2 (on Green or Blue after rollback): loads `[x0]` into `x3`, writes `x4` (CANARY_B)
///   to `[x0 + 8]`, `x2 += 1`, `svc #0`
/// - Trap 3 (`USER_NOTIF` slow path): `x2 += 1`, `svc #0` (caller sets `x0 = NOTIF_X0`)
const GUEST_PAYLOAD: [u32; 12] = [
    0xF900_0001, // str x1, [x0]
    0x9100_0442, // add x2, x2, #1
    0xD280_1588, // mov x8, #172
    0xD400_0001, // svc #0
    0xF940_0003, // ldr x3, [x0]
    0xF900_0404, // str x4, [x0, #8]
    0x9100_0442, // add x2, x2, #1
    0xD280_1588, // mov x8, #172
    0xD400_0001, // svc #0
    0x9100_0442, // add x2, x2, #1
    0xD280_1588, // mov x8, #172
    0xD400_0001, // svc #0
];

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
// Raw Linux arm64 SCM_RIGHTS, pidfd, poll, dup, and memfd helpers
// ---------------------------------------------------------------------------

const SYS_FCNTL: usize = 25;
const SYS_PPOLL: usize = 73;
const SYS_SENDMSG: usize = 211;
const SYS_RECVMSG: usize = 212;
#[cfg(feature = "test-device")]
const SYS_MEMFD_CREATE: usize = 279;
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
    // SAFETY: Raw Linux aarch64 syscall with caller-validated arguments.
    unsafe {
        core::arch::asm!(
            "svc #0",
            inlateout("x8") nr => _,
            inlateout("x0") a0 as isize => ret,
            in("x1") a1,
            in("x2") a2,
            options(nostack),
        );
    }
    ret
}

fn raw_syscall4(nr: usize, a0: usize, a1: usize, a2: usize, a3: usize) -> isize {
    let ret: isize;
    // SAFETY: Raw Linux aarch64 syscall with caller-validated arguments.
    unsafe {
        core::arch::asm!(
            "svc #0",
            inlateout("x8") nr => _,
            inlateout("x0") a0 as isize => ret,
            in("x1") a1,
            in("x2") a2,
            in("x3") a3,
            options(nostack),
        );
    }
    ret
}

fn cmsg_align(len: usize) -> usize {
    (len + 7) & !7
}

/// Send `payload` (at least 1 byte) plus `fds` over an `AF_UNIX` stream socket via `SCM_RIGHTS`.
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

/// Receive a framed payload + `expected_fds` descriptors sent by [`send_msg_with_fds`].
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
        let rc = raw_syscall4(
            SYS_PPOLL,
            (&raw mut pfd) as usize,
            1,
            (&raw const ts) as usize,
            0,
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

/// Find `(offset, inode)` for the mapping starting at `va` in `/proc/<pid>/maps`.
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

fn write_code_payload(base: usize) {
    let dst = base as *mut u32;
    for (i, &w) in GUEST_PAYLOAD.iter().enumerate() {
        // SAFETY: Caller provides a valid writable `HostRegion` of at least 1 page.
        unsafe { dst.add(i).write_volatile(w) };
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
// Test 1A: In-process live handover (SharedMemfd + LinuxHost + USER_NOTIF)
// ---------------------------------------------------------------------------

#[test]
fn in_process_live_handover_shared_mem_and_notif_continuity() {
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
    write_code_payload(code_region.base);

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

    let mut regs = Arm64::init_user_regs(CODE_VA, DATA_VA + PAGE);
    regs.pt.x[0] = DATA_VA;
    regs.pt.x[1] = CANARY_A;
    regs.pt.x[2] = 0;
    regs.pt.x[4] = CANARY_B;

    // Trap 1 on Blue: guest writes CANARY_A to [DATA_VA], x2 becomes 1.
    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.pt.x[2], 1);
    assert_eq!(read_u64(data_region.base, 0), CANARY_A);
    let data_map_before = proc_maps_entry(stub_pid, DATA_VA).expect("data mapping before handover");

    // Export space and regions from Blue and send over UnixStream::pair (SCM_RIGHTS).
    let (export, export_fds) = plat_blue
        .export_space_live(space_blue)
        .expect("export_space_live");
    assert_eq!(export_fds.len(), LIVE_STUB_FD_COUNT);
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

    // Resume on Green: Trap 2 reads CANARY_A into x3 and writes CANARY_B to [DATA_VA + 8].
    let vcpu_green = plat_green
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu on Green");

    assert_eq!(
        plat_green.run(vcpu_green, space_green, &mut regs),
        Ok(Exit::Syscall),
        "zero spurious exits across Blue -> Green handover"
    );
    assert_eq!(regs.pt.x[2], 2, "syscall sequence must be continuous");
    assert_eq!(regs.pt.x[3], CANARY_A, "guest must read CANARY_A intact");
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

    // Trap 3 on Green: trigger USER_NOTIF slow path (`x0 = 0x0000_7EFD_FFFF_FDFC`).
    regs.pt.x[0] = NOTIF_X0;
    assert_eq!(
        plat_green.run(vcpu_green, space_green, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.pt.x[2], 3);
    assert_eq!(
        regs.pt.x[0], NOTIF_X0,
        "USER_NOTIF slow path must recover exact 64-bit x0 on Green"
    );
    assert_eq!(regs.orig_x0, NOTIF_X0);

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
fn in_process_live_handover_device_and_notif_continuity() {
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
    write_code_payload(code_region.base);

    // Register a memfd stand-in device sized to hold offset DEV_VA + PAGE.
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

    let mut regs = Arm64::init_user_regs(CODE_VA, DEV_VA + PAGE);
    regs.pt.x[0] = DEV_VA;
    regs.pt.x[1] = CANARY_A;
    regs.pt.x[2] = 0;
    regs.pt.x[4] = CANARY_B;

    // Trap 1 on Blue: writes CANARY_A into the live device VMA.
    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.pt.x[2], 1);
    let dev_map_before = proc_maps_entry(stub_pid, DEV_VA).expect("device VMA before handover");
    assert_eq!(
        dev_map_before.0, DEV_VA,
        "device VMA offset must equal DEV_VA"
    );

    // Export space + device descriptors from Blue.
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

    // Import device into Green's BackingRegistry under exact device_id + test fail-closed cases.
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
    // Next fresh device registration must not collide with imported device_id.
    let fresh_dev = create_memfd_sized(c"rvisor-fresh-dev", PAGE);
    let fresh_dev_id = reg_green.register_device_for_test(fresh_dev);
    assert!(fresh_dev_id > device_id);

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

    // Resume on Green: guest reads CANARY_A and writes CANARY_B through the surviving device VMA.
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
    assert_eq!(regs.pt.x[2], 2);
    assert_eq!(regs.pt.x[3], CANARY_A);

    // Verify CANARY_B landed at offset DEV_VA + 8 in the underlying device memfd.
    use std::os::unix::fs::FileExt;
    let dev_file = fs::File::from(dev_fd_check);
    let mut word = [0u8; 8];
    dev_file
        .read_exact_at(&mut word, DEV_VA + 8)
        .expect("read device memfd");
    assert_eq!(u64::from_le_bytes(word), CANARY_B);

    let dev_map_after = proc_maps_entry(stub_pid, DEV_VA).expect("device VMA after handover");
    assert_eq!(
        dev_map_after, dev_map_before,
        "live MapSource::Device VMA must keep exact inode & offset across handover"
    );

    // Verify USER_NOTIF slow path on Green.
    regs.pt.x[0] = NOTIF_X0;
    assert_eq!(
        plat_green.run(vcpu_green, space_green, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.pt.x[2], 3);
    assert_eq!(regs.pt.x[0], NOTIF_X0);

    plat_green.destroy_vcpu(vcpu_green).expect("destroy_vcpu");
    plat_green
        .destroy_address_space(space_green)
        .expect("destroy_address_space");
}

// ---------------------------------------------------------------------------
// Test 2: Pre-Commit abort rolls back cleanly on Blue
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

    let code_region = host_blue
        .alloc_backing(PAGE as usize)
        .expect("code backing");
    let data_region = host_blue
        .alloc_backing(PAGE as usize)
        .expect("data backing");
    write_code_payload(code_region.base);

    let space_blue = plat_blue.new_address_space().expect("new_address_space");
    map_region(&plat_blue, space_blue, CODE_VA, code_region.id, RX);
    map_region(&plat_blue, space_blue, DATA_VA, data_region.id, RW);

    let vcpu_blue = plat_blue
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let mut regs = Arm64::init_user_regs(CODE_VA, DATA_VA + PAGE);
    regs.pt.x[0] = DATA_VA;
    regs.pt.x[1] = CANARY_A;
    regs.pt.x[2] = 0;
    regs.pt.x[4] = CANARY_B;

    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.pt.x[2], 1);
    assert_eq!(read_u64(data_region.base, 0), CANARY_A);

    // Export on Blue -> space is now fenced.
    let (export, export_fds) = plat_blue
        .export_space_live(space_blue)
        .expect("export_space_live");

    // Verify fence rejects map/protect/unmap/run with EBUSY.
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

    // Stage on Green, then drop StagedLiveSpace WITHOUT activating.
    let reg_green = Arc::new(BackingRegistry::new());
    let plat_green = SeccompTrapPlatform::with_registry_and_config(
        reg_green,
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("create Green platform");
    let staged = plat_green
        .import_space_live(&export, export_fds)
        .expect("import_space_live");
    drop(staged);
    drop(plat_green);

    // Roll back on Blue and resume cleanly.
    plat_blue
        .abort_space_handoff(space_blue)
        .expect("abort_space_handoff");

    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.pt.x[2], 2);
    assert_eq!(regs.pt.x[3], CANARY_A);
    assert_eq!(read_u64(data_region.base, 8), CANARY_B);

    // USER_NOTIF must still work on Blue after rollback!
    regs.pt.x[0] = NOTIF_X0;
    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.pt.x[2], 3);
    assert_eq!(regs.pt.x[0], NOTIF_X0);

    plat_blue.destroy_vcpu(vcpu_blue).expect("destroy_vcpu");
    plat_blue
        .destroy_address_space(space_blue)
        .expect("destroy_address_space");
}

// ---------------------------------------------------------------------------
// Test 3: Cross-process Blue exit survival, lifeline orphan kill, digest reject
// ---------------------------------------------------------------------------

const ENV_CHILD_MODE: &str = "RVISOR_LIVE_HANDOVER_CHILD";
const ENV_CHILD_SOCK: &str = "RVISOR_LIVE_HANDOVER_SOCK_FD";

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
    write_code_payload(code_region.base);

    let space = plat.new_address_space().expect("child space");
    map_region(&plat, space, CODE_VA, code_region.id, RX);
    map_region(&plat, space, DATA_VA, data_region.id, RW);

    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("child vcpu");

    let mut regs = Arm64::init_user_regs(CODE_VA, DATA_VA + PAGE);
    regs.pt.x[0] = DATA_VA;
    regs.pt.x[1] = CANARY_A;
    regs.pt.x[2] = 0;
    regs.pt.x[4] = CANARY_B;

    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.pt.x[2], 1);

    let (export, export_fds) = plat.export_space_live(space).expect("child export");
    let export_bytes = export.to_bytes();

    // Send [export_len: u32, export_bytes, pc: u64, sp: u64] + 6 stub fds + data memfd.
    let regions = host.export_regions().expect("child export_regions");
    let data_er = regions
        .into_iter()
        .find(|r| r.region_id == data_region.id)
        .expect("data exported region");

    let mut payload = Vec::with_capacity(4 + export_bytes.len() + 16);
    payload.extend_from_slice(&(export_bytes.len() as u32).to_le_bytes());
    payload.extend_from_slice(&export_bytes);
    payload.extend_from_slice(&regs.pt.pc.to_le_bytes());
    payload.extend_from_slice(&regs.pt.sp.to_le_bytes());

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
    write_code_payload(code_region.base);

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
    let mut regs = Arm64::init_user_regs(CODE_VA, DATA_VA + PAGE);
    regs.pt.x[0] = DATA_VA;
    regs.pt.x[1] = CANARY_A;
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
        .arg("cross_process_blue_exit_survives_and_lifeline_kills_orphan")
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
fn cross_process_blue_exit_survives_and_lifeline_kills_orphan() {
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
        let pc = u64::from_le_bytes(payload[4 + export_len..12 + export_len].try_into().unwrap());
        let sp = u64::from_le_bytes(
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

        let mut regs = Arm64::init_user_regs(pc, sp);
        regs.pt.x[0] = DATA_VA;
        regs.pt.x[2] = 1;
        regs.pt.x[4] = CANARY_B;

        assert_eq!(
            plat_green.run(vcpu_green, space_green, &mut regs),
            Ok(Exit::Syscall)
        );
        assert_eq!(regs.pt.x[2], 2);
        assert_eq!(regs.pt.x[3], CANARY_A);
        assert_eq!(read_u64(data_imported.base, 8), CANARY_B);

        // USER_NOTIF slow path after Blue process exit.
        regs.pt.x[0] = NOTIF_X0;
        assert_eq!(
            plat_green.run(vcpu_green, space_green, &mut regs),
            Ok(Exit::Syscall)
        );
        assert_eq!(regs.pt.x[2], 3);
        assert_eq!(regs.pt.x[0], NOTIF_X0);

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

        let t0 = Instant::now();
        child.kill_and_wait();
        let exited = poll_in(stub_pidfd.as_raw_fd(), 2_000_000_000);
        let elapsed_ms = t0.elapsed().as_millis();
        eprintln!(
            "lifeline orphan kill observed: stub_pid={stub_pid}, lifeline_ms=50, elapsed_ms={elapsed_ms}"
        );
        assert!(
            exited,
            "orphaned stub {stub_pid} must exit via lifeline within 2s after Blue SIGKILL"
        );
    }

    // --- Sub-case C: Digest mismatch rejected cleanly, Blue rolls back and continues ---
    {
        let reg_blue = Arc::new(BackingRegistry::new());
        let host_blue = LinuxHost::with_registry(Arc::clone(&reg_blue));
        let plat_blue = SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&reg_blue),
            SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
        )
        .expect("Blue platform");

        let code_region = host_blue.alloc_backing(PAGE as usize).expect("code");
        let data_region = host_blue.alloc_backing(PAGE as usize).expect("data");
        write_code_payload(code_region.base);

        let space_blue = plat_blue.new_address_space().expect("space");
        map_region(&plat_blue, space_blue, CODE_VA, code_region.id, RX);
        map_region(&plat_blue, space_blue, DATA_VA, data_region.id, RW);
        let vcpu_blue = plat_blue
            .new_vcpu(&VcpuConfig {
                id: VcpuId(1),
                cpu_features: Default::default(),
            })
            .expect("vcpu");

        let mut regs = Arm64::init_user_regs(CODE_VA, DATA_VA + PAGE);
        regs.pt.x[0] = DATA_VA;
        regs.pt.x[1] = CANARY_A;
        regs.pt.x[2] = 0;
        regs.pt.x[4] = CANARY_B;
        assert_eq!(
            plat_blue.run(vcpu_blue, space_blue, &mut regs),
            Ok(Exit::Syscall)
        );

        let (export, export_fds) = plat_blue
            .export_space_live(space_blue)
            .expect("export_space_live");

        // While fenced, `destroy_address_space` and `get_fp_state` must fail closed with EBUSY.
        assert_eq!(
            plat_blue.destroy_address_space(space_blue),
            Err(PlatformError::Backend(Errno::EBUSY.raw()))
        );
        let mut fp_buf = vec![0u8; plat_blue.caps().fp_state.size as usize];
        assert_eq!(
            plat_blue.get_fp_state(vcpu_blue, &mut fp_buf),
            Err(PlatformError::Backend(Errno::EBUSY.raw()))
        );

        let plat_green = SeccompTrapPlatform::with_registry_and_config(
            Arc::new(BackingRegistry::new()),
            SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
        )
        .expect("Green platform");

        // Empty `slots`, `spawn_seq == 0`, and digest mismatch must all be rejected cleanly
        // even when 6 valid descriptors are supplied (so the M5 checks, not `fds.len() != 6`, run).
        let dup_six = |src: &[OwnedFd]| -> Vec<OwnedFd> {
            src.iter().map(|fd| dup_cloexec(fd.as_raw_fd())).collect()
        };
        let mut bad_empty_slots = export.clone();
        bad_empty_slots.slots.clear();
        assert_eq!(
            plat_green
                .import_space_live(&bad_empty_slots, dup_six(&export_fds))
                .err(),
            Some(PlatformError::InvalidArgument)
        );
        let mut bad_spawn_seq = export.clone();
        bad_spawn_seq.spawn_seq = 0;
        assert_eq!(
            plat_green
                .import_space_live(&bad_spawn_seq, dup_six(&export_fds))
                .err(),
            Some(PlatformError::InvalidArgument)
        );
        let mut bad_digest = export;
        bad_digest.stub_abi_digest[0] ^= 0xFF;
        assert!(matches!(
            plat_green.import_space_live(&bad_digest, export_fds),
            Err(PlatformError::InvalidArgument)
        ));

        // Verify `BackingRegistry::import_device` rejects a non-char-device regular file,
        // and `LinuxHost::import_region` rejects a writable fd for `RegionKind::PrivateFile`.
        struct ScopedTempDir(std::path::PathBuf);
        impl Drop for ScopedTempDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tmp_dir = ScopedTempDir(std::env::temp_dir().join(format!(
            "rvisor-handover-import-checks-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )));
        fs::create_dir_all(&tmp_dir.0).expect("create temp dir");
        let reg_path = tmp_dir.0.join("rw.bin");
        let rw_file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&reg_path)
            .expect("open rw file");
        rw_file.set_len(PAGE).expect("set_len");
        let reg_check = Arc::new(BackingRegistry::new());
        assert_eq!(
            reg_check
                .import_device(1, dup_cloexec(rw_file.as_raw_fd()))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        let host_check = LinuxHost::with_registry(Arc::clone(&reg_check));
        assert_eq!(
            host_check.import_region(ExportedRegion {
                region_id: RegionId(999),
                kind: RegionKind::PrivateFile,
                fd_offset: 0,
                len: PAGE,
                source_id: None,
                fd: rw_file.into(),
            }),
            Err(HostError::InvalidArgument)
        );

        plat_blue
            .abort_space_handoff(space_blue)
            .expect("abort_space_handoff");
        assert_eq!(
            plat_blue.run(vcpu_blue, space_blue, &mut regs),
            Ok(Exit::Syscall)
        );
        assert_eq!(regs.pt.x[2], 2);
        assert_eq!(regs.pt.x[3], CANARY_A);
        assert_eq!(read_u64(data_region.base, 8), CANARY_B);

        plat_blue.destroy_vcpu(vcpu_blue).expect("destroy_vcpu");
        plat_blue
            .destroy_address_space(space_blue)
            .expect("destroy_address_space");
    }
}

// ---------------------------------------------------------------------------
// Test 4: Zero fd or process leaks after handover + teardown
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

    let (stub_pidfd, slot_pidfd) = {
        let reg_blue = Arc::new(BackingRegistry::new());
        let host_blue = LinuxHost::with_registry(Arc::clone(&reg_blue));
        let plat_blue = SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&reg_blue),
            SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
        )
        .expect("Blue platform");

        let code_region = host_blue.alloc_backing(PAGE as usize).expect("code");
        let data_region = host_blue.alloc_backing(PAGE as usize).expect("data");
        write_code_payload(code_region.base);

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
        let mut regs = Arm64::init_user_regs(CODE_VA, DATA_VA + PAGE);
        regs.pt.x[0] = DATA_VA;
        regs.pt.x[1] = CANARY_A;
        regs.pt.x[4] = CANARY_B;
        assert_eq!(
            plat_blue.run(vcpu_blue, space_blue, &mut regs),
            Ok(Exit::Syscall)
        );

        let (export, export_fds) = plat_blue
            .export_space_live(space_blue)
            .expect("export_space_live");
        let stub_pidfd = pidfd_open(stub_pid);
        let slot_pidfd = pidfd_open(export.slots[0].tid);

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
        assert_eq!(regs.pt.x[3], CANARY_A);

        plat_green.destroy_vcpu(vcpu_green).expect("destroy_vcpu");
        plat_green
            .destroy_address_space(space_green)
            .expect("destroy_address_space");
        drop(plat_green);
        drop(host_blue);
        (stub_pidfd, slot_pidfd)
    };

    // Both stub and slot vCPU processes must have exited promptly.
    assert!(
        poll_in(stub_pidfd.as_raw_fd(), 2_000_000_000),
        "stub pidfd must report POLLIN after teardown"
    );
    assert!(
        poll_in(slot_pidfd.as_raw_fd(), 2_000_000_000),
        "slot vCPU pidfd must report POLLIN after teardown"
    );
    drop(stub_pidfd);
    drop(slot_pidfd);

    let after = open_fds();
    assert_eq!(
        after.len(),
        before.len(),
        "fd leak detected: before={before:?} after={after:?}"
    );
}
