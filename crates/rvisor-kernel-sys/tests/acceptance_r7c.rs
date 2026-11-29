#![forbid(unsafe_code)]

//! Acceptance tests for Package R7c (`rt_sigaction`, `rt_sigprocmask`,
//! `rt_sigreturn` in `rvisor-kernel-sys/src/sys/`).

mod common;

use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_PRIVATE, PROT_READ, PROT_WRITE};
use rvisor_kernel_abi::signal::{
    KernelSigAction, SA_RESTART, SA_RESTORER, SA_SIGINFO, SIG_BLOCK, SIG_DFL, SIG_SETMASK,
    SIG_UNBLOCK, SIGKILL, SIGSTOP, SIGTERM, SIGUSR1, SIGUSR2, SigInfo, SigSet,
};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, FpState, Regs, syscall};
use rvisor_kernel_core::{Exit, Platform, VcpuConfig};
use rvisor_kernel_sys::{
    DEFAULT_STACK_SIZE, SyscallArgs, SyscallOutcome, TaskExit, deliver_pending_signals,
    dispatch_syscall_arm64, lookup_syscall_arm64, lookup_syscall_x86_64, run_task_loop,
};

use common::{PAGE_U64, TestKernelEnv};

fn encode_sigaction(act: KernelSigAction) -> [u8; 32] {
    let mut buf = [0u8; 32];
    buf[0..8].copy_from_slice(&act.handler.to_le_bytes());
    buf[8..16].copy_from_slice(&act.flags.to_le_bytes());
    buf[16..24].copy_from_slice(&act.restorer.to_le_bytes());
    buf[24..32].copy_from_slice(&act.mask.0.to_le_bytes());
    buf
}

fn decode_sigaction(buf: &[u8; 32]) -> KernelSigAction {
    KernelSigAction {
        handler: u64::from_le_bytes(buf[0..8].try_into().unwrap()),
        flags: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
        restorer: u64::from_le_bytes(buf[16..24].try_into().unwrap()),
        mask: SigSet(u64::from_le_bytes(buf[24..32].try_into().unwrap())),
    }
}

#[test]
fn r7c_rt_sigaction_installs_queries_validates_sigsetsize_and_rejects_kill_stop() {
    assert_eq!(
        lookup_syscall_arm64(syscall::SYS_RT_SIGACTION as usize)
            .unwrap()
            .name,
        "rt_sigaction"
    );
    assert_eq!(lookup_syscall_x86_64(13).unwrap().name, "rt_sigaction");

    let mut env = TestKernelEnv::new_stub();
    let buf_va = env
        .mm
        .mmap_anonymous_abi(
            &env.thread,
            env.as_handle,
            0,
            PAGE_U64,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .expect("mmap sigaction buffer");
    let act_va = buf_va;
    let oldact_va = buf_va + 64;

    // 1. Install handler WITH SA_RESTORER and read initial SIG_DFL into oldact.
    let act1 = KernelSigAction {
        handler: 0x40_1200,
        flags: SA_RESTORER | SA_SIGINFO | SA_RESTART,
        restorer: 0x40_8888,
        mask: SigSet::of(SIGUSR2).union(SigSet::of(SIGKILL)),
    };
    env.mm
        .copy_out(env.as_handle, act_va, &encode_sigaction(act1))
        .unwrap();
    let _ = env.pool.drain_dirty();

    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_RT_SIGACTION as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [SIGTERM as u64, act_va, oldact_va, 8, 0, 0]
                }
            ),
            SyscallOutcome::Return(0)
        );
    }
    assert!(
        !env.pool.drain_dirty().is_empty(),
        "writing oldact through mm must mark guest page dirty in R2"
    );

    let mut old_bytes = [0u8; 32];
    env.mm
        .copy_in(env.as_handle, oldact_va, &mut old_bytes)
        .unwrap();
    assert_eq!(decode_sigaction(&old_bytes).handler, SIG_DFL);

    // 2. Replace with handler WITHOUT SA_RESTORER; verify act1 returned in oldact (with SIGKILL stripped from mask).
    let act2 = KernelSigAction {
        handler: 0x40_2400,
        flags: 0,
        restorer: 0,
        mask: SigSet::of(SIGUSR1),
    };
    env.mm
        .copy_out(env.as_handle, act_va, &encode_sigaction(act2))
        .unwrap();
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_RT_SIGACTION as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [SIGTERM as u64, act_va, oldact_va, 8, 0, 0]
                }
            ),
            SyscallOutcome::Return(0)
        );
    }
    env.mm
        .copy_in(env.as_handle, oldact_va, &mut old_bytes)
        .unwrap();
    let got_act1 = decode_sigaction(&old_bytes);
    assert_eq!(got_act1.handler, act1.handler);
    assert_eq!(got_act1.flags, act1.flags);
    assert_eq!(got_act1.restorer, act1.restorer);
    assert_eq!(got_act1.mask, SigSet::of(SIGUSR2));

    // Read-only query (act = NULL) reads back act2.
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_RT_SIGACTION as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [SIGTERM as u64, 0, oldact_va, 8, 0, 0]
                }
            ),
            SyscallOutcome::Return(0)
        );
    }
    env.mm
        .copy_in(env.as_handle, oldact_va, &mut old_bytes)
        .unwrap();
    assert_eq!(decode_sigaction(&old_bytes), act2);

    // 3. Reject sigsetsize != 8, SIGKILL, SIGSTOP, invalid signal numbers, and bad pointers.
    {
        let mut ctx = env.make_ctx();
        for bad_size in [0u64, 4, 16, 128] {
            assert_eq!(
                dispatch_syscall_arm64(
                    syscall::SYS_RT_SIGACTION as usize,
                    &mut ctx,
                    &SyscallArgs {
                        args: [SIGTERM as u64, act_va, oldact_va, bad_size, 0, 0]
                    }
                ),
                SyscallOutcome::Error(Errno::EINVAL)
            );
        }
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_RT_SIGACTION as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [SIGKILL as u64, act_va, 0, 8, 0, 0]
                }
            ),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_RT_SIGACTION as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [SIGSTOP as u64, act_va, 0, 8, 0, 0]
                }
            ),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_RT_SIGACTION as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [0, act_va, 0, 8, 0, 0]
                }
            ),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_RT_SIGACTION as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [SIGTERM as u64, 0x1000, 0, 8, 0, 0]
                }
            ),
            SyscallOutcome::Error(Errno::EFAULT)
        );
    }

    env.teardown();
}

#[test]
fn r7c_rt_sigprocmask_blocks_unblocks_sets_and_strips_kill_stop() {
    assert_eq!(
        lookup_syscall_arm64(syscall::SYS_RT_SIGPROCMASK as usize)
            .unwrap()
            .name,
        "rt_sigprocmask"
    );
    assert_eq!(lookup_syscall_x86_64(14).unwrap().name, "rt_sigprocmask");

    let mut env = TestKernelEnv::new_stub();
    let buf_va = env
        .mm
        .mmap_anonymous_abi(
            &env.thread,
            env.as_handle,
            0,
            PAGE_U64,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .expect("mmap sigset buffer");
    let set_va = buf_va;
    let oldset_va = buf_va + 64;

    // 1. SIG_BLOCK with SIGUSR1 | SIGKILL | SIGSTOP -> strips SIGKILL & SIGSTOP!
    let mask_with_uncatchables = SigSet::of(SIGUSR1)
        .union(SigSet::of(SIGKILL))
        .union(SigSet::of(SIGSTOP));
    env.mm
        .write_guest_u64(env.as_handle, set_va, mask_with_uncatchables.0)
        .unwrap();
    let _ = env.pool.drain_dirty();
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_RT_SIGPROCMASK as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [SIG_BLOCK as u64, set_va, oldset_va, 8, 0, 0]
                }
            ),
            SyscallOutcome::Return(0)
        );
    }
    assert!(!env.pool.drain_dirty().is_empty());
    assert_eq!(env.mm.read_guest_u64(env.as_handle, oldset_va).unwrap(), 0);
    assert_eq!(
        env.tasks.blocked_mask(env.owner_ref()),
        SigSet::of(SIGUSR1),
        "SIGKILL and SIGSTOP must be silently stripped"
    );

    // Queue SIGUSR1 while blocked -> NOT deliverable yet.
    env.tasks
        .queue_task_signal(env.task, SIGUSR1, SigInfo::default(), &env.thread)
        .expect("queue blocked SIGUSR1");
    assert!(
        !env.tasks
            .has_deliverable_signal(env.owner_ref(), &env.thread)
    );

    // 2. SIG_BLOCK SIGUSR2 -> mask becomes SIGUSR1 | SIGUSR2, oldset == SIGUSR1.
    env.mm
        .write_guest_u64(env.as_handle, set_va, SigSet::of(SIGUSR2).0)
        .unwrap();
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_RT_SIGPROCMASK as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [SIG_BLOCK as u64, set_va, oldset_va, 8, 0, 0]
                }
            ),
            SyscallOutcome::Return(0)
        );
    }
    assert_eq!(
        env.mm.read_guest_u64(env.as_handle, oldset_va).unwrap(),
        SigSet::of(SIGUSR1).0
    );
    assert_eq!(
        env.tasks.blocked_mask(env.owner_ref()),
        SigSet::of(SIGUSR1).union(SigSet::of(SIGUSR2))
    );

    // 3. SIG_UNBLOCK SIGUSR1 -> exposes pending SIGUSR1 immediately!
    env.mm
        .write_guest_u64(env.as_handle, set_va, SigSet::of(SIGUSR1).0)
        .unwrap();
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_RT_SIGPROCMASK as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [SIG_UNBLOCK as u64, set_va, oldset_va, 8, 0, 0]
                }
            ),
            SyscallOutcome::Return(0)
        );
    }
    assert_eq!(env.tasks.blocked_mask(env.owner_ref()), SigSet::of(SIGUSR2));
    assert!(
        env.tasks
            .has_deliverable_signal(env.owner_ref(), &env.thread),
        "unmasking SIGUSR1 must expose the pending signal"
    );

    // 4. SIG_SETMASK replaces mask wholesale (also stripping uncatchables).
    env.mm
        .write_guest_u64(
            env.as_handle,
            set_va,
            SigSet::of(SIGTERM).union(SigSet::of(SIGKILL)).0,
        )
        .unwrap();
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_RT_SIGPROCMASK as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [SIG_SETMASK as u64, set_va, oldset_va, 8, 0, 0]
                }
            ),
            SyscallOutcome::Return(0)
        );
    }
    assert_eq!(
        env.mm.read_guest_u64(env.as_handle, oldset_va).unwrap(),
        SigSet::of(SIGUSR2).0
    );
    assert_eq!(env.tasks.blocked_mask(env.owner_ref()), SigSet::of(SIGTERM));

    // 5. Reject sigsetsize != 8 and invalid `how` with -EINVAL.
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_RT_SIGPROCMASK as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [SIG_BLOCK as u64, set_va, oldset_va, 16, 0, 0]
                }
            ),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_RT_SIGPROCMASK as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [99, set_va, oldset_va, 8, 0, 0]
                }
            ),
            SyscallOutcome::Error(Errno::EINVAL)
        );
    }

    env.teardown();
}

#[test]
fn r7c_rt_sigreturn_restores_context_without_clobbering_x0() {
    assert_eq!(
        lookup_syscall_arm64(syscall::SYS_RT_SIGRETURN as usize)
            .unwrap()
            .name,
        "rt_sigreturn"
    );
    assert_eq!(lookup_syscall_x86_64(15).unwrap().name, "rt_sigreturn");

    let mut env = TestKernelEnv::new_stub();
    env.mm
        .map_stack(
            &env.thread,
            env.as_handle,
            ARM64_LAYOUT.default_stack_top,
            DEFAULT_STACK_SIZE,
        )
        .expect("map_stack");

    let handler_va = 0x0000_0000_0040_5000u64;
    let act = KernelSigAction {
        handler: handler_va,
        flags: 0,
        restorer: 0,
        mask: SigSet::of(SIGUSR2),
    };
    env.tasks
        .sigaction(env.thread_group, SIGUSR1, Some(act), &env.thread)
        .unwrap();

    let pre_mask = SigSet::of(SIGTERM);
    env.tasks
        .set_blocked_mask(env.owner.as_mut().unwrap(), pre_mask);

    let sentinel_x0 = 0x1122_3344_5566_7788u64;
    let mut pre_regs = Regs::default();
    pre_regs.pt.x[0] = sentinel_x0;
    pre_regs.pt.x[1] = 0xAAAA_BBBB_CCCC_DDDD;
    pre_regs.pt.x[29] = 0x0000_7EFF_FEFF_F000;
    pre_regs.pt.sp = ARM64_LAYOUT.default_stack_top - 64;
    pre_regs.pt.pc = 0x0000_0000_0040_1000;
    pre_regs.pt.pstate = 0x6000_0000;
    let mut pre_fp = FpState::default();
    pre_fp.vregs[5] = [0x0123_4567_89AB_CDEF, 0xFEDC_BA98_7654_3210];
    pre_fp.fpsr = 0x0000_0007;
    pre_fp.fpcr = 0x0100_0000;
    env.tasks
        .store_regs(env.owner.as_mut().unwrap(), pre_regs, pre_fp);

    // Deliver SIGUSR1 so guest enters handler with a real `rt_sigframe` on stack.
    env.tasks
        .queue_task_signal(env.task, SIGUSR1, SigInfo::default(), &env.thread)
        .unwrap();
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
    assert!(matches!(
        delivery,
        rvisor_kernel_sys::SignalDeliveryResult::DeliveredHandler { signo, .. } if signo == SIGUSR1
    ));

    // Execute rt_sigreturn through the REAL `run_task_loop` so we prove end-to-end
    // that the run loop observes `NoWriteReturn`, NEVER overwrites restored `x0`
    // with 0, and pushes the restored FP state onto the live vCPU via `set_fp_state`!
    let pspace = env.mm.platform_space(env.as_handle).unwrap();
    let vcpu = env
        .platform
        .new_vcpu(&VcpuConfig {
            id: common::next_vcpu_id(),
            cpu_features: Default::default(),
        })
        .unwrap();

    // Step 1: handler executes `rt_sigreturn` (syscall 139).
    env.platform.push_step(vcpu, move |_, regs| {
        assert_eq!(regs.pt.pc, handler_va);
        assert_eq!(regs.pt.x[0], SIGUSR1 as u64);
        regs.pt.x[8] = syscall::SYS_RT_SIGRETURN;
        Exit::Syscall
    });
    // Step 2: back in pre-signal context! Verify exact x0 (NOT 0!), pc, sp, pstate,
    // and live vCPU FpState pushed via `Platform::set_fp_state`!
    let plat_check = Arc::clone(&env.platform);
    env.platform.push_step(vcpu, move |_, regs| {
        assert_eq!(
            regs.pt.x[0], sentinel_x0,
            "run loop MUST NOT overwrite restored x0 with 0 after rt_sigreturn"
        );
        assert_eq!(regs.pt.x[1], pre_regs.pt.x[1]);
        assert_eq!(regs.pt.x[29], pre_regs.pt.x[29]);
        assert_eq!(regs.pt.sp, pre_regs.pt.sp);
        assert_eq!(regs.pt.pc, pre_regs.pt.pc);
        assert_eq!(regs.pt.pstate, pre_regs.pt.pstate);
        assert_eq!(
            plat_check.read_fp_state(vcpu),
            pre_fp,
            "run loop must push restored FpState via Platform::set_fp_state after rt_sigreturn"
        );

        regs.pt.x[0] = 0;
        regs.pt.x[8] = syscall::SYS_EXIT_GROUP;
        Exit::Syscall
    });

    let owner = env.owner.take().unwrap();
    let out = run_task_loop(
        env.platform.as_ref(),
        &env.mm,
        &env.tasks,
        vcpu,
        pspace,
        owner,
        env.thread_group,
        env.as_handle,
        &mut env.thread,
    )
    .expect("run_task_loop");
    let _ = env.platform.destroy_vcpu(vcpu);
    env.owner = Some(out.owner);
    assert_eq!(out.exit, TaskExit::GroupExited(0));
    assert_eq!(env.tasks.blocked_mask(env.owner_ref()), pre_mask);
    assert_eq!(env.tasks.fp_state(env.owner_ref()).to_arch(), pre_fp);

    env.teardown();
}
