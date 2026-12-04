use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::SIGKILL;
use rvisor_kernel_arch::Arch;
use rvisor_kernel_arch::arm64::{Arm64, FpState, PAGE_SIZE, syscall};
use rvisor_kernel_core::{
    Access, Exit, GuestRange, Host, Platform, PlatformError, Prot, VcpuConfig, VcpuId,
};
use rvisor_kernel_platform::{BackingRegistry, LinuxHost, SeccompTrapConfig, SeccompTrapPlatform};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use crate::helpers::*;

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
