use core::ffi::{c_int, c_void};
use std::collections::BTreeMap;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::process::Child;
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Instant;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::{ExtentRun, GuestRange, MapSource, Platform, Prot, RegionId, SpaceId};

pub const PAGE: u64 = 4096;
pub const CODE_VA: u64 = 0x0040_0000;
pub const DATA_VA: u64 = 0x0050_0000;
#[cfg(feature = "test-device")]
pub const DEV_VA: u64 = 0x1000_0000;
pub const RW: Prot = Prot::READ.union(Prot::WRITE);
pub const RX: Prot = Prot::READ.union(Prot::EXEC);

pub const CANARY_A: u64 = 0xDEAD_BEEF_CAFE_0001;
pub const CANARY_B: u64 = 0x1122_3344_5566_7788;
pub const LIFELINE_NS: u64 = 100_000_000; // 100 ms
pub const ORPHAN_LIFELINE_NS: u64 = 50_000_000; // 50 ms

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
pub const GUEST_PAYLOAD: &[u8] = &[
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
pub const LOOP_SYSCALL_PAYLOAD: &[u8] = &[
    0x49, 0xff, 0xc4, // inc r12
    0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
    0x0f, 0x05, // syscall
    0xeb, 0xf4, // jmp -12
];

/// Tight spin loop (`jmp .`) for testing active-vCPU export refusal.
pub const SPIN_PAYLOAD: &[u8] = &[0xeb, 0xfe];

/// File-local RwLock preventing parallel tests from racing with `/proc/self/fd` leak checks.
static FD_TABLE: RwLock<()> = RwLock::new(());

pub fn fd_shared() -> RwLockReadGuard<'static, ()> {
    FD_TABLE.read().unwrap_or_else(PoisonError::into_inner)
}

pub fn fd_exclusive() -> RwLockWriteGuard<'static, ()> {
    FD_TABLE.write().unwrap_or_else(PoisonError::into_inner)
}

pub fn open_fds() -> BTreeMap<u32, String> {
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

pub fn send_msg_with_fds(sock: &UnixStream, payload: &[u8], fds: &[RawFd]) {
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

pub fn recv_msg_with_fds(sock: &UnixStream, expected_fds: usize) -> (Vec<u8>, Vec<OwnedFd>) {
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

pub fn pidfd_open(pid: i32) -> OwnedFd {
    let rc = raw_syscall3(SYS_PIDFD_OPEN, pid as isize as usize, 0, 0);
    assert!(rc >= 0, "pidfd_open({pid}) failed: {rc}");
    // SAFETY: `pidfd_open` returned a fresh owned fd.
    unsafe { OwnedFd::from_raw_fd(rc as i32) }
}

pub fn dup_cloexec(fd: RawFd) -> OwnedFd {
    let rc = raw_syscall3(SYS_FCNTL, fd as isize as usize, F_DUPFD_CLOEXEC, 0);
    assert!(rc >= 0, "fcntl(F_DUPFD_CLOEXEC) failed: {rc}");
    // SAFETY: `fcntl` returned a fresh owned fd.
    unsafe { OwnedFd::from_raw_fd(rc as i32) }
}

pub fn dup_inheritable(fd: RawFd) -> OwnedFd {
    let rc = raw_syscall3(SYS_FCNTL, fd as isize as usize, F_DUPFD, 3);
    assert!(rc >= 0, "fcntl(F_DUPFD) failed: {rc}");
    // SAFETY: `fcntl` returned a fresh owned fd without FD_CLOEXEC.
    unsafe { OwnedFd::from_raw_fd(rc as i32) }
}

pub fn poll_in(fd: RawFd, timeout_ns: u64) -> bool {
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
pub fn create_memfd_sized(name: &core::ffi::CStr, len: u64) -> OwnedFd {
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

pub fn proc_maps_entry(pid: i32, va: u64) -> Option<(u64, u64)> {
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

pub fn write_bytes(base: usize, code: &[u8]) {
    // SAFETY: Caller provides a valid writable `HostRegion` of at least `code.len()` bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(code.as_ptr(), base as *mut u8, code.len());
    }
}

pub fn read_u64(base: usize, offset: usize) -> u64 {
    // SAFETY: Caller provides a valid readable `HostRegion` with sufficient length.
    unsafe { core::ptr::read_volatile((base + offset) as *const u64) }
}

pub fn map_region(
    plat: &dyn Platform,
    space: SpaceId,
    guest_va: u64,
    region: RegionId,
    prot: Prot,
) {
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

pub struct ChildGuard(Option<Child>);

impl ChildGuard {
    pub fn new(child: Child) -> Self {
        Self(Some(child))
    }

    pub fn kill_and_wait(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    pub fn wait_success(&mut self) {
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
