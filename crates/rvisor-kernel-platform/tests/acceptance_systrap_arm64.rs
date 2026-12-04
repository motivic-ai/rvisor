//! Comprehensive acceptance, security, concurrency, and regression tests for
//! the hardened Linux arm64 (`aarch64`) `SeccompTrapPlatform` (`SECCOMP_RET_TRAP`
//! + `SECCOMP_RET_USER_NOTIF` `-514`/`-516` slow path) backend.
//!
//! Strict peer of `tests/acceptance_systrap_x86_64.rs` plus arm64-specific
//! invariants (arbitrary 64-bit `x0` with low 32 bits `-514`/`-516`, TBI0
//! tagged-PC trap enforcement, `ESR_MAGIC` fault classification, `PSTATE`
//! validation, and live K5 arm64 vDSO execution).

#![cfg(all(target_os = "linux", target_arch = "aarch64"))]

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGBUS, SIGFPE, SIGILL, SIGKILL, SIGSEGV, SIGSYS, SIGTRAP};
use rvisor_kernel_abi::time::Timespec;
use rvisor_kernel_arch::arm64::{
    ARM64_LAYOUT, Arm64, DEFAULT_FP_LAYOUT, FpState, PAGE_SIZE, SIGRETURN_TRAMPOLINE, pstate,
    syscall,
};
use rvisor_kernel_arch::{Arch, ArchKind};
use rvisor_kernel_core::{
    Access, CacheMode, DeviceRange, Exit, ExtentRun, GuestRange, Host, MapSource, Platform,
    PlatformError, Prot, RegionId, SpaceId, VcpuConfig, VcpuId,
};
use rvisor_kernel_platform::vdso::arm64::{
    ARM64_VDSO_PAGE, ARM64_VVAR_PAGE, SYM_CLOCK_GETTIME, build_arm64_vdso_image, install_arm64_vdso,
};
use rvisor_kernel_platform::vdso::lookup_vdso_symbol;
use rvisor_kernel_platform::{BackingRegistry, LinuxHost, SeccompTrapConfig, SeccompTrapPlatform};

// Verified AArch64 instruction encodings (little-endian, assembled via GNU `as` + `objdump`).
const INSN_SVC0: u32 = 0xD400_0001;
const INSN_NOP: u32 = 0xD503_201F;
const INSN_BRK0: u32 = 0xD420_0000;
const INSN_UDF0: u32 = 0x0000_0000;
const INSN_B_SELF: u32 = 0x1400_0000;
const INSN_B_BACK1: u32 = 0x17FF_FFFF;
const INSN_ADD_X0_1: u32 = 0x9100_0400;
const INSN_LDR_X1_X0: u32 = 0xF940_0001;
const INSN_STR_X1_X0: u32 = 0xF900_0001;
const INSN_STR_W1_X0: u32 = 0xB900_0001;
const INSN_BR_X0: u32 = 0xD61F_0000;
const INSN_MOV_X8_GETPID: u32 = 0xD280_1588; // mov x8, #172
const INSN_MRS_X9_TPIDR_EL0: u32 = 0xD53B_D049; // mrs x9, tpidr_el0
const INSN_MSR_TPIDR_EL0_X10: u32 = 0xD51B_D04A; // msr tpidr_el0, x10

// NEON loop:
//   add v0.2d, v0.2d, v1.2d
//   add v2.2d, v0.2d, v1.2d
//   fadd v3.2d, v4.2d, v5.2d
//   mov x8, #172
//   svc #0
//   b -20
const PAYLOAD_NEON_LOOP: [u32; 6] = [
    0x4EE1_8400,
    0x4EE1_8402,
    0x4E65_D483,
    0xD280_1588,
    0xD400_0001,
    0x17FF_FFFB,
];

// Bounded busy loop:
//   subs x0, x0, #1; b.ne -4; mov x8, #172; svc #0
const PAYLOAD_BUSY_LOOP: [u32; 4] = [0xF100_0400, 0x54FF_FFE1, 0xD280_1588, 0xD400_0001];

// Fault after short 32-iteration loop:
//   mov x9, #32; 1: subs x9, x9, #1; b.ne 1b; str w1, [x0]; mov x8, #172; svc #0
// Faulting `str w1, [x0]` sits at offset +12 (0x0c).
const PAYLOAD_FAULT_AFTER_LOOP: [u32; 6] = [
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
const PAYLOAD_GADGET_SCAN: [u32; 20] = [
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
const PAYLOAD_CORRUPT_SHM: [u32; 10] = [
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
const PAYLOAD_CLEAR_MM_SLEEP: [u32; 3] = [0xB900_841F, 0xD280_1588, 0xD400_0001];

// Forge state + spin:
//   x0 = shm_addr, w1 = forged_state, w2 = forged_exit_kind, x3 = forged_stub_err
//   str x3, [x0, #0x20]; str w2, [x0, #0x100]; stlr w1, [x0]; b .
const PAYLOAD_FORGE_STATE_SPIN: [u32; 4] = [0xF900_1003, 0xB901_0002, 0x889F_FC01, 0x1400_0000];

// Forge STATE_STUB_EXIT (4) + EXIT_KICKED (4), wait until warden writes STATE_WARDEN_CMD (2),
// then toggle shm.state between 2 and 3 forever to spam EAGAIN on futex_wait_timeout.
const PAYLOAD_FORGE_TOGGLE: [u32; 11] = [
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
const PAYLOAD_VDSO_MONO_LOOP: [u32; 17] = [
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

fn fd_shared() -> RwLockReadGuard<'static, ()> {
    FD_TABLE.read().unwrap_or_else(PoisonError::into_inner)
}

fn fd_exclusive() -> RwLockWriteGuard<'static, ()> {
    FD_TABLE.write().unwrap_or_else(PoisonError::into_inner)
}

/// `/proc/self/fd`: fd number -> link target.
fn open_fds() -> std::collections::BTreeMap<u32, String> {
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

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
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

fn write_region_insns(base: usize, byte_offset: usize, insns: &[u32]) {
    let dst = (base + byte_offset) as *mut u32;
    for (i, &w) in insns.iter().enumerate() {
        // SAFETY: Caller provides a valid writable `HostRegion` base with sufficient length.
        unsafe { dst.add(i).write_volatile(w) };
    }
}

fn write_region_bytes(base: usize, offset: usize, bytes: &[u8]) {
    // SAFETY: Caller provides a valid writable `HostRegion` base with sufficient length.
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), (base + offset) as *mut u8, bytes.len());
    }
}

fn read_region_u64(base: usize, offset: usize) -> u64 {
    // SAFETY: Caller provides a valid readable `HostRegion` base with sufficient length.
    unsafe { core::ptr::read_volatile((base + offset) as *const u64) }
}

fn map_backing(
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
    fn kill(pid: core::ffi::c_int, sig: core::ffi::c_int) -> core::ffi::c_int;
    fn waitpid(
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

fn is_our_child(pid: i32) -> bool {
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
fn assert_pid_reapable_or_gone(pid: i32) {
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

fn assert_pid_fully_reaped(pid: i32) {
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

#[test]
fn systrap_arm64_syscall_trap_regs_tls_and_thread_movability() {
    let _fds = fd_shared();
    for config in [
        SeccompTrapConfig::default(),
        SeccompTrapConfig::with_spin_ns(SeccompTrapConfig::DEFAULT_SPIN_NS),
        SeccompTrapConfig::pure_futex(),
    ] {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = Arc::new(
            SeccompTrapPlatform::with_registry_and_config(Arc::clone(&registry), config)
                .expect("create SeccompTrapPlatform with isolated BackingRegistry"),
        );
        assert_eq!(plat.config(), config);
        assert!(Arc::ptr_eq(&plat.registry(), &registry));
        let dyn_plat: &dyn Platform = plat.as_ref();

        // Verify PlatformCaps and dirty tracking contract.
        let caps = dyn_plat.caps();
        assert_eq!(caps.arch, ArchKind::Arm64);
        assert!(!caps.cpu_feature_masking);
        assert!(!caps.native_dirty_tracking);
        assert!(caps.precise_fault_access);
        assert!(caps.device_mapping);
        assert!(caps.vcpu_thread_movable);
        assert_eq!(caps.fp_state, DEFAULT_FP_LAYOUT);
        assert_eq!(dyn_plat.layout(), ARM64_LAYOUT);
        assert_eq!(
            dyn_plat.set_dirty_tracking(true),
            Err(PlatformError::Unsupported)
        );
        assert_eq!(dyn_plat.take_dirty(), None);

        let space = dyn_plat.new_address_space().expect("new_address_space");
        let vcpu = dyn_plat
            .new_vcpu(&VcpuConfig {
                id: VcpuId(1),
                cpu_features: Default::default(),
            })
            .expect("new_vcpu");

        // Verify stub process starts with ZERO mappings outside ARM64_LAYOUT.stub_reserved
        // and ONLY fd 3 (STUB_SOCK_FD) open (no leaked fds 0, 1, 2, notif_fd, or warden fds).
        let stub_pid = plat.stub_pid(space).expect("stub pid");
        let maps = fs::read_to_string(format!("/proc/{stub_pid}/maps")).expect("read stub maps");
        for line in maps.lines() {
            let range = line.split_whitespace().next().unwrap_or("");
            if let Some((lo_hex, hi_hex)) = range.split_once('-') {
                let lo = u64::from_str_radix(lo_hex, 16).unwrap_or(0);
                let hi = u64::from_str_radix(hi_hex, 16).unwrap_or(0);
                assert!(
                    ARM64_LAYOUT.stub_reserved.contains_range(lo, hi - lo),
                    "stub mapping outside ARM64_LAYOUT.stub_reserved before Platform::map: {line}"
                );
            }
        }
        let mut open_fds: Vec<String> = fs::read_dir(format!("/proc/{stub_pid}/fd"))
            .expect("read stub /proc/fd")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        open_fds.sort();
        assert_eq!(
            open_fds,
            vec!["3".to_owned(), "4".to_owned()],
            "stub must close fds 0, 1, 2, notif_fd, and all inherited warden fds"
        );
        // fd 4 is the MM reply memfd, which the stub holds but never maps.
        let reply = fs::read_link(format!("/proc/{stub_pid}/fd/4")).expect("readlink fd 4");
        assert!(
            reply
                .to_string_lossy()
                .contains("rvisor-arm64-systrap-reply"),
            "fd 4 must be the MM reply memfd, got {reply:?}"
        );
        assert!(!maps.contains("rvisor-arm64-systrap-reply"));

        let mem = host
            .alloc_backing(2 * PAGE_SIZE as usize)
            .expect("alloc_backing");
        let code_va = 0x0010_0000u64;
        let stack_va = 0x0011_0000u64;

        // Read initial TLS into x9, update TLS to x10, trap `svc #0`, then second `svc #0`.
        write_region_insns(
            mem.base,
            0,
            &[
                INSN_MRS_X9_TPIDR_EL0,
                INSN_MSR_TPIDR_EL0_X10,
                INSN_SVC0,
                INSN_SVC0,
            ],
        );
        map_backing(
            dyn_plat,
            space,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            dyn_plat,
            space,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");

        let initial_tls = 0x0000_1234_5678_9AB0u64;
        let updated_tls = 0x0000_BEEF_CAFE_0040u64;
        let mut regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        for (i, slot) in regs.pt.x.iter_mut().enumerate() {
            *slot = 0x1000_0000_0000_0000u64 + (i as u64) * 0x0101_0101_0001;
        }
        regs.pt.x[0] = 0x11;
        regs.pt.x[1] = 0x22;
        regs.pt.x[2] = 0x33;
        regs.pt.x[3] = 0x44;
        regs.pt.x[4] = 0x55;
        regs.pt.x[5] = 0x66;
        regs.pt.x[7] = 0x7777_8888_9999_AAAA;
        regs.pt.x[8] = syscall::SYS_WRITE;
        regs.pt.x[10] = updated_tls;
        regs.pt.pstate = pstate::NZCV_MASK & 0x6000_0000; // Z | C flags
        Arm64::set_tls(&mut regs, initial_tls);
        let expected_x = regs.pt.x;

        // Run vCPU from a DIFFERENT OS thread to verify `vcpu_thread_movable == true`.
        let plat_clone = Arc::clone(&plat);
        let regs_after = std::thread::spawn(move || {
            let mut r = regs;
            let exit1 = plat_clone.run(vcpu, space, &mut r).expect("run 1");
            assert_eq!(exit1, Exit::Syscall);
            assert_eq!(Arm64::syscall_nr(&r), syscall::SYS_WRITE);
            assert_eq!(
                Arm64::syscall_args(&r),
                [0x11, 0x22, 0x33, 0x44, 0x55, 0x66]
            );
            assert_eq!(r.orig_x0, 0x11);
            assert_eq!(r.pt.pc, code_va + 12);
            assert_eq!(r.pt.sp, stack_va + PAGE_SIZE);
            assert_eq!(r.pt.pstate & pstate::NZCV_MASK, 0x6000_0000);
            assert_eq!(
                r.pt.x[9], initial_tls,
                "mrs x9, tpidr_el0 must see initial TLS"
            );
            assert_eq!(
                Arm64::tls(&r),
                updated_tls,
                "msr tpidr_el0, x10 must propagate back"
            );
            for i in 0..31usize {
                if i == 9 {
                    continue;
                }
                assert_eq!(
                    r.pt.x[i], expected_x[i],
                    "register x{i} must be preserved verbatim across svc #0"
                );
            }

            // Return 0x100 from syscall 1 and continue to syscall 2 with fresh x7.
            Arm64::set_syscall_ret(&mut r, 0x100);
            r.pt.x[7] = 0xAABB_CCDD_EEFF_0011;
            let exit2 = plat_clone.run(vcpu, space, &mut r).expect("run 2");
            assert_eq!(exit2, Exit::Syscall);
            assert_eq!(r.pt.pc, code_va + 16);
            assert_eq!(r.pt.x[0], 0x100);
            assert_eq!(r.orig_x0, 0x100);
            assert_eq!(r.pt.x[7], 0xAABB_CCDD_EEFF_0011);
            assert_eq!(Arm64::tls(&r), updated_tls);
            r
        })
        .join()
        .expect("worker thread join");

        assert_eq!(regs_after.pt.x[0], 0x100);

        dyn_plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        dyn_plat
            .destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(mem.id).expect("release mem");
    }
}

#[test]
fn systrap_arm64_restart_errnos_arbitrary_64bit_x0_and_concurrent_kick_race() {
    let _fds = fd_shared();
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = Arc::new(
        SeccompTrapPlatform::with_registry(Arc::clone(&registry))
            .expect("create SeccompTrapPlatform"),
    );
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu_a = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu_a");
    let vcpu_b = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu_b");

    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x0018_0000u64;
    let stack_va = 0x0019_0000u64;
    // +0x00: svc #0; nop; svc #0
    write_region_insns(mem.base, 0, &[INSN_SVC0, INSN_NOP, INSN_SVC0]);
    map_backing(
        plat.as_ref(),
        space,
        code_va,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        plat.as_ref(),
        space,
        stack_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    // 1. Exhaustive arm64 restart errno & arbitrary 64-bit x0 preservation checks:
    //    -512..-516 sign-extended, zero-extended, and arbitrary non-zero upper 32 bits
    //    (e.g. guest pointers whose low 32 bits alias -514 or -516 -> USER_NOTIF slow path!).
    let x0_cases: &[(u64, &str)] = &[
        ((-Errno::ERESTARTSYS.raw() as i64) as u64, "-512 sext"),
        (((-Errno::ERESTARTSYS.raw()) as u32) as u64, "-512 zext"),
        (0x1234_5678_FFFF_FE00, "-512 arbitrary hi32"),
        ((-Errno::ERESTARTNOINTR.raw() as i64) as u64, "-513 sext"),
        (((-Errno::ERESTARTNOINTR.raw()) as u32) as u64, "-513 zext"),
        (0x1234_5678_FFFF_FDFF, "-513 arbitrary hi32"),
        (
            (-Errno::ERESTARTNOHAND.raw() as i64) as u64,
            "-514 sext (TRAP|tag)",
        ),
        (
            ((-Errno::ERESTARTNOHAND.raw()) as u32) as u64,
            "-514 zext (TRAP|tag)",
        ),
        (0x0000_7EFD_FFFF_FDFE, "0x0000_7EFD_FFFF_FDFE (USER_NOTIF)"),
        (0x1234_5678_FFFF_FDFE, "0x1234_5678_FFFF_FDFE (USER_NOTIF)"),
        ((-515i64) as u64, "-515 sext"),
        (0x1234_5678_FFFF_FDFD, "-515 arbitrary hi32"),
        (
            (-Errno::ERESTART_RESTARTBLOCK.raw() as i64) as u64,
            "-516 sext (TRAP|tag)",
        ),
        (
            ((-Errno::ERESTART_RESTARTBLOCK.raw()) as u32) as u64,
            "-516 zext (TRAP|tag)",
        ),
        (0x0000_7EFD_FFFF_FDFC, "0x0000_7EFD_FFFF_FDFC (USER_NOTIF)"),
        (0x1234_5678_FFFF_FDFC, "0x1234_5678_FFFF_FDFC (USER_NOTIF)"),
        ((-Errno::EINTR.raw() as i64) as u64, "real -EINTR (-4)"),
    ];

    for &(x0_val, label) in x0_cases {
        let mut regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        regs.pt.x[8] = syscall::SYS_GETPID;
        regs.pt.x[0] = x0_val;
        regs.pt.x[7] = 0x1234_5678_9ABC_DEF0;

        assert_eq!(
            plat.run(vcpu_a, space, &mut regs),
            Ok(Exit::Syscall),
            "case {label}: expected Exit::Syscall"
        );
        assert_eq!(
            regs.pt.pc,
            code_va + 4,
            "case {label}: pc must be svc_pc + 4"
        );
        assert_eq!(
            regs.pt.x[0], x0_val,
            "case {label}: exact 64-bit x0 must be preserved verbatim (got {:#x})",
            regs.pt.x[0]
        );
        assert_eq!(regs.orig_x0, x0_val, "case {label}: orig_x0 mismatch");
        assert_eq!(regs.pt.x[7], 0x1234_5678_9ABC_DEF0);
        assert_eq!(regs.pt.x[8], syscall::SYS_GETPID);

        // Resume into second `svc #0` to verify no stale KICK_SIG or PC corruption.
        regs.pt.x[0] = 0;
        assert_eq!(
            plat.run(vcpu_a, space, &mut regs),
            Ok(Exit::Syscall),
            "case {label}: follow-up svc #0 must succeed with zero stale signals"
        );
        assert_eq!(regs.pt.pc, code_va + 12);
    }

    // 1b. Verify sign- and zero-extended `-514`/`-516` stay on `SECCOMP_RET_TRAP | tag`
    //     and therefore BEAT outer container `SECCOMP_RET_ERRNO` filters even on negative
    //     or unknown syscall numbers (`x8 = -1, -2, 9999`) where Docker's default seccomp
    //     profile returns `SECCOMP_RET_ERRNO | ENOSYS` (`TRAP < ERRNO < USER_NOTIF`)!
    for &nr in &[u64::MAX, u64::MAX - 1, 9999u64] {
        for &(x0_val, label) in &[
            ((-Errno::ERESTARTNOHAND.raw() as i64) as u64, "-514 sext"),
            (((-Errno::ERESTARTNOHAND.raw()) as u32) as u64, "-514 zext"),
            (
                (-Errno::ERESTART_RESTARTBLOCK.raw() as i64) as u64,
                "-516 sext",
            ),
            (
                ((-Errno::ERESTART_RESTARTBLOCK.raw()) as u32) as u64,
                "-516 zext",
            ),
        ] {
            let mut regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
            regs.pt.x[8] = nr;
            regs.pt.x[0] = x0_val;
            regs.pt.x[7] = 0xCAFE_BABE_1122_3344;
            assert_eq!(
                plat.run(vcpu_a, space, &mut regs),
                Ok(Exit::Syscall),
                "nr={nr:#x} {label}: tagged SECCOMP_RET_TRAP must beat outer SECCOMP_RET_ERRNO"
            );
            assert_eq!(regs.pt.pc, code_va + 4, "nr={nr:#x} {label}: pc mismatch");
            assert_eq!(regs.pt.x[0], x0_val, "nr={nr:#x} {label}: x0 mismatch");
            assert_eq!(regs.orig_x0, x0_val, "nr={nr:#x} {label}: orig_x0 mismatch");
            assert_eq!(regs.pt.x[7], 0xCAFE_BABE_1122_3344);
            assert_eq!(regs.pt.x[8], nr);
        }
    }

    // 2. Explicit `prepare_syscall_restart()` round-trip across -512, -514, -516, and arbitrary hi32.
    for x0_val in [
        (-Errno::ERESTARTSYS.raw() as i64) as u64,
        (-Errno::ERESTARTNOHAND.raw() as i64) as u64,
        (-Errno::ERESTART_RESTARTBLOCK.raw() as i64) as u64,
        0x0000_7EFD_FFFF_FDFC,
    ] {
        let mut regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        regs.pt.x[8] = syscall::SYS_GETPID;
        regs.pt.x[0] = x0_val;
        assert_eq!(plat.run(vcpu_a, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.pt.pc, code_va + 4);
        assert_eq!(regs.pt.x[0], x0_val);

        regs.prepare_syscall_restart();
        assert_eq!(regs.pt.pc, code_va);
        assert_eq!(regs.pt.x[0], x0_val);

        assert_eq!(plat.run(vcpu_a, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.pt.pc, code_va + 4);
        assert_eq!(regs.pt.x[0], x0_val);
    }

    // 3. Concurrent `kick()` racing `-516` (`0x1234_5678_FFFF_FDFC`) `SECCOMP_RET_USER_NOTIF`:
    //    Verifies BOTH `Exit::Syscall` (with exact `x0` and `pc == code_va + 4`) and `Exit::Kicked`
    //    (with exact `x0` and `pc == code_va`), ZERO signal leakage to `vcpu_b` on the same space!
    let stop = Arc::new(AtomicBool::new(false));
    let pause = Arc::new(AtomicBool::new(false));
    let bar = Arc::new(Barrier::new(2));
    let kicker = {
        let plat = Arc::clone(&plat);
        let stop = Arc::clone(&stop);
        let pause = Arc::clone(&pause);
        let bar = Arc::clone(&bar);
        std::thread::spawn(move || {
            bar.wait();
            let mut n = 0u32;
            while !stop.load(Ordering::Relaxed) {
                if pause.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                let _ = plat.kick(vcpu_a);
                n = n.wrapping_add(1);
                if n.is_multiple_of(8) {
                    std::thread::sleep(Duration::from_micros(60));
                } else {
                    for _ in 0..256 {
                        core::hint::spin_loop();
                    }
                }
            }
        })
    };

    bar.wait();
    let target_x0 = 0x1234_5678_FFFF_FDFCu64;
    let mut notif_syscalls = 0usize;
    let mut kicked = 0usize;
    let mut kick_streak = 0usize;
    let deadline = Instant::now() + Duration::from_secs(5);
    for iter in 0..1_000 {
        let mut ra = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        ra.pt.x[8] = syscall::SYS_GETPID;
        ra.pt.x[0] = target_x0;
        match plat
            .run(vcpu_a, space, &mut ra)
            .expect("run vcpu_a -516 race")
        {
            Exit::Syscall => {
                assert_eq!(ra.pt.x[0], target_x0, "x0 corrupted during -516 kick race");
                assert_eq!(ra.orig_x0, target_x0);
                assert_eq!(ra.pt.pc, code_va + 4, "pc must be svc_pc + 4 on Syscall");
                notif_syscalls += 1;
                kick_streak = 0;
                pause.store(false, Ordering::Release);
            }
            Exit::Kicked => {
                assert_eq!(
                    ra.pt.x[0], target_x0,
                    "x0 corrupted when kick interrupted -516"
                );
                assert_eq!(ra.pt.pc, code_va, "pc must remain at svc_pc when kicked");
                kicked += 1;
                kick_streak += 1;
                if kick_streak >= 8 {
                    pause.store(true, Ordering::Release);
                }
            }
            other => panic!("unexpected exit during -516 USER_NOTIF kick race: {other:?}"),
        }

        // `vcpu_b` on the SAME space is NEVER kicked; any leaked `KICK_SIG (64)` from
        // `NotifWatcher` + `kick()` racing on `vcpu_a` would fail right here!
        let mut rb = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        rb.pt.x[8] = syscall::SYS_GETPID;
        rb.pt.x[0] = 42;
        assert_eq!(
            plat.run(vcpu_b, space, &mut rb),
            Ok(Exit::Syscall),
            "stale KICK_SIG from -516 race on vcpu_a leaked to vcpu_b!"
        );
        assert_eq!(rb.pt.x[0], 42);

        if iter >= 100 && notif_syscalls >= 20 && kicked >= 10 {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    stop.store(true, Ordering::Relaxed);
    kicker.join().expect("join kicker");
    assert!(
        notif_syscalls > 0,
        "expected USER_NOTIF Syscall exits during -516 kick race"
    );
    assert!(kicked > 0, "expected Kicked exits during -516 kick race");

    plat.destroy_vcpu(vcpu_a).expect("destroy vcpu_a");
    plat.destroy_vcpu(vcpu_b).expect("destroy vcpu_b");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_arm64_fp_state_roundtrip_and_lazy_preservation() {
    let _fds = fd_shared();
    for config in [
        SeccompTrapConfig::default(),
        SeccompTrapConfig::pure_futex(),
    ] {
        let host = LinuxHost::new();
        let plat = SeccompTrapPlatform::with_config(config).expect("create SeccompTrapPlatform");
        let space = plat.new_address_space().expect("new_address_space");
        let vcpu = plat
            .new_vcpu(&VcpuConfig::default())
            .expect("new_vcpu default");

        // Reject undersized FP buffers.
        let mut small = [0u8; 64];
        assert_eq!(
            plat.get_fp_state(vcpu, &mut small),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            plat.set_fp_state(vcpu, &small),
            Err(PlatformError::InvalidArgument)
        );

        let mem = host
            .alloc_backing(2 * PAGE_SIZE as usize)
            .expect("alloc_backing");
        let code_va = 0x0020_0000u64;
        let stack_va = 0x0021_0000u64;

        write_region_insns(mem.base, 0, &PAYLOAD_NEON_LOOP);
        map_backing(
            &plat,
            space,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            &plat,
            space,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");

        let mut init_fp = FpState::default();
        for (i, slot) in init_fp.vregs.iter_mut().enumerate() {
            *slot = [
                0x0100_0000_0000_0001u64.wrapping_mul((i + 1) as u64),
                0x0200_0000_0000_0003u64.wrapping_mul((i + 1) as u64),
            ];
        }
        init_fp.vregs[0] = [10, 20];
        init_fp.vregs[1] = [30, 40];
        init_fp.vregs[4] = [1.5f64.to_bits(), (-2.25f64).to_bits()];
        init_fp.vregs[5] = [2.25f64.to_bits(), 5.5f64.to_bits()];
        init_fp.fpsr = 0x0800_0010; // QC + IDC sticky bits
        init_fp.fpcr = 0x01C0_0000; // FZ=1, RMode=RZ

        plat.set_fp_state(vcpu, &init_fp.to_le_bytes())
            .expect("set_fp_state");

        let mut regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);

        // Run 1: loads FP into stub signal frame, executes NEON ops, traps.
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        let mut out1 = [0u8; FpState::SIZE];
        plat.get_fp_state(vcpu, &mut out1).expect("get_fp_state 1");
        let fp1 = FpState::from_le_bytes(&out1);
        assert_eq!(fp1.vregs[0], [40, 60]);
        assert_eq!(fp1.vregs[2], [70, 100]);
        assert_eq!(fp1.vregs[3], [3.75f64.to_bits(), 3.25f64.to_bits()]);
        for i in [1usize, 4, 5].into_iter().chain(6..32) {
            assert_eq!(fp1.vregs[i], init_fp.vregs[i], "v{i} mismatch");
        }
        assert_eq!(fp1.fpsr, init_fp.fpsr);
        assert_eq!(fp1.fpcr, init_fp.fpcr);
        assert_eq!(fp1._reserved, [0, 0]);

        // Run 2 WITHOUT calling set_fp_state: verifies lazy FP state stays intact across hot run()!
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        let mut out2 = [0u8; FpState::SIZE];
        plat.get_fp_state(vcpu, &mut out2).expect("get_fp_state 2");
        let fp2 = FpState::from_le_bytes(&out2);
        assert_eq!(fp2.vregs[0], [70, 100]);
        assert_eq!(fp2.vregs[2], [100, 140]);
        assert_eq!(fp2.vregs[31], init_fp.vregs[31]);

        // Run 3: mutate FP state while paused via set_fp_state.
        let mut updated_fp = fp2;
        updated_fp.vregs[0] = [1000, 2000];
        plat.set_fp_state(vcpu, &updated_fp.to_le_bytes())
            .expect("set_fp_state 3");
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        let mut out3 = [0u8; FpState::SIZE];
        plat.get_fp_state(vcpu, &mut out3).expect("get_fp_state 3");
        let fp3 = FpState::from_le_bytes(&out3);
        assert_eq!(fp3.vregs[0], [1030, 2040]);

        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(mem.id).expect("release mem");
    }
}

#[test]
fn systrap_arm64_precise_esr_fault_access_signals_and_pstate_validation() {
    let _fds = fd_shared();
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("create SeccompTrapPlatform"));
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let mem = host
        .alloc_backing(4 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x0030_0000u64;
    let ro_data_va = 0x0031_0000u64;
    let none_data_va = 0x0032_0000u64;
    let stack_va = 0x0033_0000u64;
    let bus_va = 0x0034_0000u64;

    // +0x00: ldr x1, [x0]     (READ fault)
    // +0x04: str x1, [x0]     (WRITE fault)
    // +0x08: br  x0           (EXEC fault)
    // +0x0c: udf #0           (SIGILL)
    // +0x10: brk #0           (SIGTRAP)
    // +0x14: b .              (loop for SIGFPE / non-seccomp SIGSYS delivery)
    // +0x18: mov x8, #172; svc #0 (liveness probe)
    write_region_insns(
        mem.base,
        0,
        &[
            INSN_LDR_X1_X0,
            INSN_STR_X1_X0,
            INSN_BR_X0,
            INSN_UDF0,
            INSN_BRK0,
            INSN_B_SELF,
            INSN_MOV_X8_GETPID,
            INSN_SVC0,
        ],
    );
    write_region_insns(mem.base, PAGE_SIZE as usize, &[INSN_NOP, INSN_SVC0]);

    map_backing(
        plat.as_ref(),
        space,
        code_va,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        plat.as_ref(),
        space,
        ro_data_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ,
    )
    .expect("map ro_data");
    map_backing(
        plat.as_ref(),
        space,
        none_data_va,
        mem.id,
        2 * PAGE_SIZE,
        PAGE_SIZE,
        Prot::NONE,
    )
    .expect("map none_data");
    map_backing(
        plat.as_ref(),
        space,
        stack_va,
        mem.id,
        3 * PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    // 1. Unmapped READ and PROT_NONE READ -> Access::READ
    for target in [0x0040_0128u64, none_data_va + 0x20] {
        let mut regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        regs.pt.x[0] = target;
        assert_eq!(
            plat.run(vcpu, space, &mut regs),
            Ok(Exit::Fault {
                addr: target,
                access: Access::READ,
            })
        );
        assert_eq!(regs.pt.pc, code_va);
    }

    // 2. Write to PROT_READ page -> Access::WRITE
    let mut regs = Arm64::init_user_regs(code_va + 4, stack_va + PAGE_SIZE);
    regs.pt.x[0] = ro_data_va + 0x40;
    regs.pt.x[1] = 0x1234;
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: ro_data_va + 0x40,
            access: Access::WRITE,
        })
    );
    assert_eq!(regs.pt.pc, code_va + 4);

    // 3. Branch to non-executable PROT_READ page -> Access::EXEC
    regs = Arm64::init_user_regs(code_va + 8, stack_va + PAGE_SIZE);
    regs.pt.x[0] = ro_data_va;
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: ro_data_va,
            access: Access::EXEC,
        })
    );
    assert_eq!(regs.pt.pc, ro_data_va);

    // 4. `udf #0` -> Exit::Signal(SIGILL)
    regs = Arm64::init_user_regs(code_va + 12, stack_va + PAGE_SIZE);
    match plat.run(vcpu, space, &mut regs).expect("run udf") {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGILL);
            assert!(info.code > 0);
            assert_eq!(info.addr, code_va + 12);
        }
        other => panic!("expected Exit::Signal(SIGILL), got {other:?}"),
    }

    // 5. `brk #0` -> Exit::Signal(SIGTRAP)
    regs = Arm64::init_user_regs(code_va + 16, stack_va + PAGE_SIZE);
    match plat.run(vcpu, space, &mut regs).expect("run brk") {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGTRAP);
            assert!(info.code > 0);
            assert_eq!(info.addr, code_va + 16);
        }
        other => panic!("expected Exit::Signal(SIGTRAP), got {other:?}"),
    }

    // 6. `SIGBUS`: (a) access truncated file-backed page, (b) unaligned PC alignment fault.
    let tmp = TempDir::new("sigbus");
    let bus_path = tmp.0.join("trunc.bin");
    fs::write(&bus_path, vec![0xABu8; PAGE_SIZE as usize]).expect("write trunc.bin");
    let bus_src = host
        .register_readonly_file(File::open(&bus_path).expect("open trunc.bin"))
        .expect("register trunc.bin");
    let bus_reg = host
        .map_readonly_private(bus_src, 0, PAGE_SIZE as usize)
        .expect("map trunc.bin");
    map_backing(
        plat.as_ref(),
        space,
        bus_va,
        bus_reg.id,
        0,
        PAGE_SIZE,
        Prot::READ,
    )
    .expect("map bus_va");
    OpenOptions::new()
        .write(true)
        .open(&bus_path)
        .expect("reopen rw")
        .set_len(0)
        .expect("truncate to 0");
    regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    regs.pt.x[0] = bus_va;
    match plat.run(vcpu, space, &mut regs) {
        Ok(Exit::Signal(info)) => {
            assert_eq!(info.signo, SIGBUS);
            assert_eq!(info.addr, bus_va);
        }
        other => panic!("expected Exit::Signal(SIGBUS) on truncated file, got {other:?}"),
    }
    regs = Arm64::init_user_regs(code_va + 2, stack_va + PAGE_SIZE);
    match plat.run(vcpu, space, &mut regs) {
        Ok(Exit::Signal(info)) => {
            assert_eq!(info.signo, SIGBUS);
            assert_eq!(info.addr, code_va + 2);
        }
        other => panic!("expected Exit::Signal(SIGBUS) on unaligned PC, got {other:?}"),
    }

    // 7. `SIGFPE`, non-seccomp `SIGSYS` (`si_code != SYS_SECCOMP` -> Exit::Signal(SIGSYS),
    //    NEVER misclassified as Exit::Syscall!), and user-sent `SIGSEGV` (`si_code <= 0`,
    //    `esr == 0` -> Exit::Signal(SIGSEGV), NOT Exit::Fault!).
    let vcpu_pid = plat.debug_vcpu_slot(space, vcpu).expect("vcpu slot").tid;
    for target_sig in [SIGFPE, SIGSYS, SIGSEGV] {
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(8));
            // SAFETY: `vcpu_pid` is the live vCPU process of our child stub.
            assert_eq!(unsafe { kill(vcpu_pid, target_sig) }, 0);
        });
        regs = Arm64::init_user_regs(code_va + 20, stack_va + PAGE_SIZE);
        let exit = plat.run(vcpu, space, &mut regs).expect("run signal test");
        sender.join().expect("join sender");
        match exit {
            Exit::Signal(info) => {
                assert_eq!(info.signo, target_sig);
            }
            other => panic!("expected Exit::Signal({target_sig}), got {other:?}"),
        }
    }

    // 8. Invalid `PSTATE` returns `Err(InvalidArgument)` WITHOUT killing the stub!
    for bad_pstate in [
        0x5u64,             // EL1h mode
        pstate::MODE32_BIT, // AArch32
        pstate::I_BIT,      // IRQ mask
        pstate::SS_BIT,     // Privileged software step
        1u64 << 40,         // RES0 bit
    ] {
        regs = Arm64::init_user_regs(code_va + 24, stack_va + PAGE_SIZE);
        regs.pt.pstate = bad_pstate;
        assert_eq!(
            plat.run(vcpu, space, &mut regs),
            Err(PlatformError::InvalidArgument),
            "forbidden PSTATE {bad_pstate:#x} must return InvalidArgument"
        );
    }

    // 9. PCs inside `stub_reserved` (untagged and TBI0-tagged) return `Access::EXEC` without entering stub!
    for bad_pc in [
        ARM64_LAYOUT.stub_reserved.start + 0x1000,
        (ARM64_LAYOUT.stub_reserved.start + 0x1000) | (0x01u64 << 56),
    ] {
        regs = Arm64::init_user_regs(bad_pc, stack_va + PAGE_SIZE);
        assert_eq!(
            plat.run(vcpu, space, &mut regs),
            Ok(Exit::Fault {
                addr: bad_pc,
                access: Access::EXEC,
            })
        );
    }

    // Confirm the stub is STILL alive and healthy after all invalid-pstate & bad-PC checks!
    regs = Arm64::init_user_regs(code_va + 24, stack_va + PAGE_SIZE);
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(Arm64::syscall_nr(&regs), syscall::SYS_GETPID);

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(bus_reg.id).expect("release bus_reg");
    host.unregister_source(bus_src).expect("unregister bus_src");
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_arm64_map_protect_unmap_and_readonly_file_offset() {
    let _fds = fd_shared();
    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::new().expect("create SeccompTrapPlatform");
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let mem = host
        .alloc_backing(3 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x0050_0000u64;
    let data_va = 0x0051_0000u64;
    let stack_va = 0x0052_0000u64;

    // +0x00: str x1, [x0]; svc #0
    // +0x08: ldr x1, [x0]; svc #0
    write_region_insns(
        mem.base,
        0,
        &[INSN_STR_X1_X0, INSN_SVC0, INSN_LDR_X1_X0, INSN_SVC0],
    );

    map_backing(
        &plat,
        space,
        code_va,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        &plat,
        space,
        data_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map data RW");
    map_backing(
        &plat,
        space,
        stack_va,
        mem.id,
        2 * PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    // 1. Guest write visible in shared memfd.
    let sentinel = 0xDEAD_BEEF_CAFE_BABEu64;
    let mut regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    regs.pt.x[0] = data_va + 0x80;
    regs.pt.x[1] = sentinel;
    regs.pt.x[8] = syscall::SYS_GETPID;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(
        read_region_u64(mem.base, PAGE_SIZE as usize + 0x80),
        sentinel
    );

    // 2. Synchronous protect -> READ; next write faults Access::WRITE, read succeeds.
    plat.protect(space, GuestRange::new(data_va, PAGE_SIZE), Prot::READ)
        .expect("protect READ");
    regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    regs.pt.x[0] = data_va + 0x80;
    regs.pt.x[1] = 0x9999;
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: data_va + 0x80,
            access: Access::WRITE,
        })
    );
    assert_eq!(
        read_region_u64(mem.base, PAGE_SIZE as usize + 0x80),
        sentinel
    );

    regs = Arm64::init_user_regs(code_va + 8, stack_va + PAGE_SIZE);
    regs.pt.x[0] = data_va + 0x80;
    regs.pt.x[8] = syscall::SYS_GETPID;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.pt.x[1], sentinel);

    // 3. Synchronous unmap -> next read faults Access::READ.
    plat.unmap(space, GuestRange::new(data_va, PAGE_SIZE))
        .expect("unmap data");
    regs = Arm64::init_user_regs(code_va + 8, stack_va + PAGE_SIZE);
    regs.pt.x[0] = data_va + 0x80;
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: data_va + 0x80,
            access: Access::READ,
        })
    );

    // 4. `PrivateFile` with non-zero `fd_offset + run.offset` + `MAP_PRIVATE` CoW protection.
    let tmp = TempDir::new("ro-file");
    let file_path = tmp.0.join("ro.bin");
    let file_magic = 0x1122_3344_5566_7788u64;
    {
        let mut f = File::create(&file_path).expect("create ro file");
        let mut buf = vec![0u8; 3 * PAGE_SIZE as usize];
        buf[2 * PAGE_SIZE as usize..2 * PAGE_SIZE as usize + 8]
            .copy_from_slice(&file_magic.to_le_bytes());
        f.write_all(&buf).expect("write ro file");
        f.sync_all().expect("sync ro file");
    }
    let src_id = host
        .register_readonly_file(File::open(&file_path).expect("open ro"))
        .expect("register_readonly_file");
    let ro_reg = host
        .map_readonly_private(src_id, PAGE_SIZE, 2 * PAGE_SIZE as usize)
        .expect("map_readonly_private");

    map_backing(
        &plat,
        space,
        data_va,
        ro_reg.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ,
    )
    .expect("map ro private");
    regs = Arm64::init_user_regs(code_va + 8, stack_va + PAGE_SIZE);
    regs.pt.x[0] = data_va;
    regs.pt.x[8] = syscall::SYS_GETPID;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.pt.x[1], file_magic);

    map_backing(
        &plat,
        space,
        data_va,
        ro_reg.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map PrivateFile RW CoW");
    regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    regs.pt.x[0] = data_va;
    regs.pt.x[1] = 0x9999_8888_7777_6666u64;
    regs.pt.x[8] = syscall::SYS_GETPID;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    let on_disk = fs::read(&file_path).expect("read back ro.bin");
    assert_eq!(
        u64::from_le_bytes(
            on_disk[2 * PAGE_SIZE as usize..2 * PAGE_SIZE as usize + 8]
                .try_into()
                .unwrap()
        ),
        file_magic,
        "MAP_PRIVATE CoW write must never modify source file on disk"
    );

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(ro_reg.id).expect("release ro_reg");
    host.unregister_source(src_id).expect("unregister source");
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_arm64_rule_h2_layout_sigreturn_trampoline_and_k5_vdso() {
    let _fds = fd_shared();
    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::new().expect("create SeccompTrapPlatform");
    assert_eq!(plat.layout(), ARM64_LAYOUT);

    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let shareable = host
        .alloc_backing(4 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let private = host
        .alloc_region(PAGE_SIZE as usize)
        .expect("alloc_region private");

    // 1. Reject private anonymous Host::alloc_region backing.
    assert_eq!(
        map_backing(
            &plat,
            space,
            0x0010_0000,
            private.id,
            0,
            PAGE_SIZE,
            Prot::READ
        ),
        Err(PlatformError::InvalidArgument)
    );

    // 2. Reject an unregistered device id.
    assert_eq!(
        plat.map(
            space,
            GuestRange::new(0x0010_0000, PAGE_SIZE),
            MapSource::Device(DeviceRange {
                device_id: 0,
                offset: 0,
                len: PAGE_SIZE,
                cache_mode: CacheMode::Uncached,
            }),
            Prot::READ,
        ),
        Err(PlatformError::InvalidArgument)
    );

    // 3. Reject Rule H2 reserved holes (low_reserved, vdso guard Page 1, stub_reserved, unaligned).
    for bad_addr in [
        0x0u64,
        0x1000,
        ARM64_LAYOUT.low_reserved.end - PAGE_SIZE,
        ARM64_LAYOUT.sigreturn_trampoline_page + PAGE_SIZE, // Page 1 guard
        ARM64_LAYOUT.stub_reserved.start,
        0x0000_7F70_0000_0000,
        ARM64_LAYOUT.stub_reserved.end - PAGE_SIZE,
        0x0010_0123, // unaligned
    ] {
        assert_eq!(
            map_backing(
                &plat,
                space,
                bad_addr,
                shareable.id,
                0,
                PAGE_SIZE,
                Prot::READ
            ),
            Err(PlatformError::InvalidAddress),
            "expected InvalidAddress for bad_addr={bad_addr:#x}"
        );
    }

    // 4. Permit exact sigreturn_trampoline_page mapped RX and execute SIGRETURN_TRAMPOLINE.
    write_region_bytes(shareable.base, 0, SIGRETURN_TRAMPOLINE);
    map_backing(
        &plat,
        space,
        ARM64_LAYOUT.sigreturn_trampoline_page,
        shareable.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map sigreturn_trampoline_page");

    let stack_va = 0x0070_0000u64;
    let vdso_code_va = 0x0071_0000u64;
    let vdso_data_va = 0x0072_0000u64;
    write_region_insns(
        shareable.base,
        2 * PAGE_SIZE as usize,
        &PAYLOAD_VDSO_MONO_LOOP,
    );
    write_region_insns(
        shareable.base,
        2 * PAGE_SIZE as usize + 0x100,
        &[INSN_STR_X1_X0, INSN_SVC0],
    );
    map_backing(
        &plat,
        space,
        stack_va,
        shareable.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");
    map_backing(
        &plat,
        space,
        vdso_code_va,
        shareable.id,
        2 * PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map vdso harness code");
    map_backing(
        &plat,
        space,
        vdso_data_va,
        shareable.id,
        3 * PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map vdso output data");

    let mut regs =
        Arm64::init_user_regs(ARM64_LAYOUT.sigreturn_trampoline_addr, stack_va + PAGE_SIZE);
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(Arm64::syscall_nr(&regs), syscall::SYS_RT_SIGRETURN);
    assert_eq!(
        regs.pt.pc,
        ARM64_LAYOUT.sigreturn_trampoline_addr + SIGRETURN_TRAMPOLINE.len() as u64
    );

    // 5. K5 live `install_arm64_vdso`: execute 1,000 zero-trap `CLOCK_MONOTONIC` calls in ONE run!
    // SAFETY: `host` outlives `vdso`, and we uninstall cleanly before releasing regions.
    let vdso = unsafe { install_arm64_vdso(&host, &plat, space) }.expect("install_arm64_vdso");
    assert_eq!(vdso.vvar_guest_addr(), ARM64_VVAR_PAGE);
    assert_eq!(vdso.vdso_guest_addr(), ARM64_VDSO_PAGE);

    // Verify guest write to RO `vvar` faults with exact `Access::WRITE`!
    let mut ro_regs = Arm64::init_user_regs(vdso_code_va + 0x100, stack_va + PAGE_SIZE);
    ro_regs.pt.x[0] = ARM64_VVAR_PAGE;
    ro_regs.pt.x[1] = 0xDEAD_BEEF;
    assert_eq!(
        plat.run(vcpu, space, &mut ro_regs),
        Ok(Exit::Fault {
            addr: ARM64_VVAR_PAGE,
            access: Access::WRITE,
        })
    );

    let img = build_arm64_vdso_image();
    let gettime_addr =
        vdso.vdso_guest_addr() + lookup_vdso_symbol(&img, SYM_CLOCK_GETTIME).expect("gettime sym");
    let host_before = host.monotonic_nanos();
    let mut vregs = Arm64::init_user_regs(vdso_code_va, stack_va + PAGE_SIZE);
    vregs.pt.x[19] = gettime_addr;
    vregs.pt.x[20] = vdso_data_va;
    vregs.pt.x[21] = 1_000;
    vregs.pt.x[22] = 0;
    vregs.pt.x[23] = 0;
    vregs.pt.x[24] = 1_000_000_000;
    assert_eq!(plat.run(vcpu, space, &mut vregs), Ok(Exit::Syscall));
    let host_after = host.monotonic_nanos();

    assert_eq!(Arm64::syscall_nr(&vregs), syscall::SYS_GETPID);
    assert_eq!(
        vregs.pt.x[21], 0,
        "all 1,000 vDSO iterations must complete in 1 run"
    );
    assert_eq!(
        vregs.pt.x[23], 0,
        "zero vDSO errors or backward jumps allowed"
    );
    // SAFETY: `vdso_data_va` is backed by page 3 of `shareable`.
    let ts =
        unsafe { ((shareable.base + 3 * PAGE_SIZE as usize) as *const Timespec).read_volatile() };
    assert!(ts.is_valid(), "invalid timespec: {ts:?}");
    let guest_ns = (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64);
    assert_eq!(guest_ns, vregs.pt.x[22]);
    assert!(
        guest_ns >= host_before.saturating_sub(20_000_000)
            && guest_ns <= host_after.saturating_add(20_000_000),
        "guest vDSO monotonic time {guest_ns} outside host window [{host_before}, {host_after}]"
    );

    vdso.uninstall(&host, &plat, space).expect("uninstall vdso");
    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(private.id).expect("release private");
    host.release_region(shareable.id)
        .expect("release shareable");
}

#[test]
fn systrap_arm64_kick_prelatched_double_inflight_and_delivery_order_race() {
    let _fds = fd_shared();
    // Part 1: Pre-latched, coalesced double kick, and in-flight cross-thread kick in BOTH modes.
    for config in [
        SeccompTrapConfig::default(),
        SeccompTrapConfig::pure_futex(),
    ] {
        let host = LinuxHost::new();
        let plat =
            Arc::new(SeccompTrapPlatform::with_config(config).expect("create SeccompTrapPlatform"));
        let space = plat.new_address_space().expect("new_address_space");
        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

        let mem = host
            .alloc_backing(2 * PAGE_SIZE as usize)
            .expect("alloc_backing");
        let code_va = 0x0060_0000u64;
        let stack_va = 0x0061_0000u64;

        // +0x00: mov x8, #172; svc #0
        // +0x08: add x0, x0, #1; b -4 (progress spin loop)
        // +0x10: mov x8, #172; svc #0
        write_region_insns(
            mem.base,
            0,
            &[
                INSN_MOV_X8_GETPID,
                INSN_SVC0,
                INSN_ADD_X0_1,
                INSN_B_BACK1,
                INSN_MOV_X8_GETPID,
                INSN_SVC0,
            ],
        );
        map_backing(
            plat.as_ref(),
            space,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            plat.as_ref(),
            space,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");

        // Pre-latched + coalesced double kick -> exactly one Exit::Kicked, PC unchanged.
        let mut regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        plat.kick(vcpu).expect("pre-kick 1");
        plat.kick(vcpu).expect("pre-kick 2");
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Kicked));
        assert_eq!(regs.pt.pc, code_va);

        // First syscall enters loop at code_va + 8.
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.pt.pc, code_va + 8);

        // In-flight cross-thread kick interrupting `add x0, x0, #1; b -4`.
        regs.pt.x[0] = 0;
        let plat_kicker = Arc::clone(&plat);
        let kicker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            plat_kicker.kick(vcpu).expect("in-flight kick");
        });
        let start = Instant::now();
        let exit = plat.run(vcpu, space, &mut regs).expect("run spin loop");
        let elapsed = start.elapsed();
        kicker.join().expect("kicker join");

        assert_eq!(exit, Exit::Kicked);
        assert!(regs.pt.pc == code_va + 8 || regs.pt.pc == code_va + 12);
        assert!(
            regs.pt.x[0] > 0,
            "guest loop must have made progress before kick"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "kick took too long: {elapsed:?}"
        );

        // Follow-up run past loop traps cleanly with zero stale KICK_SIG.
        regs.pt.pc = code_va + 16;
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(Arm64::syscall_nr(&regs), syscall::SYS_GETPID);

        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(mem.id).expect("release mem");
    }

    // Part 2: Delivery-order race against SIGSEGV AND SIGSYS + multi-RT-kick draining!
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = Arc::new(
        SeccompTrapPlatform::with_registry(Arc::clone(&registry))
            .expect("create SeccompTrapPlatform"),
    );
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu_a = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu_a");
    let vcpu_b = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu_b");

    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x00ca_0000u64;
    let stack_va = 0x00cb_0000u64;
    let unmapped_va = 0x00cc_0000u64;

    // +0x00: fault after short loop (`str w1, [x0]` at +0x0c)
    // +0x40: pure `mov x8, #172; svc #0`
    write_region_insns(mem.base, 0x00, &PAYLOAD_FAULT_AFTER_LOOP);
    write_region_insns(mem.base, 0x40, &[INSN_MOV_X8_GETPID, INSN_SVC0]);
    map_backing(
        plat.as_ref(),
        space,
        code_va,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        plat.as_ref(),
        space,
        stack_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    // 2a. Hammer `kick(vcpu_a)` while `vcpu_a` alternates between SIGSEGV and SIGSYS,
    //     and `vcpu_b` runs clean syscalls on the SAME space (proving zero phantom traps,
    //     zero PC teleportation, and zero leaked KICK_SIG to `vcpu_b`!).
    let stop = Arc::new(AtomicBool::new(false));
    let pause = Arc::new(AtomicBool::new(false));
    let bar = Arc::new(Barrier::new(2));
    let kicker = {
        let plat = Arc::clone(&plat);
        let stop = Arc::clone(&stop);
        let pause = Arc::clone(&pause);
        let bar = Arc::clone(&bar);
        std::thread::spawn(move || {
            bar.wait();
            let mut n = 0u32;
            while !stop.load(Ordering::Relaxed) {
                if pause.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                let _ = plat.kick(vcpu_a);
                n = n.wrapping_add(1);
                if n.is_multiple_of(8) {
                    std::thread::sleep(Duration::from_micros(50));
                } else {
                    for _ in 0..256 {
                        core::hint::spin_loop();
                    }
                }
            }
        })
    };

    bar.wait();
    let mut fault_count = 0usize;
    let mut sys_count = 0usize;
    let mut kick_count = 0usize;
    let mut kick_streak = 0usize;
    let deadline = Instant::now() + Duration::from_secs(5);
    for iter in 0..2_000 {
        let do_fault = iter % 2 == 0;
        let entry = if do_fault { code_va } else { code_va + 0x40 };
        let mut ra = Arm64::init_user_regs(entry, stack_va + PAGE_SIZE);
        ra.pt.x[0] = unmapped_va;
        ra.pt.x[1] = 1;
        match plat.run(vcpu_a, space, &mut ra).expect("run vcpu_a") {
            Exit::Fault { addr, access } => {
                assert!(do_fault, "phantom fault on syscall-only path!");
                assert_eq!(addr, unmapped_va);
                assert_eq!(access, Access::WRITE);
                assert_eq!(ra.pt.pc, code_va + 0x0c);
                fault_count += 1;
                kick_streak = 0;
                pause.store(false, Ordering::Release);
            }
            Exit::Syscall => {
                assert!(!do_fault, "phantom syscall on fault path!");
                assert_eq!(ra.pt.pc, code_va + 0x48);
                assert_eq!(Arm64::syscall_nr(&ra), syscall::SYS_GETPID);
                sys_count += 1;
                kick_streak = 0;
                pause.store(false, Ordering::Release);
            }
            Exit::Kicked => {
                if do_fault {
                    assert!(
                        ra.pt.pc >= code_va && ra.pt.pc <= code_va + 0x0c,
                        "PC teleported on kick during fault loop: {:#x}",
                        ra.pt.pc
                    );
                } else {
                    assert!(
                        ra.pt.pc == code_va + 0x40 || ra.pt.pc == code_va + 0x44,
                        "PC teleported on kick during syscall: {:#x}",
                        ra.pt.pc
                    );
                }
                kick_count += 1;
                kick_streak += 1;
                if kick_streak >= 8 {
                    pause.store(true, Ordering::Release);
                }
            }
            other => panic!("unexpected exit for vcpu_a under concurrent kick: {other:?}"),
        }

        let mut rb = Arm64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
        assert_eq!(
            plat.run(vcpu_b, space, &mut rb),
            Ok(Exit::Syscall),
            "stale KICK_SIG from vcpu_a must NEVER leak to vcpu_b on the same space"
        );
        assert_eq!(Arm64::syscall_nr(&rb), syscall::SYS_GETPID);

        if iter >= 200 && fault_count >= 15 && sys_count >= 15 && kick_count >= 10 {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    stop.store(true, Ordering::Relaxed);
    kicker.join().expect("join kicker");
    assert!(fault_count > 0 && sys_count > 0 && kick_count > 0);

    // 2b. Verify Linux queues 3 external SIGRTMAX (64) without coalescing, and multi-RT drain!
    let mut drain_r = Arm64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
    let _ = plat.run(vcpu_a, space, &mut drain_r);
    let vcpu_pid = plat
        .debug_vcpu_slot(space, vcpu_a)
        .expect("vcpu_a slot")
        .tid;

    // SAFETY: `vcpu_pid` is the live vCPU process of our stub; signal 64 is `KICK_SIG`.
    unsafe {
        assert_eq!(kill(vcpu_pid, 64), 0);
        assert_eq!(kill(vcpu_pid, 64), 0);
        assert_eq!(kill(vcpu_pid, 64), 0);
    }
    let mut external_kicks = 0usize;
    for _ in 0..10 {
        let mut r = Arm64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
        match plat.run(vcpu_a, space, &mut r).expect("run vcpu_a") {
            Exit::Kicked => external_kicks += 1,
            Exit::Syscall => break,
            other => panic!("unexpected exit draining injected RT signals: {other:?}"),
        }
    }
    assert_eq!(
        external_kicks, 3,
        "Linux must queue all 3 injected SIGRTMAX (64) signals"
    );

    plat.destroy_vcpu(vcpu_a).expect("destroy vcpu_a");
    plat.destroy_vcpu(vcpu_b).expect("destroy vcpu_b");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_arm64_multi_vcpu_fp_migration_and_kick_under_contention() {
    let _fds = fd_shared();
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("create SeccompTrapPlatform"));

    let space_a = plat.new_address_space().expect("space_a");
    let space_b = plat.new_address_space().expect("space_b");
    let vcpu1 = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu1");
    let vcpu2 = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu2");

    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x00a0_0000u64;
    let stack_va = 0x00a1_0000u64;

    write_region_insns(mem.base, 0x00, &PAYLOAD_NEON_LOOP);
    write_region_insns(mem.base, 0x40, &PAYLOAD_BUSY_LOOP);

    for sp in [space_a, space_b] {
        map_backing(
            plat.as_ref(),
            sp,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            plat.as_ref(),
            sp,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");
    }

    // --- Part A: Concurrent A<->B space migration + multi-vCPU NEON FP isolation (B6) ---
    let mut fp1 = FpState::default();
    fp1.vregs[0] = [0x1000, 0x2000];
    fp1.vregs[1] = [1, 2];
    fp1.vregs[29] = [0xAAAA_1111_2222_3333, 0xBBBB_4444_5555_6666];
    plat.set_fp_state(vcpu1, &fp1.to_le_bytes())
        .expect("set fp1");

    let mut fp2 = FpState::default();
    fp2.vregs[0] = [0x9000, 0xA000];
    fp2.vregs[1] = [10, 20];
    fp2.vregs[29] = [0xCCCC_7777_8888_9999, 0xDDDD_0000_1111_2222];
    plat.set_fp_state(vcpu2, &fp2.to_le_bytes())
        .expect("set fp2");

    let mut regs1 = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    let mut regs2 = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    assert_eq!(plat.run(vcpu1, space_a, &mut regs1), Ok(Exit::Syscall));
    assert_eq!(plat.run(vcpu2, space_b, &mut regs2), Ok(Exit::Syscall));

    const ROUNDS: u64 = 10;
    let barrier = Arc::new(Barrier::new(2));
    let plat1 = Arc::clone(&plat);
    let b1 = Arc::clone(&barrier);
    let t1 = std::thread::spawn(move || {
        let mut r = regs1;
        for round in 0..ROUNDS {
            let target = if round % 2 == 0 { space_b } else { space_a };
            b1.wait();
            assert_eq!(plat1.run(vcpu1, target, &mut r), Ok(Exit::Syscall));
        }
    });
    let plat2 = Arc::clone(&plat);
    let b2 = Arc::clone(&barrier);
    let t2 = std::thread::spawn(move || {
        let mut r = regs2;
        for round in 0..ROUNDS {
            let target = if round % 2 == 0 { space_a } else { space_b };
            b2.wait();
            assert_eq!(plat2.run(vcpu2, target, &mut r), Ok(Exit::Syscall));
        }
    });
    t1.join().expect("migrator 1 join (no AB-BA deadlock)");
    t2.join().expect("migrator 2 join (no AB-BA deadlock)");

    let mut out1 = [0u8; FpState::SIZE];
    let mut out2 = [0u8; FpState::SIZE];
    plat.get_fp_state(vcpu1, &mut out1).expect("get fp1");
    plat.get_fp_state(vcpu2, &mut out2).expect("get fp2");
    let final1 = FpState::from_le_bytes(&out1);
    let final2 = FpState::from_le_bytes(&out2);
    let total_steps = 1 + ROUNDS;
    assert_eq!(
        final1.vregs[0],
        [0x1000 + total_steps, 0x2000 + 2 * total_steps]
    );
    assert_eq!(final1.vregs[29], fp1.vregs[29]);
    assert_eq!(
        final2.vregs[0],
        [0x9000 + 10 * total_steps, 0xA000 + 20 * total_steps]
    );
    assert_eq!(final2.vregs[29], fp2.vregs[29]);

    // --- Part B: kick(vcpu2) under `rpc_lock` contention (M1) ---
    let v1_started = Arc::new(AtomicBool::new(false));
    let v2_entered = Arc::new(AtomicBool::new(false));

    let plat_v1 = Arc::clone(&plat);
    let v1_flag = Arc::clone(&v1_started);
    let h1 = std::thread::spawn(move || {
        let mut r = Arm64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
        r.pt.x[0] = 80_000_000; // ~25-60ms bounded busy loop
        v1_flag.store(true, Ordering::Release);
        plat_v1.run(vcpu1, space_a, &mut r)
    });

    while !v1_started.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    std::thread::sleep(Duration::from_millis(5));

    let plat_v2 = Arc::clone(&plat);
    let v2_flag = Arc::clone(&v2_entered);
    let h2 = std::thread::spawn(move || {
        let mut r = Arm64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
        r.pt.x[0] = u64::MAX; // would run effectively forever if kick were lost!
        v2_flag.store(true, Ordering::Release);
        plat_v2.run(vcpu2, space_a, &mut r)
    });

    while !v2_entered.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    std::thread::sleep(Duration::from_millis(5));
    plat.kick(vcpu2).expect("kick contended vcpu2");

    let exit_v1 = h1.join().expect("v1 thread join");
    let exit_v2 = h2.join().expect("v2 thread join");
    assert_eq!(
        exit_v1,
        Ok(Exit::Syscall),
        "kick(vcpu2) while vcpu2 contends on rpc_lock must NOT spuriously kick vcpu1!"
    );
    assert_eq!(
        exit_v2,
        Ok(Exit::Kicked),
        "kick(vcpu2) while vcpu2 contends on rpc_lock must NOT be lost!"
    );

    plat.destroy_vcpu(vcpu1).expect("destroy vcpu1");
    plat.destroy_vcpu(vcpu2).expect("destroy vcpu2");
    plat.destroy_address_space(space_a)
        .expect("destroy space_a");
    plat.destroy_address_space(space_b)
        .expect("destroy space_b");
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_arm64_security_sealed_code_ro_mmreq_tbi0_bpf_gadgets_and_hostile_shm() {
    let _fds = fd_shared();
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry))
        .expect("create SeccompTrapPlatform");

    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let stub_pid = plat.stub_pid(space).expect("stub_pid");
    let layout = plat.debug_stub_layout(space).expect("debug_stub_layout");

    // 1. Verify 2 threads (MM + spawner) before any run, Seccomp: 2 on BOTH tasks, and NO
    //    `mw` (`VM_MAYWRITE`) on sealed `stub_code` (`r-xs`) or the RO `MmReqPage` + `SlotRo`
    //    mapping (`r--s`) in `/proc/{stub_pid}/smaps`.
    let status = fs::read_to_string(format!("/proc/{stub_pid}/status")).expect("read stub status");
    assert!(
        status.lines().any(|l| l.trim() == "Threads:\t2"),
        "expected 2 stub threads (MM + spawner), got:\n{status}"
    );
    let mut task_seccomp_count = 0usize;
    for entry in fs::read_dir(format!("/proc/{stub_pid}/task")).expect("read stub tasks") {
        let tid = entry.expect("task entry").file_name();
        let tstatus = fs::read_to_string(format!(
            "/proc/{stub_pid}/task/{}/status",
            tid.to_string_lossy()
        ))
        .expect("read task status");
        assert!(
            tstatus.lines().any(|l| l.trim() == "Seccomp:\t2"),
            "every stub thread must run under Seccomp filter mode (2), tid={}:\n{tstatus}",
            tid.to_string_lossy()
        );
        task_seccomp_count += 1;
    }
    assert_eq!(task_seccomp_count, 2);

    let smaps = fs::read_to_string(format!("/proc/{stub_pid}/smaps")).expect("read stub smaps");
    let check_no_maywrite = |start_addr: u64, expected_perms: &str, label: &str| {
        let prefix = format!("{start_addr:x}-");
        let mut lines = smaps.lines();
        let header = lines
            .find(|l| l.starts_with(&prefix))
            .unwrap_or_else(|| panic!("missing {label} VMA at {start_addr:#x} in smaps"));
        let perms = header.split_whitespace().nth(1).unwrap_or("");
        assert_eq!(
            perms, expected_perms,
            "{label} VMA perms mismatch: {header}"
        );
        let vm_flags = lines
            .find(|l| l.starts_with("VmFlags:"))
            .unwrap_or_else(|| panic!("missing VmFlags for {label}"));
        let has_mw = vm_flags.split_whitespace().any(|tok| tok == "mw");
        assert!(
            !has_mw,
            "{label} VMA must NOT carry VM_MAYWRITE (`mw`): {vm_flags}"
        );
    };
    check_no_maywrite(layout.code_start, "r-xs", "sealed stub_code");
    check_no_maywrite(layout.mm_req_addr, "r--s", "RO MmReqPage");

    let mem = host
        .alloc_backing(3 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x0040_0000u64;
    let stack_va = 0x0041_0000u64;
    let extra_va = 0x0042_0000u64;

    // Place payloads at fixed offsets in code page:
    //   +0x000: PAYLOAD_GADGET_SCAN (80B)
    //   +0x080: `svc #0` (4B, for live TBI0 tagged-PC test at `0x0100_0000_0040_0080`)
    //   +0x0c0: `str w1, [x0]; svc #0` (8B, RO MmReqPage write test)
    //   +0x100: PAYLOAD_CORRUPT_SHM (40B)
    //   +0x180: PAYLOAD_CLEAR_MM_SLEEP (12B)
    //   +0x1c0: PAYLOAD_FORGE_STATE_SPIN (16B)
    //   +0x200: PAYLOAD_FORGE_TOGGLE (44B)
    write_region_insns(mem.base, 0x000, &PAYLOAD_GADGET_SCAN);
    write_region_insns(mem.base, 0x080, &[INSN_SVC0]);
    write_region_insns(mem.base, 0x0c0, &[INSN_STR_W1_X0, INSN_SVC0]);
    write_region_insns(mem.base, 0x100, &PAYLOAD_CORRUPT_SHM);
    write_region_insns(mem.base, 0x180, &PAYLOAD_CLEAR_MM_SLEEP);
    write_region_insns(mem.base, 0x1c0, &PAYLOAD_FORGE_STATE_SPIN);
    write_region_insns(mem.base, 0x200, &PAYLOAD_FORGE_TOGGLE);

    map_backing(
        &plat,
        space,
        code_va,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        &plat,
        space,
        stack_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    // 2. Live TBI0 tagged-PC bypass test: `0x0100_0000_0040_0080` has `ip_hi = 0x0100_0000 >= 0x7F00`
    //    (which would bypass a naive `ip_hi >= stub_hi` filter!) — MUST trap as a guest syscall!
    let tbi_pc = (code_va + 0x080) | (0x01u64 << 56);
    for (nr, name) in [
        (syscall::SYS_GETPID, "SYS_GETPID"),
        (syscall::SYS_MMAP, "SYS_MMAP"),
        (syscall::SYS_EXIT_GROUP, "SYS_EXIT_GROUP"),
    ] {
        let mut r = Arm64::init_user_regs(tbi_pc, stack_va + PAGE_SIZE);
        r.pt.x[8] = nr;
        r.pt.x[0] = 0;
        assert_eq!(
            plat.run(vcpu, space, &mut r),
            Ok(Exit::Syscall),
            "TBI0 tagged-PC {tbi_pc:#x} invoking {name} MUST trap as guest syscall, never execute!"
        );
        assert_eq!(Arm64::syscall_nr(&r), nr);
        // Hardware with TBI0 clears [63:56] on eret/branch, while CPUs/kernels retaining the
        // tag byte report `tbi_pc + 4`; either way the untagged PC is `code_va + 0x084`.
        assert_eq!(r.pt.pc & 0x00FF_FFFF_FFFF_FFFF, code_va + 0x084);
    }

    // 3. Live Section 1 (bootstrap) & Section 2 (MM runtime) gadget traps:
    //    Jumping to `svc #0` inside `[code_start .. mm_code_start)` or `[mm_code_start .. vcpu_code_start)`
    //    MUST trap via `SECCOMP_RET_TRAP` on the vCPU thread (NEVER execute on host!).
    let mut r = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    r.pt.x[19] = layout.code_start;
    r.pt.x[20] = layout.mm_code_start;
    r.pt.x[21] = syscall::SYS_MUNMAP;
    r.pt.x[22] = code_va;
    r.pt.x[23] = PAGE_SIZE;
    assert_eq!(
        plat.run(vcpu, space, &mut r),
        Ok(Exit::Syscall),
        "bootstrap-section svc gadget must trap, never execute SYS_MUNMAP"
    );
    assert_eq!(Arm64::syscall_nr(&r), syscall::SYS_MUNMAP);
    assert!(r.pt.x[25] >= layout.code_start && r.pt.x[25] < layout.mm_code_start);
    assert_eq!(r.pt.pc, r.pt.x[25] + 4);

    let mut r = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    r.pt.x[19] = layout.mm_code_start;
    r.pt.x[20] = layout.vcpu_code_start;
    r.pt.x[21] = syscall::SYS_MMAP;
    r.pt.x[22] = 0;
    r.pt.x[23] = PAGE_SIZE;
    r.pt.x[24] = 7;
    assert_eq!(
        plat.run(vcpu, space, &mut r),
        Ok(Exit::Syscall),
        "MM-section svc gadget must trap on vCPU thread, never execute SYS_MMAP"
    );
    assert_eq!(Arm64::syscall_nr(&r), syscall::SYS_MMAP);
    assert!(r.pt.x[25] >= layout.mm_code_start && r.pt.x[25] < layout.vcpu_code_start);
    assert_eq!(r.pt.pc, r.pt.x[25] + 4);

    // The first run spawned exactly one vCPU thread: its own process under seccomp.
    assert_eq!(stub_threads(stub_pid).len(), 2, "MM + spawner");
    assert_vcpu_process(
        stub_pid,
        plat.debug_vcpu_slot(space, vcpu).expect("slot").tid,
    );

    // 4. RO write faults: MM RPC header (spin hint included), spawn request, no-clone
    //    filter, AND this vCPU's (and another slot's) USER_NOTIF `run_gen`/`notif_gen`/
    //    `notif_x0`/`notif_pc` and spin hint.
    let slot_ro = |k: u64| layout.slot_ro_addr + k * layout.slot_ro_stride;
    for addr in [
        0x00u64, 0x04, 0x08, 0x10, 0x18, 0x80, 0x84, 0x100, 0x110, 0x188,
    ]
    .map(|off| layout.mm_req_addr + off)
    .into_iter()
    .chain([0x00u64, 0x08, 0x10, 0x18, 0x20].map(|off| slot_ro(0) + off))
    .chain([slot_ro(1), slot_ro(1023) + 0x18, slot_ro(1023) + 0x20])
    {
        let mut r = Arm64::init_user_regs(code_va + 0x0c0, stack_va + PAGE_SIZE);
        r.pt.x[0] = addr;
        r.pt.x[1] = 0xDEAD_BEEF;
        assert_eq!(
            plat.run(vcpu, space, &mut r),
            Ok(Exit::Fault {
                addr,
                access: Access::WRITE,
            }),
            "guest store to stub-RO {addr:#x} MUST fault with Access::WRITE"
        );
    }

    // 5. Hostile RW `ShmControl` corruption safety (pre-written `mm_ack_seq`, `i64::MIN` returns).
    let mut r = Arm64::init_user_regs(code_va + 0x100, stack_va + PAGE_SIZE);
    r.pt.x[0] = layout.shm_addr;
    assert_eq!(plat.run(vcpu, space, &mut r), Ok(Exit::Syscall));
    assert_eq!(Arm64::syscall_nr(&r), syscall::SYS_GETPID);
    map_backing(
        &plat,
        space,
        extra_va,
        mem.id,
        2 * PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map after hostile SHM write");
    plat.protect(space, GuestRange::new(extra_va, PAGE_SIZE), Prot::READ)
        .expect("protect after hostile SHM write");
    plat.unmap(space, GuestRange::new(extra_va, PAGE_SIZE))
        .expect("unmap after hostile SHM write");
    // The payload also forged the spawn channel; spawning a second vCPU thread must still work.
    let vcpu_b = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu_b");
    let mut r = Arm64::init_user_regs(code_va + 0x080, stack_va + PAGE_SIZE);
    r.pt.x[8] = syscall::SYS_GETPID;
    assert_eq!(plat.run(vcpu_b, space, &mut r), Ok(Exit::Syscall));
    assert_eq!(stub_threads(stub_pid).len(), 2);
    let tid_b = plat.debug_vcpu_slot(space, vcpu_b).expect("slot b").tid;
    assert_vcpu_process(stub_pid, tid_b);
    plat.destroy_vcpu(vcpu_b).expect("destroy vcpu_b");

    plat.destroy_address_space(space)
        .expect("destroy_address_space");

    // 6. Live vCPU seccomp filter MUST kill stub via SECCOMP_RET_KILL_PROCESS (warden sees ESRCH)
    //    when guest invokes ANY forbidden syscall via an `svc #0` gadget inside `[vcpu_code_start .. code_end)`.
    //    `clone`/`seccomp` with the spawner's exact arguments are killed too: every vCPU
    //    thread revoked them for itself with the no-clone filter.
    for (nr, name, args, arg2) in [
        (222u64, "SYS_MMAP", None, 7),
        (226, "SYS_MPROTECT", None, 7),
        (215, "SYS_MUNMAP", None, 7),
        (212, "SYS_RECVMSG", None, 7),
        (57, "SYS_CLOSE", None, 7),
        (68, "SYS_PWRITE64(reply fd 4)", Some((4, 0)), 1),
        (29, "SYS_IOCTL", None, 7),
        (24, "SYS_DUP3(fd 3 -> cache fd 16)", Some((3, 16)), 0),
        (167, "SYS_PRCTL", None, 7),
        (56, "SYS_OPENAT", None, 7),
        (277, "SYS_SECCOMP", None, 7),
        (220, "SYS_CLONE", None, 7),
        (
            220,
            "SYS_CLONE(CLONE_VCPU_FLAGS)",
            Some((0x0008_0711u64, 0)),
            0,
        ),
        (167, "SYS_PRCTL(PR_SET_PDEATHSIG, SIGKILL)", Some((1, 9)), 0),
        (277, "SYS_SECCOMP(SET_MODE_FILTER, 0)", Some((1, 0)), 0),
    ] {
        let s = plat.new_address_space().expect("new_address_space");
        let lay = plat.debug_stub_layout(s).expect("layout");
        map_backing(
            &plat,
            s,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            &plat,
            s,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");

        let mut r = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        r.pt.x[19] = lay.vcpu_code_start;
        r.pt.x[20] = lay.code_end;
        r.pt.x[21] = nr;
        r.pt.x[22] = args.map_or(lay.code_start, |a| a.0);
        r.pt.x[23] = args.map_or(PAGE_SIZE, |a| a.1);
        r.pt.x[24] = arg2;
        assert_eq!(
            plat.run(vcpu, s, &mut r),
            Err(PlatformError::Backend(Errno::ESRCH.raw())),
            "vCPU seccomp filter MUST kill stub on {name} (nr={nr}) via vCPU gadget"
        );
        plat.destroy_address_space(s)
            .expect("destroy_address_space");
    }

    // 7. B1 regression (`pure_futex` + hostile guest clears `shm.mm_sleeping = 0`):
    //    Next MM RPC recovers via bounded `FUTEX_WAIT` poll + unconditional `FUTEX_WAKE`.
    {
        let pf_plat = SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&registry),
            SeccompTrapConfig::pure_futex(),
        )
        .expect("create pure-futex platform");
        let s = pf_plat.new_address_space().expect("space");
        let v = pf_plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
        let lay = pf_plat.debug_stub_layout(s).expect("layout");
        map_backing(
            &pf_plat,
            s,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            &pf_plat,
            s,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");

        std::thread::sleep(Duration::from_millis(10));
        let mut r = Arm64::init_user_regs(code_va + 0x180, stack_va + PAGE_SIZE);
        r.pt.x[0] = lay.shm_addr;
        assert_eq!(pf_plat.run(v, s, &mut r), Ok(Exit::Syscall));

        let t0 = Instant::now();
        map_backing(
            &pf_plat,
            s,
            extra_va,
            mem.id,
            2 * PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map must recover after hostile guest cleared mm_sleeping");
        pf_plat
            .protect(s, GuestRange::new(extra_va, PAGE_SIZE), Prot::READ)
            .expect("protect");
        pf_plat
            .unmap(s, GuestRange::new(extra_va, PAGE_SIZE))
            .expect("unmap");
        assert!(t0.elapsed() < Duration::from_secs(2));

        pf_plat.destroy_vcpu(v).expect("destroy_vcpu");
        pf_plat
            .destroy_address_space(s)
            .expect("destroy_address_space");
    }

    // 8. B2 regressions: forged `STATE_STUB_DEAD`, forged invalid `sig_exit_kind`,
    //    forged `EXIT_NOTIF_SYSCALL` (without matching `notif_gen`!), forged `EXIT_KICKED` +
    //    infinite loop, and EAGAIN `shm.state` toggle attack during `destroy_address_space()`.
    for (case_idx, forged_state, forged_kind, forged_err, expect_ok) in [
        (1u32, 5u64, 0u64, i64::MIN as u64, false), // forged STATE_STUB_DEAD
        (2u32, 4u64, 0xDEAD_BEEFu64, 0u64, false),  // forged invalid exit_kind
        (3u32, 4u64, 5u64, 0u64, false),            // forged EXIT_NOTIF_SYSCALL (rejected!)
        (4u32, 4u64, 4u64, 0u64, true),             // forged EXIT_KICKED while spinning
    ] {
        let s = plat.new_address_space().expect("space");
        let v = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
        let lay = plat.debug_stub_layout(s).expect("layout");
        map_backing(
            &plat,
            s,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            &plat,
            s,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");

        let mut r = Arm64::init_user_regs(code_va + 0x1c0, stack_va + PAGE_SIZE);
        r.pt.x[0] = lay.slot_shm_addr;
        r.pt.x[1] = forged_state;
        r.pt.x[2] = forged_kind;
        r.pt.x[3] = forged_err;
        let run_res = plat.run(v, s, &mut r);
        if expect_ok {
            assert_eq!(run_res, Ok(Exit::Kicked), "case {case_idx}");
        } else {
            assert_eq!(
                run_res,
                Err(PlatformError::Backend(Errno::EIO.raw())),
                "case {case_idx}: forged state/kind must fail closed with EIO"
            );
        }

        let t0 = Instant::now();
        plat.destroy_address_space(s)
            .expect("destroy_address_space must not deadlock");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "case {case_idx} hung"
        );
        plat.destroy_vcpu(v).expect("destroy_vcpu");
    }

    // EAGAIN toggle attack (`shm.state` 2 <-> 3 forever during `destroy_address_space()`):
    {
        let s = plat.new_address_space().expect("space");
        let v = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
        let lay = plat.debug_stub_layout(s).expect("layout");
        map_backing(
            &plat,
            s,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            &plat,
            s,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");

        let mut r = Arm64::init_user_regs(code_va + 0x200, stack_va + PAGE_SIZE);
        r.pt.x[0] = lay.slot_shm_addr;
        assert_eq!(plat.run(v, s, &mut r), Ok(Exit::Kicked));

        let t0 = Instant::now();
        plat.destroy_address_space(s)
            .expect("destroy_address_space must defeat EAGAIN shm.state toggle attack");
        assert!(t0.elapsed() < Duration::from_secs(2));
        plat.destroy_vcpu(v).expect("destroy_vcpu");
    }

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_arm64_lifecycle_zero_zombies_sigkill_and_64_rapid_cycles() {
    // Part 3 counts this process's fds: no other test may open or close one meanwhile.
    let _fds = fd_exclusive();
    // 1. Explicit destroy_vcpu before destroy_address_space AND reverse order -> zero zombies.
    {
        let plat = SeccompTrapPlatform::new().expect("create plat");
        let s1 = plat.new_address_space().expect("s1");
        let v1 = plat.new_vcpu(&VcpuConfig::default()).expect("v1");
        let pid1 = plat.stub_pid(s1).expect("pid1");
        assert!(std::path::Path::new(&format!("/proc/{pid1}")).exists());
        plat.destroy_vcpu(v1).expect("destroy v1");
        plat.destroy_address_space(s1).expect("destroy s1");
        assert_pid_reapable_or_gone(pid1);

        let s2 = plat.new_address_space().expect("s2");
        assert_pid_fully_reaped(pid1);
        let v2 = plat.new_vcpu(&VcpuConfig::default()).expect("v2");
        let pid2 = plat.stub_pid(s2).expect("pid2");
        plat.destroy_address_space(s2).expect("destroy s2 first");
        assert_pid_reapable_or_gone(pid2);
        plat.destroy_vcpu(v2).expect("destroy v2 second");

        // Drop platform directly with live space -> sweeps s2 and reaps s3 synchronously!
        let s3 = plat.new_address_space().expect("s3");
        assert_pid_fully_reaped(pid2);
        let pid3 = plat.stub_pid(s3).expect("pid3");
        drop(plat);
        assert_pid_fully_reaped(pid3);
    }

    // 2. Unexpected external SIGKILL mid-run returns Err(ESRCH) promptly without hanging.
    {
        let host = LinuxHost::new();
        let plat = Arc::new(SeccompTrapPlatform::new().expect("create plat"));
        let space = plat.new_address_space().expect("space");
        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
        let stub_pid = plat.stub_pid(space).expect("stub_pid");

        let mem = host
            .alloc_backing(2 * PAGE_SIZE as usize)
            .expect("alloc_backing");
        let code_va = 0x0090_0000u64;
        let stack_va = 0x0091_0000u64;
        write_region_insns(mem.base, 0, &[INSN_B_SELF]);
        map_backing(
            plat.as_ref(),
            space,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            plat.as_ref(),
            space,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");

        let killer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            // SAFETY: `stub_pid` is our live child stub process.
            assert_eq!(unsafe { kill(stub_pid, SIGKILL) }, 0);
        });

        let mut regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        let start = Instant::now();
        let res = plat.run(vcpu, space, &mut regs);
        let elapsed = start.elapsed();
        killer.join().expect("killer join");

        assert_eq!(res, Err(PlatformError::Backend(Errno::ESRCH.raw())));
        assert!(
            elapsed < Duration::from_secs(2),
            "run() took too long to notice SIGKILLed stub: {elapsed:?}"
        );

        plat.kick(vcpu).expect("kick after dead stub");
        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        assert_pid_fully_reaped(stub_pid);
        host.release_region(mem.id).expect("release mem");
    }

    // 3. 64 rapid space create/run/destroy cycles -> zero zombies, zero leaked fds!
    {
        let host = LinuxHost::new();
        let mem = host
            .alloc_backing(2 * PAGE_SIZE as usize)
            .expect("alloc_backing");
        let code_va = 0x00e0_0000u64;
        let stack_va = 0x00e1_0000u64;
        write_region_insns(mem.base, 0, &[INSN_MOV_X8_GETPID, INSN_SVC0]);

        let run_cycle = |plat: &SeccompTrapPlatform, vcpu, i: u64| -> i32 {
            let s = plat.new_address_space().expect("rapid space");
            let pid = plat.stub_pid(s).expect("rapid pid");
            map_backing(
                plat,
                s,
                code_va,
                mem.id,
                0,
                PAGE_SIZE,
                Prot::READ.union(Prot::EXEC),
            )
            .expect("map code");
            map_backing(
                plat,
                s,
                stack_va,
                mem.id,
                PAGE_SIZE,
                PAGE_SIZE,
                Prot::READ.union(Prot::WRITE),
            )
            .expect("map stack");

            let mut r = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
            // Exercise both normal TRAP and -516 USER_NOTIF across rapid cycles!
            r.pt.x[0] = if i.is_multiple_of(8) {
                0x1234_5678_FFFF_FDFC
            } else {
                i
            };
            assert_eq!(plat.run(vcpu, s, &mut r), Ok(Exit::Syscall));
            assert_eq!(
                r.pt.x[0],
                if i.is_multiple_of(8) {
                    0x1234_5678_FFFF_FDFC
                } else {
                    i
                }
            );

            plat.destroy_address_space(s).expect("destroy rapid space");
            pid
        };

        // Warm-up cycles down both paths (USER_NOTIF, then TRAP) open anything created once
        // per process before the baseline is taken; dropping `plat_warm` drains `DyingStubs`.
        {
            let plat_warm = SeccompTrapPlatform::new().expect("create warm plat");
            let vcpu_warm = plat_warm
                .new_vcpu(&VcpuConfig::default())
                .expect("warm vcpu");
            let p0 = run_cycle(&plat_warm, vcpu_warm, 0);
            let p1 = run_cycle(&plat_warm, vcpu_warm, 1);
            plat_warm
                .destroy_vcpu(vcpu_warm)
                .expect("destroy warm vcpu");
            drop(plat_warm);
            assert_pid_fully_reaped(p0);
            assert_pid_fully_reaped(p1);
        }
        let warm_deadline = Instant::now() + Duration::from_secs(2);
        while open_fds().values().any(|t| {
            t.contains("rvisor-arm64-systrap-shm") || t.contains("rvisor-arm64-systrap-reply")
        }) && Instant::now() < warm_deadline
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        let fds_before = open_fds();

        let plat = SeccompTrapPlatform::new().expect("create plat");
        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
        let mut pids = Vec::with_capacity(64);
        for i in 0..64u64 {
            pids.push(run_cycle(&plat, vcpu, i));
        }

        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        drop(plat);

        for pid in pids {
            assert_pid_fully_reaped(pid);
        }

        // `NotifWatcher` may still hold the last space's `Arc<StubProcess>` for one epoll
        // iteration after `destroy_address_space` returns: wait for the table to settle
        // instead of sleeping a fixed time. A leaked fd never comes back.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut fds_after = open_fds();
        while fds_after.len() > fds_before.len() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
            fds_after = open_fds();
        }
        let grown: Vec<_> = fds_after
            .iter()
            .filter(|&(fd, target)| fds_before.get(fd) != Some(target))
            .collect();
        assert!(
            fds_after.len() <= fds_before.len(),
            "file descriptor leak across 64 rapid space cycles: before={}, after={}, new: {grown:?}",
            fds_before.len(),
            fds_after.len()
        );

        host.release_region(mem.id).expect("release mem");
    }
}

/// Regression test for Blocker 1 (`NotifWatcherShared` fd-reuse ABA race):
/// Continuously churn `new_address_space()` + `USER_NOTIF` + `destroy_address_space()`
/// (plus abrupt `SIGKILL` to provoke concurrent `EPOLLHUP` wakeups) across threads so
/// Linux immediately reuses the same low OS fd numbers for newly registered spaces,
/// while long-lived spaces concurrently hammer `-516` (`0x0000_7EFD_FFFF_FDFC`) and
/// `-514` (`0x0000_7EFD_FFFF_FDFE`) `SECCOMP_RET_USER_NOTIF` syscalls.
///
/// With monotonic `u64` registration tokens in `epoll_event.data`, a stale `EPOLLHUP`
/// or `EPOLLIN` from a torn-down space can never unregister or misroute a newly created
/// space that reused the same OS fd number.
#[test]
fn systrap_arm64_notif_watcher_fd_reuse_aba_under_concurrent_space_churn() {
    let _fds = fd_shared();
    let registry = Arc::new(BackingRegistry::new());
    let host = Arc::new(LinuxHost::with_registry(Arc::clone(&registry)));
    let plat = Arc::new(
        SeccompTrapPlatform::with_registry(Arc::clone(&registry))
            .expect("create SeccompTrapPlatform"),
    );

    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x0030_0000u64;
    let stack_va = 0x0031_0000u64;
    // `svc #0; b -4` so we can execute repeated USER_NOTIF syscalls cleanly.
    write_region_insns(mem.base, 0, &[INSN_SVC0, INSN_NOP]);

    let done = Arc::new(AtomicBool::new(false));
    let bar = Arc::new(Barrier::new(5));

    // 2 long-lived worker spaces continuously executing non-trivial-hi32 `-516` / `-514`
    // `USER_NOTIF` syscalls while churn threads recycle fd numbers underneath `NotifWatcher`.
    let mut workers = Vec::new();
    for worker_idx in 0..2u64 {
        let plat = Arc::clone(&plat);
        let done = Arc::clone(&done);
        let bar = Arc::clone(&bar);
        let region_id = mem.id;
        workers.push(std::thread::spawn(move || {
            let space = plat.new_address_space().expect("worker new_address_space");
            let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("worker vcpu");
            map_backing(
                plat.as_ref(),
                space,
                code_va,
                region_id,
                0,
                PAGE_SIZE,
                Prot::READ.union(Prot::EXEC),
            )
            .expect("worker map code");
            map_backing(
                plat.as_ref(),
                space,
                stack_va,
                region_id,
                PAGE_SIZE,
                PAGE_SIZE,
                Prot::READ.union(Prot::WRITE),
            )
            .expect("worker map stack");

            bar.wait();

            let mut count = 0u64;
            while !done.load(Ordering::Acquire) || count < 60 {
                let target_x0 = if (count + worker_idx).is_multiple_of(2) {
                    0x0000_7EFD_FFFF_FDFCu64 | ((worker_idx + 1) << 48)
                } else {
                    0x0000_7EFD_FFFF_FDFEu64 | ((worker_idx + 1) << 48)
                };
                let mut regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
                regs.pt.x[8] = syscall::SYS_GETPID;
                regs.pt.x[0] = target_x0;
                let exit = plat
                    .run(vcpu, space, &mut regs)
                    .expect("worker USER_NOTIF run must never fail/hang under fd churn");
                assert_eq!(exit, Exit::Syscall);
                assert_eq!(regs.pt.pc, code_va + 4);
                assert_eq!(regs.pt.x[0], target_x0);
                assert_eq!(regs.orig_x0, target_x0);
                count += 1;
            }

            plat.destroy_vcpu(vcpu).expect("worker destroy_vcpu");
            plat.destroy_address_space(space)
                .expect("worker destroy_address_space");
            count
        }));
    }

    // 3 concurrent churn threads rapidly creating spaces, executing `-516` USER_NOTIF,
    // occasionally sending abrupt `SIGKILL` to force `EPOLLHUP`, destroying the space,
    // and immediately creating the next space (reusing the exact freed OS fd number!).
    let mut churners = Vec::new();
    for churn_idx in 0..3u64 {
        let plat = Arc::clone(&plat);
        let bar = Arc::clone(&bar);
        let region_id = mem.id;
        churners.push(std::thread::spawn(move || {
            let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("churn vcpu");
            let mut pids = Vec::with_capacity(24);
            bar.wait();

            for iter in 0..24u64 {
                let space = plat.new_address_space().expect("churn new_address_space");
                let pid = plat.stub_pid(space).expect("churn stub_pid");
                pids.push(pid);
                map_backing(
                    plat.as_ref(),
                    space,
                    code_va,
                    region_id,
                    0,
                    PAGE_SIZE,
                    Prot::READ.union(Prot::EXEC),
                )
                .expect("churn map code");
                map_backing(
                    plat.as_ref(),
                    space,
                    stack_va,
                    region_id,
                    PAGE_SIZE,
                    PAGE_SIZE,
                    Prot::READ.union(Prot::WRITE),
                )
                .expect("churn map stack");

                let target_x0 = 0x0000_7EFD_FFFF_FDFCu64 | ((churn_idx + 1) << 48);
                let mut regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
                regs.pt.x[8] = syscall::SYS_GETPID;
                regs.pt.x[0] = target_x0;
                assert_eq!(
                    plat.run(vcpu, space, &mut regs),
                    Ok(Exit::Syscall),
                    "churn thread {churn_idx} iter {iter}: USER_NOTIF failed on newly reused fd"
                );
                assert_eq!(regs.pt.x[0], target_x0);
                assert_eq!(regs.pt.pc, code_va + 4);

                // Every 3rd iteration, SIGKILL the stub BEFORE `destroy_address_space` so the
                // kernel delivers a genuine `EPOLLHUP` on the old `notif_fd` racing against
                // `destroy_address_space` + immediate `new_address_space` fd-number reuse!
                if iter % 3 == 0 {
                    // SAFETY: `pid` is our owned live stub child process (not yet destroyed/reaped).
                    assert_eq!(unsafe { kill(pid, SIGKILL) }, 0, "kill churn stub");
                }
                plat.destroy_address_space(space)
                    .expect("churn destroy_address_space");
            }

            plat.destroy_vcpu(vcpu).expect("churn destroy_vcpu");
            pids
        }));
    }

    let mut churn_pids = Vec::new();
    for h in churners {
        churn_pids.extend(h.join().expect("churn thread panicked"));
    }
    done.store(true, Ordering::Release);
    for h in workers {
        let completed = h.join().expect("worker thread panicked");
        assert!(completed >= 60);
    }
    drop(plat);
    for pid in churn_pids {
        assert_pid_fully_reaped(pid);
    }

    host.release_region(mem.id).expect("release mem");
}

// `1: ldar w1, [x0]; cbz w1, 1b; mov x8, #172; svc #0` (spin until *x0 != 0).
const PAYLOAD_SPIN_ON_FLAG: [u32; 4] = [0x88DF_FC01, 0x34FF_FFE1, 0xD280_1588, 0xD400_0001];
// `mov w1, #1; stlr w1, [x0]; mov x8, #172; svc #0`.
const PAYLOAD_SET_FLAG: [u32; 4] = [0x5280_0021, 0x889F_FC01, 0xD280_1588, 0xD400_0001];
// Ping (`x0 = &a, x1 = &b`): `*a = 1`, spin until `*b != 0`, `svc #0`.
const PAYLOAD_PING: [u32; 6] = [
    0x5280_0022,
    0x889F_FC02,
    0x88DF_FC23,
    0x34FF_FFE3,
    0xD280_1588,
    0xD400_0001,
];
// Pong (`x0 = &a, x1 = &b`): spin until `*a != 0`, `*b = 1`, `svc #0`.
const PAYLOAD_PONG: [u32; 6] = [
    0x88DF_FC03,
    0x34FF_FFE3,
    0x5280_0022,
    0x889F_FC22,
    0xD280_1588,
    0xD400_0001,
];
// Read loop (`x0 = &P, x3 = &witness, x4 = seq`):
//   1: ldr x1, [x0]; str x1, [x3]; add x4, x4, #1; dmb ish; str x4, [x3, #8]; dmb ish; b 1b
const PAYLOAD_READ_LOOP: [u32; 7] = [
    0xF940_0001,
    0xF900_0061,
    0x9100_0484,
    0xD503_3BBF,
    0xF900_0464,
    0xD503_3BBF,
    0x17FF_FFFA,
];
// Write loop (`x0 = &P, x3 = &witness, x4 = seq`):
//   1: str x4, [x0]; add x4, x4, #1; dmb ish; str x4, [x3, #8]; dmb ish; b 1b
const PAYLOAD_WRITE_LOOP: [u32; 6] = [
    0xF900_0004,
    0x9100_0484,
    0xD503_3BBF,
    0xF900_0464,
    0xD503_3BBF,
    0x17FF_FFFB,
];

fn read_region_u64_acquire(base: usize, offset: usize) -> u64 {
    let v = read_region_u64(base, offset);
    std::sync::atomic::fence(Ordering::Acquire);
    v
}

fn stub_threads(stub_pid: i32) -> Vec<String> {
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

fn status_field(status: &str, key: &str) -> String {
    status
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// A vCPU thread is its own single-thread process, a child of the stub, under the stub's
/// seccomp filters plus its own no-clone filter.
fn assert_vcpu_process(stub_pid: i32, tid: i32) {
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
fn assert_vcpu_process_gone(tid: i32) {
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

/// Join `handle`, kicking `vcpus` and failing if it does not finish by `deadline`.
fn join_or_kick<T>(
    plat: &SeccompTrapPlatform,
    handle: std::thread::JoinHandle<T>,
    vcpus: &[VcpuId],
    deadline: Instant,
    what: &str,
) -> T {
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            for &v in vcpus {
                let _ = plat.kick(v);
            }
            let _ = handle.join();
            panic!("{what} did not finish before the deadline");
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    handle.join().expect("vCPU thread panicked")
}

#[test]
fn systrap_arm64_smp_vcpus_in_one_space_run_concurrently_without_kick() {
    let _fds = fd_shared();
    for config in [
        SeccompTrapConfig::default(),
        SeccompTrapConfig::with_spin_ns(SeccompTrapConfig::DEFAULT_SPIN_NS),
        SeccompTrapConfig::pure_futex(),
    ] {
        let host = LinuxHost::new();
        let plat =
            Arc::new(SeccompTrapPlatform::with_config(config).expect("create SeccompTrapPlatform"));
        let space = plat.new_address_space().expect("new_address_space");
        let vcpu0 = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu0");
        let vcpu1 = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu1");
        let stub_pid = plat.stub_pid(space).expect("stub pid");

        let mem = host
            .alloc_backing(3 * PAGE_SIZE as usize)
            .expect("alloc_backing");
        let code_va = 0x0070_0000u64;
        let data_va = 0x0071_0000u64;
        let stack_va = 0x0072_0000u64;
        write_region_insns(mem.base, 0x00, &PAYLOAD_SPIN_ON_FLAG);
        write_region_insns(mem.base, 0x40, &PAYLOAD_SET_FLAG);
        write_region_insns(mem.base, 0x80, &PAYLOAD_PING);
        write_region_insns(mem.base, 0xc0, &PAYLOAD_PONG);
        for (va, off, prot) in [
            (code_va, 0, Prot::READ.union(Prot::EXEC)),
            (data_va, PAGE_SIZE, Prot::READ.union(Prot::WRITE)),
            (stack_va, 2 * PAGE_SIZE, Prot::READ.union(Prot::WRITE)),
        ] {
            map_backing(plat.as_ref(), space, va, mem.id, off, PAGE_SIZE, prot).expect("map");
        }
        let data_host = mem.base + PAGE_SIZE as usize;
        assert_eq!(
            stub_threads(stub_pid).len(),
            2,
            "MM + spawner before any run"
        );

        // vCPU 0 spins on a guest-memory flag; vCPU 1 of the SAME space sets it from another
        // host thread. Completing without a kick requires both to execute concurrently.
        let spinner = {
            let plat = Arc::clone(&plat);
            std::thread::spawn(move || {
                let mut r = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
                r.pt.x[0] = data_va;
                (plat.run(vcpu0, space, &mut r), r)
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(!spinner.is_finished(), "vCPU 0 must still be spinning");
        let setter = {
            let plat = Arc::clone(&plat);
            std::thread::spawn(move || {
                let mut r = Arm64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
                r.pt.x[0] = data_va;
                (plat.run(vcpu1, space, &mut r), r)
            })
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        let (exit1, r1) = join_or_kick(&plat, setter, &[vcpu0, vcpu1], deadline, "vCPU 1");
        assert_eq!(exit1, Ok(Exit::Syscall));
        assert_eq!(r1.pt.pc, code_va + 0x50);
        let (exit0, r0) = join_or_kick(&plat, spinner, &[vcpu0], deadline, "vCPU 0");
        assert_eq!(
            exit0,
            Ok(Exit::Syscall),
            "vCPU 0 must see vCPU 1's store unkicked"
        );
        assert_eq!(Arm64::syscall_nr(&r0), syscall::SYS_GETPID);
        assert_eq!(r0.pt.pc, code_va + 0x10);
        assert_eq!(r0.pt.x[1], 1);
        assert_eq!(read_region_u64(data_host, 0) as u32, 1);

        // Each vCPU owns its own seccomp-filtered stub thread and altstack.
        let s0 = plat.debug_vcpu_slot(space, vcpu0).expect("vcpu0 slot");
        let s1 = plat.debug_vcpu_slot(space, vcpu1).expect("vcpu1 slot");
        assert_ne!(s0.index, s1.index);
        assert_ne!(s0.tid, s1.tid);
        assert!(s0.altstack_hi <= s1.altstack_lo || s1.altstack_hi <= s0.altstack_lo);
        assert_eq!(stub_threads(stub_pid).len(), 2, "MM + spawner");
        assert_vcpu_process(stub_pid, s0.tid);
        assert_vcpu_process(stub_pid, s1.tid);

        // Ping-pong needs BOTH vCPUs inside guest code at the same time, every round.
        for round in 0..50 {
            write_region_bytes(data_host, 0x100, &[0u8; 16]);
            let (a, b) = (data_va + 0x100, data_va + 0x108);
            let ping = {
                let plat = Arc::clone(&plat);
                std::thread::spawn(move || {
                    let mut r = Arm64::init_user_regs(code_va + 0x80, stack_va + PAGE_SIZE);
                    (r.pt.x[0], r.pt.x[1]) = (a, b);
                    plat.run(vcpu0, space, &mut r)
                })
            };
            let pong = {
                let plat = Arc::clone(&plat);
                std::thread::spawn(move || {
                    let mut r = Arm64::init_user_regs(code_va + 0xc0, stack_va + PAGE_SIZE);
                    (r.pt.x[0], r.pt.x[1]) = (a, b);
                    plat.run(vcpu1, space, &mut r)
                })
            };
            let deadline = Instant::now() + Duration::from_secs(10);
            let what = format!("ping-pong round {round}");
            assert_eq!(
                join_or_kick(&plat, ping, &[vcpu0, vcpu1], deadline, &what),
                Ok(Exit::Syscall)
            );
            assert_eq!(
                join_or_kick(&plat, pong, &[vcpu0, vcpu1], deadline, &what),
                Ok(Exit::Syscall)
            );
        }

        // A destroyed vCPU's slot (thread) is reused by the next vCPU with clean FP state.
        let mut dirty_fp = FpState::default();
        dirty_fp.vregs[7] = [0xDEAD_BEEF, 0xCAFE_F00D];
        dirty_fp.fpcr = 0x0040_0000;
        plat.set_fp_state(vcpu1, &dirty_fp.to_le_bytes())
            .expect("set fp vcpu1");
        let mut r = Arm64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
        r.pt.x[0] = data_va;
        assert_eq!(plat.run(vcpu1, space, &mut r), Ok(Exit::Syscall));
        plat.destroy_vcpu(vcpu1).expect("destroy vcpu1");
        let vcpu2 = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu2");
        let mut r = Arm64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
        r.pt.x[0] = data_va;
        assert_eq!(plat.run(vcpu2, space, &mut r), Ok(Exit::Syscall));
        let s2 = plat.debug_vcpu_slot(space, vcpu2).expect("vcpu2 slot");
        assert_eq!(
            (s2.index, s2.tid),
            (s1.index, s1.tid),
            "freed slot is reused"
        );
        assert_eq!(stub_threads(stub_pid).len(), 2);
        let mut out = [0u8; FpState::SIZE];
        plat.get_fp_state(vcpu2, &mut out).expect("get fp vcpu2");
        assert_eq!(
            FpState::from_le_bytes(&out),
            FpState::default(),
            "vcpu2 must not inherit vcpu1's FP state from the reused slot"
        );

        plat.destroy_vcpu(vcpu0).expect("destroy vcpu0");
        plat.destroy_vcpu(vcpu2).expect("destroy vcpu2");
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        drop(plat);
        assert_pid_fully_reaped(stub_pid);
        assert_vcpu_process_gone(s0.tid);
        assert_vcpu_process_gone(s1.tid);
        host.release_region(mem.id).expect("release mem");
    }
}

#[test]
fn systrap_arm64_smp_map_protect_unmap_while_vcpus_run_never_expose_stale_mapping() {
    let _fds = fd_shared();
    const VAL_A: u64 = 0xAAAA_0000_0000_000A;
    const VAL_B: u64 = 0xBBBB_0000_0000_000B;
    const WITNESS: [usize; 2] = [0x000, 0x100];

    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("create SeccompTrapPlatform"));
    let space = plat.new_address_space().expect("new_address_space");
    let vcpus = [
        plat.new_vcpu(&VcpuConfig::default()).expect("vcpu0"),
        plat.new_vcpu(&VcpuConfig::default()).expect("vcpu1"),
    ];

    // Pages: 0 code, 1 witness, 2 stack, 3 target A, 4 target B, 5 writable target C.
    let mem = host
        .alloc_backing(6 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x0080_0000u64;
    let w_va = 0x0081_0000u64;
    let stack_va = 0x0082_0000u64;
    let p_va = 0x0083_0000u64;
    let w_host = mem.base + PAGE_SIZE as usize;
    write_region_insns(mem.base, 0x00, &PAYLOAD_READ_LOOP);
    write_region_insns(mem.base, 0x40, &PAYLOAD_WRITE_LOOP);
    write_region_bytes(mem.base, 3 * PAGE_SIZE as usize, &VAL_A.to_le_bytes());
    write_region_bytes(mem.base, 4 * PAGE_SIZE as usize, &VAL_B.to_le_bytes());
    for (va, off, prot) in [
        (code_va, 0, Prot::READ.union(Prot::EXEC)),
        (w_va, PAGE_SIZE, Prot::READ.union(Prot::WRITE)),
        (stack_va, 2 * PAGE_SIZE, Prot::READ.union(Prot::WRITE)),
    ] {
        map_backing(plat.as_ref(), space, va, mem.id, off, PAGE_SIZE, prot).expect("map");
    }

    let seq = |i: usize| read_region_u64_acquire(w_host, WITNESS[i] + 8);
    let value = |i: usize| read_region_u64_acquire(w_host, WITNESS[i]);
    let start = |entry: u64| -> Vec<std::thread::JoinHandle<(Result<Exit, PlatformError>, u64)>> {
        write_region_bytes(w_host, 0, &[0u8; 0x200]);
        (0..2)
            .map(|i| {
                let plat = Arc::clone(&plat);
                let vcpu = vcpus[i];
                std::thread::spawn(move || {
                    let mut r = Arm64::init_user_regs(entry, stack_va + PAGE_SIZE);
                    r.pt.x[0] = p_va;
                    r.pt.x[3] = w_va + WITNESS[i] as u64;
                    r.pt.x[4] = 0;
                    let exit = plat.run(vcpu, space, &mut r);
                    (exit, r.pt.pc)
                })
            })
            .collect()
    };
    let wait_progress = |floor: [u64; 2], what: &str| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while (0..2).any(|i| seq(i) < floor[i]) {
            assert!(
                Instant::now() < deadline,
                "{what}: vCPUs stalled at {:?}",
                [seq(0), seq(1)]
            );
            std::hint::spin_loop();
        }
    };

    for round in 0..10 {
        // A. Replace P (A -> B) with MAP_FIXED while both vCPUs keep loading it.
        map_backing(
            plat.as_ref(),
            space,
            p_va,
            mem.id,
            3 * PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ,
        )
        .expect("map A");
        let hs = start(code_va);
        wait_progress([1000, 1000], "map A");
        assert_eq!([value(0), value(1)], [VAL_A, VAL_A]);
        map_backing(
            plat.as_ref(),
            space,
            p_va,
            mem.id,
            4 * PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ,
        )
        .expect("map B over A while running");
        let s0 = [seq(0), seq(1)];
        wait_progress([s0[0] + 3, s0[1] + 3], "map B");
        assert_eq!(
            [value(0), value(1)],
            [VAL_B, VAL_B],
            "round {round}: a vCPU loaded the old mapping after map() returned"
        );
        for &v in &vcpus {
            plat.kick(v).expect("kick");
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        for h in hs {
            let (exit, _) = join_or_kick(&plat, h, &vcpus, deadline, "kicked read loop");
            assert_eq!(exit, Ok(Exit::Kicked));
        }

        // B. Write-protect P while both vCPUs keep storing to it.
        map_backing(
            plat.as_ref(),
            space,
            p_va,
            mem.id,
            5 * PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map C");
        let hs = start(code_va + 0x40);
        wait_progress([1000, 1000], "write loop");
        plat.protect(space, GuestRange::new(p_va, PAGE_SIZE), Prot::READ)
            .expect("protect while running");
        let s0 = [seq(0), seq(1)];
        let deadline = Instant::now() + Duration::from_secs(10);
        for (i, h) in hs.into_iter().enumerate() {
            let (exit, pc) = join_or_kick(&plat, h, &vcpus, deadline, "write-protect fault");
            assert_eq!(
                exit,
                Ok(Exit::Fault {
                    addr: p_va,
                    access: Access::WRITE,
                }),
                "round {round}: vCPU {i} must fault on its own after protect()"
            );
            assert_eq!(pc, code_va + 0x40);
            assert!(
                seq(i) <= s0[i] + 1,
                "round {round}: vCPU {i} stored through a stale writable mapping ({} > {} + 1)",
                seq(i),
                s0[i]
            );
        }

        // C. Unmap P while both vCPUs keep loading it.
        let hs = start(code_va);
        wait_progress([1000, 1000], "read loop");
        plat.unmap(space, GuestRange::new(p_va, PAGE_SIZE))
            .expect("unmap while running");
        let s0 = [seq(0), seq(1)];
        let deadline = Instant::now() + Duration::from_secs(10);
        for (i, h) in hs.into_iter().enumerate() {
            let (exit, pc) = join_or_kick(&plat, h, &vcpus, deadline, "unmap fault");
            assert_eq!(
                exit,
                Ok(Exit::Fault {
                    addr: p_va,
                    access: Access::READ,
                }),
                "round {round}: vCPU {i} must fault on its own after unmap()"
            );
            assert_eq!(pc, code_va);
            assert!(
                seq(i) <= s0[i] + 1,
                "round {round}: vCPU {i} loaded through a stale mapping ({} > {} + 1)",
                seq(i),
                s0[i]
            );
        }
    }

    for &v in &vcpus {
        plat.destroy_vcpu(v).expect("destroy vcpu");
    }
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(mem.id).expect("release mem");
}

// Hostile-guest payloads for the forged-reply-channel regression tests.
// x0 = mm_req (stub-RO), x1 = global shm (RW), x2 = pid:
//   add x5, x0, #0x80; add x4, x1, #0x100
//   1: ldar w3, [x5]; str x2, [x4, #8]; stlr w3, [x4]; b 1b
// (forever: spawn_ret = pid; spawn_ack_seq = mm_req.spawn_seq)
const PAYLOAD_SPAWN_FORGER: [u32; 6] = [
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
const PAYLOAD_MM_FORGER: [u32; 7] = [
    0x9102_0024,
    0x88DF_FC02,
    0xF940_0C03,
    0xF900_4823,
    0xB900_843F,
    0x889F_FC82,
    0x17FF_FFFB,
];
// x0 = target, x2 = &value: 1: ldr x1, [x2]; str w1, [x0]; b 1b
const PAYLOAD_SPRAY_W: [u32; 3] = [0xF940_0041, 0xB900_0001, 0x17FF_FFFE];
// mov sp, x0; br x1
const PAYLOAD_JUMP_SP: [u32; 2] = [0x9100_001F, 0xD61F_0020];
// str x1, [x0]; mov x8, #172; svc #0
const PAYLOAD_STORE_X1: [u32; 3] = [INSN_STR_X1_X0, INSN_MOV_X8_GETPID, INSN_SVC0];
// ldr x1, [x0]; mov x8, #172; svc #0
const PAYLOAD_LOAD_X1: [u32; 3] = [INSN_LDR_X1_X0, INSN_MOV_X8_GETPID, INSN_SVC0];

const H_CODE: u64 = 0x0070_0000;
const H_STACK: u64 = 0x0072_0000;
const H_FRAME: u64 = 0x0074_0000;
const H_OFF_SPAWN_FORGER: u64 = 0x000;
const H_OFF_MM_FORGER: u64 = 0x040;
const H_OFF_STORE: u64 = 0x080;
const H_OFF_LOAD: u64 = 0x0c0;
const H_OFF_SPIN: u64 = 0x100;
const H_OFF_SPRAY: u64 = 0x140;
const H_OFF_JUMP_SP: u64 = 0x180;
const H_OFF_MARK_SPIN: u64 = 0x1c0;

/// One space with the hostile payloads at `H_CODE`, a stack, and two RW frame pages at
/// `H_FRAME` for hand-built `rt_sigreturn` frames. Returns the host views of the stack
/// and frame pages.
fn hostile_space(plat: &SeccompTrapPlatform, host: &LinuxHost) -> (SpaceId, usize, usize) {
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

fn start_vcpu(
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

fn run_at(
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

fn join_within<T>(h: std::thread::JoinHandle<T>, secs: u64, what: &str) -> T {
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
fn write_sigframe(frame: usize, pc: u64, sp: u64, x: [u64; 2], sigmask: u64) {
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

struct KillOnDrop(std::process::Child);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Review PoC 1: a guest vCPU forges the spawn ack with an unrelated host pid while another
/// vCPU binds. The warden must never adopt (and so never signal) a process that is not a
/// vCPU child of this stub; it adopts the genuine child or fails closed.
#[test]
fn systrap_arm64_forged_spawn_tid_never_adopts_or_signals_a_foreign_process() {
    let _fds = fd_shared();
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("platform"));
    let (space, _, _) = hostile_space(&plat, &host);
    let lay = plat.debug_stub_layout(space).expect("layout");
    let stub_pid = plat.stub_pid(space).expect("stub pid");
    let mut victim = KillOnDrop(
        std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn victim"),
    );
    let victim_pid = victim.0.id() as i32;

    let forger = plat.new_vcpu(&VcpuConfig::default()).expect("forger");
    let h = start_vcpu(
        &plat,
        forger,
        space,
        H_CODE + H_OFF_SPAWN_FORGER,
        [lay.mm_req_addr, lay.shm_addr, victim_pid as u64],
    );
    std::thread::sleep(Duration::from_millis(30));

    let mut adopted = Vec::new();
    let mut failed_closed = false;
    for _ in 0..8 {
        let v = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
        match run_at(&plat, v, space, H_CODE + H_OFF_LOAD, [H_STACK, 0]).0 {
            Ok(Exit::Syscall) => {
                let s = plat.debug_vcpu_slot(space, v).expect("slot");
                assert_ne!(s.tid, victim_pid, "warden adopted the forged tid");
                assert_vcpu_process(stub_pid, s.tid);
                adopted.push(v);
            }
            Err(_) => {
                failed_closed = true;
                break;
            }
            other => panic!("unexpected exit {other:?}"),
        }
    }
    for &v in &adopted {
        let _ = plat.kick(v);
    }
    let _ = plat.kick(forger);
    let forger_exit = join_within(h, 10, "forger");
    if failed_closed {
        assert!(forger_exit.is_err(), "space must be dead: {forger_exit:?}");
    }
    let _ = plat.destroy_address_space(space);
    assert!(
        victim.0.try_wait().expect("try_wait").is_none(),
        "foreign process was signalled"
    );
}

/// Review PoCs 2 and 3: a guest vCPU forges the MM ack (`mm_ack_seq`, `mm_ret`) and clears
/// `mm_sleeping` while the warden maps. Every `map` must return only after the stub really
/// mapped the right fd at the right protection: no early `Ok`, no fd drift, no shared
/// write-through to a private file source.
#[test]
fn systrap_arm64_forged_mm_ack_never_completes_or_misassociates_a_map() {
    let _fds = fd_shared();
    const SECRET: u64 = 0x5EC2_E700_0000_0001;
    const MARKER_W: u64 = 0xBAD0_0000_0000_C0DE;
    const MARKER_F: u64 = 0xF11E_0000_0000_BEEF;
    let dir = std::env::temp_dir().join(format!("rvisor-forged-mm-{}", std::process::id()));
    fs::create_dir_all(&dir).expect("tmp dir");
    let path = dir.join("src.bin");
    fs::write(&path, vec![0x11u8; PAGE_SIZE as usize]).expect("write src");
    let file = File::open(&path).expect("open src");

    let host = LinuxHost::new();
    let file_region = RegionId(host.register_readonly_file(file).expect("register file"));
    let plat = Arc::new(SeccompTrapPlatform::new().expect("platform"));
    let (space, _, _) = hostile_space(&plat, &host);
    let lay = plat.debug_stub_layout(space).expect("layout");
    let worker = plat.new_vcpu(&VcpuConfig::default()).expect("worker");
    let forger = plat.new_vcpu(&VcpuConfig::default()).expect("forger");
    assert_eq!(
        run_at(&plat, worker, space, H_CODE + H_OFF_LOAD, [H_STACK, 0]).0,
        Ok(Exit::Syscall)
    );
    let h = start_vcpu(
        &plat,
        forger,
        space,
        H_CODE + H_OFF_MM_FORGER,
        [lay.mm_req_addr, lay.shm_addr, 0],
    );
    std::thread::sleep(Duration::from_millis(30));

    let page = |region, va, prot| {
        plat.map(
            space,
            GuestRange::new(va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region,
                offset: 0,
                len: PAGE_SIZE,
            }),
            prot,
        )
    };
    for round in 0..10u64 {
        let x = host.alloc_backing(PAGE_SIZE as usize).expect("x");
        let w = host.alloc_backing(PAGE_SIZE as usize).expect("w");
        write_region_bytes(x.base, 0, &(SECRET + round).to_le_bytes());
        let (va_x, va_f, va_w) = (
            0x0090_0000 + round * 0x3_0000,
            0x0091_0000 + round * 0x3_0000,
            0x0092_0000 + round * 0x3_0000,
        );
        assert_eq!(page(x.id, va_x, Prot::READ), Ok(()));
        assert_eq!(
            page(file_region, va_f, Prot::READ.union(Prot::WRITE)),
            Ok(())
        );
        assert_eq!(page(w.id, va_w, Prot::READ.union(Prot::WRITE)), Ok(()));

        // X is really mapped, read-only, at va_x.
        assert_eq!(
            run_at(&plat, worker, space, H_CODE + H_OFF_LOAD, [va_x, 0]),
            (Ok(Exit::Syscall), SECRET + round)
        );
        assert_eq!(
            run_at(&plat, worker, space, H_CODE + H_OFF_STORE, [va_x, MARKER_W]).0,
            Ok(Exit::Fault {
                addr: va_x,
                access: Access::WRITE,
            })
        );
        // The file is mapped private; W shared at its own address.
        assert_eq!(
            run_at(&plat, worker, space, H_CODE + H_OFF_STORE, [va_f, MARKER_F]).0,
            Ok(Exit::Syscall)
        );
        assert_eq!(
            run_at(&plat, worker, space, H_CODE + H_OFF_STORE, [va_w, MARKER_W]).0,
            Ok(Exit::Syscall)
        );
        assert_eq!(read_region_u64(x.base, 0), SECRET + round);
        assert_eq!(read_region_u64(w.base, 0), MARKER_W);
    }
    let _ = plat.kick(forger);
    assert_eq!(join_within(h, 10, "forger"), Ok(Exit::Kicked));
    plat.destroy_address_space(space).expect("destroy");
    let on_disk = fs::read(&path).expect("read src");
    let _ = fs::remove_dir_all(&dir);
    assert!(
        on_disk.iter().all(|&b| b == 0x11),
        "guest store reached the private file source"
    );
}

/// Review M1: the MM thread used to read the received fd number back from its RW stack
/// after `recvmsg`. A guest vCPU overwrites that slot: first with a bad fd, so the real one
/// leaks, then with the leaked fd, so the next map would map the previous request's page.
/// Every map must map exactly its own page.
#[test]
fn systrap_arm64_overwritten_mm_recv_fd_never_misassociates_a_map() {
    let _fds = fd_shared();
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("platform"));
    let (space, stack_host, _) = hostile_space(&plat, &host);
    let lay = plat.debug_stub_layout(space).expect("layout");
    let worker = plat.new_vcpu(&VcpuConfig::default()).expect("worker");
    let sprayer = plat.new_vcpu(&VcpuConfig::default()).expect("sprayer");
    assert_eq!(
        run_at(&plat, worker, space, H_CODE + H_OFF_LOAD, [H_STACK, 0]).0,
        Ok(Exit::Syscall)
    );
    let set_fd = |fd: u64| write_region_bytes(stack_host, 0x800, &fd.to_le_bytes());
    set_fd(1);
    // `cmsg.fd` sits at `sp + 96` of the MM thread's 128-byte `recvmsg` frame.
    let h = start_vcpu(
        &plat,
        sprayer,
        space,
        H_CODE + H_OFF_SPRAY,
        [lay.mm_stack_top - 32, 0, H_STACK + 0x800],
    );
    std::thread::sleep(Duration::from_millis(30));

    for i in 0..20u64 {
        let p = host.alloc_backing(PAGE_SIZE as usize).expect("page");
        write_region_bytes(p.base, 0, &(0xA000 + i).to_le_bytes());
        let va = 0x0100_0000 + i * 0x1_0000;
        let res = plat.map(
            space,
            GuestRange::new(va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: p.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ,
        );
        set_fd(0);
        let (exit, x1) = run_at(&plat, worker, space, H_CODE + H_OFF_LOAD, [va, 0]);
        match (res, exit) {
            (Ok(()), Ok(Exit::Syscall)) => assert_eq!(x1, 0xA000 + i, "wrong page at {va:#x}"),
            (Err(_), Ok(Exit::Fault { addr, .. })) if addr == va => {}
            (res, exit) => panic!("map {i}: {res:?} then load {exit:?}"),
        }
    }
    let _ = plat.kick(sprayer);
    assert_eq!(join_within(h, 10, "sprayer"), Ok(Exit::Kicked));
    plat.destroy_address_space(space).expect("destroy");
}

/// Review m4: a guest enters a hand-built `rt_sigreturn` frame whose signal mask blocks
/// `KICK_SIG`, then spins. A kick can no longer stop it, so `run()` must fail closed within
/// the kick deadline instead of hanging, and teardown must not wedge.
#[test]
fn systrap_arm64_guest_blocking_kick_signal_fails_closed() {
    let _fds = fd_shared();
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("platform"));
    let (space, stack_host, frame_host) = hostile_space(&plat, &host);
    let lay = plat.debug_stub_layout(space).expect("layout");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
    write_sigframe(
        frame_host,
        H_CODE + H_OFF_MARK_SPIN,
        H_STACK + PAGE_SIZE,
        [H_STACK + 0x800, 1],
        u64::MAX,
    );
    let h = start_vcpu(
        &plat,
        vcpu,
        space,
        H_CODE + H_OFF_JUMP_SP,
        [H_FRAME, lay.vcpu_code_start, 0],
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while read_region_u64_acquire(stack_host, 0x800) != 1 {
        assert!(
            Instant::now() < deadline && !h.is_finished(),
            "guest never reached the frame"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let t = Instant::now();
    plat.kick(vcpu).expect("kick");
    let exit = join_within(h, 15, "unkickable vCPU");
    assert!(
        matches!(exit, Err(PlatformError::Backend(e)) if e == Errno::ESRCH.raw()),
        "{exit:?}"
    );
    assert!(t.elapsed() >= Duration::from_secs(1), "{:?}", t.elapsed());
    let _ = plat.destroy_address_space(space);
}

fn stub_fds(pid: i32) -> usize {
    fs::read_dir(format!("/proc/{pid}/fd"))
        .expect("stub /proc/fd")
        .count()
}

/// The stub keeps backing fds across `map` calls (64-entry fd cache). A released backing is
/// never served again, even when the warden reuses its fd number; a released region cannot
/// be mapped from the cache; with more live backings than cache entries every map still gets
/// its own backing; and the stub's fd table stays bounded and drops released backings.
#[test]
fn systrap_arm64_map_fd_cache_is_never_stale_and_bounded() {
    let _fds = fd_shared();
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("platform"));
    let (space, _, _) = hostile_space(&plat, &host);
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
    let pid = plat.stub_pid(space).expect("pid");
    let load = |va: u64| run_at(&plat, vcpu, space, H_CODE + H_OFF_LOAD, [va, 0]);
    let page = |value: u64| {
        let p = host.alloc_backing(PAGE_SIZE as usize).expect("page");
        write_region_bytes(p.base, 0, &value.to_le_bytes());
        p
    };
    let map = |va: u64, region: RegionId| {
        map_backing(plat.as_ref(), space, va, region, 0, PAGE_SIZE, Prot::READ)
    };
    let va = 0x0100_0000u64;

    // Map, hit, unmap, release: the next backing (often on the same host fd) is never stale.
    for round in 0..100u64 {
        let p = page(0x5eed_0000 + round);
        for _ in 0..2 {
            map(va, p.id).expect("map");
            assert_eq!(
                load(va),
                (Ok(Exit::Syscall), 0x5eed_0000 + round),
                "round {round}"
            );
        }
        plat.unmap(space, GuestRange::new(va, PAGE_SIZE))
            .expect("unmap");
        host.release_region(p.id).expect("release");
    }
    assert!(
        stub_fds(pid) <= 4,
        "dead cache fds stay open: {}",
        stub_fds(pid)
    );

    // Released while still mapped: the guest keeps its pages, but the region cannot be
    // mapped again, and the next backing at the same address is its own.
    let p = page(0xdead);
    map(va, p.id).expect("map");
    host.release_region(p.id).expect("release");
    assert!(map(va + PAGE_SIZE, p.id).is_err(), "released region mapped");
    assert!(
        matches!(load(va + PAGE_SIZE).0, Ok(Exit::Fault { addr, .. }) if addr == va + PAGE_SIZE),
        "nothing may be mapped from a released region"
    );
    assert_eq!(load(va), (Ok(Exit::Syscall), 0xdead));
    let q = page(0xbeef);
    map(va, q.id).expect("map q");
    assert_eq!(load(va), (Ok(Exit::Syscall), 0xbeef));

    // More live backings than cache entries: eviction never mixes them up.
    let pages: Vec<_> = (0..80u64).map(|i| page(0xc000 + i)).collect();
    for round in 0..2 {
        for (i, p) in pages.iter().enumerate() {
            let at = 0x0200_0000 + i as u64 * 0x1_0000;
            map(at, p.id).expect("map");
            assert_eq!(
                load(at),
                (Ok(Exit::Syscall), 0xc000 + i as u64),
                "round {round} page {i}"
            );
        }
        assert!(
            stub_fds(pid) <= 2 + 64,
            "fd cache unbounded: {}",
            stub_fds(pid)
        );
    }
    for p in &pages {
        host.release_region(p.id).expect("release");
    }
    host.release_region(q.id).expect("release q");
    let r = page(0x1234);
    map(va, r.id).expect("map r");
    assert_eq!(load(va), (Ok(Exit::Syscall), 0x1234));
    assert!(
        stub_fds(pid) <= 4,
        "released backings still pinned: {}",
        stub_fds(pid)
    );
    plat.destroy_address_space(space).expect("destroy");
    host.release_region(r.id).expect("release r");
}

unsafe extern "C" {
    fn prlimit(
        pid: core::ffi::c_int,
        resource: core::ffi::c_int,
        new_limit: *const [u64; 2],
        old_limit: *mut [u64; 2],
    ) -> core::ffi::c_int;
}

/// Set the soft limit only (raising a hard limit needs `CAP_SYS_RESOURCE`).
fn set_stub_rlimit(pid: i32, resource: i32, cur: u64) {
    let mut old = [0u64; 2];
    // SAFETY: `old` is a valid writable `struct rlimit`; no new value is passed.
    let rc = unsafe { prlimit(pid, resource, std::ptr::null(), &mut old) };
    assert_eq!(rc, 0, "prlimit({pid}, {resource}) get");
    let lim = [cur.min(old[1]), old[1]];
    // SAFETY: `lim` is a valid `struct rlimit`; no old value is requested.
    let rc = unsafe { prlimit(pid, resource, &lim, std::ptr::null_mut()) };
    assert_eq!(rc, 0, "prlimit({pid}, {resource}, {cur})");
}

fn stub_fd_numbers(pid: i32) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(format!("/proc/{pid}/fd"))
        .expect("stub /proc/fd")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// Review m1 of #485: a cache install whose `dup3` succeeds but whose `mmap` fails (here
/// the stub's `RLIMIT_AS` is its current size) must not leave the backing at a cache fd the
/// warden records as free.
#[test]
fn systrap_arm64_failed_cache_install_leaves_no_untracked_fd() {
    let _fds = fd_shared();
    const RLIMIT_AS: i32 = 9;
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("platform"));
    let (space, _, _) = hostile_space(&plat, &host);
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
    let pid = plat.stub_pid(space).expect("pid");
    let before = stub_fd_numbers(pid);
    let status = fs::read_to_string(format!("/proc/{pid}/status")).expect("status");
    let vm_kib: u64 = status_field(&status, "VmSize:")
        .split_whitespace()
        .next()
        .and_then(|v| v.parse().ok())
        .expect("VmSize");

    let a = host.alloc_backing(PAGE_SIZE as usize).expect("a");
    set_stub_rlimit(pid, RLIMIT_AS, vm_kib * 1024);
    let res = map_backing(
        plat.as_ref(),
        space,
        0x0100_0000,
        a.id,
        0,
        PAGE_SIZE,
        Prot::READ,
    );
    set_stub_rlimit(pid, RLIMIT_AS, u64::MAX);
    assert!(res.is_err(), "map under RLIMIT_AS = VmSize: {res:?}");
    assert_eq!(
        stub_fd_numbers(pid),
        before,
        "untracked cache fd left in the stub"
    );

    let b = host.alloc_backing(PAGE_SIZE as usize).expect("b");
    write_region_bytes(b.base, 0, &0xbbbbu64.to_le_bytes());
    map_backing(
        plat.as_ref(),
        space,
        0x0100_0000,
        b.id,
        0,
        PAGE_SIZE,
        Prot::READ,
    )
    .expect("map b");
    assert_eq!(
        run_at(&plat, vcpu, space, H_CODE + H_OFF_LOAD, [0x0100_0000, 0]),
        (Ok(Exit::Syscall), 0xbbbb)
    );
    plat.destroy_address_space(space).expect("destroy");
    host.release_region(a.id).expect("release a");
    host.release_region(b.id).expect("release b");
}

/// Review m2 of #485: with the stub's `RLIMIT_NOFILE` below the cache fds, `dup3` fails;
/// every map must then fall back to the uncached path instead of failing for good.
#[test]
fn systrap_arm64_low_nofile_limit_falls_back_to_uncached_map() {
    let _fds = fd_shared();
    const RLIMIT_NOFILE: i32 = 7;
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("platform"));
    let (space, _, _) = hostile_space(&plat, &host);
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
    let pid = plat.stub_pid(space).expect("pid");
    set_stub_rlimit(pid, RLIMIT_NOFILE, 18);
    let mut pages = Vec::new();
    for i in 0..6u64 {
        let p = host.alloc_backing(PAGE_SIZE as usize).expect("page");
        write_region_bytes(p.base, 0, &(0x100 + i).to_le_bytes());
        let va = 0x0100_0000 + i * 0x1_0000;
        map_backing(plat.as_ref(), space, va, p.id, 0, PAGE_SIZE, Prot::READ)
            .unwrap_or_else(|e| panic!("map {i} with RLIMIT_NOFILE=18: {e:?}"));
        assert_eq!(
            run_at(&plat, vcpu, space, H_CODE + H_OFF_LOAD, [va, 0]),
            (Ok(Exit::Syscall), 0x100 + i)
        );
        pages.push(p);
    }
    plat.destroy_address_space(space).expect("destroy");
    for p in pages {
        host.release_region(p.id).expect("release");
    }
}

/// Review nit of #532: sibling vCPUs keep zeroing `msg_controllen` in the MM thread's
/// `recvmsg` frame (which makes the kernel drop the descriptor) while the warden maps a
/// device. The device descriptor never stays in the stub, every successful map is the device
/// at offset == address, and a failed one leaves nothing at its address.
#[test]
fn systrap_arm64_raced_device_maps_never_leave_the_descriptor_in_the_stub() {
    let _fds = fd_shared();
    use std::os::unix::fs::{FileExt, MetadataExt};
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("platform"));
    let (space, stack_host, _) = hostile_space(&plat, &host);
    let lay = plat.debug_stub_layout(space).expect("layout");
    let pid = plat.stub_pid(space).expect("pid");
    let worker = plat.new_vcpu(&VcpuConfig::default()).expect("worker");
    let base = 0x1000_0000u64;
    let n = 500u64;
    let dir = TempDir::new("raced-device");
    let dev = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(dir.0.join("device"))
        .expect("device file");
    dev.set_len(base + 2 * n * PAGE_SIZE).expect("size device");
    let ino = dev.metadata().expect("metadata").ino();
    let id = plat
        .registry()
        .register_device_for_test(dev.try_clone().expect("dup").into());
    let device_in_stub = || {
        fs::read_dir(format!("/proc/{pid}/fd"))
            .expect("stub fds")
            .filter_map(|e| fs::metadata(e.ok()?.path()).ok())
            .any(|m| m.ino() == ino && m.dev() == dev.metadata().expect("metadata").dev())
    };

    // `msg_controllen` sits at `sp + 40` of the MM thread's 128-byte `recvmsg` frame.
    write_region_bytes(stack_host, 0x800, &0u64.to_le_bytes());
    let sprayers: Vec<_> = (0..3)
        .map(|_| {
            let v = plat.new_vcpu(&VcpuConfig::default()).expect("sprayer");
            let h = start_vcpu(
                &plat,
                v,
                space,
                H_CODE + H_OFF_SPRAY,
                [lay.mm_stack_top - 128 + 40, 0, H_STACK + 0x800],
            );
            (v, h)
        })
        .collect();
    std::thread::sleep(Duration::from_millis(30));

    let (mut ok, mut failed) = (Vec::new(), Vec::new());
    for i in 0..n {
        let va = base + 2 * i * PAGE_SIZE;
        let res = plat.map(
            space,
            GuestRange::new(va, PAGE_SIZE),
            MapSource::Device(DeviceRange {
                device_id: id,
                offset: va,
                len: PAGE_SIZE,
                cache_mode: CacheMode::Uncached,
            }),
            Prot::READ.union(Prot::WRITE),
        );
        assert!(
            !device_in_stub(),
            "map {i} ({res:?}) left the device in the stub"
        );
        match res {
            Ok(()) => ok.push(va),
            Err(PlatformError::Backend(e)) if e == Errno::ESRCH.raw() || e == Errno::EIO.raw() => {
                panic!("map {i} killed the stub: {res:?}")
            }
            Err(_) => failed.push(va),
        }
    }
    for (v, h) in sprayers {
        let _ = plat.kick(v);
        assert_eq!(join_within(h, 10, "sprayer"), Ok(Exit::Kicked));
    }
    for &va in &ok {
        dev.write_all_at(&(va ^ 0x5a5a).to_le_bytes(), va)
            .expect("pwrite device");
        assert_eq!(
            run_at(&plat, worker, space, H_CODE + H_OFF_LOAD, [va, 0]),
            (Ok(Exit::Syscall), va ^ 0x5a5a),
            "Ok map at {va:#x} is not the device at offset == address"
        );
    }
    for &va in &failed {
        assert!(
            matches!(run_at(&plat, worker, space, H_CODE + H_OFF_LOAD, [va, 0]).0, Ok(Exit::Fault { addr, .. }) if addr == va),
            "failed map at {va:#x} left a mapping"
        );
    }
    plat.destroy_address_space(space).expect("destroy");
}

/// `DyingStubs` sweeps killed stubs without blocking on subsequent space creations and
/// destructions, keeps unreaped stubs bounded by `MAX_DYING_STUBS` (8) during a rapid
/// create/destroy storm, never reuses a stub across spaces, and reaps all remaining live
/// and dying stubs synchronously on `SeccompTrapPlatform::drop` with zero zombies.
#[test]
fn systrap_arm64_dying_stubs_sweep_bounded_and_reap_cleanly_on_drop() {
    let _fds = fd_shared();
    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::new().expect("platform");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x00d0_0000u64;
    let stack_va = 0x00d1_0000u64;
    write_region_insns(mem.base, 0, &[INSN_MOV_X8_GETPID, INSN_SVC0]);

    // 1. Fresh stub after a destroyed space's guest ran, swept on the next space creation.
    let s1 = plat.new_address_space().expect("space 1");
    let pid1 = plat.stub_pid(s1).expect("pid 1");
    map_backing(
        &plat,
        s1,
        code_va,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        &plat,
        s1,
        stack_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");
    let mut r = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    r.pt.x[0] = 42;
    assert_eq!(plat.run(vcpu, s1, &mut r), Ok(Exit::Syscall));
    assert_eq!(r.pt.x[0], 42);
    plat.destroy_address_space(s1).expect("destroy s1");
    assert_pid_reapable_or_gone(pid1);

    let s2 = plat.new_address_space().expect("space 2");
    assert_pid_fully_reaped(pid1);
    let pid2 = plat.stub_pid(s2).expect("pid 2");
    assert_ne!(pid1, pid2);
    plat.destroy_address_space(s2).expect("destroy s2");
    plat.destroy_vcpu(vcpu).expect("destroy vcpu");

    // 2. A 64-space create/destroy storm keeps unreaped stubs bounded by MAX_DYING_STUBS (8),
    //    allowing at most 9 (the 8 held + the one just killed).
    let mut pids = vec![pid2];
    for _ in 0..64 {
        let s = plat.new_address_space().expect("storm space");
        pids.push(plat.stub_pid(s).expect("storm pid"));
        plat.destroy_address_space(s).expect("storm destroy");
        let unreaped = pids.iter().filter(|&&p| is_our_child(p)).count();
        assert!(
            unreaped <= 9,
            "{unreaped} destroyed stubs still unreaped (limit MAX_DYING_STUBS=8)"
        );
    }

    // 3. Create one more live space and drop the platform immediately; every dying and live
    //    stub must be reaped synchronously by `Drop` with zero zombies.
    let live = plat.new_address_space().expect("live space");
    pids.push(plat.stub_pid(live).expect("live pid"));
    drop(plat);

    for pid in pids {
        assert_pid_fully_reaped(pid);
    }
    host.release_region(mem.id).expect("release mem");
}

/// Set in the re-executed test binary that runs the isolated half of
/// `systrap_arm64_pipelined_slot0_destroy_before_run_leaves_zero_leaks`.
const PIPELINED_SLOT0_CHILD_ENV: &str = "RVISOR_SYSTRAP_ARM64_PIPELINED_SLOT0_CHILD";

/// Slot 0 is spawned while `new_address_space` finishes and adopted only by the first
/// `run()`. Destroying spaces (with and without maps) and dropping the platform before any
/// `run()`, whether slot 0's clone is still in flight or already parked, must leave no vCPU
/// process, zombie or fd behind. Runs in a re-executed copy of this test binary that is a
/// child subreaper, so every orphaned vCPU process is reparented to it and must die there.
#[test]
fn systrap_arm64_pipelined_slot0_destroy_before_run_leaves_zero_leaks() {
    const NAME: &str = "systrap_arm64_pipelined_slot0_destroy_before_run_leaves_zero_leaks";
    if std::env::var_os(PIPELINED_SLOT0_CHILD_ENV).is_some() {
        pipelined_slot0_isolated_child();
        return;
    }
    let _fds = fd_shared();
    let tmp = TempDir::new("pipelined-slot0");
    let log_path = tmp.0.join("child.log");
    let log = File::create(&log_path).expect("create child log");
    let mut child = KillOnDrop(
        std::process::Command::new(std::env::current_exe().expect("current_exe"))
            .args(["--exact", NAME, "--include-ignored", "--test-threads=1"])
            .args(["--nocapture"])
            .env(PIPELINED_SLOT0_CHILD_ENV, "1")
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone().expect("clone log fd"))
            .stderr(log)
            .spawn()
            .expect("re-execute test binary"),
    );
    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(st) = child.0.try_wait().expect("try_wait isolated child") {
            break st;
        }
        assert!(
            Instant::now() < deadline,
            "isolated child timed out:\n{}",
            fs::read_to_string(&log_path).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let out = fs::read_to_string(&log_path).unwrap_or_default();
    assert!(status.success(), "isolated child failed ({status}):\n{out}");
    assert!(
        out.contains("1 passed"),
        "isolated child ran no test:\n{out}"
    );
}

/// Every pid that is a child of `parent` per `/proc/<pid>/stat`.
fn children_of(parent: i32) -> Vec<i32> {
    fs::read_dir("/proc")
        .expect("read /proc")
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .filter(|&pid| {
            fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| {
                    let after_comm = stat.rsplit_once(')')?.1.to_owned();
                    after_comm.split_whitespace().nth(1)?.parse::<i32>().ok()
                })
                == Some(parent)
        })
        .collect()
}

/// Reap every child of this (subreaper) process, failing if one is still alive after 5 s.
fn reap_all_children() -> Vec<i32> {
    const WNOHANG: core::ffi::c_int = 1;
    const __WALL: core::ffi::c_int = 0x4000_0000;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut reaped = Vec::new();
    loop {
        let mut status: core::ffi::c_int = 0;
        // SAFETY: `waitpid(-1, WNOHANG | __WALL)` reaps any exited child of this process.
        let rc = unsafe { waitpid(-1, &raw mut status, WNOHANG | __WALL) };
        if rc > 0 {
            reaped.push(rc);
            continue;
        }
        if rc < 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            assert_eq!(err, Errno::ECHILD.raw(), "waitpid(-1) failed");
            return reaped;
        }
        assert!(
            Instant::now() < deadline,
            "children still alive 5s after the platform was dropped: {:?}",
            children_of(std::process::id() as i32)
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn pipelined_slot0_isolated_child() {
    const PR_SET_CHILD_SUBREAPER: core::ffi::c_int = 36;
    unsafe extern "C" {
        fn prctl(option: core::ffi::c_int, ...) -> core::ffi::c_int;
    }
    let on: core::ffi::c_ulong = 1;
    // SAFETY: Plain `prctl` on this process; orphaned descendants reparent to it.
    assert_eq!(unsafe { prctl(PR_SET_CHILD_SUBREAPER, on) }, 0);
    let count_open_fds = || {
        fs::read_dir("/proc/self/fd")
            .expect("read /proc/self/fd")
            .count()
    };
    let host = LinuxHost::new();
    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x00c0_0000u64;
    let stack_va = 0x00c1_0000u64;
    write_region_insns(mem.base, 0, &[INSN_MOV_X8_GETPID, INSN_SVC0]);
    let map_both = |plat: &SeccompTrapPlatform, s: SpaceId| {
        map_backing(
            plat,
            s,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            plat,
            s,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");
    };

    // Warm up the process-lifetime state (stub spawner thread, sealed code memfd) with one
    // full cycle, including a run, so the fd baseline below is exact.
    {
        let plat = SeccompTrapPlatform::new().expect("warm-up platform");
        let s = plat.new_address_space().expect("warm-up space");
        map_both(&plat, s);
        let v = plat.new_vcpu(&VcpuConfig::default()).expect("warm-up vcpu");
        let mut r = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        r.pt.x[0] = 7;
        assert_eq!(plat.run(v, s, &mut r), Ok(Exit::Syscall));
        assert_eq!(r.pt.x[0], 7);
        plat.destroy_vcpu(v).expect("warm-up destroy_vcpu");
        plat.destroy_address_space(s).expect("warm-up destroy");
    }
    let warm_reaped = reap_all_children();
    assert!(
        warm_reaped.is_empty(),
        "warm-up cycle left reparented slot/orphan processes after drop: {warm_reaped:?}"
    );
    let warm_deadline = Instant::now() + Duration::from_secs(2);
    while open_fds()
        .values()
        .any(|t| t.contains("rvisor-arm64-systrap-shm") || t.contains("rvisor-arm64-systrap-reply"))
        && Instant::now() < warm_deadline
    {
        std::thread::sleep(Duration::from_millis(1));
    }
    let fds_before = count_open_fds();

    let plat = SeccompTrapPlatform::new().expect("platform");
    let mut stubs = Vec::new();
    let mut parked_slot0 = Vec::new();
    for i in 0..32u32 {
        let s = plat.new_address_space().expect("space");
        let pid = plat.stub_pid(s).expect("stub pid");
        stubs.push(pid);
        if i % 2 == 1 {
            map_both(&plat, s);
        }
        if i % 4 == 3 {
            // Let slot 0's clone land first, so destroy kills a parked, never-adopted vCPU
            // process; the other cycles destroy while the clone may still be in flight.
            let deadline = Instant::now() + Duration::from_secs(2);
            let tid = loop {
                if let [tid] = children_of(pid)[..] {
                    break tid;
                }
                assert!(
                    Instant::now() < deadline,
                    "slot 0 of stub {pid} never spawned"
                );
                std::thread::sleep(Duration::from_micros(200));
            };
            parked_slot0.push(tid);
        }
        plat.destroy_address_space(s).expect("destroy before run");
    }
    // Live spaces whose slot 0 was never adopted, torn down by the platform's `Drop`.
    for i in 0..4 {
        let s = plat.new_address_space().expect("live space");
        stubs.push(plat.stub_pid(s).expect("live stub pid"));
        if i % 2 == 0 {
            map_both(&plat, s);
        }
    }
    drop(plat);

    for &pid in &stubs {
        assert_pid_fully_reaped(pid);
    }
    for &tid in &parked_slot0 {
        assert_vcpu_process_gone(tid);
    }
    let reaped = reap_all_children();
    assert!(
        reaped.is_empty(),
        "platform left reparented slot/orphan processes after drop: {reaped:?}"
    );
    let settle_deadline = Instant::now() + Duration::from_secs(5);
    let mut fds_after = count_open_fds();
    while fds_after > fds_before && Instant::now() < settle_deadline {
        std::thread::sleep(Duration::from_millis(1));
        fds_after = count_open_fds();
    }
    assert_eq!(
        fds_after, fds_before,
        "fd leak across 36 never-run spaces: before={fds_before}, after={fds_after}"
    );
    host.release_region(mem.id).expect("release mem");
}

/// Regression test for the lazy slot-0 adoption PID-recycling TOCTOU: if the stub is
/// externally `SIGKILL`ed after slot 0 has parked in `STATE_STUB_READY` but before the
/// first `run()`, `run()` must reject the dead stub with `ESRCH` without adopting or
/// signaling a dead/recycled `tid`, and both the first and any follow-up `run()` fail
/// cleanly.
#[test]
fn systrap_arm64_pipelined_slot0_external_kill_before_first_run_returns_esrch() {
    let _fds = fd_shared();
    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::new().expect("platform");
    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x00c2_0000u64;
    let stack_va = 0x00c3_0000u64;
    write_region_insns(mem.base, 0, &[INSN_MOV_X8_GETPID, INSN_SVC0]);

    let space = plat.new_address_space().expect("space");
    let stub_pid = plat.stub_pid(space).expect("stub_pid");
    map_backing(
        &plat,
        space,
        code_va,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        &plat,
        space,
        stack_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    // Wait until slot 0 has cloned (so `spawn_ack_seq == 1` and `spawn_ret` is published),
    // then kill the stub externally before the first `run()`.
    let deadline = Instant::now() + Duration::from_secs(2);
    let slot0_tid = loop {
        if let [tid] = children_of(stub_pid)[..] {
            break tid;
        }
        assert!(
            Instant::now() < deadline,
            "slot 0 of stub {stub_pid} never spawned"
        );
        std::thread::sleep(Duration::from_micros(200));
    };
    // Give slot 0 a moment to reach `STATE_STUB_READY` so both fast paths are armed.
    std::thread::sleep(Duration::from_millis(2));

    // SAFETY: `stub_pid` is our live child stub process.
    assert_eq!(unsafe { kill(stub_pid, SIGKILL) }, 0);
    assert_pid_reapable_or_gone(stub_pid);
    let slot_deadline = Instant::now() + Duration::from_secs(2);
    while std::path::Path::new(&format!("/proc/{slot0_tid}")).exists()
        && Instant::now() < slot_deadline
    {
        std::thread::sleep(Duration::from_millis(1));
    }

    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
    let mut regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Err(PlatformError::Backend(Errno::ESRCH.raw()))
    );
    // Second `run()` after failed adoption must also fail cleanly with ESRCH.
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Err(PlatformError::Backend(Errno::ESRCH.raw()))
    );

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    assert_pid_fully_reaped(stub_pid);

    // Subcase 2: kill slot 0 directly while the stub stays alive so the stub auto-reaps
    // slot 0 (`SIGCHLD = SIG_IGN`); `adopt_spawned` must reject adoption with `ESRCH`.
    {
        let s2 = plat.new_address_space().expect("space 2");
        let stub2 = plat.stub_pid(s2).expect("stub_pid 2");
        let dl = Instant::now() + Duration::from_secs(2);
        let tid2 = loop {
            if let [tid] = children_of(stub2)[..] {
                break tid;
            }
            assert!(Instant::now() < dl, "slot 0 of stub {stub2} never spawned");
            std::thread::sleep(Duration::from_micros(200));
        };
        std::thread::sleep(Duration::from_millis(2));
        // SAFETY: `tid2` is slot 0, a child of our stub `stub2`.
        assert_eq!(unsafe { kill(tid2, SIGKILL) }, 0);
        // Wait until `tid2` is auto-reaped by `stub2` (gone completely, never a zombie).
        assert_vcpu_process_gone(tid2);

        let v2 = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu 2");
        let mut r2 = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        assert_eq!(
            plat.run(v2, s2, &mut r2),
            Err(PlatformError::Backend(Errno::ESRCH.raw()))
        );
        plat.destroy_vcpu(v2).expect("destroy_vcpu 2");
        plat.destroy_address_space(s2)
            .expect("destroy_address_space 2");
        assert_pid_fully_reaped(stub2);
    }

    host.release_region(mem.id).expect("release mem");
}

// Arm permits DC CVAU to complete without translating its VA. Probe an
// unmapped address in an isolated native child on this CPU before requiring
// the same outcome from the guest. The parent retains its own mapping.
fn native_unmapped_cvau_faults(mapped: usize) -> bool {
    use std::os::unix::process::ExitStatusExt;

    unsafe extern "C" {
        fn fork() -> i32;
        fn munmap(addr: *mut core::ffi::c_void, length: usize) -> i32;
        fn _exit(status: i32) -> !;
    }

    // SAFETY: the child only unmaps its private copy of a live, page-aligned
    // host mapping, executes the probe, and exits without touching Rust state.
    let pid = unsafe { fork() };
    assert!(pid >= 0, "fork native DC CVAU probe failed");
    if pid == 0 {
        unsafe {
            if munmap(mapped as *mut core::ffi::c_void, PAGE_SIZE as usize) != 0 {
                _exit(2);
            }
            core::arch::asm!("dc cvau, {addr}", "dsb ish", addr = in(reg) mapped, options(nostack));
            _exit(0);
        }
    }
    let mut raw = 0;
    loop {
        // SAFETY: pid identifies our child and raw is a live status slot.
        if unsafe { waitpid(pid, &mut raw, 0) } == pid {
            break;
        }
        assert_eq!(
            std::io::Error::last_os_error().kind(),
            std::io::ErrorKind::Interrupted
        );
    }
    let status = std::process::ExitStatus::from_raw(raw);
    if status.success() {
        return false;
    }
    assert_eq!(
        status.signal(),
        Some(SIGSEGV),
        "native DC CVAU probe: {status}"
    );
    true
}

#[test]
fn k3_cache_maintenance_and_dczva_fault_access_classification() {
    let _fd = fd_shared();
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat =
        SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("SeccompTrapPlatform");
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_va = 0x00e0_0000u64;
    let stack_va = 0x00e1_0000u64;
    let target_va = 0x00e2_0000u64;
    let unmapped_va = 0x00e3_0000u64;

    let code_mem = host.alloc_backing(PAGE_SIZE as usize).expect("code mem");
    let stack_mem = host.alloc_backing(PAGE_SIZE as usize).expect("stack mem");
    let ro_mem = host.alloc_backing(PAGE_SIZE as usize).expect("ro mem");

    // Sequence A (+0):  dc cvau, x0; mov x8, #SYS_GETPID; svc #0
    // Sequence B (+12): dc zva, x0;  mov x8, #SYS_GETPID; svc #0
    let code: [u32; 6] = [
        0xD50B_7B20, // dc cvau, x0
        0xD280_1588, // mov x8, #172 (SYS_GETPID)
        0xD400_0001, // svc #0
        0xD50B_7420, // dc zva, x0
        0xD280_1588, // mov x8, #172 (SYS_GETPID)
        0xD400_0001, // svc #0
    ];
    // SAFETY: `code_mem.base` points to `PAGE_SIZE` writable bytes.
    unsafe {
        let dst = core::slice::from_raw_parts_mut(code_mem.base as *mut u32, code.len());
        dst.copy_from_slice(&code);
    }

    plat.map(
        space,
        GuestRange {
            start: code_va,
            len: PAGE_SIZE,
        },
        MapSource::Extents(ExtentRun {
            region: code_mem.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    plat.map(
        space,
        GuestRange {
            start: stack_va,
            len: PAGE_SIZE,
        },
        MapSource::Extents(ExtentRun {
            region: stack_mem.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    // If DC CVAU translates the address, Linux classifies WnR=1, CM=1
    // as a read fault. Otherwise the guest reaches the following syscall.
    let mut regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    regs.pt.x[0] = target_va;
    let expected = if native_unmapped_cvau_faults(ro_mem.base) {
        Exit::Fault {
            addr: target_va,
            access: Access::READ,
        }
    } else {
        Exit::Syscall
    };
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(expected));

    // 2. After mapping `target_va` strictly read-only (`Prot::READ`), `dc cvau` completes cleanly.
    plat.map(
        space,
        GuestRange {
            start: target_va,
            len: PAGE_SIZE,
        },
        MapSource::Extents(ExtentRun {
            region: ro_mem.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ,
    )
    .expect("map target RO");
    if expected == Exit::Syscall {
        assert_eq!(regs.pt.x[8], syscall::SYS_GETPID);
        regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        regs.pt.x[0] = target_va;
    }
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Syscall),
        "dc cvau must succeed once target page is mapped PROT_READ"
    );
    assert_eq!(regs.pt.x[8], syscall::SYS_GETPID);

    // 3. `dc zva, x0` (when permitted at EL0) sets `WnR = 1, CM = 0` and MUST stay `Access::WRITE`
    //    on both a `PROT_READ`-only page (`SEGV_ACCERR`) and an unmapped page (`SEGV_MAPERR`).
    if rvisor_kernel_platform::arm64_host_info()
        .dczid_block_bytes
        .is_some()
    {
        for fault_va in [target_va, unmapped_va] {
            let mut zva_regs = Arm64::init_user_regs(code_va + 12, stack_va + PAGE_SIZE);
            zva_regs.pt.x[0] = fault_va;
            assert_eq!(
                plat.run(vcpu, space, &mut zva_regs),
                Ok(Exit::Fault {
                    addr: fault_va,
                    access: Access::WRITE,
                }),
                "dc zva on {fault_va:#x} must report Access::WRITE"
            );
        }
    }

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(ro_mem.id).expect("release ro");
    host.release_region(stack_mem.id).expect("release stack");
    host.release_region(code_mem.id).expect("release code");
}

#[test]
fn systrap_arm64_reset_vcpu_unknown_never_ran_reuse_and_slot_release() {
    let _fds = fd_shared();
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat =
        SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("SeccompTrapPlatform");

    // Unknown id returns InvalidArgument.
    assert_eq!(
        plat.reset_vcpu(VcpuId(999_999)),
        Err(PlatformError::InvalidArgument)
    );

    let space_a = plat.new_address_space().expect("space A");
    let space_b = plat.new_address_space().expect("space B");
    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(11),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    // Resetting a vCPU that never ran succeeds and leaves it runnable.
    plat.reset_vcpu(vcpu).expect("reset before first run");

    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x0010_0000u64;
    let stack_va = 0x0011_0000u64;
    write_region_insns(
        mem.base,
        0,
        &[INSN_MRS_X9_TPIDR_EL0, INSN_MSR_TPIDR_EL0_X10, INSN_SVC0],
    );
    for space in [space_a, space_b] {
        map_backing(
            &plat,
            space,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            &plat,
            space,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");
    }

    let run_basic = |space: SpaceId, seed: u64| {
        let mut regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        regs.pt.x[8] = syscall::SYS_WRITE;
        regs.pt.x[0] = 1 + seed;
        regs.pt.x[1] = 0x1111_0000_0000_0000 | seed;
        regs.pt.x[2] = 13 + seed;
        regs.pt.x[3] = 0x3333 ^ seed;
        regs.pt.x[4] = 0x4444 ^ seed;
        regs.pt.x[5] = 0x5555 ^ seed;
        regs.pt.x[7] = 0x7777_8888_9999_0000 | seed;
        let tls_in = 0x0000_1234_5678_0000 | (seed << 4);
        let tls_out = 0x0000_ABCD_EF01_0000 | (seed << 4);
        regs.pt.x[10] = tls_out;
        regs.tpidr_el0 = tls_in;

        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(Arm64::syscall_nr(&regs), syscall::SYS_WRITE);
        assert_eq!(regs.pt.pc, code_va + 12);
        assert_eq!(regs.pt.x[0], 1 + seed);
        assert_eq!(regs.pt.x[1], 0x1111_0000_0000_0000 | seed);
        assert_eq!(regs.pt.x[2], 13 + seed);
        assert_eq!(regs.pt.x[3], 0x3333 ^ seed);
        assert_eq!(regs.pt.x[4], 0x4444 ^ seed);
        assert_eq!(regs.pt.x[5], 0x5555 ^ seed);
        assert_eq!(regs.pt.x[7], 0x7777_8888_9999_0000 | seed);
        assert_eq!(regs.pt.x[9], tls_in);
        assert_eq!(regs.tpidr_el0, tls_out);
    };

    // Run in A, reset, then run in B and again in A.
    run_basic(space_a, 1);
    let slot_a_before = plat
        .debug_vcpu_slot(space_a, vcpu)
        .expect("vcpu bound in A before reset");
    plat.reset_vcpu(vcpu).expect("reset after run in A");
    assert!(
        plat.debug_vcpu_slot(space_a, vcpu).is_none(),
        "vcpu slot in A must be unbound after reset_vcpu"
    );

    // Another vCPU running in A receives the exact slot returned to A's free list.
    let vcpu2 = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu2");
    let mut regs2 = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    regs2.pt.x[8] = syscall::SYS_GETPID;
    assert_eq!(plat.run(vcpu2, space_a, &mut regs2), Ok(Exit::Syscall));
    let slot_a_vcpu2 = plat
        .debug_vcpu_slot(space_a, vcpu2)
        .expect("vcpu2 bound in A");
    assert_eq!(slot_a_vcpu2.index, slot_a_before.index);
    assert_eq!(slot_a_vcpu2.tid, slot_a_before.tid);

    // While vcpu2 still holds vcpu's old slot in A, run vcpu directly in A as its first run
    // after reset; it must bind a different slot rather than hitting a stale per-vCPU cache.
    run_basic(space_a, 2);
    let slot_a_after = plat
        .debug_vcpu_slot(space_a, vcpu)
        .expect("vcpu bound in A after reset");
    assert_ne!(slot_a_after.index, slot_a_vcpu2.index);
    assert_ne!(slot_a_after.tid, slot_a_vcpu2.tid);

    plat.reset_vcpu(vcpu2).expect("reset vcpu2");
    assert!(plat.debug_vcpu_slot(space_a, vcpu2).is_none());

    // Now the original reset vCPU runs cleanly in B, then again in A.
    run_basic(space_b, 3);
    run_basic(space_a, 4);

    plat.destroy_vcpu(vcpu2).expect("destroy vcpu2");
    plat.destroy_vcpu(vcpu).expect("destroy vcpu");
    plat.destroy_address_space(space_b).expect("destroy B");
    plat.destroy_address_space(space_a).expect("destroy A");
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_arm64_reset_vcpu_clears_latched_kick() {
    let _fds = fd_shared();
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat =
        SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("SeccompTrapPlatform");
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x0014_0000u64;
    let stack_va = 0x0015_0000u64;
    write_region_insns(mem.base, 0, &[INSN_MOV_X8_GETPID, INSN_SVC0]);
    map_backing(
        &plat,
        space,
        code_va,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        &plat,
        space,
        stack_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    // Control: without reset_vcpu, a pre-latched kick causes the next run to return Exit::Kicked.
    let mut regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    plat.kick(vcpu).expect("control pre-kick");
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Kicked));
    assert_eq!(regs.pt.pc, code_va);

    // Pre-latched kick before any slot is bound is cleared by reset_vcpu.
    plat.kick(vcpu).expect("pre-kick before bind");
    plat.reset_vcpu(vcpu).expect("reset clears kick");
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(Arm64::syscall_nr(&regs), syscall::SYS_GETPID);
    assert_eq!(regs.pt.pc, code_va + 8);

    // Pre-latched kick after the vCPU has run and bound a slot is also cleared by reset_vcpu.
    regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    plat.kick(vcpu).expect("pre-kick after bind");
    plat.reset_vcpu(vcpu).expect("reset clears kick after bind");
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(Arm64::syscall_nr(&regs), syscall::SYS_GETPID);
    assert_eq!(regs.pt.pc, code_va + 8);

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space).expect("destroy_space");
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_arm64_reset_vcpu_fp_isolation_and_destroyed_space() {
    let _fds = fd_shared();
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat =
        SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("SeccompTrapPlatform");
    let space_a = plat.new_address_space().expect("space A");
    let space_b = plat.new_address_space().expect("space B");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x0020_0000u64;
    let stack_va = 0x0021_0000u64;
    write_region_insns(mem.base, 0, &PAYLOAD_NEON_LOOP);
    for space in [space_a, space_b] {
        map_backing(
            &plat,
            space,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            &plat,
            space,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");
    }

    let make_fp = |base: u64, v0: [u64; 2], v1: [u64; 2], fpsr: u32, fpcr: u32| {
        let mut fp = FpState::default();
        for (i, slot) in fp.vregs.iter_mut().enumerate() {
            *slot = [
                base.wrapping_add((i as u64) * 3 + 1),
                base.wrapping_add((i as u64) * 5 + 2),
            ];
        }
        fp.vregs[0] = v0;
        fp.vregs[1] = v1;
        fp.vregs[4] = [1.5f64.to_bits(), (-2.25f64).to_bits()];
        fp.vregs[5] = [2.25f64.to_bits(), 5.5f64.to_bits()];
        fp.fpsr = fpsr;
        fp.fpcr = fpcr;
        fp
    };

    // 1. Run in A with FP image X live in A's slot.
    let fp_x = make_fp(
        0xAAAA_0000,
        [100, 200],
        [300, 400],
        0x0800_0010,
        0x01C0_0000,
    );
    plat.set_fp_state(vcpu, &fp_x.to_le_bytes())
        .expect("set fp X");
    let mut regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    assert_eq!(plat.run(vcpu, space_a, &mut regs), Ok(Exit::Syscall));

    // 2. Reset, install Y, run in B then directly in A (no intervening get_fp_state):
    //    B observes Y (v0 = [10,20]+[30,40] = [40,60]), then A observes B's live output
    //    (v0 = [40,60]+[30,40] = [70,100], v2 = [100,140]), never X.
    plat.reset_vcpu(vcpu).expect("reset_vcpu 1");
    let fp_y = make_fp(0xBBBB_0000, [10, 20], [30, 40], 0x0800_0000, 0x0180_0000);
    plat.set_fp_state(vcpu, &fp_y.to_le_bytes())
        .expect("set fp Y");

    regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    assert_eq!(plat.run(vcpu, space_b, &mut regs), Ok(Exit::Syscall));
    regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    assert_eq!(plat.run(vcpu, space_a, &mut regs), Ok(Exit::Syscall));

    let mut out = [0u8; FpState::SIZE];
    plat.get_fp_state(vcpu, &mut out)
        .expect("get fp after B->A");
    let got_ba = FpState::from_le_bytes(&out);
    assert_eq!(got_ba.vregs[0], [70, 100]);
    assert_eq!(got_ba.vregs[2], [100, 140]);
    assert_eq!(got_ba.vregs[3], [3.75f64.to_bits(), 3.25f64.to_bits()]);
    for i in [1usize, 4, 5].into_iter().chain(6..32) {
        assert_eq!(got_ba.vregs[i], fp_y.vregs[i], "v{i} mismatch after B->A");
    }
    assert_eq!(got_ba.fpsr, fp_y.fpsr);
    assert_eq!(got_ba.fpcr, fp_y.fpcr);

    // 3. Also verify get_fp_state directly after B, then after A.
    plat.reset_vcpu(vcpu).expect("reset_vcpu 2");
    let fp_y2 = make_fp(0xCCCC_0000, [5, 7], [11, 13], 0x0800_0010, 0x01C0_0000);
    plat.set_fp_state(vcpu, &fp_y2.to_le_bytes())
        .expect("set fp Y2");
    regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    assert_eq!(plat.run(vcpu, space_b, &mut regs), Ok(Exit::Syscall));
    plat.get_fp_state(vcpu, &mut out).expect("get fp after B");
    let got_b = FpState::from_le_bytes(&out);
    assert_eq!(got_b.vregs[0], [16, 20]);
    assert_eq!(got_b.vregs[2], [27, 33]);
    assert_eq!(got_b.vregs[31], fp_y2.vregs[31]);

    regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    assert_eq!(plat.run(vcpu, space_a, &mut regs), Ok(Exit::Syscall));
    plat.get_fp_state(vcpu, &mut out).expect("get fp after A");
    let got_a = FpState::from_le_bytes(&out);
    assert_eq!(got_a.vregs[0], [27, 33]);
    assert_eq!(got_a.vregs[2], [38, 46]);
    assert_eq!(got_a.vregs[31], fp_y2.vregs[31]);

    // 4. After reset_vcpu (with FP live in A), destroy A; get_fp_state, set_fp_state,
    //    and run in B must all succeed with nothing still pointing into A.
    plat.reset_vcpu(vcpu).expect("reset before destroy A");
    plat.destroy_address_space(space_a).expect("destroy A");
    plat.get_fp_state(vcpu, &mut out)
        .expect("get_fp_state after destroy A");
    let fp_y3 = make_fp(0xDDDD_0000, [1, 2], [3, 4], 0x0800_0000, 0x0180_0000);
    plat.set_fp_state(vcpu, &fp_y3.to_le_bytes())
        .expect("set_fp_state after destroy A");
    regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    assert_eq!(plat.run(vcpu, space_b, &mut regs), Ok(Exit::Syscall));
    plat.get_fp_state(vcpu, &mut out)
        .expect("get_fp_state after run in B");
    let got_b3 = FpState::from_le_bytes(&out);
    assert_eq!(got_b3.vregs[0], [4, 6]);
    assert_eq!(got_b3.vregs[2], [7, 10]);
    assert_eq!(got_b3.vregs[31], fp_y3.vregs[31]);

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space_b).expect("destroy B");
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_arm64_reset_vcpu_concurrent_shared_private_and_space_churn() {
    let _fds = fd_shared();
    const WORKERS: usize = 4;
    const ROUNDS: u64 = 16;
    const DEADLINE_SECS: u64 = 120;

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = Arc::new(
        SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("SeccompTrapPlatform"),
    );

    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x0018_0000u64;
    let stack_va = 0x0019_0000u64;
    write_region_insns(mem.base, 0, &[INSN_MOV_X8_GETPID, INSN_SVC0]);

    let map_space = |space: SpaceId| {
        map_backing(
            plat.as_ref(),
            space,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            plat.as_ref(),
            space,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");
    };

    let shared_space = plat.new_address_space().expect("shared space");
    map_space(shared_space);

    let mut private_spaces = Vec::with_capacity(WORKERS);
    let mut vcpus = Vec::with_capacity(WORKERS);
    for _ in 0..WORKERS {
        let priv_space = plat.new_address_space().expect("private space");
        map_space(priv_space);
        private_spaces.push(priv_space);
        vcpus.push(plat.new_vcpu(&VcpuConfig::default()).expect("worker vcpu"));
    }

    let deadline = Instant::now() + Duration::from_secs(DEADLINE_SECS);
    let start_barrier = Arc::new(Barrier::new(WORKERS + 1));
    let done = Arc::new(AtomicBool::new(false));

    let churn_plat = Arc::clone(&plat);
    let churn_barrier = Arc::clone(&start_barrier);
    let churn_done = Arc::clone(&done);
    let churn_handle = std::thread::spawn(move || {
        churn_barrier.wait();
        let mut created = 0u64;
        loop {
            assert!(
                Instant::now() < deadline,
                "space churn thread exceeded {DEADLINE_SECS}s deadline after {created} spaces"
            );
            let s = churn_plat
                .new_address_space()
                .expect("churn new_address_space");
            churn_plat
                .destroy_address_space(s)
                .expect("churn destroy_address_space");
            created += 1;
            if churn_done.load(Ordering::Acquire) {
                break;
            }
        }
        created
    });

    struct ChurnGuard {
        done: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<u64>>,
        deadline_secs: u64,
    }

    impl ChurnGuard {
        fn stop_and_join(mut self) -> u64 {
            self.done.store(true, Ordering::Release);
            let handle = self.handle.take().expect("churn handle present");
            join_within(handle, self.deadline_secs, "space churn thread")
        }
    }

    impl Drop for ChurnGuard {
        fn drop(&mut self) {
            self.done.store(true, Ordering::Release);
            if let Some(handle) = self.handle.take() {
                if std::thread::panicking() {
                    let deadline = Instant::now() + Duration::from_secs(self.deadline_secs);
                    while !handle.is_finished() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    if handle.is_finished() {
                        let _ = handle.join();
                    }
                } else {
                    let _ = join_within(handle, self.deadline_secs, "space churn thread");
                }
            }
        }
    }

    let churn_guard = ChurnGuard {
        done: Arc::clone(&done),
        handle: Some(churn_handle),
        deadline_secs: DEADLINE_SECS,
    };

    let mut worker_handles = Vec::with_capacity(WORKERS);
    for worker_idx in 0..WORKERS {
        let plat = Arc::clone(&plat);
        let barrier = Arc::clone(&start_barrier);
        let vcpu = vcpus[worker_idx];
        let priv_space = private_spaces[worker_idx];
        worker_handles.push(std::thread::spawn(move || {
            barrier.wait();
            for round in 0..ROUNDS {
                assert!(
                    Instant::now() < deadline,
                    "worker {worker_idx} exceeded {DEADLINE_SECS}s deadline at round {round}"
                );
                let mut regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
                regs.pt.x[0] = ((worker_idx as u64) << 16) | round;
                assert_eq!(plat.run(vcpu, shared_space, &mut regs), Ok(Exit::Syscall));
                assert_eq!(Arm64::syscall_nr(&regs), syscall::SYS_GETPID);
                assert_eq!(regs.pt.pc, code_va + 8);
                assert_eq!(regs.pt.x[0], ((worker_idx as u64) << 16) | round);

                plat.reset_vcpu(vcpu).expect("reset after shared run");

                let mut regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
                regs.pt.x[0] = ((worker_idx as u64) << 16) | round | 0x8000;
                assert_eq!(plat.run(vcpu, priv_space, &mut regs), Ok(Exit::Syscall));
                assert_eq!(Arm64::syscall_nr(&regs), syscall::SYS_GETPID);
                assert_eq!(regs.pt.pc, code_va + 8);
                assert_eq!(regs.pt.x[0], ((worker_idx as u64) << 16) | round | 0x8000);

                plat.reset_vcpu(vcpu).expect("reset after private run");
            }
        }));
    }

    for (idx, h) in worker_handles.into_iter().enumerate() {
        join_within(h, DEADLINE_SECS, &format!("reset_vcpu worker {idx}"));
    }
    let churned = churn_guard.stop_and_join();
    assert!(churned > 0, "churn thread should create at least one space");

    for vcpu in vcpus {
        plat.destroy_vcpu(vcpu).expect("destroy worker vcpu");
    }
    for priv_space in private_spaces {
        plat.destroy_address_space(priv_space)
            .expect("destroy private space");
    }
    plat.destroy_address_space(shared_space)
        .expect("destroy shared space");
    host.release_region(mem.id).expect("release mem");
}

fn parse_stub_maps(pid: i32) -> Vec<(u64, u64, String)> {
    let maps = fs::read_to_string(format!("/proc/{pid}/maps")).expect("read stub maps");
    maps.lines()
        .filter_map(|line| {
            let mut cols = line.split_whitespace();
            let (lo_hex, hi_hex) = cols.next()?.split_once('-')?;
            let perms = cols.next()?.to_owned();
            let lo = u64::from_str_radix(lo_hex, 16).ok()?;
            let hi = u64::from_str_radix(hi_hex, 16).ok()?;
            Some((lo, hi, perms))
        })
        .collect()
}

fn assert_maps_range_perms(entries: &[(u64, u64, String)], start: u64, end: u64, want_perms: &str) {
    let mut cursor = start;
    for (lo, hi, perms) in entries {
        if *hi <= start || *lo >= end {
            continue;
        }
        assert_eq!(
            perms, want_perms,
            "unexpected perms {perms} for [{lo:#x}, {hi:#x}) inside [{start:#x}, {end:#x})"
        );
        assert!(
            *lo <= cursor,
            "gap in stub maps at {cursor:#x} before [{lo:#x}, {hi:#x})"
        );
        cursor = cursor.max((*hi).min(end));
    }
    assert_eq!(
        cursor, end,
        "incomplete stub maps coverage for [{start:#x}, {end:#x}): reached {cursor:#x}"
    );
}

#[test]
fn systrap_arm64_unmap_multi_gib_sparse_mappings_across_chunk_boundaries() {
    let _fds = fd_shared();
    const CHUNK: u64 = 64 * 1024 * 1024;
    const RANGE_START: u64 = 0x1000_0000;
    const RANGE_LEN: u64 = 2 * 1024 * 1024 * 1024 + 3 * PAGE_SIZE;
    const RANGE_END: u64 = RANGE_START + RANGE_LEN;
    const BELOW_VA: u64 = RANGE_START - PAGE_SIZE;
    const ABOVE_VA: u64 = RANGE_END;
    const CODE_VA: u64 = 0x0040_0000;
    const STACK_VA: u64 = 0x0041_0000;
    const MAGIC_BELOW: u64 = 0x1122_3344_5566_7788;
    const MAGIC_ABOVE: u64 = 0x8877_6655_4433_2211;
    const MAGIC_INSIDE: u64 = 0xCAFE_BABE_DEAD_BEEF;

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat =
        SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("SeccompTrapPlatform");
    let space = plat.new_address_space().expect("new_address_space");
    let stub_pid = plat.stub_pid(space).expect("stub_pid");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_reg = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("code_reg");
    write_region_insns(
        code_reg.base,
        0,
        &[INSN_LDR_X1_X0, INSN_MOV_X8_GETPID, INSN_SVC0],
    );
    map_backing(
        &plat,
        space,
        CODE_VA,
        code_reg.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        &plat,
        space,
        STACK_VA,
        code_reg.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    let guard_reg = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("guard_reg");
    write_region_bytes(guard_reg.base, 0, &MAGIC_BELOW.to_le_bytes());
    write_region_bytes(
        guard_reg.base,
        PAGE_SIZE as usize,
        &MAGIC_ABOVE.to_le_bytes(),
    );
    map_backing(
        &plat,
        space,
        BELOW_VA,
        guard_reg.id,
        0,
        PAGE_SIZE,
        Prot::READ,
    )
    .expect("map below guard");
    map_backing(
        &plat,
        space,
        ABOVE_VA,
        guard_reg.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ,
    )
    .expect("map above guard");

    let small_reg = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("small_reg");
    write_region_bytes(small_reg.base, 0, &MAGIC_INSIDE.to_le_bytes());
    write_region_bytes(
        small_reg.base,
        PAGE_SIZE as usize,
        &MAGIC_INSIDE.to_le_bytes(),
    );

    // Map start edge, trailing partial-piece end edge, 2-page mappings straddling 64 MiB chunk
    // boundaries, and 256 small mappings spread across the full 2 GiB+ range with gaps.
    map_backing(
        &plat,
        space,
        RANGE_START,
        small_reg.id,
        0,
        PAGE_SIZE,
        Prot::READ,
    )
    .expect("map start edge");
    map_backing(
        &plat,
        space,
        RANGE_END - PAGE_SIZE,
        small_reg.id,
        0,
        PAGE_SIZE,
        Prot::READ,
    )
    .expect("map end edge");
    for k in [1u64, 2, 16, 31] {
        let straddle = RANGE_START + k * CHUNK - PAGE_SIZE;
        map_backing(
            &plat,
            space,
            straddle,
            small_reg.id,
            0,
            2 * PAGE_SIZE,
            Prot::READ,
        )
        .expect("map boundary straddler");
    }
    for i in 0u64..256 {
        let va = RANGE_START + i * (8 * 1024 * 1024) + 4 * PAGE_SIZE;
        map_backing(&plat, space, va, small_reg.id, 0, PAGE_SIZE, Prot::READ)
            .expect("map sparse page");
    }

    let before_entries = parse_stub_maps(stub_pid);
    let inside_before = before_entries
        .iter()
        .filter(|(lo, hi, _)| *lo < RANGE_END && *hi > RANGE_START)
        .count();
    assert!(
        inside_before >= 260,
        "expected >= 260 stub mappings inside range before unmap, got {inside_before}"
    );

    let run_read = |addr: u64| {
        let mut regs = Arm64::init_user_regs(CODE_VA, STACK_VA + PAGE_SIZE);
        regs.pt.x[0] = addr;
        let exit = plat.run(vcpu, space, &mut regs).expect("run guest read");
        (exit, regs.pt.x[1])
    };

    assert_eq!(run_read(BELOW_VA), (Exit::Syscall, MAGIC_BELOW));
    assert_eq!(run_read(RANGE_START + CHUNK), (Exit::Syscall, MAGIC_INSIDE));
    assert_eq!(
        run_read(RANGE_END - PAGE_SIZE),
        (Exit::Syscall, MAGIC_INSIDE)
    );
    assert_eq!(run_read(ABOVE_VA), (Exit::Syscall, MAGIC_ABOVE));

    plat.unmap(space, GuestRange::new(RANGE_START, RANGE_LEN))
        .expect("single multi-GiB unmap");

    let after_entries = parse_stub_maps(stub_pid);
    for (lo, hi, perms) in &after_entries {
        assert!(
            *hi <= RANGE_START || *lo >= RANGE_END,
            "stub mapping [{lo:#x}, {hi:#x}) ({perms}) survived inside unmapped [{RANGE_START:#x}, {RANGE_END:#x})"
        );
    }
    assert_maps_range_perms(&after_entries, BELOW_VA, BELOW_VA + PAGE_SIZE, "r--s");
    assert_maps_range_perms(&after_entries, ABOVE_VA, ABOVE_VA + PAGE_SIZE, "r--s");

    assert_eq!(run_read(BELOW_VA), (Exit::Syscall, MAGIC_BELOW));
    assert_eq!(run_read(ABOVE_VA), (Exit::Syscall, MAGIC_ABOVE));
    for probe in [
        RANGE_START,
        RANGE_START + CHUNK - PAGE_SIZE,
        RANGE_START + CHUNK,
        RANGE_END - PAGE_SIZE,
    ] {
        let (exit, _) = run_read(probe);
        assert_eq!(
            exit,
            Exit::Fault {
                addr: probe,
                access: Access::READ,
            },
            "address {probe:#x} should fault after unmap"
        );
    }
    assert_eq!(run_read(BELOW_VA), (Exit::Syscall, MAGIC_BELOW));

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space).expect("destroy_space");
    drop(plat);
    assert_pid_fully_reaped(stub_pid);
    host.release_region(small_reg.id).expect("release small");
    host.release_region(guard_reg.id).expect("release guard");
    host.release_region(code_reg.id).expect("release code");
}

#[test]
fn systrap_arm64_protect_across_chunk_boundary() {
    let _fds = fd_shared();
    const CHUNK: u64 = 64 * 1024 * 1024;
    const BASE: u64 = 0x2000_0000;
    const LEN: u64 = CHUNK + 2 * PAGE_SIZE;
    const END: u64 = BASE + LEN;
    const BELOW_VA: u64 = BASE - PAGE_SIZE;
    const ABOVE_VA: u64 = END;
    const CODE_VA: u64 = 0x0040_0000;
    const STACK_VA: u64 = 0x0041_0000;

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat =
        SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("SeccompTrapPlatform");
    let space = plat.new_address_space().expect("new_address_space");
    let stub_pid = plat.stub_pid(space).expect("stub_pid");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_reg = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("code_reg");
    write_region_insns(
        code_reg.base,
        0,
        &[INSN_STR_X1_X0, INSN_MOV_X8_GETPID, INSN_SVC0],
    );
    map_backing(
        &plat,
        space,
        CODE_VA,
        code_reg.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        &plat,
        space,
        STACK_VA,
        code_reg.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    let guard_reg = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("guard_reg");
    map_backing(
        &plat,
        space,
        BELOW_VA,
        guard_reg.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map below guard");
    map_backing(
        &plat,
        space,
        ABOVE_VA,
        guard_reg.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map above guard");

    // Single contiguous sparse mapping straddling `BASE + CHUNK`.
    let big_reg = host.alloc_backing(LEN as usize).expect("big_reg");
    map_backing(
        &plat,
        space,
        BASE,
        big_reg.id,
        0,
        LEN,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map straddling range");

    let run_write = |addr: u64, val: u64| {
        let mut regs = Arm64::init_user_regs(CODE_VA, STACK_VA + PAGE_SIZE);
        regs.pt.x[0] = addr;
        regs.pt.x[1] = val;
        plat.run(vcpu, space, &mut regs).expect("run guest write")
    };

    let probes = [
        BASE,
        BASE + CHUNK - PAGE_SIZE,
        BASE + CHUNK,
        END - PAGE_SIZE,
    ];
    for (idx, &addr) in probes.iter().enumerate() {
        let val = 0xA000_0000_0000_0001u64 + idx as u64;
        assert_eq!(run_write(addr, val), Exit::Syscall);
        assert_eq!(read_region_u64(big_reg.base, (addr - BASE) as usize), val);
    }

    plat.protect(space, GuestRange::new(BASE, LEN), Prot::READ)
        .expect("protect RO across boundary");

    let ro_entries = parse_stub_maps(stub_pid);
    assert_maps_range_perms(&ro_entries, BASE, END, "r--s");
    assert_maps_range_perms(&ro_entries, BELOW_VA, BELOW_VA + PAGE_SIZE, "rw-s");
    assert_maps_range_perms(&ro_entries, ABOVE_VA, ABOVE_VA + PAGE_SIZE, "rw-s");

    for &addr in &probes {
        assert_eq!(
            run_write(addr, 0xDEAD_BEEF),
            Exit::Fault {
                addr,
                access: Access::WRITE,
            },
            "write to {addr:#x} must fault after RO protect"
        );
    }

    plat.protect(
        space,
        GuestRange::new(BASE, LEN),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("protect RW across boundary");

    let rw_entries = parse_stub_maps(stub_pid);
    assert_maps_range_perms(&rw_entries, BASE, END, "rw-s");

    for (idx, &addr) in probes.iter().enumerate() {
        let val = 0xB000_0000_0000_0001u64 + idx as u64;
        assert_eq!(run_write(addr, val), Exit::Syscall);
        assert_eq!(read_region_u64(big_reg.base, (addr - BASE) as usize), val);
    }

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space).expect("destroy_space");
    drop(plat);
    assert_pid_fully_reaped(stub_pid);
    host.release_region(big_reg.id).expect("release big");
    host.release_region(guard_reg.id).expect("release guard");
    host.release_region(code_reg.id).expect("release code");
}
