#![forbid(unsafe_code)]

//! Acceptance tests for Package R6 (sys half: arm64 signal delivery,
//! `rt_sigreturn`, trampoline fallback, and syscall restart in `rvisor-kernel-sys`).

mod common;

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_PRIVATE, PROT_READ, PROT_WRITE};
use rvisor_kernel_abi::signal::{
    KernelSigAction, SA_RESTART, SA_RESTORER, SA_SIGINFO, SIGSEGV, SIGTERM, SIGUSR1, SIGUSR2,
    SigInfo, SigSet,
};
use rvisor_kernel_abi::time::Timespec;
use rvisor_kernel_arch::arm64::signal::SC_PSTATE_OFFSET;
use rvisor_kernel_arch::arm64::{
    ARM64_LAYOUT, FpState, RT_SIGFRAME_SIZE, RT_SIGFRAME_UC_OFFSET, UC_MCONTEXT_OFFSET, pstate,
    syscall,
};
use rvisor_kernel_arch::{Regs, SignalFrameLayout};
use rvisor_kernel_core::{Exit, Platform, VcpuConfig};
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
use rvisor_kernel_sys::TaskControl;
use rvisor_kernel_sys::{
    DEFAULT_STACK_SIZE, ElfLoadSpec, RestartKind, RunLoopHooks, SyscallArgs, SyscallOutcome,
    TaskExit, deliver_pending_signals, dispatch_syscall_arm64, load_static_elf64,
    run_task_loop_with_hooks,
};
use rvisor_kernel_task::ClockId;

use common::{PAGE_U64, TestKernelEnv};

#[test]
fn r6_deliver_handler_with_sa_restorer_and_sigreturn_restores_fp() {
    let mut env = TestKernelEnv::new_stub();
    let stack = env
        .mm
        .map_stack(
            &env.thread,
            env.as_handle,
            ARM64_LAYOUT.default_stack_top,
            DEFAULT_STACK_SIZE,
        )
        .expect("map_stack");
    assert!(stack.len >= DEFAULT_STACK_SIZE);

    let handler_addr = 0x0000_0000_0040_9000u64;
    let restorer_addr = 0x0000_0000_0040_8888u64;
    let act = KernelSigAction {
        handler: handler_addr,
        flags: SA_RESTORER | SA_SIGINFO,
        restorer: restorer_addr,
        mask: SigSet::of(SIGUSR1),
    };
    env.tasks
        .sigaction(env.thread_group, SIGTERM, Some(act), &env.thread)
        .expect("install SIGTERM handler with SA_RESTORER");

    let initial_mask = SigSet::of(SIGUSR2);
    env.tasks
        .set_blocked_mask(env.owner.as_mut().unwrap(), initial_mask);

    // Populate distinct non-zero general registers, real arm64 EL0t pstate, and non-zero FpState.
    let mut pre_regs = Regs::default();
    for (i, slot) in pre_regs.general.pt.x.iter_mut().enumerate() {
        *slot = 0x1000_0000_0000_0000 + (i as u64) * 0x0101_0001 + 7;
    }
    pre_regs.general.pt.x[0] = 0xCAFE_BABE_1234_5678;
    // Intentionally 8-byte aligned SP to verify delivery aligns frame SP down to 16 bytes.
    pre_regs.general.pt.sp = ARM64_LAYOUT.default_stack_top - 8;
    pre_regs.general.pt.pc = 0x0000_0000_0040_1234;
    pre_regs.general.pt.pstate = 0x6000_1000; // NZCV + SSBS bit
    pre_regs.general.tpidr_el0 = 0x0000_7efe_0000_1230;
    for (i, vreg) in pre_regs.fp.vregs.iter_mut().enumerate() {
        *vreg = [
            0xA000_0000_0000_0000 | ((i as u64) << 8) | 0x11,
            0xB000_0000_0000_0000 | ((i as u64) << 8) | 0x22,
        ];
    }
    pre_regs.fp.fpsr = 0x0800_0015;
    pre_regs.fp.fpcr = 0x0340_0000;
    env.tasks.store_regs(env.owner.as_mut().unwrap(), pre_regs);

    // Drain prior dirty pages so we can verify signal frame copy-out marks guest stack pages dirty.
    let _ = env.pool.drain_dirty();

    // Queue SIGTERM and deliver signal frame.
    let queued = env
        .tasks
        .queue_group_signal(env.thread_group, SIGTERM, SigInfo::default(), &env.thread)
        .expect("queue SIGTERM");
    assert!(queued);

    let delivery = {
        let owner = env.owner.as_mut().unwrap();
        deliver_pending_signals(
            &env.mm,
            &env.tasks,
            owner,
            env.thread_group,
            env.as_handle,
            &env.thread,
            None,
        )
    };
    let layout = match delivery {
        rvisor_kernel_sys::SignalDeliveryResult::DeliveredHandler { signo, layout } => {
            assert_eq!(signo, SIGTERM);
            layout
        }
        other => panic!("expected DeliveredHandler, got {other:?}"),
    };

    // Verify handler entry register state.
    let handler_regs = env.tasks.load_regs(env.owner_ref());
    assert_eq!(handler_regs.general.pt.x[0], SIGTERM as u64);
    assert_eq!(handler_regs.general.pt.x[1], layout.info_addr);
    assert_eq!(handler_regs.general.pt.x[2], layout.ucontext_addr);
    assert_eq!(handler_regs.general.pt.x[30], restorer_addr);
    assert_eq!(handler_regs.general.pt.sp, layout.frame_addr);
    assert_eq!(handler_regs.general.pt.sp % 16, 0);
    assert_eq!(handler_regs.general.pt.pc, handler_addr);
    assert_eq!(handler_regs.general.tpidr_el0, pre_regs.general.tpidr_el0);
    assert_eq!(
        handler_regs.fp,
        FpState::default(),
        "live FP state must be reset on handler entry"
    );

    // Blocked mask during handler must include initial mask | sa_mask | SIGTERM.
    assert_eq!(
        env.tasks.blocked_mask(env.owner_ref()),
        initial_mask
            .union(SigSet::of(SIGUSR1))
            .union(SigSet::of(SIGTERM))
    );

    // Verify guest stack frame write went through R5/R2 and marked dirty pages.
    let dirty = env.pool.drain_dirty();
    assert!(
        !dirty.is_empty(),
        "signal frame copy-out must mark guest stack pages dirty in R2"
    );

    // Verify the frame bytes exist in guest memory before invoking rt_sigreturn.
    let mut frame_bytes = vec![0u8; RT_SIGFRAME_SIZE];
    env.mm
        .copy_in(env.as_handle, layout.frame_addr, &mut frame_bytes)
        .expect("read rt_sigframe from guest stack");

    // Clobber handler registers and FP state (while keeping sp == frame_addr).
    let mut clobbered = handler_regs;
    clobbered.general.pt.x[0] = 0xDEAD_0000;
    clobbered.general.pt.x[19] = 0xBAD0_BAD0;
    clobbered.fp.vregs[0] = [0xFFFF, 0xEEEE];
    clobbered.fp.fpsr = 0x9999;
    env.tasks.store_regs(env.owner.as_mut().unwrap(), clobbered);

    // Invoke SYS_RT_SIGRETURN (139) and assert NoWriteReturn + exact context restoration!
    let outcome = {
        let mut ctx = env.make_ctx();
        dispatch_syscall_arm64(
            syscall::SYS_RT_SIGRETURN as usize,
            &mut ctx,
            &SyscallArgs::default(),
        )
    };
    assert_eq!(outcome, SyscallOutcome::NoWriteReturn);

    let restored = env.tasks.load_regs(env.owner_ref());
    assert_eq!(restored.general.pt, pre_regs.general.pt);
    assert_eq!(
        restored.general.pt.x[0], pre_regs.general.pt.x[0],
        "rt_sigreturn must restore pre-signal x0 untouched"
    );
    assert_eq!(restored.general.tpidr_el0, pre_regs.general.tpidr_el0);
    assert_eq!(restored.fp, pre_regs.fp);
    assert_eq!(env.tasks.blocked_mask(env.owner_ref()), initial_mask);

    // Negative check: corrupt saved pstate with privileged EL1 mode bit -> forces SIGSEGV!
    let pstate_off = RT_SIGFRAME_UC_OFFSET + UC_MCONTEXT_OFFSET + SC_PSTATE_OFFSET;
    let bad_pstate = pstate::MODE_EL0T | 0x5 | pstate::DAIF_MASK;
    frame_bytes[pstate_off..pstate_off + 8].copy_from_slice(&bad_pstate.to_le_bytes());
    env.mm
        .copy_out(env.as_handle, layout.frame_addr, &frame_bytes)
        .expect("write corrupted pstate frame");
    env.tasks.general_regs_mut(env.owner.as_mut().unwrap()).sp = layout.frame_addr;
    let corrupt_outcome = {
        let mut ctx = env.make_ctx();
        dispatch_syscall_arm64(
            syscall::SYS_RT_SIGRETURN as usize,
            &mut ctx,
            &SyscallArgs::default(),
        )
    };
    assert_eq!(corrupt_outcome, SyscallOutcome::NoWriteReturn);
    assert!(
        env.tasks
            .pending_signals(env.owner_ref(), &env.thread)
            .contains(SIGSEGV),
        "corrupt PSTATE in rt_sigreturn must force SIGSEGV"
    );
    assert_ne!(
        env.tasks.general_regs(env.owner_ref()).pstate,
        bad_pstate,
        "privileged PSTATE must never be loaded into guest regs"
    );

    env.teardown();
}

#[test]
fn r6_deliver_handler_without_sa_restorer_uses_rule_h2_trampoline() {
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        use std::sync::{Condvar, Mutex};

        let fixture = common::load_arm64_fixture("spinloop-raw-sigaction");
        let mut env = TestKernelEnv::with_platform(common::ptrace_platform());
        let loaded = load_static_elf64(
            &env.mm,
            &env.thread,
            env.as_handle,
            &fixture,
            &ElfLoadSpec::new(&[b"/bin/spinloop-raw-sigaction"], &[]),
        )
        .expect("load spinloop-raw-sigaction ELF64");
        env.tasks
            .store_regs(env.owner.as_mut().unwrap(), loaded.initial_regs);

        let pspace = env
            .mm
            .platform_space(env.as_handle)
            .expect("platform_space");
        let vcpu_id = common::next_vcpu_id();
        let mut vcpu = env
            .platform
            .new_vcpu(&VcpuConfig {
                id: vcpu_id,
                cpu_feature_mask: [0; 4],
            })
            .expect("new_vcpu");

        let ready_pair = Arc::new((Mutex::new(Vec::<u8>::new()), Condvar::new()));
        let ready_sink = Arc::clone(&ready_pair);
        let _console_guard = common::install_console_sink(Arc::new(move |bytes| {
            let (lock, cv) = &*ready_sink;
            let mut buf = lock.lock().unwrap_or_else(|e| e.into_inner());
            buf.extend_from_slice(bytes);
            if buf.windows(6).any(|w| w == b"ready\n") {
                cv.notify_all();
            }
        }));

        let control = TaskControl::new(
            Arc::clone(&env.platform),
            Arc::clone(&env.tasks),
            env.thread_group,
            vcpu_id,
        );
        let ctrl_control = control.clone();
        let ctrl_quiescence = Arc::clone(&env.quiescence);
        let ctrl_ready = Arc::clone(&ready_pair);

        let sender = thread::spawn(move || {
            let ctrl_thread = ctrl_quiescence.register();
            let (lock, cv) = &*ctrl_ready;
            let mut buf = lock.lock().unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !buf.windows(6).any(|w| w == b"ready\n") {
                if let Some(exit) = ctrl_control.exit_status() {
                    panic!(
                        "spinloop-raw-sigaction exited early with {exit:?} before printing `ready\\n`"
                    );
                }
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(
                    !rem.is_zero(),
                    "timed out waiting for `ready\\n` from spinloop-raw-sigaction"
                );
                let (g, _) = cv
                    .wait_timeout(buf, rem.min(Duration::from_millis(50)))
                    .unwrap();
                buf = g;
            }
            drop(buf);
            ctrl_control
                .send_sigterm(&ctrl_thread)
                .expect("send SIGTERM to spinloop-raw-sigaction");
        });

        #[derive(Default)]
        struct TrampolineHooks {
            delivered_x30: Option<u64>,
            delivered_restorer: Option<u64>,
            sigreturn_pc: Option<u64>,
            saw_raw_sigaction: bool,
        }

        impl RunLoopHooks for TrampolineHooks {
            fn on_syscall_enter(
                &mut self,
                nr: u64,
                _args: &SyscallArgs,
                regs: &Regs,
                _bypass_seccomp: bool,
            ) {
                if nr == syscall::SYS_RT_SIGACTION {
                    self.saw_raw_sigaction = true;
                }
                if nr == syscall::SYS_RT_SIGRETURN {
                    self.sigreturn_pc = Some(regs.general.pt.pc);
                }
            }

            fn on_signal_delivered(
                &mut self,
                signo: i32,
                layout: &SignalFrameLayout,
                handler_regs: &Regs,
            ) {
                if signo == SIGTERM {
                    self.delivered_x30 = Some(handler_regs.general.pt.x[30]);
                    self.delivered_restorer = Some(layout.restorer_addr);
                }
            }
        }

        let mut hooks = TrampolineHooks::default();
        let owner = env.owner.take().unwrap();
        let outcome = run_task_loop_with_hooks(
            env.platform.as_ref(),
            &env.mm,
            &env.tasks,
            &mut vcpu,
            &pspace,
            owner,
            env.thread_group,
            env.as_handle,
            &mut env.thread,
            &mut hooks,
        )
        .expect("run_task_loop_with_hooks on live arm64 PtracePlatform");
        control.notify_exited(outcome.exit);
        ready_pair.1.notify_all();
        env.owner = Some(outcome.owner);
        sender.join().expect("controller thread join");

        assert!(hooks.saw_raw_sigaction);
        assert_eq!(
            hooks.delivered_x30,
            Some(ARM64_LAYOUT.sigreturn_trampoline_addr),
            "x30 must point to ARM64_LAYOUT.sigreturn_trampoline_addr when SA_RESTORER is unset"
        );
        assert_eq!(
            hooks.delivered_restorer,
            Some(ARM64_LAYOUT.sigreturn_trampoline_addr)
        );
        assert_eq!(
            hooks.sigreturn_pc,
            Some(ARM64_LAYOUT.sigreturn_trampoline_addr + 8),
            "handler return must execute `mov x8, #139; svc #0` on the mapped Rule H2 trampoline page"
        );
        assert_eq!(outcome.exit, TaskExit::GroupExited(0));
        env.teardown();
    }

    #[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
    {
        use rvisor_kernel_core::Prot;
        // Portable x86-64/macOS path: load the real `spinloop-raw-sigaction` ELF64 fixture to
        // verify segments & trampoline mapping, then drive a real arm64 instruction-fetching
        // MockPlatform executing raw rt_sigaction(sa_flags=0, sa_restorer=0), SIGTERM delivery,
        // handler `ret` -> REAL mapped trampoline page (`mov x8, #139; svc #0`) -> rt_sigreturn
        // -> exit_group(0)!
        let fixture = common::load_arm64_fixture("spinloop-raw-sigaction");
        let host = common::mock_host();
        let platform = common::Arm64MockPlatform::new(host);
        let mut env = TestKernelEnv::with_platform(Arc::clone(&platform));

        let loaded = load_static_elf64(
            &env.mm,
            &env.thread,
            env.as_handle,
            &fixture,
            &ElfLoadSpec::new(&[b"/bin/spinloop-raw-sigaction"], &[]),
        )
        .expect("load spinloop-raw-sigaction ELF64");
        let pspace = env
            .mm
            .platform_space(env.as_handle)
            .expect("platform_space");

        // Verify the mapped Rule H2 trampoline page decodes to `mov x8, #139; svc #0`.
        assert_eq!(
            platform.fetch_insn(&pspace, ARM64_LAYOUT.sigreturn_trampoline_addr),
            Ok(rvisor_kernel_arch::arm64::MOV_X8_RT_SIGRETURN_INSN)
        );
        assert_eq!(
            platform.fetch_insn(&pspace, ARM64_LAYOUT.sigreturn_trampoline_addr + 4),
            Ok(rvisor_kernel_arch::arm64::SVC_0_INSN)
        );

        // Map a tiny arm64 guest code page:
        // - Main entry (va):  movz x0, #0; movz x8, #94 (exit_group); svc #0
        // - Handler (va+16):  ret  (jumps straight to x30 == Rule H2 trampoline!)
        let code_va = 0x0000_0000_1000_0000u64;
        let handler_va = code_va + 16;
        let insns: [u32; 5] = [
            common::aarch64_movz(0, 0),
            common::aarch64_movz(8, syscall::SYS_EXIT_GROUP as u16),
            rvisor_kernel_arch::arm64::SVC_0_INSN,
            0,
            common::AARCH64_RET,
        ];
        let mut code_bytes = Vec::with_capacity(insns.len() * 4);
        for w in insns {
            code_bytes.extend_from_slice(&w.to_le_bytes());
        }
        env.mm
            .map_initial_segment(
                &env.thread,
                env.as_handle,
                code_va,
                PAGE_U64,
                Prot::READ.union(Prot::EXEC),
                0,
                &code_bytes,
                true,
            )
            .expect("map arm64 test code");

        // Install handler via raw SYS_RT_SIGACTION with sa_flags = 0 and sa_restorer = 0.
        let data_va = env
            .mm
            .mmap_anonymous(
                &env.thread,
                env.as_handle,
                0,
                PAGE_U64,
                Prot::READ.union(Prot::WRITE),
                MAP_PRIVATE | MAP_ANONYMOUS,
            )
            .expect("mmap kact buffer");
        let mut kact = [0u8; 32];
        kact[0..8].copy_from_slice(&handler_va.to_le_bytes());
        // flags = 0 (NO SA_RESTORER), restorer = 0, mask = 0
        env.mm
            .copy_out(env.as_handle, data_va, &kact)
            .expect("write kact");
        {
            let mut ctx = env.make_ctx();
            let rc = dispatch_syscall_arm64(
                syscall::SYS_RT_SIGACTION as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [SIGTERM as u64, data_va, 0, 8, 0, 0],
                },
            );
            assert_eq!(rc, SyscallOutcome::Return(0));
        }

        // Start guest at `code_va` with the real loaded stack and a pre-signal x0 sentinel.
        let mut start_regs = loaded.initial_regs;
        start_regs.general.pt.pc = code_va;
        start_regs.general.pt.x[0] = 0x1357_2468;
        env.tasks
            .store_regs(env.owner.as_mut().unwrap(), start_regs);

        // Queue SIGTERM before entering the run loop.
        env.tasks
            .queue_group_signal(env.thread_group, SIGTERM, SigInfo::default(), &env.thread)
            .expect("queue SIGTERM");

        #[derive(Default)]
        struct TrampolineHooks {
            delivered_x30: Option<u64>,
            sigreturn_pc: Option<u64>,
        }
        impl RunLoopHooks for TrampolineHooks {
            fn on_syscall_enter(
                &mut self,
                nr: u64,
                _args: &SyscallArgs,
                regs: &Regs,
                _bypass_seccomp: bool,
            ) {
                if nr == syscall::SYS_RT_SIGRETURN {
                    self.sigreturn_pc = Some(regs.general.pt.pc);
                }
            }
            fn on_signal_delivered(
                &mut self,
                signo: i32,
                _layout: &SignalFrameLayout,
                handler_regs: &Regs,
            ) {
                if signo == SIGTERM {
                    self.delivered_x30 = Some(handler_regs.general.pt.x[30]);
                }
            }
        }

        let mut vcpu = env
            .platform
            .new_vcpu(&VcpuConfig {
                id: common::next_vcpu_id(),
                cpu_feature_mask: [0; 4],
            })
            .expect("new_vcpu");
        let mut hooks = TrampolineHooks::default();
        let owner = env.owner.take().unwrap();
        let outcome = run_task_loop_with_hooks(
            env.platform.as_ref(),
            &env.mm,
            &env.tasks,
            &mut vcpu,
            &pspace,
            owner,
            env.thread_group,
            env.as_handle,
            &mut env.thread,
            &mut hooks,
        )
        .expect("run_task_loop_with_hooks");
        env.owner = Some(outcome.owner);

        assert_eq!(
            hooks.delivered_x30,
            Some(ARM64_LAYOUT.sigreturn_trampoline_addr)
        );
        assert_eq!(
            hooks.sigreturn_pc,
            Some(ARM64_LAYOUT.sigreturn_trampoline_addr + 8)
        );
        assert_eq!(outcome.exit, TaskExit::GroupExited(0));
        env.teardown();
    }
}

#[test]
fn r6_syscall_restart_preserves_args_saved_mask_and_reuses_for_stop() {
    let mut env = TestKernelEnv::new_stub();
    env.mm
        .map_stack(
            &env.thread,
            env.as_handle,
            ARM64_LAYOUT.default_stack_top,
            DEFAULT_STACK_SIZE,
        )
        .expect("map_stack");

    let arg_page = env
        .mm
        .mmap_anonymous_abi(
            &env.thread,
            env.as_handle,
            0,
            PAGE_U64,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .expect("mmap arg page");

    // -------------------------------------------------------------------------
    // Part 1: Caught SA_RESTART signal interrupts a blocking syscall with an
    //         armed absolute deadline, saved args, and saved signal mask.
    // -------------------------------------------------------------------------
    let handler_addr = 0x0000_0000_0040_A000u64;
    let act_restart = KernelSigAction {
        handler: handler_addr,
        flags: SA_RESTART,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    env.tasks
        .sigaction(env.thread_group, SIGUSR1, Some(act_restart), &env.thread)
        .expect("install SA_RESTART SIGUSR1 handler");

    let orig_mask = SigSet::of(SIGUSR2);
    env.tasks
        .set_blocked_mask(env.owner.as_mut().unwrap(), orig_mask);
    // Simulate a blocking syscall that temporarily swapped the signal mask (as in ppoll/sigsuspend).
    let prev = env
        .tasks
        .enter_saved_sigmask(env.owner.as_mut().unwrap(), SigSet::EMPTY);
    assert_eq!(prev, orig_mask);

    let orig_x0 = arg_page;
    let saved_deadline = ClockId::Monotonic.deadline_after(500_000_000);
    {
        let g = env.tasks.general_regs_mut(env.owner.as_mut().unwrap());
        g.pc = 0x0000_0000_0040_1004; // pc right after 4-byte `svc #0`
        g.sp = ARM64_LAYOUT.default_stack_top - 64;
        g.x[0] = orig_x0;
        g.x[8] = syscall::SYS_NANOSLEEP;
        g.save_orig_x0();
        // Simulate syscall clobbering x0 before unwinding.
        g.x[0] = 0x9999_9999;
    }
    {
        let rec = env.tasks.restart_record_mut(env.owner.as_mut().unwrap());
        rec.arm(
            syscall::SYS_NANOSLEEP,
            rvisor_kernel_task::RestartKind::Sys,
            1,
        );
        rec.set_deadline(saved_deadline);
        rec.args[0] = 0x1122_3344_5566_7788;
    }

    env.tasks
        .queue_task_signal(env.task, SIGUSR1, SigInfo::default(), &env.thread)
        .expect("queue SIGUSR1");

    let delivery = {
        let owner = env.owner.as_mut().unwrap();
        deliver_pending_signals(
            &env.mm,
            &env.tasks,
            owner,
            env.thread_group,
            env.as_handle,
            &env.thread,
            Some(RestartKind::Sys),
        )
    };
    assert!(matches!(
        delivery,
        rvisor_kernel_sys::SignalDeliveryResult::DeliveredHandler { signo, .. } if signo == SIGUSR1
    ));

    // RestartRecord must remain armed with bypass_seccomp, exact deadline, and saved args.
    {
        let rec = env.tasks.restart_record(env.owner_ref());
        assert!(rec.is_active());
        assert!(rec.bypass_seccomp());
        assert_eq!(rec.deadline(), Some(saved_deadline));
        assert_eq!(rec.args[0], 0x1122_3344_5566_7788);
    }

    // Handler returns via rt_sigreturn: verify pc rewound by 4, orig_x0 restored,
    // original saved signal mask restored, and RestartRecord still armed!
    {
        let mut ctx = env.make_ctx();
        let rc = dispatch_syscall_arm64(
            syscall::SYS_RT_SIGRETURN as usize,
            &mut ctx,
            &SyscallArgs::default(),
        );
        assert_eq!(rc, SyscallOutcome::NoWriteReturn);
    }
    {
        let g = env.tasks.general_regs(env.owner_ref());
        assert_eq!(
            g.pc, 0x0000_0000_0040_1000,
            "SA_RESTART must rewind pc by 4"
        );
        assert_eq!(g.x[0], orig_x0, "SA_RESTART must restore orig_x0");
    }
    assert_eq!(
        env.tasks.blocked_mask(env.owner_ref()),
        orig_mask,
        "saved signal mask must be restored after signal delivery + rt_sigreturn"
    );
    {
        let rec = env.tasks.restart_record(env.owner_ref());
        assert!(rec.is_active());
        assert!(rec.bypass_seccomp());
        assert_eq!(rec.deadline(), Some(saved_deadline));
        assert_eq!(rec.args[0], 0x1122_3344_5566_7788);
    }

    // -------------------------------------------------------------------------
    // Part 2: rt_sigsuspend-style RestartKind::NoHand with saved_sigmask.
    //         Even with SA_RESTART installed, NoHand returns -EINTR and restores
    //         the temporarily displaced signal mask via rt_sigreturn!
    // -------------------------------------------------------------------------
    let orig_mask_2 = SigSet::of(SIGUSR1).union(SigSet::of(SIGUSR2));
    env.tasks
        .set_blocked_mask(env.owner.as_mut().unwrap(), orig_mask_2);
    env.tasks
        .enter_saved_sigmask(env.owner.as_mut().unwrap(), SigSet::of(SIGUSR2));
    {
        let g = env.tasks.general_regs_mut(env.owner.as_mut().unwrap());
        g.pc = 0x0000_0000_0040_1804;
        g.x[0] = 0x1234;
        g.save_orig_x0();
    }
    env.tasks
        .queue_task_signal(env.task, SIGUSR1, SigInfo::default(), &env.thread)
        .expect("queue SIGUSR1 for NoHand");
    let nohand_delivery = {
        let owner = env.owner.as_mut().unwrap();
        deliver_pending_signals(
            &env.mm,
            &env.tasks,
            owner,
            env.thread_group,
            env.as_handle,
            &env.thread,
            Some(RestartKind::NoHand),
        )
    };
    assert!(matches!(
        nohand_delivery,
        rvisor_kernel_sys::SignalDeliveryResult::DeliveredHandler { signo, .. } if signo == SIGUSR1
    ));
    assert!(!env.tasks.restart_record(env.owner_ref()).is_active());
    {
        let mut ctx = env.make_ctx();
        let rc = dispatch_syscall_arm64(
            syscall::SYS_RT_SIGRETURN as usize,
            &mut ctx,
            &SyscallArgs::default(),
        );
        assert_eq!(rc, SyscallOutcome::NoWriteReturn);
    }
    assert_eq!(
        env.tasks.general_regs(env.owner_ref()).x[0],
        Errno::EINTR.to_syscall_ret(),
        "NoHand with handler must deliver -EINTR"
    );
    assert_eq!(
        env.tasks.general_regs(env.owner_ref()).pc,
        0x0000_0000_0040_1804,
        "NoHand with handler must NOT rewind pc"
    );
    assert_eq!(
        env.tasks.blocked_mask(env.owner_ref()),
        orig_mask_2,
        "NoHand must restore saved sigmask on rt_sigreturn"
    );

    // -------------------------------------------------------------------------
    // Part 3: Stop-the-world interruption of a real blocking `nanosleep` through
    //         `run_task_loop_with_hooks`: verify pc-=4, orig_x0 restored,
    //         absolute deadline preserved, guest memory args NOT re-read after
    //         corruption, and `bypass_seccomp == true` on restart!
    // -------------------------------------------------------------------------
    env.tasks
        .set_blocked_mask(env.owner.as_mut().unwrap(), SigSet::EMPTY);
    env.tasks
        .restart_record_mut(env.owner.as_mut().unwrap())
        .clear();

    let req_va = arg_page;
    let rem_va = arg_page + 64;
    let req_ts = Timespec {
        tv_sec: 0,
        tv_nsec: 80_000_000, // 80 ms
    };
    let mut ts_bytes = [0u8; 16];
    ts_bytes[0..8].copy_from_slice(&req_ts.tv_sec.to_le_bytes());
    ts_bytes[8..16].copy_from_slice(&req_ts.tv_nsec.to_le_bytes());
    env.mm
        .copy_out(env.as_handle, req_va, &ts_bytes)
        .expect("write req timespec");
    // Seed rem_va with sentinel so we can verify stop-the-world NEVER writes rem.
    let rem_sentinel = [0xA5u8; 16];
    env.mm
        .copy_out(env.as_handle, rem_va, &rem_sentinel)
        .expect("write rem sentinel");

    let mut start_regs = Regs::default();
    start_regs.general.pt.pc = 0x0000_0000_0040_2000;
    start_regs.general.pt.sp = ARM64_LAYOUT.default_stack_top - 128;
    start_regs.general.pt.x[0] = req_va;
    start_regs.general.pt.x[1] = rem_va;
    start_regs.general.pt.x[8] = syscall::SYS_NANOSLEEP;
    env.tasks
        .store_regs(env.owner.as_mut().unwrap(), start_regs);

    let pspace = env.mm.platform_space(env.as_handle).unwrap();
    let mut vcpu = env
        .platform
        .new_vcpu(&VcpuConfig {
            id: common::next_vcpu_id(),
            cpu_feature_mask: [0; 4],
        })
        .unwrap();

    // Step 1: initial nanosleep `svc #0` at pc=0x40_2000 -> advances pc to 0x40_2004.
    vcpu.push_step(|_, regs| {
        assert_eq!(regs.general.pt.pc, 0x0000_0000_0040_2000);
        regs.general.pt.pc += 4;
        Exit::Syscall
    });
    // Step 2: after stop-the-world rewind, pc MUST be back at 0x40_2000 with x0 == req_va!
    vcpu.push_step(move |_, regs| {
        assert_eq!(
            regs.general.pt.pc, 0x0000_0000_0040_2000,
            "stop-the-world restart must rewind pc by 4"
        );
        assert_eq!(
            regs.general.pt.x[0], req_va,
            "stop-the-world restart must restore orig_x0"
        );
        regs.general.pt.pc += 4;
        Exit::Syscall
    });
    // Step 3: after nanosleep completes returning 0, invoke exit_group(0).
    vcpu.push_step(|_, regs| {
        assert_eq!(regs.general.pt.x[0], 0, "restarted nanosleep must return 0");
        regs.general.pt.x[0] = 0;
        regs.general.pt.x[8] = syscall::SYS_EXIT_GROUP;
        regs.general.pt.pc += 4;
        Exit::Syscall
    });

    let tasks_bg = Arc::clone(&env.tasks);
    let task_h = env.task;
    let quiescence_bg = Arc::clone(&env.quiescence);
    let mm_ref = &env.mm;
    let as_h = env.as_handle;

    #[derive(Default)]
    struct RestartHooks {
        nanosleep_entries: Vec<bool>, // bypass_seccomp per entry
    }
    impl RunLoopHooks for RestartHooks {
        fn on_syscall_enter(
            &mut self,
            nr: u64,
            _args: &SyscallArgs,
            _regs: &Regs,
            bypass_seccomp: bool,
        ) {
            if nr == syscall::SYS_NANOSLEEP {
                self.nanosleep_entries.push(bypass_seccomp);
            }
        }
    }

    let mut hooks = RestartHooks::default();
    let owner = env.owner.take().unwrap();
    let outcome = thread::scope(|s| {
        let coord = s.spawn(move || {
            let coord_thread = quiescence_bg.register();
            // Wait until the task enters its interruptible nanosleep wait.
            let wait_deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !tasks_bg.waiters().is_in_interruptible_wait(task_h) {
                assert!(
                    std::time::Instant::now() < wait_deadline,
                    "timed out waiting for task to block in nanosleep"
                );
                thread::yield_now();
            }

            // Trigger stop-the-world and wait for task thread to park at safe point!
            tasks_bg.request_stop_all();
            assert!(
                tasks_bg.wait_all_parked(Some(&coord_thread), Duration::from_secs(5)),
                "task must park promptly on stop-the-world"
            );

            // Inspect parked task via OwnershipColumn claim: verify rewound pc, orig_x0,
            // armed deadline, and RESTART_FLAG_BYPASS_SECCOMP!
            let claim = tasks_bg
                .try_claim_task(task_h)
                .expect("parked task must be claimable");
            let parked_regs = *tasks_bg.general_regs_claimed(&claim);
            let parked_rec = *tasks_bg.restart_record_claimed(&claim);
            assert_eq!(parked_regs.pc, 0x0000_0000_0040_2000);
            assert_eq!(parked_regs.x[0], req_va);
            assert!(parked_rec.is_active());
            assert!(parked_rec.bypass_seccomp());
            let armed_deadline = parked_rec
                .deadline()
                .expect("armed absolute deadline must persist while parked");
            assert_eq!(armed_deadline.clock, ClockId::Monotonic);
            drop(claim);

            // Corrupt guest `req_va` with an invalid negative Timespec while parked!
            // If restart re-read guest memory it would fail with -EINVAL instead of completing.
            let mut bad_ts = [0u8; 16];
            bad_ts[0..8].copy_from_slice(&(-99i64).to_le_bytes());
            bad_ts[8..16].copy_from_slice(&(-1i64).to_le_bytes());
            mm_ref
                .copy_out(as_h, req_va, &bad_ts)
                .expect("overwrite req_va while parked");

            tasks_bg.unpark_all();
            armed_deadline
        });

        let out = run_task_loop_with_hooks(
            env.platform.as_ref(),
            &env.mm,
            &env.tasks,
            &mut vcpu,
            &pspace,
            owner,
            env.thread_group,
            env.as_handle,
            &mut env.thread,
            &mut hooks,
        )
        .expect("run_task_loop_with_hooks");
        let armed = coord.join().expect("coordinator join");
        (out, armed)
    });

    let (run_out, armed_deadline) = outcome;
    env.owner = Some(run_out.owner);
    assert_eq!(run_out.exit, TaskExit::GroupExited(0));
    assert_eq!(
        hooks.nanosleep_entries,
        vec![false, true],
        "first entry evaluates seccomp; restarted entry MUST set bypass_seccomp=true"
    );
    assert!(
        armed_deadline.is_expired(),
        "nanosleep must complete only once its preserved absolute deadline expires"
    );
    assert!(run_out.stats.stop_parks >= 1);

    // Transparent stop-the-world must NOT have written `rem_va`.
    let mut rem_after = [0u8; 16];
    env.mm
        .copy_in(env.as_handle, rem_va, &mut rem_after)
        .expect("read rem_va");
    assert_eq!(rem_after, rem_sentinel);

    env.teardown();
}
