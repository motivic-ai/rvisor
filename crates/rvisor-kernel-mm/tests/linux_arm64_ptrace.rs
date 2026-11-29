#![forbid(unsafe_code)]

//! Live Linux arm64 `PtracePlatform` + `LinuxHost` integration test for `rvisor-kernel-mm` (R5).
//!
//! Exercises real guest execution on arm64 Linux (CI `Linux (arm64)` runner):
//! 1. Demand-zero anonymous page fault -> guest writes and reads back via real `ptrace`.
//! 2. Imprecise `Access::UNKNOWN` read-then-write copy-on-write fault breaking on real `ptrace`.
//! 3. Executing the fixed Rule H2 signal-return trampoline page (`mov x8, #139; svc #0`).

#![cfg(all(target_os = "linux", target_arch = "aarch64"))]

use std::sync::{Arc, OnceLock};

use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_PRIVATE};
use rvisor_kernel_arch::Regs;
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, syscall};
use rvisor_kernel_core::{Access, Exit, Platform, Prot, VcpuConfig, VcpuId, init_host};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{FaultResolution, MmManager};
use rvisor_kernel_platform::{BackingRegistry, LinuxHost, PtracePlatform};

const PAGE_U64: u64 = PAGE_SIZE as u64;

// Verified AArch64 instruction encodings (little-endian).
const INSN_LDR_X1_X0: u32 = 0xF940_0001; // ldr x1, [x0]
const INSN_STR_X1_X0: u32 = 0xF900_0001; // str x1, [x0]
const INSN_LDR_X2_X0: u32 = 0xF940_0002; // ldr x2, [x0]
const INSN_SVC0: u32 = 0xD400_0001; // svc #0

fn init_linux_platform() -> Arc<PtracePlatform> {
    static PLATFORM: OnceLock<Arc<PtracePlatform>> = OnceLock::new();
    Arc::clone(PLATFORM.get_or_init(|| {
        let registry = Arc::new(BackingRegistry::new());
        let host: &'static LinuxHost =
            Box::leak(Box::new(LinuxHost::with_registry(Arc::clone(&registry))));
        let _ = init_host(host);
        Arc::new(PtracePlatform::with_registry(registry).expect("PtracePlatform::with_registry"))
    }))
}

fn encode_insns(insns: &[u32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(insns.len() * 4);
    for &w in insns {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    bytes
}

#[test]
fn r5_live_linux_arm64_ptrace_demand_fault_cow_and_trampoline() {
    let platform = init_linux_platform();
    let pool = Arc::new(ExtentPool::new());
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform))
        .expect("MmManager::new_standalone");
    let thread = mm.quiescence().register();
    let as_h = mm
        .create_address_space(&thread)
        .expect("create_address_space");
    let pspace = mm.platform_space(as_h).expect("platform_space");

    let mut vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(0),
            cpu_feature_mask: [0; 4],
        })
        .expect("new_vcpu");

    // 1. Execute the fixed Rule H2 signal-return trampoline page directly (`mov x8, #139; svc #0`).
    let mut regs = Regs::default();
    regs.general.pt.pc = ARM64_LAYOUT.sigreturn_trampoline_addr;
    let exit = platform.run(&mut vcpu, &pspace, &mut regs).unwrap();
    assert_eq!(exit, Exit::Syscall);
    assert_eq!(
        regs.general.pt.x[8],
        syscall::SYS_RT_SIGRETURN,
        "Rule H2 trampoline page must invoke SYS_rt_sigreturn (139)"
    );

    // 2. Map a code page (`str x1, [x0]; ldr x2, [x0]; svc #0`) and an unmapped demand-zero data page.
    let code_va = 0x0000_0000_2000_0000u64;
    let code_bytes = encode_insns(&[INSN_STR_X1_X0, INSN_LDR_X2_X0, INSN_SVC0]);
    mm.map_initial_segment(
        &thread,
        as_h,
        code_va,
        PAGE_U64,
        Prot::READ.union(Prot::EXEC),
        0,
        &code_bytes,
        true,
    )
    .expect("map code segment");

    let data_va = mm
        .mmap_anonymous(
            &thread,
            as_h,
            0,
            PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .expect("mmap anonymous data page");

    let sentinel = 0x0123_4567_89AB_CDEFu64;
    regs = Regs::default();
    regs.general.pt.pc = code_va;
    regs.general.pt.x[0] = data_va + 64;
    regs.general.pt.x[1] = sentinel;

    // Guest faults on unmapped demand-zero page with ptrace Access::UNKNOWN -> mm maps it RW -> guest writes & reads back!
    let exit_fault = platform.run(&mut vcpu, &pspace, &mut regs).unwrap();
    match exit_fault {
        Exit::Fault { addr, access } => {
            assert_eq!(addr, data_va + 64);
            let res = mm.handle_fault(as_h, addr, access).unwrap();
            assert_eq!(
                res,
                FaultResolution::Mapped {
                    page_va: data_va,
                    installed_prot: Prot::READ.union(Prot::WRITE)
                }
            );
        }
        other => panic!("expected demand-zero fault, got {other:?}"),
    }

    let exit_done = platform.run(&mut vcpu, &pspace, &mut regs).unwrap();
    assert_eq!(exit_done, Exit::Syscall);
    assert_eq!(regs.general.pt.x[2], sentinel);
    assert_eq!(mm.read_guest_u64(as_h, data_va + 64).unwrap(), sentinel);

    // 3. Real arm64 ptrace imprecise Access::UNKNOWN read-then-write CoW break!
    let cow_code_va = 0x0000_0000_2001_0000u64;
    let cow_code = encode_insns(&[
        INSN_LDR_X1_X0, // read shared page -> fault 1 (maps READ)
        INSN_SVC0,      // observe x1 == orig_val while refcount still 2
        INSN_STR_X1_X0, // write shared page -> fault 2 (infers WRITE, breaks CoW)
        INSN_LDR_X2_X0, // read back new value
        INSN_SVC0,
    ]);
    mm.map_initial_segment(
        &thread,
        as_h,
        cow_code_va,
        PAGE_U64,
        Prot::READ.union(Prot::EXEC),
        0,
        &cow_code,
        true,
    )
    .unwrap();

    let orig = pool.alloc_extent(1).unwrap();
    let orig_val = 0x1122_3344_5566_7788u64;
    let new_val = 0xDEAD_BEEF_CAFE_BABEu64;
    pool.write_u64(orig.extent, 128, orig_val).unwrap();
    let cow_va = 0x0000_0000_3000_0000u64;
    mm.map_cow_extent(&thread, as_h, cow_va, orig, Prot::READ.union(Prot::WRITE))
        .unwrap();
    assert_eq!(pool.page_refcount(orig.extent, 0), 2);

    regs = Regs::default();
    regs.general.pt.pc = cow_code_va;
    regs.general.pt.x[0] = cow_va + 128;

    // Read fault -> maps READ only (refcount stays 2).
    match platform.run(&mut vcpu, &pspace, &mut regs).unwrap() {
        Exit::Fault { addr, access } => {
            assert_eq!(addr, cow_va + 128);
            assert_eq!(access, Access::UNKNOWN);
            let res = mm.handle_fault(as_h, addr, access).unwrap();
            assert_eq!(
                res,
                FaultResolution::Mapped {
                    page_va: cow_va,
                    installed_prot: Prot::READ
                }
            );
            assert_eq!(pool.page_refcount(orig.extent, 0), 2);
        }
        other => panic!("expected CoW read fault, got {other:?}"),
    }

    // Read succeeds, reaches first svc #0 with x1 == orig_val.
    assert_eq!(
        platform.run(&mut vcpu, &pspace, &mut regs).unwrap(),
        Exit::Syscall
    );
    assert_eq!(regs.general.pt.x[1], orig_val);

    // Replace x1 = new_val and continue into str x1, [x0] -> write fault with Access::UNKNOWN!
    regs.general.pt.x[1] = new_val;
    match platform.run(&mut vcpu, &pspace, &mut regs).unwrap() {
        Exit::Fault { addr, access } => {
            assert_eq!(addr, cow_va + 128);
            assert_eq!(access, Access::UNKNOWN);
            let res = mm.handle_fault(as_h, addr, access).unwrap();
            assert_eq!(
                res,
                FaultResolution::CowBroken {
                    page_va: cow_va,
                    installed_prot: Prot::READ.union(Prot::WRITE)
                }
            );
            assert_eq!(pool.page_refcount(orig.extent, 0), 1);
        }
        other => panic!("expected CoW write fault, got {other:?}"),
    }

    // Write succeeds and ldr x2, [x0] reads new_val while original shared extent stays orig_val!
    assert_eq!(
        platform.run(&mut vcpu, &pspace, &mut regs).unwrap(),
        Exit::Syscall
    );
    assert_eq!(regs.general.pt.x[2], new_val);
    assert_eq!(mm.read_guest_u64(as_h, cow_va + 128).unwrap(), new_val);
    assert_eq!(pool.read_u64(orig.extent, 128).unwrap(), orig_val);

    pool.release_range(orig).unwrap();
    mm.destroy_address_space(&thread, as_h).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}
