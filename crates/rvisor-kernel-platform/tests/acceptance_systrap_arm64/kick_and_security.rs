use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::Arch;
use rvisor_kernel_arch::arm64::{Arm64, FpState, PAGE_SIZE, syscall};
use rvisor_kernel_core::{
    Access, Exit, GuestRange, Host, Platform, PlatformError, Prot, VcpuConfig,
};
use rvisor_kernel_platform::{BackingRegistry, LinuxHost, SeccompTrapConfig, SeccompTrapPlatform};
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use crate::helpers::*;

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
