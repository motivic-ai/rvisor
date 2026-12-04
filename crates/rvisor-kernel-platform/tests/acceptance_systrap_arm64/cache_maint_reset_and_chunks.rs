use rvisor_kernel_abi::signal::SIGSEGV;
use rvisor_kernel_arch::Arch;
use rvisor_kernel_arch::arm64::{Arm64, FpState, PAGE_SIZE, syscall};
use rvisor_kernel_core::{
    Access, Exit, ExtentRun, GuestRange, Host, MapSource, Platform, PlatformError, Prot, SpaceId,
    VcpuConfig, VcpuId,
};
use rvisor_kernel_platform::{BackingRegistry, LinuxHost, SeccompTrapPlatform};
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use crate::helpers::*;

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
