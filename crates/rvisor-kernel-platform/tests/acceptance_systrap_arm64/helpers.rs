use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::Arch;
use rvisor_kernel_arch::arm64::{Arm64, PAGE_SIZE};
use rvisor_kernel_core::{
    Exit, ExtentRun, GuestRange, Host, MapSource, Platform, PlatformError, Prot, RegionId, SpaceId,
    VcpuId,
};
use rvisor_kernel_platform::{LinuxHost, SeccompTrapPlatform};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

// Verified AArch64 instruction encodings (little-endian, assembled via GNU `as` + `objdump`).
pub(crate) const INSN_SVC0: u32 = 0xD400_0001;
pub(crate) const INSN_NOP: u32 = 0xD503_201F;
pub(crate) const INSN_BRK0: u32 = 0xD420_0000;
pub(crate) const INSN_UDF0: u32 = 0x0000_0000;
pub(crate) const INSN_B_SELF: u32 = 0x1400_0000;
pub(crate) const INSN_B_BACK1: u32 = 0x17FF_FFFF;
pub(crate) const INSN_ADD_X0_1: u32 = 0x9100_0400;
pub(crate) const INSN_LDR_X1_X0: u32 = 0xF940_0001;
pub(crate) const INSN_STR_X1_X0: u32 = 0xF900_0001;
pub(crate) const INSN_STR_W1_X0: u32 = 0xB900_0001;
pub(crate) const INSN_BR_X0: u32 = 0xD61F_0000;
pub(crate) const INSN_MOV_X8_GETPID: u32 = 0xD280_1588; // mov x8, #172
pub(crate) const INSN_MRS_X9_TPIDR_EL0: u32 = 0xD53B_D049; // mrs x9, tpidr_el0
pub(crate) const INSN_MSR_TPIDR_EL0_X10: u32 = 0xD51B_D04A; // msr tpidr_el0, x10

// NEON loop:
//   add v0.2d, v0.2d, v1.2d
//   add v2.2d, v0.2d, v1.2d
//   fadd v3.2d, v4.2d, v5.2d
//   mov x8, #172
//   svc #0
//   b -20
pub(crate) const PAYLOAD_NEON_LOOP: [u32; 6] = [
    0x4EE1_8400,
    0x4EE1_8402,
    0x4E65_D483,
    0xD280_1588,
    0xD400_0001,
    0x17FF_FFFB,
];

// Bounded busy loop:
//   subs x0, x0, #1; b.ne -4; mov x8, #172; svc #0
pub(crate) const PAYLOAD_BUSY_LOOP: [u32; 4] = [0xF100_0400, 0x54FF_FFE1, 0xD280_1588, 0xD400_0001];

// Fault after short 32-iteration loop:
//   mov x9, #32; 1: subs x9, x9, #1; b.ne 1b; str w1, [x0]; mov x8, #172; svc #0
// Faulting `str w1, [x0]` sits at offset +12 (0x0c).
pub(crate) const PAYLOAD_FAULT_AFTER_LOOP: [u32; 6] = [
    0xD280_0409,
    0xF100_0529,
    0x54FF_FFE1,
    0xB900_0001,
    0xD280_1588,
    0xD400_0001,
];

// Gadget scanner:
//   x19 = scan_start, x20 = scan_end, x21 = target_nr, x22 = arg0, x23 = arg1, x24 = arg2
//   finds 0xD400_0001 (`svc #0`) in [x19 .. x20), saves gadget addr in x25,
//   loads x8/x0/x1/x2 (zeroing x3..x5), and `br x10`. Executes `udf #0` if not found.
pub(crate) const PAYLOAD_GADGET_SCAN: [u32; 20] = [
    0xAA13_03EA, // mov x10, x19
    0x5280_002B, // movz w11, #0x0001
    0x72BA_800B, // movk w11, #0xd400, lsl #16
    0xEB14_015F, // cmp x10, x20
    0x5400_01E2, // b.hs not_found (+0x3c)
    0xB940_014C, // ldr w12, [x10]
    0x6B0B_019F, // cmp w12, w11
    0x5400_0060, // b.eq found (+0x0c)
    0x9100_114A, // add x10, x10, #4
    0x17FF_FFFA, // b loop (-24)
    0xAA0A_03F9, // mov x25, x10
    0xAA15_03E8, // mov x8, x21
    0xAA16_03E0, // mov x0, x22
    0xAA17_03E1, // mov x1, x23
    0xAA18_03E2, // mov x2, x24
    0xD280_0003, // mov x3, #0
    0xD280_0004, // mov x4, #0
    0xD280_0005, // mov x5, #0
    0xD61F_0140, // br x10
    0x0000_0000, // udf #0
];

// Hostile SHM corruption payload (`x0 = shm_addr`):
//   mm_ack_seq (+0x80) = 3
//   mm_ret (+0x90) = i64::MIN
//   rpc_ret (+0x18) = i64::MIN
//   sig_exit_kind (+0x100) = 0xdeadbeef
//   mov x8, #172; svc #0
pub(crate) const PAYLOAD_CORRUPT_SHM: [u32; 10] = [
    0x5280_0069, // mov w9, #3
    0xB900_8009, // str w9, [x0, #0x80]
    0xD2F0_000A, // movz x10, #0x8000, lsl #48
    0xF900_480A, // str x10, [x0, #0x90]
    0xF900_0C0A, // str x10, [x0, #0x18]
    0x5297_DDEB, // movz w11, #0xbeef
    0x72BB_D5AB, // movk w11, #0xdead, lsl #16
    0xB901_000B, // str w11, [x0, #0x100]
    0xD280_1588, // mov x8, #172
    0xD400_0001, // svc #0
];

// Clear shm.mm_sleeping (+0x84 = 0); mov x8, #172; svc #0
pub(crate) const PAYLOAD_CLEAR_MM_SLEEP: [u32; 3] = [0xB900_841F, 0xD280_1588, 0xD400_0001];

// Forge state + spin:
//   x0 = shm_addr, w1 = forged_state, w2 = forged_exit_kind, x3 = forged_stub_err
//   str x3, [x0, #0x20]; str w2, [x0, #0x100]; stlr w1, [x0]; b .
pub(crate) const PAYLOAD_FORGE_STATE_SPIN: [u32; 4] =
    [0xF900_1003, 0xB901_0002, 0x889F_FC01, 0x1400_0000];

// Forge STATE_STUB_EXIT (4) + EXIT_KICKED (4), wait until warden writes STATE_WARDEN_CMD (2),
// then toggle shm.state between 2 and 3 forever to spam EAGAIN on futex_wait_timeout.
pub(crate) const PAYLOAD_FORGE_TOGGLE: [u32; 11] = [
    0x5280_0089, // mov w9, #4
    0xB901_0009, // str w9, [x0, #0x100]
    0x889F_FC09, // stlr w9, [x0]
    0xD503_203F, // yield
    0x88DF_FC0A, // ldar w10, [x0]
    0x7100_095F, // cmp w10, #2
    0x54FF_FFA1, // b.ne -12
    0x5280_004B, // mov w11, #2
    0xB900_000B, // str w11, [x0]
    0x5200_016B, // eor w11, w11, #1
    0x17FF_FFFE, // b -8
];

// K5 arm64 vDSO zero-trap CLOCK_MONOTONIC loop harness (same verified sequence as acceptance_k5_vdso.rs):
//   x19 = __kernel_clock_gettime addr, x20 = &timespec, x21 = iters,
//   x22 = prev_ns (0), x23 = err_count (0), x24 = 1_000_000_000
pub(crate) const PAYLOAD_VDSO_MONO_LOOP: [u32; 17] = [
    0x5280_0020, // mov  w0, #1 (CLOCK_MONOTONIC)
    0xAA14_03E1, // mov  x1, x20
    0xD63F_0260, // blr  x19
    0xB500_0120, // cbnz x0, .Lerr
    0xA940_6A99, // ldp  x25, x26, [x20]
    0xEB18_035F, // cmp  x26, x24
    0x5400_00C2, // b.hs .Lerr
    0x9B18_6B39, // madd x25, x25, x24, x26
    0xEB16_033F, // cmp  x25, x22
    0x5400_0063, // b.lo .Lerr
    0xAA19_03F6, // mov  x22, x25
    0x1400_0002, // b    .Lnext
    0x9100_06F7, // add  x23, x23, #1  (.Lerr)
    0xF100_06B5, // subs x21, x21, #1  (.Lnext)
    0x54FF_FE41, // b.ne .Lmono_loop
    0xD280_1588, // mov  x8, #172 (SYS_GETPID sentinel)
    0xD400_0001, // svc  #0
];

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// The tests in this binary run in parallel and share one fd table. Every test holds
/// `fd_shared()` for its whole body; a test that counts this process's own fds holds
/// `fd_exclusive()` instead, so no other test opens or closes an fd while it counts.
static FD_TABLE: RwLock<()> = RwLock::new(());

pub(crate) fn fd_shared() -> RwLockReadGuard<'static, ()> {
    FD_TABLE.read().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn fd_exclusive() -> RwLockWriteGuard<'static, ()> {
    FD_TABLE.write().unwrap_or_else(PoisonError::into_inner)
}

/// `/proc/self/fd`: fd number -> link target.
pub(crate) fn open_fds() -> std::collections::BTreeMap<u32, String> {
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

pub(crate) struct TempDir(pub(crate) PathBuf);

impl TempDir {
    pub(crate) fn new(tag: &str) -> Self {
        let pid = std::process::id();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-systrap-arm64-{tag}-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create isolated temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn write_region_insns(base: usize, byte_offset: usize, insns: &[u32]) {
    let dst = (base + byte_offset) as *mut u32;
    for (i, &w) in insns.iter().enumerate() {
        // SAFETY: Caller provides a valid writable `HostRegion` base with sufficient length.
        unsafe { dst.add(i).write_volatile(w) };
    }
}

pub(crate) fn write_region_bytes(base: usize, offset: usize, bytes: &[u8]) {
    // SAFETY: Caller provides a valid writable `HostRegion` base with sufficient length.
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), (base + offset) as *mut u8, bytes.len());
    }
}

pub(crate) fn read_region_u64(base: usize, offset: usize) -> u64 {
    // SAFETY: Caller provides a valid readable `HostRegion` base with sufficient length.
    unsafe { core::ptr::read_volatile((base + offset) as *const u64) }
}

pub(crate) fn map_backing(
    plat: &dyn Platform,
    space: SpaceId,
    guest_addr: u64,
    region: RegionId,
    offset: u64,
    len: u64,
    prot: Prot,
) -> Result<(), PlatformError> {
    plat.map(
        space,
        GuestRange::new(guest_addr, len),
        MapSource::Extents(ExtentRun {
            region,
            offset,
            len,
        }),
        prot,
    )
}

unsafe extern "C" {
    pub(crate) fn kill(pid: core::ffi::c_int, sig: core::ffi::c_int) -> core::ffi::c_int;
    pub(crate) fn waitpid(
        pid: core::ffi::c_int,
        status: *mut core::ffi::c_int,
        options: core::ffi::c_int,
    ) -> core::ffi::c_int;
    fn waitid(
        idtype: core::ffi::c_uint,
        id: core::ffi::c_uint,
        infop: *mut [u64; 16],
        options: core::ffi::c_int,
    ) -> core::ffi::c_int;
}

pub(crate) fn is_our_child(pid: i32) -> bool {
    let our_pid = std::process::id();
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            let after_comm = stat.rsplit_once(')')?.1;
            after_comm.split_whitespace().nth(1)?.parse::<u32>().ok()
        })
        .is_some_and(|ppid| ppid == our_pid)
}

/// Wait until `pid` is either already reaped (`ECHILD`) or guaranteed reapable by
/// `wait4(pid, WNOHANG)` without consuming its wait status (`WEXITED | WNOHANG | WNOWAIT`).
pub(crate) fn assert_pid_reapable_or_gone(pid: i32) {
    const P_PID: core::ffi::c_uint = 1;
    const WNOHANG: core::ffi::c_int = 1;
    const WEXITED: core::ffi::c_int = 4;
    const WNOWAIT: core::ffi::c_int = 0x0100_0000;

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let mut siginfo = [0u64; 16];
        // SAFETY: `siginfo` is an 8-byte-aligned 128-byte buffer for Linux `siginfo_t`;
        // `WNOWAIT` peeks without reaping `pid`.
        let rc = unsafe {
            waitid(
                P_PID,
                pid as core::ffi::c_uint,
                &raw mut siginfo,
                WEXITED | WNOHANG | WNOWAIT,
            )
        };
        if rc == 0 {
            let si_signo = (siginfo[0] & 0xffff_ffff) as i32;
            if si_signo != 0 {
                return;
            }
        } else {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err == Errno::ECHILD.raw() {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "stub pid {pid} still not reapable 2s after destroy"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

pub(crate) fn assert_pid_fully_reaped(pid: i32) {
    let mut status: core::ffi::c_int = 0;
    // SAFETY: `waitpid` with `WNOHANG` checks whether `pid` is still an unreaped child.
    let rc = unsafe {
        waitpid(pid, &raw mut status, 1 /* WNOHANG */)
    };
    let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    assert!(
        rc == -1 && err == Errno::ECHILD.raw(),
        "stub pid {pid} was not reaped: waitpid returned {rc}, errno={err}"
    );
    assert!(
        !is_our_child(pid),
        "stub pid {pid} is still listed as a child of our process"
    );
}

pub(crate) fn read_region_u64_acquire(base: usize, offset: usize) -> u64 {
    let v = read_region_u64(base, offset);
    std::sync::atomic::fence(Ordering::Acquire);
    v
}

pub(crate) fn stub_threads(stub_pid: i32) -> Vec<String> {
    let mut tids: Vec<String> = fs::read_dir(format!("/proc/{stub_pid}/task"))
        .expect("read stub tasks")
        .map(|e| {
            e.expect("task entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    tids.sort();
    for tid in &tids {
        let st = fs::read_to_string(format!("/proc/{stub_pid}/task/{tid}/status"))
            .expect("read task status");
        assert!(
            st.lines().any(|l| l.trim() == "Seccomp:\t2"),
            "every stub thread must run under Seccomp filter mode (2), tid={tid}:\n{st}"
        );
    }
    tids
}

pub(crate) fn status_field(status: &str, key: &str) -> String {
    status
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// A vCPU thread is its own single-thread process, a child of the stub, under the stub's
/// seccomp filters plus its own no-clone filter.
pub(crate) fn assert_vcpu_process(stub_pid: i32, tid: i32) {
    let st = fs::read_to_string(format!("/proc/{tid}/status")).expect("read vCPU status");
    assert_eq!(status_field(&st, "Tgid:"), tid.to_string(), "{st}");
    assert_eq!(status_field(&st, "PPid:"), stub_pid.to_string(), "{st}");
    assert_eq!(status_field(&st, "Threads:"), "1", "{st}");
    assert_eq!(status_field(&st, "Seccomp:"), "2", "{st}");
    let spawner = stub_threads(stub_pid)
        .into_iter()
        .find(|t| *t != stub_pid.to_string())
        .expect("spawner thread");
    let sp = fs::read_to_string(format!("/proc/{stub_pid}/task/{spawner}/status"))
        .expect("read spawner status");
    let filters = |s: &str| {
        status_field(s, "Seccomp_filters:")
            .parse::<u32>()
            .expect("Seccomp_filters")
    };
    assert_eq!(filters(&st), filters(&sp) + 1, "no-clone filter stacked");
}

/// After the stub is reaped its vCPU processes are gone (auto-reaped by the stub, never zombies).
pub(crate) fn assert_vcpu_process_gone(tid: i32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let st = fs::read_to_string(format!("/proc/{tid}/status")).unwrap_or_default();
        if st.is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "vCPU process {tid} survived or became a zombie after stub teardown:\n{st}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

// Hostile-guest payloads for the forged-reply-channel regression tests.
// x0 = mm_req (stub-RO), x1 = global shm (RW), x2 = pid:
//   add x5, x0, #0x80; add x4, x1, #0x100
//   1: ldar w3, [x5]; str x2, [x4, #8]; stlr w3, [x4]; b 1b
// (forever: spawn_ret = pid; spawn_ack_seq = mm_req.spawn_seq)
pub(crate) const PAYLOAD_SPAWN_FORGER: [u32; 6] = [
    0x9102_0005,
    0x9104_0024,
    0x88DF_FCA3,
    0xF900_0482,
    0x889F_FC83,
    0x17FF_FFFD,
];
// x0 = mm_req, x1 = global shm:
//   add x4, x1, #0x80
//   1: ldar w2, [x0]; ldr x3, [x0, #0x18]; str x3, [x1, #0x90]; str wzr, [x1, #0x84]
//      stlr w2, [x4]; b 1b
// (forever: mm_ret = mm_arg0; mm_sleeping = 0; mm_ack_seq = mm_req.mm_seq)
pub(crate) const PAYLOAD_MM_FORGER: [u32; 7] = [
    0x9102_0024,
    0x88DF_FC02,
    0xF940_0C03,
    0xF900_4823,
    0xB900_843F,
    0x889F_FC82,
    0x17FF_FFFB,
];
// x0 = target, x2 = &value: 1: ldr x1, [x2]; str w1, [x0]; b 1b
pub(crate) const PAYLOAD_SPRAY_W: [u32; 3] = [0xF940_0041, 0xB900_0001, 0x17FF_FFFE];
// mov sp, x0; br x1
pub(crate) const PAYLOAD_JUMP_SP: [u32; 2] = [0x9100_001F, 0xD61F_0020];
// str x1, [x0]; mov x8, #172; svc #0
pub(crate) const PAYLOAD_STORE_X1: [u32; 3] = [INSN_STR_X1_X0, INSN_MOV_X8_GETPID, INSN_SVC0];
// ldr x1, [x0]; mov x8, #172; svc #0
pub(crate) const PAYLOAD_LOAD_X1: [u32; 3] = [INSN_LDR_X1_X0, INSN_MOV_X8_GETPID, INSN_SVC0];

pub(crate) const H_CODE: u64 = 0x0070_0000;
pub(crate) const H_STACK: u64 = 0x0072_0000;
pub(crate) const H_FRAME: u64 = 0x0074_0000;
pub(crate) const H_OFF_SPAWN_FORGER: u64 = 0x000;
pub(crate) const H_OFF_MM_FORGER: u64 = 0x040;
pub(crate) const H_OFF_STORE: u64 = 0x080;
pub(crate) const H_OFF_LOAD: u64 = 0x0c0;
pub(crate) const H_OFF_SPIN: u64 = 0x100;
pub(crate) const H_OFF_SPRAY: u64 = 0x140;
pub(crate) const H_OFF_JUMP_SP: u64 = 0x180;
pub(crate) const H_OFF_MARK_SPIN: u64 = 0x1c0;

/// One space with the hostile payloads at `H_CODE`, a stack, and two RW frame pages at
/// `H_FRAME` for hand-built `rt_sigreturn` frames. Returns the host views of the stack
/// and frame pages.
pub(crate) fn hostile_space(
    plat: &SeccompTrapPlatform,
    host: &LinuxHost,
) -> (SpaceId, usize, usize) {
    let space = plat.new_address_space().expect("new_address_space");
    let mem = host.alloc_backing(4 * PAGE_SIZE as usize).expect("alloc");
    for (off, insns) in [
        (H_OFF_SPAWN_FORGER, &PAYLOAD_SPAWN_FORGER[..]),
        (H_OFF_MM_FORGER, &PAYLOAD_MM_FORGER[..]),
        (H_OFF_STORE, &PAYLOAD_STORE_X1[..]),
        (H_OFF_LOAD, &PAYLOAD_LOAD_X1[..]),
        (H_OFF_SPIN, &[INSN_B_SELF][..]),
        (H_OFF_SPRAY, &PAYLOAD_SPRAY_W[..]),
        (H_OFF_JUMP_SP, &PAYLOAD_JUMP_SP[..]),
        (H_OFF_MARK_SPIN, &[INSN_STR_X1_X0, INSN_B_SELF][..]),
    ] {
        write_region_insns(mem.base, off as usize, insns);
    }
    for (va, off, len, prot) in [
        (H_CODE, 0, PAGE_SIZE, Prot::READ.union(Prot::EXEC)),
        (H_STACK, PAGE_SIZE, PAGE_SIZE, Prot::READ.union(Prot::WRITE)),
        (
            H_FRAME,
            2 * PAGE_SIZE,
            2 * PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        ),
    ] {
        map_backing(plat, space, va, mem.id, off, len, prot).expect("map");
    }
    (
        space,
        mem.base + PAGE_SIZE as usize,
        mem.base + 2 * PAGE_SIZE as usize,
    )
}

pub(crate) fn start_vcpu(
    plat: &Arc<SeccompTrapPlatform>,
    vcpu: VcpuId,
    space: SpaceId,
    pc: u64,
    x: [u64; 3],
) -> std::thread::JoinHandle<Result<Exit, PlatformError>> {
    let plat = Arc::clone(plat);
    std::thread::spawn(move || {
        let mut r = Arm64::init_user_regs(pc, H_STACK + PAGE_SIZE);
        r.pt.x[..3].copy_from_slice(&x);
        plat.run(vcpu, space, &mut r)
    })
}

pub(crate) fn run_at(
    plat: &SeccompTrapPlatform,
    vcpu: VcpuId,
    space: SpaceId,
    pc: u64,
    x: [u64; 2],
) -> (Result<Exit, PlatformError>, u64) {
    let mut r = Arm64::init_user_regs(pc, H_STACK + PAGE_SIZE);
    (r.pt.x[0], r.pt.x[1]) = (x[0], x[1]);
    let exit = plat.run(vcpu, space, &mut r);
    (exit, r.pt.x[1])
}

pub(crate) fn join_within<T>(h: std::thread::JoinHandle<T>, secs: u64, what: &str) -> T {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !h.is_finished() {
        assert!(
            Instant::now() < deadline,
            "{what} did not finish within {secs} s"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    h.join().expect("vCPU thread panicked")
}

/// Write a minimal arm64 `rt_sigframe` at host address `frame` resuming at `pc`/`sp` with
/// `x0`/`x1` and signal mask `sigmask`, with the FPSIMD record `rt_sigreturn` requires.
pub(crate) fn write_sigframe(frame: usize, pc: u64, sp: u64, x: [u64; 2], sigmask: u64) {
    write_region_bytes(frame, 0, &[0u8; 2 * PAGE_SIZE as usize]);
    let uc = 128usize;
    let put = |off: usize, v: u64| write_region_bytes(frame, off, &v.to_le_bytes());
    put(uc + 40, sigmask);
    put(uc + 184, x[0]);
    put(uc + 184 + 8, x[1]);
    put(uc + 184 + 31 * 8, sp);
    put(uc + 184 + 32 * 8, pc);
    write_region_bytes(frame, uc + 464, &0x4650_8001u32.to_le_bytes());
    write_region_bytes(frame, uc + 468, &528u32.to_le_bytes());
}

pub(crate) struct KillOnDrop(pub(crate) std::process::Child);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
