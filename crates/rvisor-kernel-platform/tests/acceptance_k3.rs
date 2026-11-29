//! Acceptance, edge-case, concurrency, and head-to-head benchmark tests for
//! Package K3 (`rvisor-kernel-platform::systrap` arm64 `SeccompTrapPlatform`).
//!
//! Run on Linux arm64 via:
//! `cargo xtask linux-test rvisor-kernel-platform acceptance_k3`

#![cfg(all(target_os = "linux", target_arch = "aarch64"))]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGILL, SIGTRAP};
use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
use rvisor_kernel_arch::{ArchKind, Regs};
use rvisor_kernel_core::{
    Access, BackingId, Exit, ExtentRun, GuestRange, Host, HostRegion, MapSource, Platform,
    PlatformError, Prot, VcpuConfig, VcpuId,
};
use rvisor_kernel_platform::{
    LinuxHost, PtracePlatform, SeccompTrapAddressSpace, SeccompTrapConfig, SeccompTrapPlatform,
};

// Verified AArch64 instruction encodings (little-endian).
const INSN_SVC0: u32 = 0xD400_0001;
const INSN_NOP: u32 = 0xD503_201F;
const INSN_BRK0: u32 = 0xD420_0000;
const INSN_UDF0: u32 = 0x0000_0000;
const INSN_B_SELF: u32 = 0x1400_0000;
const INSN_B_BACK1: u32 = 0x17FF_FFFF;
const INSN_B_BACK2: u32 = 0x17FF_FFFE;
const INSN_ADD_X0_1: u32 = 0x9100_0400;
const INSN_LDR_X1_X0: u32 = 0xF940_0001;
const INSN_STR_X1_X0: u32 = 0xF900_0001;
const INSN_STR_X1_X2: u32 = 0xF900_0041;
const INSN_BR_X0: u32 = 0xD61F_0000; // `br x0`
const INSN_MRS_X9_TPIDR_EL0: u32 = 0xD53B_D049; // `mrs x9, tpidr_el0`
const INSN_MSR_TPIDR_EL0_X10: u32 = 0xD51B_D04A; // `msr tpidr_el0, x10`
const INSN_ADD_V2_V0_V1_2D: u32 = 0x4EE1_8402; // `add v2.2d, v0.2d, v1.2d`
const INSN_FADD_V3_V4_V5_2D: u32 = 0x4E65_D483; // `fadd v3.2d, v4.2d, v5.2d`
const INSN_MOVI_V6_2D_FF: u32 = 0x6F07_E7E6; // `movi v6.2d, #0xffffffffffffffff`

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let pid = std::process::id();
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-{prefix}-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create unique temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_insns(region: &HostRegion, insns: &[u32]) {
    assert!(core::mem::size_of_val(insns) <= region.len);
    let dst = region.base as *mut u32;
    for (i, &w) in insns.iter().enumerate() {
        // SAFETY: `region.base` points to `region.len` writable bytes mapped RW in the warden.
        unsafe { dst.add(i).write_volatile(w) };
    }
}

fn map_code_page<P: Platform>(
    host: &LinuxHost,
    platform: &P,
    space: &P::AddressSpace,
    guest_addr: u64,
    insns: &[u32],
) -> HostRegion {
    let region = host.alloc_region(4096).expect("alloc code page");
    write_insns(&region, insns);
    platform
        .map(
            space,
            GuestRange::new(guest_addr, 4096),
            MapSource::Extents(ExtentRun {
                backing: BackingId(region.id.0),
                offset: 0,
                len: 4096,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code page");
    region
}

fn assert_stub_maps_rule_h2_clean(stub_pid: i32, allowed_guest_ranges: &[(u64, u64)]) {
    let maps =
        fs::read_to_string(format!("/proc/{stub_pid}/maps")).expect("read /proc/<stub_pid>/maps");
    let mut stub_vma_count = 0usize;
    for line in maps.lines() {
        let Some(range) = line.split_whitespace().next() else {
            continue;
        };
        let (lo_s, hi_s) = range.split_once('-').expect("range format");
        let lo = u64::from_str_radix(lo_s, 16).unwrap();
        let hi = u64::from_str_radix(hi_s, 16).unwrap();
        let len = hi - lo;

        if ARM64_LAYOUT.stub_reserved.contains_range(lo, len) {
            stub_vma_count += 1;
            continue;
        }
        let is_expected_guest = allowed_guest_ranges
            .iter()
            .any(|&(g_lo, g_hi)| lo >= g_lo && hi <= g_hi);
        assert!(
            is_expected_guest,
            "unexpected non-stub VMA outside ARM64_LAYOUT.stub_reserved: {line}\nfull maps:\n{maps}"
        );
    }
    assert!(
        stub_vma_count >= 3,
        "expected stub code + leader stack + shm inside stub_reserved, got {stub_vma_count}:\n{maps}"
    );
}

#[test]
fn k3_systrap_traps_svc_preserves_regs_x7_tpidr_el0_and_orig_x0() {
    for config in [
        SeccompTrapConfig::default(),
        SeccompTrapConfig::pure_futex(),
    ] {
        let host = LinuxHost::new();
        let platform = SeccompTrapPlatform::with_config(config).expect("SeccompTrapPlatform");
        let space = platform.new_address_space().expect("new_address_space");
        let mut vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(1),
                cpu_feature_mask: [0; 4],
            })
            .expect("new_vcpu");

        let code_addr = 0x0000_0000_0040_0000u64;
        // Read initial TLS into x9, update TLS to x10, then trap `svc #0`, then second `svc #0`.
        let code_region = map_code_page(
            &host,
            &platform,
            &space,
            code_addr,
            &[
                INSN_MRS_X9_TPIDR_EL0,
                INSN_MSR_TPIDR_EL0_X10,
                INSN_SVC0,
                INSN_SVC0,
            ],
        );

        let initial_tls = 0x0000_1234_5678_9AB0u64;
        let updated_tls = 0x0000_BEEF_CAFE_0040u64;
        let mut regs = Regs::default();
        regs.general.pt.pc = code_addr;
        regs.general.pt.sp = 0x0000_0000_0050_0000;
        regs.general.pt.x[0] = 1;
        regs.general.pt.x[1] = 0x1111_2222_3333_4444;
        regs.general.pt.x[2] = 13;
        regs.general.pt.x[3] = 0x3333;
        regs.general.pt.x[4] = 0x4444;
        regs.general.pt.x[5] = 0x5555;
        regs.general.pt.x[6] = 0x6666_7777_8888_9999;
        regs.general.pt.x[7] = 0x7777_8888_9999_AAAA;
        regs.general.pt.x[8] = rvisor_kernel_arch::arm64::syscall::SYS_WRITE;
        regs.general.pt.x[10] = updated_tls;
        regs.general.tpidr_el0 = initial_tls;

        let exit = platform
            .run(&mut vcpu, &space, &mut regs)
            .expect("Platform::run 1");
        assert_eq!(exit, Exit::Syscall);
        assert_eq!(regs.general.pt.pc, code_addr + 12);
        assert_eq!(regs.general.pt.sp, 0x0000_0000_0050_0000);
        assert_eq!(regs.general.pt.x[0], 1);
        assert_eq!(regs.general.orig_x0, 1);
        assert_eq!(regs.general.pt.x[1], 0x1111_2222_3333_4444);
        assert_eq!(regs.general.pt.x[2], 13);
        assert_eq!(regs.general.pt.x[3], 0x3333);
        assert_eq!(regs.general.pt.x[4], 0x4444);
        assert_eq!(regs.general.pt.x[5], 0x5555);
        assert_eq!(regs.general.pt.x[6], 0x6666_7777_8888_9999);
        assert_eq!(regs.general.pt.x[7], 0x7777_8888_9999_AAAA);
        assert_eq!(
            regs.general.pt.x[8],
            rvisor_kernel_arch::arm64::syscall::SYS_WRITE
        );
        // Guest `mrs x9, tpidr_el0` observed initial TLS, and `msr tpidr_el0, x10` propagated back!
        assert_eq!(regs.general.pt.x[9], initial_tls);
        assert_eq!(regs.general.tpidr_el0, updated_tls);

        // Resume into second `svc #0` with updated return value and fresh x7.
        regs.general.pt.x[0] = 13;
        regs.general.pt.x[7] = 0xAABB_CCDD_EEFF_0011;
        let exit2 = platform
            .run(&mut vcpu, &space, &mut regs)
            .expect("Platform::run 2");
        assert_eq!(exit2, Exit::Syscall);
        assert_eq!(regs.general.pt.pc, code_addr + 16);
        assert_eq!(regs.general.pt.x[0], 13);
        assert_eq!(regs.general.orig_x0, 13);
        assert_eq!(regs.general.pt.x[7], 0xAABB_CCDD_EEFF_0011);
        assert_eq!(regs.general.tpidr_el0, updated_tls);

        host.release_region(code_region.id).expect("release code");
    }
}

#[test]
fn k3_systrap_handles_restart_errnos_and_prepare_syscall_restart() {
    let host = LinuxHost::new();
    let platform = SeccompTrapPlatform::new().expect("SeccompTrapPlatform::new");
    let space = platform.new_address_space().expect("new_address_space");
    let mut vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(2),
            cpu_feature_mask: [0; 4],
        })
        .expect("new_vcpu");

    let code_addr = 0x0000_0000_0101_0000u64;
    let code = map_code_page(
        &host,
        &platform,
        &space,
        code_addr,
        &[INSN_SVC0, INSN_NOP, INSN_SVC0],
    );

    let restart_values = [
        (-Errno::ERESTARTSYS.raw() as i64) as u64, // -512 (sign-extended)
        ((-Errno::ERESTARTSYS.raw()) as u32) as u64, // -512 (zero-extended 32-bit)
        (-Errno::ERESTARTNOINTR.raw() as i64) as u64, // -513
        (-Errno::ERESTARTNOHAND.raw() as i64) as u64, // -514 (sign-extended)
        ((-Errno::ERESTARTNOHAND.raw()) as u32) as u64, // -514 (zero-extended)
        (-Errno::ERESTART_RESTARTBLOCK.raw() as i64) as u64, // -516 (sign-extended)
        ((-Errno::ERESTART_RESTARTBLOCK.raw()) as u32) as u64, // -516 (zero-extended)
        (-Errno::EINTR.raw() as i64) as u64,       // -4 (real -EINTR must stay -4!)
    ];

    for (idx, &x0_val) in restart_values.iter().enumerate() {
        let mut regs = Regs::default();
        regs.general.pt.pc = code_addr;
        regs.general.pt.x[8] = 172;
        regs.general.pt.x[0] = x0_val;
        regs.general.pt.x[7] = 0x1234_5678_9ABC_DEF0;

        let exit = platform.run(&mut vcpu, &space, &mut regs).expect("run 1");
        assert_eq!(exit, Exit::Syscall);
        assert_eq!(
            regs.general.pt.pc,
            code_addr + 4,
            "case {idx} (x0={x0_val:#x}): pc must point right after svc #0"
        );
        assert_eq!(
            regs.general.pt.x[0], x0_val,
            "case {idx}: x0 must be preserved verbatim across SIGSYS"
        );
        assert_eq!(regs.general.orig_x0, x0_val);
        assert_eq!(regs.general.pt.x[7], 0x1234_5678_9ABC_DEF0);
        assert_eq!(regs.general.pt.x[8], 172);

        // Resume into second `svc #0`.
        regs.general.pt.x[0] = 0;
        let exit2 = platform.run(&mut vcpu, &space, &mut regs).expect("run 2");
        assert_eq!(exit2, Exit::Syscall);
        assert_eq!(regs.general.pt.pc, code_addr + 12);
        assert_eq!(regs.general.pt.x[8], 172);
    }

    // Negative syscall numbers (`x8 = -2` and `x8 = -1`) with `-512` and `-516`.
    for &(x8_val, x0_val) in &[
        ((-2i64) as u64, (-Errno::ERESTARTSYS.raw() as i64) as u64),
        (
            (-2i64) as u64,
            (-Errno::ERESTART_RESTARTBLOCK.raw() as i64) as u64,
        ),
        ((-1i64) as u64, (-Errno::ERESTARTSYS.raw() as i64) as u64),
        (
            (-1i64) as u64,
            (-Errno::ERESTART_RESTARTBLOCK.raw() as i64) as u64,
        ),
    ] {
        let mut regs = Regs::default();
        regs.general.pt.pc = code_addr;
        regs.general.pt.x[8] = x8_val;
        regs.general.pt.x[0] = x0_val;
        regs.general.pt.x[7] = 0x5555_6666_7777_8888;

        assert_eq!(
            platform.run(&mut vcpu, &space, &mut regs),
            Ok(Exit::Syscall)
        );
        assert_eq!(regs.general.pt.pc, code_addr + 4);
        assert_eq!(regs.general.pt.x[8], x8_val);
        assert_eq!(regs.general.pt.x[0], x0_val);
        assert_eq!(regs.general.orig_x0, x0_val);
        assert_eq!(regs.general.pt.x[7], 0x5555_6666_7777_8888);
    }

    // Explicit `prepare_syscall_restart()` round-trip for both `-512` and `-516`.
    for x0_val in [
        (-Errno::ERESTARTSYS.raw() as i64) as u64,
        (-Errno::ERESTART_RESTARTBLOCK.raw() as i64) as u64,
    ] {
        let mut regs = Regs::default();
        regs.general.pt.pc = code_addr;
        regs.general.pt.x[8] = 172;
        regs.general.pt.x[0] = x0_val;
        regs.general.pt.x[7] = 0x9999_AAAA_BBBB_CCCC;

        assert_eq!(
            platform.run(&mut vcpu, &space, &mut regs),
            Ok(Exit::Syscall)
        );
        assert_eq!(regs.general.pt.pc, code_addr + 4);
        assert_eq!(regs.general.pt.x[8], 172);
        assert_eq!(regs.general.pt.x[0], x0_val);
        assert_eq!(regs.general.orig_x0, x0_val);

        regs.prepare_syscall_restart();
        assert_eq!(regs.general.pt.pc, code_addr);
        assert_eq!(regs.general.pt.x[0], x0_val);
        assert_eq!(regs.general.pt.x[8], 172);

        assert_eq!(
            platform.run(&mut vcpu, &space, &mut regs),
            Ok(Exit::Syscall)
        );
        assert_eq!(regs.general.pt.pc, code_addr + 4);
        assert_eq!(regs.general.pt.x[8], 172);
        assert_eq!(regs.general.pt.x[0], x0_val);
        assert_eq!(regs.general.pt.x[7], 0x9999_AAAA_BBBB_CCCC);
    }

    host.release_region(code.id).expect("release code");
}

#[test]
fn k3_systrap_preserves_and_mutates_full_neon_fp_state() {
    let host = LinuxHost::new();
    let platform = SeccompTrapPlatform::new().expect("SeccompTrapPlatform::new");
    let space = platform.new_address_space().expect("new_address_space");
    let mut vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(3),
            cpu_feature_mask: [0; 4],
        })
        .expect("new_vcpu");

    let code_addr = 0x0000_0000_0041_0000u64;
    // Execute integer SIMD `add v2.2d, v0.2d, v1.2d`, FP `fadd v3.2d, v4.2d, v5.2d`,
    // `movi v6.2d, #0xffffffffffffffff`, then trap `svc #0`.
    let code_region = map_code_page(
        &host,
        &platform,
        &space,
        code_addr,
        &[
            INSN_ADD_V2_V0_V1_2D,
            INSN_FADD_V3_V4_V5_2D,
            INSN_MOVI_V6_2D_FF,
            INSN_SVC0,
        ],
    );

    let mut regs = Regs::default();
    regs.general.pt.pc = code_addr;
    regs.general.pt.x[8] = rvisor_kernel_arch::arm64::syscall::SYS_GETPID;
    for (i, slot) in regs.fp.vregs.iter_mut().enumerate() {
        *slot = [
            0x0100_0000_0000_0001u64.wrapping_mul((i + 1) as u64),
            0x0200_0000_0000_0003u64.wrapping_mul((i + 1) as u64),
        ];
    }
    regs.fp.vregs[0] = [10, 20];
    regs.fp.vregs[1] = [30, 40];
    regs.fp.vregs[4] = [1.5f64.to_bits(), (-2.25f64).to_bits()];
    regs.fp.vregs[5] = [2.25f64.to_bits(), 5.5f64.to_bits()];
    // Valid architectural FPSR (QC + IDC sticky flags) and FPCR (FZ=1, RMode=RZ).
    regs.fp.fpsr = 0x0800_0010;
    regs.fp.fpcr = 0x01C0_0000;
    let initial_fp = regs.fp;

    let exit = platform
        .run(&mut vcpu, &space, &mut regs)
        .expect("Platform::run");
    assert_eq!(exit, Exit::Syscall);
    assert_eq!(regs.fp.vregs[0], [10, 20]);
    assert_eq!(regs.fp.vregs[1], [30, 40]);
    assert_eq!(regs.fp.vregs[2], [40, 60], "add v2.2d, v0.2d, v1.2d");
    assert_eq!(
        regs.fp.vregs[3],
        [3.75f64.to_bits(), 3.25f64.to_bits()],
        "fadd v3.2d, v4.2d, v5.2d"
    );
    assert_eq!(
        regs.fp.vregs[6],
        [u64::MAX, u64::MAX],
        "movi v6.2d, #0xffffffffffffffff"
    );
    for i in [4usize, 5].into_iter().chain(7..32) {
        assert_eq!(
            regs.fp.vregs[i], initial_fp.vregs[i],
            "NEON register v{i} must be preserved across fpsimd transpose"
        );
    }
    assert_eq!(regs.fp.fpsr, initial_fp.fpsr);
    assert_eq!(regs.fp.fpcr, initial_fp.fpcr);
    assert_eq!(regs.fp._reserved, [0, 0]);

    host.release_region(code_region.id).expect("release code");
}

#[test]
fn k3_systrap_reports_precise_esr_fault_access_and_sync_signals() {
    let host = LinuxHost::new();
    let platform = SeccompTrapPlatform::new().expect("SeccompTrapPlatform::new");
    assert!(platform.caps().precise_fault_access);

    let space = platform.new_address_space().expect("new_address_space");
    let mut vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(4),
            cpu_feature_mask: [0; 4],
        })
        .expect("new_vcpu");

    let code_addr = 0x0000_0000_0042_0000u64;
    let ro_data_addr = 0x0000_0000_0042_4000u64;
    let none_data_addr = 0x0000_0000_0042_8000u64;

    // +0:  `ldr x1, [x0]`  (read fault)
    // +4:  `str x1, [x0]`  (write fault)
    // +8:  `br  x0`        (exec fault when x0 points to non-exec page)
    // +12: `brk #0`        (SIGTRAP)
    // +16: `udf #0`        (SIGILL)
    let code_region = map_code_page(
        &host,
        &platform,
        &space,
        code_addr,
        &[
            INSN_LDR_X1_X0,
            INSN_STR_X1_X0,
            INSN_BR_X0,
            INSN_BRK0,
            INSN_UDF0,
        ],
    );

    let ro_region = host.alloc_region(4096).expect("alloc ro page");
    write_insns(&ro_region, &[INSN_NOP]);
    platform
        .map(
            &space,
            GuestRange::new(ro_data_addr, 4096),
            MapSource::Extents(ExtentRun {
                backing: BackingId(ro_region.id.0),
                offset: 0,
                len: 4096,
            }),
            Prot::READ,
        )
        .expect("map PROT_READ page");

    let none_region = host.alloc_region(4096).expect("alloc none page");
    platform
        .map(
            &space,
            GuestRange::new(none_data_addr, 4096),
            MapSource::Extents(ExtentRun {
                backing: BackingId(none_region.id.0),
                offset: 0,
                len: 4096,
            }),
            Prot::NONE,
        )
        .expect("map PROT_NONE page");

    let mut regs = Regs::default();

    // 1a. Read from PROT_NONE page -> Access::READ.
    regs.general.pt.pc = code_addr;
    regs.general.pt.x[0] = none_data_addr + 0x20;
    assert_eq!(
        platform.run(&mut vcpu, &space, &mut regs),
        Ok(Exit::Fault {
            addr: none_data_addr + 0x20,
            access: Access::READ,
        })
    );
    assert_eq!(regs.general.pt.pc, code_addr);

    // 1b. Read from unmapped address -> Access::READ.
    let unmapped_addr = 0x0000_0000_1234_5678u64;
    regs.general.pt.pc = code_addr;
    regs.general.pt.x[0] = unmapped_addr;
    assert_eq!(
        platform.run(&mut vcpu, &space, &mut regs),
        Ok(Exit::Fault {
            addr: unmapped_addr,
            access: Access::READ,
        })
    );

    // 2. Write to PROT_READ page -> Access::WRITE.
    regs.general.pt.pc = code_addr + 4;
    regs.general.pt.x[0] = ro_data_addr + 0x40;
    regs.general.pt.x[1] = 0xDEAD_BEEF;
    assert_eq!(
        platform.run(&mut vcpu, &space, &mut regs),
        Ok(Exit::Fault {
            addr: ro_data_addr + 0x40,
            access: Access::WRITE,
        })
    );
    assert_eq!(regs.general.pt.pc, code_addr + 4);

    // 3. Branch to non-executable PROT_READ page -> Access::EXEC.
    regs.general.pt.pc = code_addr + 8;
    regs.general.pt.x[0] = ro_data_addr;
    assert_eq!(
        platform.run(&mut vcpu, &space, &mut regs),
        Ok(Exit::Fault {
            addr: ro_data_addr,
            access: Access::EXEC,
        })
    );
    assert_eq!(regs.general.pt.pc, ro_data_addr);

    // 4. Synchronous `brk #0` -> Exit::Signal(SIGTRAP) with exact addr and positive si_code.
    regs.general.pt.pc = code_addr + 12;
    match platform.run(&mut vcpu, &space, &mut regs).expect("brk run") {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGTRAP);
            assert!(info.code > 0, "expected TRAP_* code, got {}", info.code);
            assert_eq!(info.addr, code_addr + 12);
        }
        other => panic!("expected Exit::Signal(SIGTRAP), got {other:?}"),
    }

    // 5. Synchronous `udf #0` -> Exit::Signal(SIGILL) with exact addr and positive si_code.
    regs.general.pt.pc = code_addr + 16;
    match platform.run(&mut vcpu, &space, &mut regs).expect("udf run") {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGILL);
            assert!(info.code > 0, "expected ILL_* code, got {}", info.code);
            assert_eq!(info.addr, code_addr + 16);
        }
        other => panic!("expected Exit::Signal(SIGILL), got {other:?}"),
    }

    // 6. `SIGBUS` on reading past truncated file-backed mapping -> Exit::Fault with Access::READ.
    let tmp = TempDir::new("systrap-sigbus");
    let bus_path = tmp.path().join("trunc.bin");
    fs::write(&bus_path, vec![0xABu8; 8192]).expect("write 2-page file");
    let bus_src = host
        .register_readonly_path(&bus_path)
        .expect("register bus src");
    // Truncate file to 1 page so accessing page 1 delivers kernel SIGBUS (BUS_ADRERR).
    fs::OpenOptions::new()
        .write(true)
        .open(&bus_path)
        .expect("reopen for truncate")
        .set_len(4096)
        .expect("truncate to 1 page");
    let bus_addr = 0x0000_0000_0042_C000u64;
    platform
        .map(
            &space,
            GuestRange::new(bus_addr, 8192),
            MapSource::Extents(ExtentRun {
                backing: BackingId(bus_src),
                offset: 0,
                len: 8192,
            }),
            Prot::READ,
        )
        .expect("map truncated file");
    regs.general.pt.pc = code_addr;
    regs.general.pt.x[0] = bus_addr + 4096 + 0x10;
    assert_eq!(
        platform.run(&mut vcpu, &space, &mut regs),
        Ok(Exit::Fault {
            addr: bus_addr + 4096 + 0x10,
            access: Access::READ,
        })
    );
    host.unregister_source(bus_src).expect("unregister bus src");

    host.release_region(none_region.id).expect("release none");
    host.release_region(ro_region.id).expect("release ro");
    host.release_region(code_region.id).expect("release code");
}

#[test]
fn k3_systrap_protect_unmap_multi_vcpu_visibility_and_ro_private_map() {
    let host = LinuxHost::new();
    let platform = SeccompTrapPlatform::new().expect("SeccompTrapPlatform::new");
    let space = platform.new_address_space().expect("new_address_space");

    let mut vcpu1 = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(10),
            cpu_feature_mask: [0; 4],
        })
        .expect("vcpu1");
    let mut vcpu2 = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(11),
            cpu_feature_mask: [0; 4],
        })
        .expect("vcpu2");

    let code_addr = 0x0000_0000_0102_0000u64;
    let data_addr = 0x0000_0000_0103_0000u64;
    let obs_addr = 0x0000_0000_0103_4000u64;

    // +0:  `str x1, [x0]; b #-4`               (writer loop)
    // +8:  `ldr x1, [x0]; str x1, [x2]; b #-8` (reader loop)
    // +20: `ldr x1, [x0]; str x1, [x0]; svc #0` (private file test)
    let code = map_code_page(
        &host,
        &platform,
        &space,
        code_addr,
        &[
            INSN_STR_X1_X0,
            INSN_B_BACK1,
            INSN_LDR_X1_X0,
            INSN_STR_X1_X2,
            INSN_B_BACK2,
            INSN_LDR_X1_X0,
            INSN_STR_X1_X0,
            INSN_SVC0,
        ],
    );

    let data = host.alloc_region(4096).expect("alloc data");
    let obs = host.alloc_region(4096).expect("alloc obs");
    platform
        .map(
            &space,
            GuestRange::new(data_addr, 4096),
            MapSource::Extents(ExtentRun {
                backing: BackingId(data.id.0),
                offset: 0,
                len: 4096,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map data RW");
    platform
        .map(
            &space,
            GuestRange::new(obs_addr, 4096),
            MapSource::Extents(ExtentRun {
                backing: BackingId(obs.id.0),
                offset: 0,
                len: 4096,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map obs RW");

    let mut regs1 = Regs::default();
    regs1.general.pt.pc = code_addr;
    regs1.general.pt.x[0] = data_addr;
    regs1.general.pt.x[1] = 0xBEEF_CAFE;

    let mut regs2 = Regs::default();
    regs2.general.pt.pc = code_addr + 8;
    regs2.general.pt.x[0] = data_addr;
    regs2.general.pt.x[2] = obs_addr;

    thread::scope(|s| {
        let t1 = s.spawn(|| platform.run(&mut vcpu1, &space, &mut regs1));
        let t2 = s.spawn(|| platform.run(&mut vcpu2, &space, &mut regs2));

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let val = unsafe { (obs.base as *const u64).read_volatile() };
            if val == 0xBEEF_CAFE {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "vcpu2 did not observe vcpu1's write in shared memory"
            );
            thread::sleep(Duration::from_millis(1));
        }

        // Downgrade to READ-only: vcpu1 (writer) must fault synchronously with Access::WRITE!
        platform
            .protect(&space, GuestRange::new(data_addr, 4096), Prot::READ)
            .expect("protect READ");
        let e1 = t1.join().expect("t1 join").expect("vcpu1 run");
        assert_eq!(
            e1,
            Exit::Fault {
                addr: data_addr,
                access: Access::WRITE,
            }
        );

        // Unmap data_addr: vcpu2 (reader) must fault synchronously with Access::READ!
        platform
            .unmap(&space, GuestRange::new(data_addr, 4096))
            .expect("unmap");
        let e2 = t2.join().expect("t2 join").expect("vcpu2 run");
        assert_eq!(
            e2,
            Exit::Fault {
                addr: data_addr,
                access: Access::READ,
            }
        );
    });
    assert_eq!(regs2.general.pt.x[1], 0xBEEF_CAFE);

    // Read-only source mapped RW (`MAP_PRIVATE`): guest writes stay private, file untouched.
    let tmp = TempDir::new("systrap-ro-src");
    let file_path = tmp.path().join("ro.bin");
    let mut file_bytes = vec![0u8; 4096];
    file_bytes[0..8].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
    fs::write(&file_path, &file_bytes).expect("write ro file");
    let source_id = host
        .register_readonly_path(&file_path)
        .expect("register ro");

    let ro_addr = 0x0000_0000_0106_0000u64;
    platform
        .map(
            &space,
            GuestRange::new(ro_addr, 4096),
            MapSource::Extents(ExtentRun {
                backing: BackingId(source_id),
                offset: 0,
                len: 4096,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map readonly source");

    let mut regs = Regs::default();
    regs.general.pt.pc = code_addr + 20;
    regs.general.pt.x[0] = ro_addr;
    assert_eq!(
        platform.run(&mut vcpu1, &space, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.general.pt.x[1], 0x1122_3344_5566_7788);

    regs.general.pt.pc = code_addr + 24;
    regs.general.pt.x[1] = 0x9999_8888_7777_6666;
    assert_eq!(
        platform.run(&mut vcpu1, &space, &mut regs),
        Ok(Exit::Syscall)
    );

    let on_disk = fs::read(&file_path).expect("re-read ro file");
    assert_eq!(
        u64::from_le_bytes(on_disk[0..8].try_into().unwrap()),
        0x1122_3344_5566_7788
    );

    host.unregister_source(source_id).unwrap();
    host.release_region(obs.id).unwrap();
    host.release_region(data.id).unwrap();
    host.release_region(code.id).unwrap();
}

#[test]
fn k3_systrap_kick_latched_double_mid_loop_cross_thread_and_200_storm() {
    let host = LinuxHost::new();
    let platform = SeccompTrapPlatform::new().expect("SeccompTrapPlatform::new");
    let space = platform.new_address_space().expect("space");

    let vcpu_id = VcpuId(20);
    let mut vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: vcpu_id,
            cpu_feature_mask: [0; 4],
        })
        .expect("vcpu");

    let code_addr = 0x0000_0000_0104_0000u64;
    // +0:  `add x0, x0, #1; b #-4` (incrementing spin loop)
    // +8:  `svc #0; b #-4`         (syscall loop)
    let code = map_code_page(
        &host,
        &platform,
        &space,
        code_addr,
        &[INSN_ADD_X0_1, INSN_B_BACK1, INSN_SVC0, INSN_B_BACK1],
    );

    let mut regs = Regs::default();
    regs.general.pt.pc = code_addr + 8;
    regs.general.pt.x[8] = 172;
    regs.general.pt.x[7] = 0x1357_2468;

    // 1. Pre-run latched kick & coalesced double kick -> exactly one Exit::Kicked.
    platform.kick(vcpu_id).expect("pre-kick 1");
    platform.kick(vcpu_id).expect("pre-kick 2");
    assert_eq!(platform.run(&mut vcpu, &space, &mut regs), Ok(Exit::Kicked));
    assert_eq!(regs.general.pt.pc, code_addr + 8);

    // 2. Subsequent run executes normally (latch cleared).
    assert_eq!(
        platform.run(&mut vcpu, &space, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.general.pt.pc, code_addr + 12);
    assert_eq!(regs.general.pt.x[7], 0x1357_2468);

    // 3. Mid-loop cross-thread kick while vCPU runs on a short-lived scoped thread.
    regs.general.pt.pc = code_addr;
    regs.general.pt.x[0] = 0;
    let kick_elapsed = thread::scope(|s| {
        let worker = s.spawn(|| platform.run(&mut vcpu, &space, &mut regs));
        thread::sleep(Duration::from_millis(10));
        let t0 = Instant::now();
        platform.kick(vcpu_id).expect("mid-loop kick");
        let exit = worker.join().expect("worker join").expect("worker run");
        assert_eq!(exit, Exit::Kicked);
        t0.elapsed()
    });
    assert!(
        kick_elapsed < Duration::from_secs(1),
        "kick should wake guest promptly (took {kick_elapsed:?})"
    );
    assert!(
        regs.general.pt.x[0] > 0,
        "guest loop must have made progress before kick"
    );

    // 4. 200-iteration concurrent kick storm while guest runs syscalls.
    let stop = AtomicBool::new(false);
    let mut kicked_count = 0usize;
    let mut syscall_count = 0usize;

    thread::scope(|s| {
        let kicker = s.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                platform.kick(vcpu_id).expect("storm kick");
                thread::yield_now();
            }
        });

        for _ in 0..200 {
            regs.general.pt.pc = code_addr + 8;
            regs.general.pt.x[7] = 0xDEAD_BEEF_1234_5678;
            match platform
                .run(&mut vcpu, &space, &mut regs)
                .expect("storm run")
            {
                Exit::Kicked => kicked_count += 1,
                Exit::Syscall => {
                    assert_eq!(regs.general.pt.x[7], 0xDEAD_BEEF_1234_5678);
                    syscall_count += 1;
                }
                other => panic!("unexpected exit during kick storm: {other:?}"),
            }
        }

        stop.store(true, Ordering::Relaxed);
        kicker.join().expect("kicker joined");
    });

    assert!(
        kicked_count > 0,
        "expected at least one Exit::Kicked during storm (syscalls={syscall_count})"
    );

    // Consume at most one final latched kick from the tail of the storm,
    // then verify ZERO stale SIGUSR1 signals remain across multiple clean runs!
    regs.general.pt.pc = code_addr + 8;
    regs.general.pt.x[7] = 0xABCD_EF01;
    if platform
        .run(&mut vcpu, &space, &mut regs)
        .expect("post-storm 1")
        == Exit::Kicked
    {
        regs.general.pt.pc = code_addr + 8;
        assert_eq!(
            platform.run(&mut vcpu, &space, &mut regs),
            Ok(Exit::Syscall)
        );
    }
    assert_eq!(regs.general.pt.x[7], 0xABCD_EF01);

    for _ in 0..10 {
        regs.general.pt.pc = code_addr + 8;
        assert_eq!(
            platform.run(&mut vcpu, &space, &mut regs),
            Ok(Exit::Syscall),
            "no stale SIGUSR1 may leak after kick storm"
        );
    }

    host.release_region(code.id).unwrap();
}

#[test]
fn k3_systrap_enforces_rule_h2_layout_and_zero_zombie_both_drop_orders() {
    let host = LinuxHost::new();
    let platform = SeccompTrapPlatform::new().expect("SeccompTrapPlatform::new");

    assert_eq!(platform.layout(), ARM64_LAYOUT);
    assert_eq!(platform.caps().arch, ArchKind::Arm64);
    assert!(!platform.caps().cpu_feature_masking);
    assert!(!platform.caps().native_dirty_tracking);
    assert!(platform.caps().precise_fault_access);
    assert!(
        ARM64_LAYOUT
            .stub_reserved
            .contains(platform.stub_page_addr())
    );

    let space = platform.new_address_space().expect("new_address_space");
    let stub_pid_1 = space.stub_pid();
    assert!(Path::new(&format!("/proc/{stub_pid_1}")).exists());
    // Before any guest mapping: `[0, guest_max_addr)` must be 100% empty!
    assert_stub_maps_rule_h2_clean(stub_pid_1, &[]);

    let region = host.alloc_region(4096 * 2).expect("alloc region");
    let one_page = MapSource::Extents(ExtentRun {
        backing: BackingId(region.id.0),
        offset: 0,
        len: 4096,
    });
    let two_pages = MapSource::Extents(ExtentRun {
        backing: BackingId(region.id.0),
        offset: 0,
        len: 8192,
    });

    // Reject low_reserved (exact & straddling).
    assert_eq!(
        platform.map(&space, GuestRange::new(0, 4096), one_page, Prot::READ),
        Err(PlatformError::InvalidAddress)
    );
    assert_eq!(
        platform.map(
            &space,
            GuestRange::new(ARM64_LAYOUT.low_reserved.end - 4096, 8192),
            two_pages,
            Prot::READ,
        ),
        Err(PlatformError::InvalidAddress)
    );

    // Reject stub_reserved.
    assert_eq!(
        platform.map(
            &space,
            GuestRange::new(ARM64_LAYOUT.stub_reserved.start, 4096),
            one_page,
            Prot::READ,
        ),
        Err(PlatformError::InvalidAddress)
    );
    assert_eq!(
        platform.protect(
            &space,
            GuestRange::new(ARM64_LAYOUT.stub_reserved.start, 4096),
            Prot::READ,
        ),
        Err(PlatformError::InvalidAddress)
    );
    assert_eq!(
        platform.unmap(
            &space,
            GuestRange::new(ARM64_LAYOUT.stub_reserved.start, 4096),
        ),
        Err(PlatformError::InvalidAddress)
    );

    // Reject non-trampoline pages inside vdso_reserved.
    assert_eq!(
        platform.map(
            &space,
            GuestRange::new(ARM64_LAYOUT.sigreturn_trampoline_page + 4096, 4096),
            one_page,
            Prot::READ,
        ),
        Err(PlatformError::InvalidAddress)
    );

    // Permit sigreturn_trampoline_page (map, execute svc #0 inside it, protect, unmap).
    write_insns(&region, &[INSN_SVC0]);
    let tramp = GuestRange::new(ARM64_LAYOUT.sigreturn_trampoline_page, 4096);
    platform
        .map(&space, tramp, one_page, Prot::READ.union(Prot::EXEC))
        .expect("sigreturn_trampoline_page must be mappable");

    let mut vcpu1 = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(30),
            cpu_feature_mask: [0; 4],
        })
        .expect("vcpu1");
    let mut regs = Regs::default();
    regs.general.pt.pc = ARM64_LAYOUT.sigreturn_trampoline_addr;
    regs.general.pt.x[8] = rvisor_kernel_arch::arm64::syscall::SYS_RT_SIGRETURN;
    assert_eq!(
        platform.run(&mut vcpu1, &space, &mut regs),
        Ok(Exit::Syscall)
    );
    // Even after spawning a vCPU thread, all stub mappings stay strictly inside stub_reserved!
    assert_stub_maps_rule_h2_clean(
        stub_pid_1,
        &[(
            ARM64_LAYOUT.sigreturn_trampoline_page,
            ARM64_LAYOUT.sigreturn_trampoline_page + 4096,
        )],
    );

    platform
        .protect(&space, tramp, Prot::READ)
        .expect("sigreturn_trampoline_page must be protectable");
    platform
        .unmap(&space, tramp)
        .expect("sigreturn_trampoline_page must be unmappable");

    // Drop order 1: `vcpu` BEFORE `space` -> zero zombies.
    drop(vcpu1);
    drop(space);
    assert!(
        !Path::new(&format!("/proc/{stub_pid_1}")).exists(),
        "/proc/{stub_pid_1} must disappear immediately when vcpu drops before space"
    );

    // Drop order 2: `space` BEFORE `vcpu` -> zero zombies.
    let space2: SeccompTrapAddressSpace = platform.new_address_space().expect("space2");
    let stub_pid_2 = space2.stub_pid();
    let mut vcpu2 = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(31),
            cpu_feature_mask: [0; 4],
        })
        .expect("vcpu2");
    let code2 = map_code_page(
        &host,
        &platform,
        &space2,
        0x0000_0000_0045_0000,
        &[INSN_SVC0],
    );
    let mut regs2 = Regs::default();
    regs2.general.pt.pc = 0x0000_0000_0045_0000;
    assert_eq!(
        platform.run(&mut vcpu2, &space2, &mut regs2),
        Ok(Exit::Syscall)
    );

    drop(space2);
    assert!(
        !Path::new(&format!("/proc/{stub_pid_2}")).exists(),
        "/proc/{stub_pid_2} must disappear immediately when space drops before vcpu"
    );
    drop(vcpu2);

    host.release_region(code2.id).expect("release code2");
    host.release_region(region.id).expect("release region");
}

#[test]
fn k3_systrap_api_edge_cases_cross_space_vcpu_and_pure_futex_mode() {
    use rvisor_kernel_core::{CacheMode, DeviceRange};

    let host = LinuxHost::new();
    let platform = SeccompTrapPlatform::with_config(SeccompTrapConfig::pure_futex())
        .expect("pure-futex SeccompTrapPlatform");
    assert_eq!(platform.config(), SeccompTrapConfig::pure_futex());

    let space1 = platform.new_address_space().expect("space1");
    let pid1 = space1.stub_pid();

    // Duplicate VcpuId and unknown kick return InvalidArgument.
    let vcpu_id = VcpuId(40);
    let mut vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: vcpu_id,
            cpu_feature_mask: [0; 4],
        })
        .expect("vcpu");
    assert_eq!(vcpu.id(), vcpu_id);
    assert!(matches!(
        platform.new_vcpu(&VcpuConfig {
            id: vcpu_id,
            cpu_feature_mask: [0; 4],
        }),
        Err(PlatformError::InvalidArgument)
    ));
    assert_eq!(
        platform.kick(VcpuId(999_999)),
        Err(PlatformError::InvalidArgument)
    );

    // MapSource::Device returns Unsupported.
    assert_eq!(
        platform.map(
            &space1,
            GuestRange::new(0x0000_0000_0050_0000, 4096),
            MapSource::Device(DeviceRange {
                device_id: 0,
                offset: 0,
                len: 4096,
                cache_mode: CacheMode::Uncached,
            }),
            Prot::READ.union(Prot::WRITE),
        ),
        Err(PlatformError::Unsupported)
    );
    assert_eq!(platform.take_dirty(), None);

    // Run vCPU on space1 in pure-futex mode (fault + syscall + kick), then drop space1
    // and reuse the exact same vCPU on space2!
    let code_addr = 0x0000_0000_0051_0000u64;
    let code1 = map_code_page(
        &host,
        &platform,
        &space1,
        code_addr,
        &[INSN_SVC0, INSN_B_SELF],
    );
    let mut regs = Regs::default();
    regs.general.pt.pc = code_addr;
    regs.general.pt.x[8] = 172;
    assert_eq!(
        platform.run(&mut vcpu, &space1, &mut regs),
        Ok(Exit::Syscall)
    );

    // Cross-thread kick in pure-futex mode (exercises waking a sleeping futex waiter!).
    regs.general.pt.pc = code_addr + 4;
    thread::scope(|s| {
        let h = s.spawn(|| platform.run(&mut vcpu, &space1, &mut regs));
        thread::sleep(Duration::from_millis(5));
        platform.kick(vcpu_id).expect("pure-futex kick");
        assert_eq!(h.join().unwrap(), Ok(Exit::Kicked));
    });

    drop(space1);
    assert!(!Path::new(&format!("/proc/{pid1}")).exists());

    // Reuse `vcpu` on a brand new `space2`.
    let space2 = platform.new_address_space().expect("space2");
    let pid2 = space2.stub_pid();
    let code2 = map_code_page(&host, &platform, &space2, code_addr, &[INSN_SVC0]);
    regs.general.pt.pc = code_addr;
    assert_eq!(
        platform.run(&mut vcpu, &space2, &mut regs),
        Ok(Exit::Syscall)
    );

    drop(space2);
    assert!(!Path::new(&format!("/proc/{pid2}")).exists());
    drop(vcpu);
    host.release_region(code2.id).unwrap();
    host.release_region(code1.id).unwrap();
}

// ============================================================================
// Head-to-head reproducible benchmark (`--release -- --ignored --nocapture`)
// ============================================================================

#[inline(never)]
fn raw_linux_getpid() -> i32 {
    let ret: isize;
    // SAFETY: `SYS_GETPID` (172) takes no arguments and has no side effects.
    unsafe {
        core::arch::asm!(
            "svc #0",
            inlateout("x8") 172usize => _,
            lateout("x0") ret,
            options(nostack),
        );
    }
    ret as i32
}

fn latency_stats_us(mut samples_ns: Vec<u64>) -> (f64, f64, f64) {
    samples_ns.sort_unstable();
    let avg = (samples_ns.iter().sum::<u64>() as f64 / samples_ns.len() as f64) / 1_000.0;
    let p50 = samples_ns[samples_ns.len() / 2] as f64 / 1_000.0;
    let p95 = samples_ns[(samples_ns.len() * 95) / 100] as f64 / 1_000.0;
    (avg, p50, p95)
}

#[derive(Copy, Clone)]
struct BenchIters {
    syscall: usize,
    mm: usize,
    fault: usize,
    kick: usize,
}

fn bench_platform_ops<P: Platform>(
    label: &str,
    host: &LinuxHost,
    platform: &P,
    vcpu_id: VcpuId,
    iters: BenchIters,
) -> (f64, f64, f64) {
    let BenchIters {
        syscall: syscall_iters,
        mm: mm_iters,
        fault: fault_iters,
        kick: kick_iters,
    } = iters;
    let space = platform.new_address_space().expect("space");
    let mut vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: vcpu_id,
            cpu_feature_mask: [0; 4],
        })
        .expect("vcpu");

    let code_addr = 0x0000_0000_0200_0000u64;
    let data_addr = 0x0000_0000_0201_0000u64;
    let unmapped_fault_addr = 0x0000_0000_0202_0000u64;
    // +0:  `svc #0`
    // +4:  `ldr x1, [x0]`
    // +8:  `b .`
    let code = map_code_page(
        host,
        platform,
        &space,
        code_addr,
        &[INSN_SVC0, INSN_LDR_X1_X0, INSN_B_SELF],
    );

    let mut regs = Regs::default();
    regs.general.pt.x[8] = 172;
    regs.general.pt.x[7] = 0x7777;

    // Warmup
    for _ in 0..100 {
        regs.general.pt.pc = code_addr;
        assert_eq!(
            platform.run(&mut vcpu, &space, &mut regs),
            Ok(Exit::Syscall)
        );
    }

    // 1. `svc #0` round-trip
    let mut svc_ns = Vec::with_capacity(syscall_iters);
    for _ in 0..syscall_iters {
        regs.general.pt.pc = code_addr;
        let t0 = Instant::now();
        let exit = platform.run(&mut vcpu, &space, &mut regs).expect("svc run");
        svc_ns.push(t0.elapsed().as_nanos() as u64);
        debug_assert_eq!(exit, Exit::Syscall);
    }
    let (svc_avg, svc_p50, svc_p95) = latency_stats_us(svc_ns);

    // 2. Page-fault round-trip
    let mut fault_ns = Vec::with_capacity(fault_iters);
    for _ in 0..fault_iters {
        regs.general.pt.pc = code_addr + 4;
        regs.general.pt.x[0] = unmapped_fault_addr;
        let t0 = Instant::now();
        let exit = platform
            .run(&mut vcpu, &space, &mut regs)
            .expect("fault run");
        fault_ns.push(t0.elapsed().as_nanos() as u64);
        debug_assert!(matches!(exit, Exit::Fault { .. }));
    }
    let (f_avg, f_p50, f_p95) = latency_stats_us(fault_ns);

    // 3. `map`, `protect`, `unmap`
    let data = host.alloc_region(4096).expect("alloc data");
    let extent = MapSource::Extents(ExtentRun {
        backing: BackingId(data.id.0),
        offset: 0,
        len: 4096,
    });
    let mut map_ns = Vec::with_capacity(mm_iters);
    let mut prot_ns = Vec::with_capacity(mm_iters);
    let mut unmap_ns = Vec::with_capacity(mm_iters);
    for _ in 0..mm_iters {
        let t0 = Instant::now();
        platform
            .map(
                &space,
                GuestRange::new(data_addr, 4096),
                extent,
                Prot::READ.union(Prot::WRITE),
            )
            .expect("map");
        map_ns.push(t0.elapsed().as_nanos() as u64);

        let t1 = Instant::now();
        platform
            .protect(&space, GuestRange::new(data_addr, 4096), Prot::READ)
            .expect("protect");
        prot_ns.push(t1.elapsed().as_nanos() as u64);

        let t2 = Instant::now();
        platform
            .unmap(&space, GuestRange::new(data_addr, 4096))
            .expect("unmap");
        unmap_ns.push(t2.elapsed().as_nanos() as u64);
    }
    let (m_avg, m_p50, m_p95) = latency_stats_us(map_ns);
    let (p_avg, p_p50, p_p95) = latency_stats_us(prot_ns);
    let (u_avg, u_p50, u_p95) = latency_stats_us(unmap_ns);

    // 4. Cross-thread `kick` wake latency
    let mut kick_ns = Vec::with_capacity(kick_iters);
    for _ in 0..kick_iters {
        let mut spin_regs = Regs::default();
        spin_regs.general.pt.pc = code_addr + 8; // `b .`
        let elapsed = thread::scope(|s| {
            let h = s.spawn(|| platform.run(&mut vcpu, &space, &mut spin_regs));
            thread::sleep(Duration::from_millis(1));
            let t0 = Instant::now();
            platform.kick(vcpu_id).expect("kick");
            let exit = h.join().expect("join").expect("kick run");
            let dt = t0.elapsed().as_nanos() as u64;
            assert_eq!(exit, Exit::Kicked);
            dt
        });
        kick_ns.push(elapsed);
    }
    let (k_avg, k_p50, k_p95) = latency_stats_us(kick_ns);

    println!("[{label}]");
    println!(
        "  svc #0 round-trip (n={syscall_iters}): avg={svc_avg:.2} us, p50={svc_p50:.2} us, p95={svc_p95:.2} us"
    );
    println!(
        "  page-fault trap   (n={fault_iters}):   avg={f_avg:.2} us, p50={f_p50:.2} us, p95={f_p95:.2} us"
    );
    println!(
        "  Platform::map     (n={mm_iters}):    avg={m_avg:.2} us, p50={m_p50:.2} us, p95={m_p95:.2} us"
    );
    println!(
        "  Platform::protect (n={mm_iters}):    avg={p_avg:.2} us, p50={p_p50:.2} us, p95={p_p95:.2} us"
    );
    println!(
        "  Platform::unmap   (n={mm_iters}):    avg={u_avg:.2} us, p50={u_p50:.2} us, p95={u_p95:.2} us"
    );
    println!(
        "  Platform::kick    (n={kick_iters}):     avg={k_avg:.2} us, p50={k_p50:.2} us, p95={k_p95:.2} us"
    );

    host.release_region(data.id).unwrap();
    host.release_region(code.id).unwrap();
    (svc_avg, svc_p50, svc_p95)
}

#[test]
#[ignore = "benchmark: head-to-head arm64 native vs PtracePlatform vs SeccompTrapPlatform"]
fn bench_k3_head_to_head_native_ptrace_vs_systrap() {
    let host = LinuxHost::new();

    println!("=== K3 Head-to-Head arm64 Linux Platform Benchmarks ===");

    // 1. Native Linux `getpid` syscall baseline (batch of 100k for accurate sub-us timing + per-call samples).
    let native_iters = 50_000usize;
    for _ in 0..1_000 {
        std::hint::black_box(raw_linux_getpid());
    }
    let t_native = Instant::now();
    for _ in 0..native_iters {
        std::hint::black_box(raw_linux_getpid());
    }
    let native_avg_us = (t_native.elapsed().as_nanos() as f64 / native_iters as f64) / 1_000.0;
    println!(
        "[Native Linux getpid] (n={native_iters}): avg={native_avg_us:.3} us ({:.1} ns/call)",
        native_avg_us * 1_000.0
    );

    // 2. PtracePlatform (production x7 workaround + unconditional NT_ARM_SYSTEM_CALL=-1)
    let ptrace = PtracePlatform::new().expect("PtracePlatform::new");
    let (pt_avg, pt_p50, _) = bench_platform_ops(
        "PtracePlatform (production)",
        &host,
        &ptrace,
        VcpuId(900),
        BenchIters {
            syscall: 2_000,
            mm: 500,
            fault: 1_000,
            kick: 50,
        },
    );

    // 3. SeccompTrapPlatform — pure futex (`spin_ns = 0`)
    let st_futex = SeccompTrapPlatform::with_config(SeccompTrapConfig::pure_futex())
        .expect("SeccompTrapPlatform pure_futex");
    let (ft_avg, ft_p50, _) = bench_platform_ops(
        "SeccompTrapPlatform (pure futex, spin_ns=0)",
        &host,
        &st_futex,
        VcpuId(901),
        BenchIters {
            syscall: 5_000,
            mm: 500,
            fault: 2_000,
            kick: 50,
        },
    );

    // 4. SeccompTrapPlatform — spin-then-futex sweep (10 us, 50 us, 200 us)
    for (idx, spin_ns) in [10_000u64, 50_000, 200_000].into_iter().enumerate() {
        let st_spin = SeccompTrapPlatform::with_config(SeccompTrapConfig::with_spin_ns(spin_ns))
            .expect("SeccompTrapPlatform spin");
        let label = format!("SeccompTrapPlatform (spin_ns={spin_ns})");
        let (sp_avg, sp_p50, _) = bench_platform_ops(
            &label,
            &host,
            &st_spin,
            VcpuId(902 + idx as u32),
            BenchIters {
                syscall: 5_000,
                mm: 500,
                fault: 2_000,
                kick: 50,
            },
        );
        println!(
            "  => speedup vs PtracePlatform: {:.2}x avg ({:.2}x p50); vs pure-futex: {:.2}x avg ({:.2}x p50)",
            pt_avg / sp_avg,
            pt_p50 / sp_p50,
            ft_avg / sp_avg,
            ft_p50 / sp_p50,
        );
    }
}
