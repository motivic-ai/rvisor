use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGBUS, SIGFPE, SIGILL, SIGSEGV, SIGSYS, SIGTRAP};
use rvisor_kernel_abi::time::Timespec;
use rvisor_kernel_arch::arm64::{
    ARM64_LAYOUT, Arm64, DEFAULT_FP_LAYOUT, FpState, PAGE_SIZE, SIGRETURN_TRAMPOLINE, pstate,
    syscall,
};
use rvisor_kernel_arch::{Arch, ArchKind};
use rvisor_kernel_core::{
    Access, CacheMode, DeviceRange, Exit, GuestRange, Host, MapSource, Platform, PlatformError,
    Prot, VcpuConfig, VcpuId,
};
use rvisor_kernel_platform::vdso::arm64::{
    ARM64_VDSO_PAGE, ARM64_VVAR_PAGE, SYM_CLOCK_GETTIME, build_arm64_vdso_image, install_arm64_vdso,
};
use rvisor_kernel_platform::vdso::lookup_vdso_symbol;
use rvisor_kernel_platform::{BackingRegistry, LinuxHost, SeccompTrapConfig, SeccompTrapPlatform};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use crate::helpers::*;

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
    let tmp = temp_dir("sigbus");
    let bus_path = tmp.path().join("trunc.bin");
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
    let tmp = temp_dir("ro-file");
    let file_path = tmp.path().join("ro.bin");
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
