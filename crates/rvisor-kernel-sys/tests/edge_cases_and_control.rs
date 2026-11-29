#![forbid(unsafe_code)]

//! Comprehensive edge-case tests for `rvisor-kernel-sys`:
//! - Static `ET_DYN` (PIE) ELF loading and `PT_INTERP` rejection
//! - `Exit::Fault` -> `SIGSEGV` delivery (caught and fatal) and `Exit::Signal` trap delivery
//! - `TaskControl::terminate_graceful` (`SIGTERM` graceful exit + `SIGKILL` escalation)
//! - Full syscall restart matrix (`NoIntr`, `Sys` w/o `SA_RESTART`, `RestartBlock` w/ and w/o handler)
//! - `rt_sigaction` / `rt_sigprocmask` `-EFAULT` rollback atomicity
//! - Double-fault `SIGSEGV` stack-overflow termination (no infinite loop)

mod common;

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use rvisor_kernel_abi::elf::{
    ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_AARCH64, ET_DYN, ET_EXEC, EV_CURRENT, PF_R, PF_X,
    PT_INTERP, PT_LOAD,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_PRIVATE, PROT_READ, PROT_WRITE};
use rvisor_kernel_abi::signal::{
    KernelSigAction, SA_RESTART, SA_SIGINFO, SIG_BLOCK, SIG_DFL, SIGILL, SIGKILL, SIGSEGV, SIGSTOP,
    SIGTERM, SIGUSR1, SIGUSR2, SigInfo, SigSet,
};
use rvisor_kernel_arch::Regs;
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, syscall};
use rvisor_kernel_arch::stack::{ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr, Elf64Phdr};
use rvisor_kernel_core::{Access, Exit, Platform, SignalInfo, VcpuConfig, VcpuId};
use rvisor_kernel_sys::{
    DEFAULT_STACK_SIZE, ElfLoadError, ElfLoadSpec, RestartKind, SignalDeliveryResult, SyscallArgs,
    SyscallOutcome, TaskControl, TaskExit, deliver_pending_signals, dispatch_syscall_arm64,
    load_static_elf64, run_task_loop,
};

use common::{PAGE_U64, TestKernelEnv};

#[test]
fn elf_loader_supports_static_pie_and_rejects_dynamic_pt_interp() {
    // 1. Build a valid static ET_DYN (PIE) arm64 ELF64 binary with base vaddr 0.
    let mut pie = vec![0u8; 512];
    let mut e_ident = [0u8; 16];
    e_ident[0..4].copy_from_slice(&ELF_MAGIC);
    e_ident[4] = ELFCLASS64;
    e_ident[5] = ELFDATA2LSB;
    e_ident[6] = EV_CURRENT;

    let ehdr = Elf64Ehdr {
        e_ident,
        e_type: ET_DYN,
        e_machine: EM_AARCH64,
        e_version: u32::from(EV_CURRENT),
        e_entry: 0x100,
        e_phoff: ELF64_EHDR_SIZE as u64,
        e_shoff: 0,
        e_flags: 0,
        e_ehsize: ELF64_EHDR_SIZE as u16,
        e_phentsize: ELF64_PHDR_SIZE as u16,
        e_phnum: 1,
        e_shentsize: 0,
        e_shnum: 0,
        e_shstrndx: 0,
    };
    pie[0..ELF64_EHDR_SIZE].copy_from_slice(&ehdr.to_bytes());
    let phdr = Elf64Phdr {
        p_type: PT_LOAD,
        p_flags: PF_R | PF_X,
        p_offset: 0,
        p_vaddr: 0,
        p_paddr: 0,
        p_filesz: 512,
        p_memsz: 0x2000, // 2 pages including BSS
        p_align: PAGE_U64,
    };
    pie[ELF64_EHDR_SIZE..ELF64_EHDR_SIZE + ELF64_PHDR_SIZE].copy_from_slice(&phdr.to_bytes());
    pie[0x100..0x104].copy_from_slice(&0xD400_0001u32.to_le_bytes());

    let env = TestKernelEnv::new_stub();
    let loaded = load_static_elf64(
        &env.mm,
        &env.thread,
        env.as_handle,
        &pie,
        &ElfLoadSpec::default(),
    )
    .expect("static PIE load must succeed");
    assert_eq!(loaded.load_bias, ARM64_LAYOUT.default_pie_base);
    assert_eq!(loaded.entry_point, ARM64_LAYOUT.default_pie_base + 0x100);
    assert_eq!(
        loaded.phdr_vaddr,
        Some(ARM64_LAYOUT.default_pie_base + ELF64_EHDR_SIZE as u64)
    );
    assert_eq!(loaded.brk_start, ARM64_LAYOUT.default_pie_base + 0x2000);
    assert_eq!(
        env.mm.read_guest_u32(env.as_handle, loaded.entry_point),
        Ok(0xD400_0001)
    );
    env.teardown();

    // 2. Dynamic ELF with PT_INTERP must be rejected with DynamicLinkerUnsupported.
    let mut dyn_img = vec![0u8; 512];
    let mut dyn_ehdr = ehdr;
    dyn_ehdr.e_type = ET_EXEC;
    dyn_ehdr.e_entry = 0x40_0100;
    dyn_ehdr.e_phnum = 2;
    dyn_img[0..ELF64_EHDR_SIZE].copy_from_slice(&dyn_ehdr.to_bytes());
    let ph0 = Elf64Phdr {
        p_type: PT_INTERP,
        p_flags: PF_R,
        p_offset: 0x180,
        p_vaddr: 0x40_0180,
        p_paddr: 0x40_0180,
        p_filesz: 16,
        p_memsz: 16,
        p_align: 1,
    };
    let ph1 = Elf64Phdr {
        p_type: PT_LOAD,
        p_flags: PF_R | PF_X,
        p_offset: 0,
        p_vaddr: 0x40_0000,
        p_paddr: 0x40_0000,
        p_filesz: 512,
        p_memsz: 512,
        p_align: PAGE_U64,
    };
    dyn_img[ELF64_EHDR_SIZE..ELF64_EHDR_SIZE + ELF64_PHDR_SIZE].copy_from_slice(&ph0.to_bytes());
    dyn_img[ELF64_EHDR_SIZE + ELF64_PHDR_SIZE..ELF64_EHDR_SIZE + 2 * ELF64_PHDR_SIZE]
        .copy_from_slice(&ph1.to_bytes());

    let env2 = TestKernelEnv::new_stub();
    assert_eq!(
        load_static_elf64(
            &env2.mm,
            &env2.thread,
            env2.as_handle,
            &dyn_img,
            &ElfLoadSpec::default(),
        ),
        Err(ElfLoadError::DynamicLinkerUnsupported)
    );
    env2.teardown();
}

#[test]
fn run_loop_fault_and_trap_deliver_sigsegv_and_sigill() {
    // 1. Uncaught unmapped Exit::Fault terminates with TaskExit::Signaled(SIGSEGV, core_dump=true).
    {
        let mut env = TestKernelEnv::new_stub();
        let pspace = env.mm.platform_space(env.as_handle).unwrap();
        let mut vcpu = env
            .platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(0),
                cpu_feature_mask: [0; 4],
            })
            .unwrap();
        vcpu.push_step(|_, _| Exit::Fault {
            addr: 0x0000_0000_0000_0040,
            access: Access::READ,
        });

        let owner = env.owner.take().unwrap();
        let out = run_task_loop(
            env.platform.as_ref(),
            &env.mm,
            &env.tasks,
            &mut vcpu,
            &pspace,
            owner,
            env.thread_group,
            env.as_handle,
            &mut env.thread,
        )
        .expect("run_task_loop");
        env.owner = Some(out.owner);
        assert_eq!(
            out.exit,
            TaskExit::Signaled {
                signo: SIGSEGV,
                core_dump: true
            }
        );
        assert_eq!(out.stats.faults, 1);
        env.teardown();
    }

    // 2. Caught SIGSEGV handler runs on unmapped fault and exits cleanly!
    {
        let mut env = TestKernelEnv::new_stub();
        env.mm
            .map_stack(
                &env.thread,
                env.as_handle,
                ARM64_LAYOUT.default_stack_top,
                DEFAULT_STACK_SIZE,
            )
            .unwrap();
        let handler_va = 0x0000_0000_0040_8000u64;
        env.tasks
            .sigaction(
                env.thread_group,
                SIGSEGV,
                Some(KernelSigAction {
                    handler: handler_va,
                    flags: SA_SIGINFO,
                    restorer: 0,
                    mask: SigSet::EMPTY,
                }),
                &env.thread,
            )
            .unwrap();

        let mut init_regs = Regs::default();
        init_regs.general.pt.sp = ARM64_LAYOUT.default_stack_top - 64;
        init_regs.general.pt.pc = 0x0000_0000_0040_1000;
        env.tasks.store_regs(env.owner.as_mut().unwrap(), init_regs);

        let pspace = env.mm.platform_space(env.as_handle).unwrap();
        let mut vcpu = env
            .platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(0),
                cpu_feature_mask: [0; 4],
            })
            .unwrap();
        vcpu.push_step(|_, _| Exit::Fault {
            addr: 0x0000_0000_dead_0000,
            access: Access::WRITE,
        });
        vcpu.push_step(move |_, regs| {
            assert_eq!(regs.general.pt.pc, handler_va);
            assert_eq!(regs.general.pt.x[0], SIGSEGV as u64);
            assert_eq!(
                regs.general.pt.x[30],
                ARM64_LAYOUT.sigreturn_trampoline_addr
            );
            regs.general.pt.x[0] = 77;
            regs.general.pt.x[8] = syscall::SYS_EXIT_GROUP;
            Exit::Syscall
        });

        let owner = env.owner.take().unwrap();
        let out = run_task_loop(
            env.platform.as_ref(),
            &env.mm,
            &env.tasks,
            &mut vcpu,
            &pspace,
            owner,
            env.thread_group,
            env.as_handle,
            &mut env.thread,
        )
        .expect("run_task_loop");
        env.owner = Some(out.owner);
        assert_eq!(out.exit, TaskExit::GroupExited(77));
        assert_eq!(out.stats.signals_delivered, 1);
        env.teardown();
    }

    // 3. Exit::Signal(SIGILL) terminates with TaskExit::Signaled(SIGILL, core_dump=true).
    {
        let mut env = TestKernelEnv::new_stub();
        let pspace = env.mm.platform_space(env.as_handle).unwrap();
        let mut vcpu = env
            .platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(0),
                cpu_feature_mask: [0; 4],
            })
            .unwrap();
        vcpu.push_step(|_, _| {
            Exit::Signal(SignalInfo {
                signo: SIGILL,
                code: 1,
                addr: 0x40_1234,
            })
        });

        let owner = env.owner.take().unwrap();
        let out = run_task_loop(
            env.platform.as_ref(),
            &env.mm,
            &env.tasks,
            &mut vcpu,
            &pspace,
            owner,
            env.thread_group,
            env.as_handle,
            &mut env.thread,
        )
        .expect("run_task_loop");
        env.owner = Some(out.owner);
        assert_eq!(
            out.exit,
            TaskExit::Signaled {
                signo: SIGILL,
                core_dump: true
            }
        );
        assert_eq!(out.stats.traps, 1);
        env.teardown();
    }
}

#[test]
fn task_control_terminate_graceful_sigterm_and_sigkill_escalation() {
    // 1. Graceful SIGTERM: guest catches SIGTERM and exits 0 before grace expires.
    {
        let mut env = TestKernelEnv::new_stub();
        env.platform.set_wait_on_empty_script(true);
        env.mm
            .map_stack(
                &env.thread,
                env.as_handle,
                ARM64_LAYOUT.default_stack_top,
                DEFAULT_STACK_SIZE,
            )
            .unwrap();
        let handler_va = 0x0000_0000_0040_9000u64;
        env.tasks
            .sigaction(
                env.thread_group,
                SIGTERM,
                Some(KernelSigAction {
                    handler: handler_va,
                    flags: 0,
                    restorer: 0,
                    mask: SigSet::EMPTY,
                }),
                &env.thread,
            )
            .unwrap();
        let mut init_regs = Regs::default();
        init_regs.general.pt.sp = ARM64_LAYOUT.default_stack_top - 64;
        init_regs.general.pt.pc = 0x0000_0000_0040_1000;
        env.tasks.store_regs(env.owner.as_mut().unwrap(), init_regs);

        let pspace = env.mm.platform_space(env.as_handle).unwrap();
        let vcpu_id = VcpuId(0);
        let mut vcpu = env
            .platform
            .new_vcpu(&VcpuConfig {
                id: vcpu_id,
                cpu_feature_mask: [0; 4],
            })
            .unwrap();

        // After SIGTERM is delivered and pc == handler_va, guest calls exit_group(0).
        // First step parks waiting for kick; once kicked, handler entry executes on step 2.
        let control = TaskControl::new(
            Arc::clone(&env.platform),
            Arc::clone(&env.tasks),
            env.thread_group,
            vcpu_id,
        );
        let ctrl_bg = control.clone();
        let q_bg = Arc::clone(&env.quiescence);

        let ctrl_thread = thread::spawn(move || {
            let t = q_bg.register();
            ctrl_bg.terminate_graceful(Duration::from_secs(2), &t)
        });

        // When SIGTERM is delivered (after the kick from empty-script wait), the next
        // run sees pc == handler_va -> exit_group(0).
        // Push step AFTER kick by handling pc check directly in a custom loop step:
        // Wait: `wait_on_empty_script` returns Kicked when empty, then signal delivery sets pc=handler_va,
        // and we want the handler step to fire on pc == handler_va! Let's enqueue a single step that
        // blocks until kicked if pc != handler_va, or better yet, run a simple 2-step script:
        let plat_ref = Arc::clone(&env.platform);
        vcpu.push_step(move |_, regs| {
            // Wait for control thread's kick while spinning at main pc.
            if regs.general.pt.pc != handler_va && plat_ref.kick(VcpuId(999)).is_ok() {
                thread::sleep(Duration::from_millis(5));
            }
            Exit::Kicked
        });
        vcpu.push_step(move |_, regs| {
            if regs.general.pt.pc == handler_va {
                regs.general.pt.x[0] = 0;
                regs.general.pt.x[8] = syscall::SYS_EXIT_GROUP;
                Exit::Syscall
            } else {
                Exit::Kicked
            }
        });
        // Add a fallback step in case step 1 woke slightly before SIGTERM queued.
        for _ in 0..20 {
            vcpu.push_step(move |_, regs| {
                if regs.general.pt.pc == handler_va {
                    regs.general.pt.x[0] = 0;
                    regs.general.pt.x[8] = syscall::SYS_EXIT_GROUP;
                    Exit::Syscall
                } else {
                    thread::sleep(Duration::from_millis(5));
                    Exit::Kicked
                }
            });
        }

        let owner = env.owner.take().unwrap();
        let out = run_task_loop(
            env.platform.as_ref(),
            &env.mm,
            &env.tasks,
            &mut vcpu,
            &pspace,
            owner,
            env.thread_group,
            env.as_handle,
            &mut env.thread,
        )
        .expect("run_task_loop");
        control.notify_exited(out.exit);
        env.owner = Some(out.owner);

        let term_res = ctrl_thread.join().expect("ctrl join");
        assert_eq!(out.exit, TaskExit::GroupExited(0));
        assert_eq!(term_res, Some(TaskExit::GroupExited(0)));
        env.teardown();
    }

    // 2. Escalation to SIGKILL: guest blocks SIGTERM -> grace expires -> SIGKILL terminates!
    {
        let mut env = TestKernelEnv::new_stub();
        env.platform.set_wait_on_empty_script(true);
        env.tasks
            .set_blocked_mask(env.owner.as_mut().unwrap(), SigSet::of(SIGTERM));

        let pspace = env.mm.platform_space(env.as_handle).unwrap();
        let vcpu_id = VcpuId(0);
        let mut vcpu = env
            .platform
            .new_vcpu(&VcpuConfig {
                id: vcpu_id,
                cpu_feature_mask: [0; 4],
            })
            .unwrap();

        let control = TaskControl::new(
            Arc::clone(&env.platform),
            Arc::clone(&env.tasks),
            env.thread_group,
            vcpu_id,
        );
        let ctrl_bg = control.clone();
        let q_bg = Arc::clone(&env.quiescence);

        let ctrl_thread = thread::spawn(move || {
            let t = q_bg.register();
            ctrl_bg.terminate_graceful(Duration::from_millis(30), &t)
        });

        let owner = env.owner.take().unwrap();
        let out = run_task_loop(
            env.platform.as_ref(),
            &env.mm,
            &env.tasks,
            &mut vcpu,
            &pspace,
            owner,
            env.thread_group,
            env.as_handle,
            &mut env.thread,
        )
        .expect("run_task_loop");
        control.notify_exited(out.exit);
        env.owner = Some(out.owner);

        let term_res = ctrl_thread.join().expect("ctrl join");
        assert_eq!(
            out.exit,
            TaskExit::Signaled {
                signo: SIGKILL,
                core_dump: false
            }
        );
        assert_eq!(term_res, Some(out.exit));
        env.teardown();
    }
}

#[test]
fn signal_restart_matrix_and_rollback_edge_cases() {
    let mut env = TestKernelEnv::new_stub();
    env.mm
        .map_stack(
            &env.thread,
            env.as_handle,
            ARM64_LAYOUT.default_stack_top,
            DEFAULT_STACK_SIZE,
        )
        .unwrap();

    // 1. RestartKind::Sys WITHOUT SA_RESTART -> writes -EINTR before frame, clears RestartRecord.
    env.tasks
        .sigaction(
            env.thread_group,
            SIGUSR1,
            Some(KernelSigAction {
                handler: 0x40_5000,
                flags: 0, // NO SA_RESTART
                restorer: 0,
                mask: SigSet::EMPTY,
            }),
            &env.thread,
        )
        .unwrap();
    {
        let g = env.tasks.general_regs_mut(env.owner.as_mut().unwrap());
        g.sp = ARM64_LAYOUT.default_stack_top - 64;
        g.pc = 0x40_1004;
        g.x[0] = 0x5555;
        g.save_orig_x0();
    }
    env.tasks
        .queue_task_signal(env.task, SIGUSR1, SigInfo::default(), &env.thread)
        .unwrap();
    let res = deliver_pending_signals(
        &env.mm,
        &env.tasks,
        env.owner.as_mut().unwrap(),
        env.thread_group,
        env.as_handle,
        &env.thread,
        Some(RestartKind::Sys),
    );
    assert!(matches!(res, SignalDeliveryResult::DeliveredHandler { .. }));
    assert!(!env.tasks.restart_record(env.owner_ref()).is_active());
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_RT_SIGRETURN as usize,
                &mut ctx,
                &SyscallArgs::default()
            ),
            SyscallOutcome::NoWriteReturn
        );
    }
    assert_eq!(
        env.tasks.general_regs(env.owner_ref()).x[0],
        Errno::EINTR.to_syscall_ret()
    );
    assert_eq!(env.tasks.general_regs(env.owner_ref()).pc, 0x40_1004);

    // 2. RestartKind::NoIntr WITHOUT SA_RESTART -> still rewinds pc -= 4 and restores orig_x0!
    {
        let g = env.tasks.general_regs_mut(env.owner.as_mut().unwrap());
        g.pc = 0x40_2004;
        g.x[0] = 0x7777;
        g.save_orig_x0();
        g.x[0] = 0;
    }
    env.tasks
        .queue_task_signal(env.task, SIGUSR1, SigInfo::default(), &env.thread)
        .unwrap();
    let res2 = deliver_pending_signals(
        &env.mm,
        &env.tasks,
        env.owner.as_mut().unwrap(),
        env.thread_group,
        env.as_handle,
        &env.thread,
        Some(RestartKind::NoIntr),
    );
    assert!(matches!(
        res2,
        SignalDeliveryResult::DeliveredHandler { .. }
    ));
    assert!(env.tasks.restart_record(env.owner_ref()).is_active());
    assert!(env.tasks.restart_record(env.owner_ref()).bypass_seccomp());
    {
        let mut ctx = env.make_ctx();
        dispatch_syscall_arm64(
            syscall::SYS_RT_SIGRETURN as usize,
            &mut ctx,
            &SyscallArgs::default(),
        );
    }
    assert_eq!(env.tasks.general_regs(env.owner_ref()).pc, 0x40_2000);
    assert_eq!(env.tasks.general_regs(env.owner_ref()).x[0], 0x7777);
    env.tasks
        .restart_record_mut(env.owner.as_mut().unwrap())
        .clear();

    // 3. RestartKind::RestartBlock WITH SA_RESTART handler -> still delivers -EINTR (nanosleep rule)!
    env.tasks
        .sigaction(
            env.thread_group,
            SIGUSR1,
            Some(KernelSigAction {
                handler: 0x40_5000,
                flags: SA_RESTART,
                restorer: 0,
                mask: SigSet::EMPTY,
            }),
            &env.thread,
        )
        .unwrap();
    {
        let g = env.tasks.general_regs_mut(env.owner.as_mut().unwrap());
        g.pc = 0x40_3004;
        g.x[0] = 0x8888;
        g.save_orig_x0();
    }
    env.tasks
        .queue_task_signal(env.task, SIGUSR1, SigInfo::default(), &env.thread)
        .unwrap();
    let res3 = deliver_pending_signals(
        &env.mm,
        &env.tasks,
        env.owner.as_mut().unwrap(),
        env.thread_group,
        env.as_handle,
        &env.thread,
        Some(RestartKind::RestartBlock),
    );
    assert!(matches!(
        res3,
        SignalDeliveryResult::DeliveredHandler { .. }
    ));
    {
        let mut ctx = env.make_ctx();
        dispatch_syscall_arm64(
            syscall::SYS_RT_SIGRETURN as usize,
            &mut ctx,
            &SyscallArgs::default(),
        );
    }
    assert_eq!(
        env.tasks.general_regs(env.owner_ref()).x[0],
        Errno::EINTR.to_syscall_ret()
    );
    assert_eq!(env.tasks.general_regs(env.owner_ref()).pc, 0x40_3004);

    // 4. RestartKind::RestartBlock with NO pending handler -> rewinds pc -= 4 and arms restart!
    {
        let g = env.tasks.general_regs_mut(env.owner.as_mut().unwrap());
        g.pc = 0x40_4004;
        g.x[0] = 0x9999;
        g.save_orig_x0();
        g.x[0] = 0;
    }
    let res4 = deliver_pending_signals(
        &env.mm,
        &env.tasks,
        env.owner.as_mut().unwrap(),
        env.thread_group,
        env.as_handle,
        &env.thread,
        Some(RestartKind::RestartBlock),
    );
    assert_eq!(res4, SignalDeliveryResult::None);
    assert_eq!(env.tasks.general_regs(env.owner_ref()).pc, 0x40_4000);
    assert_eq!(env.tasks.general_regs(env.owner_ref()).x[0], 0x9999);
    assert!(env.tasks.restart_record(env.owner_ref()).bypass_seccomp());
    env.tasks
        .restart_record_mut(env.owner.as_mut().unwrap())
        .clear();

    // 5. DefaultSignalAction::Stop returns Stopped cleanly.
    env.tasks
        .queue_group_signal(env.thread_group, SIGSTOP, SigInfo::default(), &env.thread)
        .unwrap();
    let stop_res = deliver_pending_signals(
        &env.mm,
        &env.tasks,
        env.owner.as_mut().unwrap(),
        env.thread_group,
        env.as_handle,
        &env.thread,
        None,
    );
    assert_eq!(stop_res, SignalDeliveryResult::Stopped { signo: SIGSTOP });

    // 6. rt_sigaction & rt_sigprocmask rollback atomicity when oldact / oldset faults!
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
        .unwrap();
    let mut act_bytes = [0u8; 32];
    act_bytes[0..8].copy_from_slice(&0x40_BBBBu64.to_le_bytes());
    env.mm.copy_out(env.as_handle, buf_va, &act_bytes).unwrap();
    env.mm
        .write_guest_u64(env.as_handle, buf_va + 64, SigSet::of(SIGUSR2).0)
        .unwrap();
    {
        let mut ctx = env.make_ctx();
        // oldact = 0x1000 (unmapped) -> EFAULT and SIGUSR2 action must stay SIG_DFL!
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_RT_SIGACTION as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [SIGUSR2 as u64, buf_va, 0x1000, 8, 0, 0]
                }
            ),
            SyscallOutcome::Error(Errno::EFAULT)
        );
        // oldset = 0x1000 (unmapped) -> EFAULT and blocked_mask must stay unchanged!
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_RT_SIGPROCMASK as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [SIG_BLOCK as u64, buf_va + 64, 0x1000, 8, 0, 0]
                }
            ),
            SyscallOutcome::Error(Errno::EFAULT)
        );
    }
    assert_eq!(
        env.tasks
            .sigaction(env.thread_group, SIGUSR2, None, &env.thread)
            .unwrap()
            .handler,
        SIG_DFL
    );
    assert_eq!(env.tasks.blocked_mask(env.owner_ref()), SigSet::EMPTY);

    // 7. Double-fault SIGSEGV onto an unmapped stack terminates immediately without looping!
    env.tasks
        .sigaction(
            env.thread_group,
            SIGSEGV,
            Some(KernelSigAction {
                handler: 0x40_7777,
                flags: 0,
                restorer: 0,
                mask: SigSet::EMPTY,
            }),
            &env.thread,
        )
        .unwrap();
    env.tasks.general_regs_mut(env.owner.as_mut().unwrap()).sp = 0x2000; // unmapped stack!
    env.tasks
        .force_task_signal(
            env.owner.as_mut().unwrap(),
            SIGSEGV,
            SigInfo::fault(SIGSEGV, 1, 0x2000),
            &env.thread,
        )
        .unwrap();
    let double_fault = deliver_pending_signals(
        &env.mm,
        &env.tasks,
        env.owner.as_mut().unwrap(),
        env.thread_group,
        env.as_handle,
        &env.thread,
        None,
    );
    assert_eq!(
        double_fault,
        SignalDeliveryResult::Terminated {
            signo: SIGSEGV,
            core_dump: true
        }
    );

    env.teardown();
}
