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
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use rvisor_kernel_abi::elf::{
    ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_AARCH64, ET_DYN, ET_EXEC, EV_CURRENT, PF_R, PF_X,
    PT_INTERP, PT_LOAD,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_PRIVATE, MAP_SHARED, PROT_READ, PROT_WRITE};
use rvisor_kernel_abi::signal::{
    BUS_ADRERR, KernelSigAction, SA_ONSTACK, SA_RESTART, SA_SIGINFO, SIG_BLOCK, SIG_DFL, SIG_IGN,
    SIGBUS, SIGCONT, SIGILL, SIGKILL, SIGSEGV, SIGSTOP, SIGTERM, SIGUSR1, SIGUSR2, SS_ONSTACK,
    SigInfo, SigSet, SignalStack,
};
use rvisor_kernel_abi::time::{NANOS_PER_SEC, Timespec};
use rvisor_kernel_arch::arm64::{
    ARM64_LAYOUT, RT_SIGFRAME_SIZE, Regs, parse_rt_sigframe_at, syscall,
};
use rvisor_kernel_arch::stack::{ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr, Elf64Phdr};
use rvisor_kernel_core::{Access, Exit, Platform, SignalInfo, VcpuConfig};
use rvisor_kernel_sys::signal::arm_syscall_restart;
use rvisor_kernel_sys::{
    DEFAULT_STACK_SIZE, ElfLoadError, ElfLoadSpec, RestartKind, RunLoopHooks, SignalDeliveryResult,
    SyscallArgs, SyscallOutcome, TaskControl, TaskExit, deliver_pending_signals,
    dispatch_syscall_arm64, load_static_elf64, run_task_loop, run_task_loop_with_hooks,
};
use rvisor_kernel_task::ClockId;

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
        let vcpu = env
            .platform
            .new_vcpu(&VcpuConfig {
                id: common::next_vcpu_id(),
                cpu_features: Default::default(),
            })
            .unwrap();
        env.platform.push_step(vcpu, |_, _| Exit::Fault {
            addr: 0x0000_0000_0000_0040,
            access: Access::READ,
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
        init_regs.pt.sp = ARM64_LAYOUT.default_stack_top - 64;
        init_regs.pt.pc = 0x0000_0000_0040_1000;
        env.tasks
            .store_general_regs(env.owner.as_mut().unwrap(), init_regs);

        let pspace = env.mm.platform_space(env.as_handle).unwrap();
        let vcpu = env
            .platform
            .new_vcpu(&VcpuConfig {
                id: common::next_vcpu_id(),
                cpu_features: Default::default(),
            })
            .unwrap();
        env.platform.push_step(vcpu, |_, _| Exit::Fault {
            addr: 0x0000_0000_dead_0000,
            access: Access::WRITE,
        });
        env.platform.push_step(vcpu, move |_, regs| {
            assert_eq!(regs.pt.pc, handler_va);
            assert_eq!(regs.pt.x[0], SIGSEGV as u64);
            assert_eq!(regs.pt.x[30], ARM64_LAYOUT.sigreturn_trampoline_addr);
            regs.pt.x[0] = 77;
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
        env.owner = Some(out.owner);
        assert_eq!(out.exit, TaskExit::GroupExited(77));
        assert_eq!(out.stats.signals_delivered, 1);
        env.teardown();
    }

    // 3. Exit::Signal(SIGILL) terminates with TaskExit::Signaled(SIGILL, core_dump=true).
    {
        let mut env = TestKernelEnv::new_stub();
        let pspace = env.mm.platform_space(env.as_handle).unwrap();
        let vcpu = env
            .platform
            .new_vcpu(&VcpuConfig {
                id: common::next_vcpu_id(),
                cpu_features: Default::default(),
            })
            .unwrap();
        env.platform.push_step(vcpu, |_, _| {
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
            vcpu,
            pspace,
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

    // 4. Exit::Fault returning FaultError::SigBus (past file EOF) delivers SIGBUS, not SIGSEGV.
    {
        let mut env = TestKernelEnv::new_stub();
        let fc = env.mm.create_file_content(&env.thread).unwrap();
        let va = env
            .mm
            .mmap_file_abi(
                &env.thread,
                env.as_handle,
                0,
                PAGE_U64,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                fc,
                0,
            )
            .unwrap();
        let pspace = env.mm.platform_space(env.as_handle).unwrap();
        let vcpu = env
            .platform
            .new_vcpu(&VcpuConfig {
                id: common::next_vcpu_id(),
                cpu_features: Default::default(),
            })
            .unwrap();
        env.platform.push_step(vcpu, move |_, _| Exit::Fault {
            addr: va,
            access: Access::READ,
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
        env.owner = Some(out.owner);
        assert_eq!(
            out.exit,
            TaskExit::Signaled {
                signo: SIGBUS,
                core_dump: true
            }
        );
        assert_eq!(out.stats.faults, 1);
        env.mm.release_file_content(&env.thread, fc).unwrap();
        env.teardown();
    }

    // 5. Caught SIGBUS handler runs on past-EOF file fault with BUS_ADRERR.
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
        let fc = env.mm.create_file_content(&env.thread).unwrap();
        let va = env
            .mm
            .mmap_file_abi(
                &env.thread,
                env.as_handle,
                0,
                PAGE_U64,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                fc,
                0,
            )
            .unwrap();
        let handler_va = 0x0000_0000_0040_9000u64;
        env.tasks
            .sigaction(
                env.thread_group,
                SIGBUS,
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
        init_regs.pt.sp = ARM64_LAYOUT.default_stack_top - 64;
        init_regs.pt.pc = 0x0000_0000_0040_1000;
        env.tasks
            .store_general_regs(env.owner.as_mut().unwrap(), init_regs);

        let pspace = env.mm.platform_space(env.as_handle).unwrap();
        let vcpu = env
            .platform
            .new_vcpu(&VcpuConfig {
                id: common::next_vcpu_id(),
                cpu_features: Default::default(),
            })
            .unwrap();
        env.platform.push_step(vcpu, move |_, _| Exit::Fault {
            addr: va + 16,
            access: Access::READ,
        });
        let seen_si = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let seen_si_clone = Arc::clone(&seen_si);
        env.platform.push_step(vcpu, move |_, regs| {
            assert_eq!(regs.pt.pc, handler_va);
            assert_eq!(regs.pt.x[0], SIGBUS as u64);
            assert_eq!(regs.pt.x[30], ARM64_LAYOUT.sigreturn_trampoline_addr);
            seen_si_clone.store(regs.pt.x[1], Ordering::SeqCst);
            regs.pt.x[0] = 88;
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
        env.owner = Some(out.owner);
        assert_eq!(out.exit, TaskExit::GroupExited(88));
        assert_eq!(out.stats.signals_delivered, 1);

        let si_addr = seen_si.load(Ordering::SeqCst);
        let mut si = [0u8; 24];
        env.mm.copy_in(env.as_handle, si_addr, &mut si).unwrap();
        let si_signo = i32::from_le_bytes(si[0..4].try_into().unwrap());
        let si_code = i32::from_le_bytes(si[8..12].try_into().unwrap());
        let fault_addr = u64::from_le_bytes(si[16..24].try_into().unwrap());
        assert_eq!(si_signo, SIGBUS);
        assert_eq!(si_code, BUS_ADRERR);
        assert_eq!(fault_addr, va + 16);

        env.mm.release_file_content(&env.thread, fc).unwrap();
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
        init_regs.pt.sp = ARM64_LAYOUT.default_stack_top - 64;
        init_regs.pt.pc = 0x0000_0000_0040_1000;
        env.tasks
            .store_general_regs(env.owner.as_mut().unwrap(), init_regs);

        let pspace = env.mm.platform_space(env.as_handle).unwrap();
        let vcpu_id = common::next_vcpu_id();
        let vcpu = env
            .platform
            .new_vcpu(&VcpuConfig {
                id: vcpu_id,
                cpu_features: Default::default(),
            })
            .unwrap();

        // After SIGTERM is delivered and pc == handler_va, guest calls exit_group(0).
        // First step parks waiting for kick; once kicked, handler entry executes on step 2.
        let control = TaskControl::new(
            Arc::clone(&env.platform) as Arc<dyn Platform>,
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

        // Deterministic wait: keep blocking for a kick while `pc != handler_va`,
        // then immediately call `exit_group(0)` once SIGTERM enters `handler_va`.
        let plat_ref = Arc::clone(&env.platform);
        env.platform.set_repeating_step(vcpu, move |_, regs| {
            if regs.pt.pc == handler_va {
                regs.pt.x[0] = 0;
                regs.pt.x[8] = syscall::SYS_EXIT_GROUP;
                Exit::Syscall
            } else {
                plat_ref.wait_for_kick(vcpu_id);
                Exit::Kicked
            }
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
        let vcpu_id = common::next_vcpu_id();
        let vcpu = env
            .platform
            .new_vcpu(&VcpuConfig {
                id: vcpu_id,
                cpu_features: Default::default(),
            })
            .unwrap();

        let control = TaskControl::new(
            Arc::clone(&env.platform) as Arc<dyn Platform>,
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
            vcpu,
            pspace,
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

#[test]
fn arm_syscall_restart_populates_syscall_nr_and_pc_without_prior_arm() {
    let mut env = TestKernelEnv::new_stub();
    env.mm
        .map_stack(
            &env.thread,
            env.as_handle,
            ARM64_LAYOUT.default_stack_top,
            DEFAULT_STACK_SIZE,
        )
        .unwrap();

    let handler_va = 0x0000_0000_0040_A000u64;
    env.tasks
        .sigaction(
            env.thread_group,
            SIGUSR1,
            Some(KernelSigAction {
                handler: handler_va,
                flags: 0,
                restorer: 0,
                mask: SigSet::EMPTY,
            }),
            &env.thread,
        )
        .unwrap();

    // 1. Direct `arm_syscall_restart` on an unarmed RestartRecord populates `syscall_nr`
    //    and `pinned_aux` (post-`svc` PC) automatically from guest regs!
    let mut r0 = Regs::default();
    r0.pt.sp = ARM64_LAYOUT.default_stack_top - 64;
    r0.pt.pc = 0x0000_0000_0040_1004;
    r0.pt.x[0] = 0x1111;
    r0.pt.x[8] = syscall::SYS_GETPID;
    r0.orig_x0 = 0x1111;
    env.tasks
        .store_general_regs(env.owner.as_mut().unwrap(), r0);
    assert!(!env.tasks.restart_record(env.owner_ref()).is_active());

    arm_syscall_restart(
        &env.tasks,
        env.owner.as_mut().unwrap(),
        RestartKind::StopTheWorld,
    );
    {
        let rec = env.tasks.restart_record(env.owner_ref());
        assert!(rec.is_active());
        assert!(rec.bypass_seccomp());
        assert_eq!(rec.syscall_nr, syscall::SYS_GETPID);
        assert_eq!(rec.pinned_aux, 0x0000_0000_0040_1004);
        assert_eq!(
            env.tasks.general_regs(env.owner_ref()).pc,
            0x0000_0000_0040_1000
        );
    }
    env.tasks
        .restart_record_mut(env.owner.as_mut().unwrap())
        .clear();

    // 2. `deliver_pending_signals(..., Some(RestartKind::NoIntr))` without any prior
    //    manual `rec.arm(...)` populates `syscall_nr` and `pinned_aux`, sets
    //    `bypass_seccomp == true` on exact re-entry, and clears on completion!
    let mut r1 = Regs::default();
    r1.pt.sp = ARM64_LAYOUT.default_stack_top - 64;
    r1.pt.pc = 0x0000_0000_0040_2004;
    r1.pt.x[0] = 0x2222;
    r1.pt.x[8] = syscall::SYS_GETPID;
    r1.orig_x0 = 0x2222;
    env.tasks
        .store_general_regs(env.owner.as_mut().unwrap(), r1);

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
        Some(RestartKind::NoIntr),
    );
    assert!(matches!(res, SignalDeliveryResult::DeliveredHandler { .. }));
    {
        let rec = env.tasks.restart_record(env.owner_ref());
        assert!(rec.is_active());
        assert!(rec.bypass_seccomp());
        assert_eq!(rec.syscall_nr, syscall::SYS_GETPID);
        assert_eq!(rec.pinned_aux, 0x0000_0000_0040_2004);
    }

    let pspace = env.mm.platform_space(env.as_handle).unwrap();
    let vcpu = env
        .platform
        .new_vcpu(&VcpuConfig {
            id: common::next_vcpu_id(),
            cpu_features: Default::default(),
        })
        .unwrap();

    // Step 1: inside handler -> rt_sigreturn.
    env.platform.push_step(vcpu, move |_, regs| {
        assert_eq!(regs.pt.pc, handler_va);
        regs.pt.x[8] = syscall::SYS_RT_SIGRETURN;
        Exit::Syscall
    });
    // Step 2: restarted SYS_GETPID at rewound PC 0x40_2000 -> post-svc PC 0x40_2004.
    env.platform.push_step(vcpu, |_, regs| {
        assert_eq!(regs.pt.pc, 0x0000_0000_0040_2000);
        assert_eq!(regs.pt.x[0], 0x2222);
        regs.pt.pc += 4;
        regs.pt.x[8] = syscall::SYS_GETPID;
        Exit::Syscall
    });
    // Step 3: fresh SYS_GETPID at the same PC after restart cleared -> bypass_seccomp must be false!
    env.platform.push_step(vcpu, |_, regs| {
        regs.pt.pc = 0x0000_0000_0040_2004;
        regs.pt.x[8] = syscall::SYS_GETPID;
        Exit::Syscall
    });
    // Step 4: exit_group(0).
    env.platform.push_step(vcpu, |_, regs| {
        regs.pt.x[0] = 0;
        regs.pt.x[8] = syscall::SYS_EXIT_GROUP;
        Exit::Syscall
    });

    #[derive(Default)]
    struct SeccompHooks {
        getpid_bypass: Vec<bool>,
    }
    impl RunLoopHooks for SeccompHooks {
        fn on_syscall_enter(
            &mut self,
            nr: u64,
            _args: &SyscallArgs,
            _regs: &Regs,
            bypass_seccomp: bool,
        ) {
            if nr == syscall::SYS_GETPID {
                self.getpid_bypass.push(bypass_seccomp);
            }
        }
    }

    let mut hooks = SeccompHooks::default();
    let owner = env.owner.take().unwrap();
    let out = run_task_loop_with_hooks(
        env.platform.as_ref(),
        &env.mm,
        &env.tasks,
        vcpu,
        pspace,
        owner,
        env.thread_group,
        env.as_handle,
        &mut env.thread,
        &mut hooks,
    )
    .expect("run_task_loop_with_hooks");
    env.owner = Some(out.owner);
    assert_eq!(out.exit, TaskExit::GroupExited(0));
    assert_eq!(hooks.getpid_bypass, vec![true, false]);
    assert!(!env.tasks.restart_record(env.owner_ref()).is_active());

    env.teardown();
}

#[test]
fn restart_record_pc_matching_isolates_handler_and_siglongjmp_syscalls() {
    // Part A: Signal handler calls `nanosleep` from a DIFFERENT PC while an outer
    //         `RestartRecord` for `nanosleep` is active at `outer_post_pc`.
    //         Verify handler's `nanosleep` gets `bypass_seccomp == false`, does NOT
    //         reuse the outer deadline, does NOT clobber the outer `RestartRecord`,
    //         and the outer `nanosleep` still resumes at `outer_post_pc` with
    //         `bypass_seccomp == true` and its preserved outer deadline!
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
            .unwrap();
        let outer_req_va = arg_page;
        let inner_req_va = arg_page + 64;

        // Corrupt `outer_req_va` with negative timespec: if the outer restart
        // failed to match or lost its RestartRecord, outer restart would fail with -EINVAL!
        let mut bad_outer = [0u8; 16];
        bad_outer[0..8].copy_from_slice(&(-99i64).to_le_bytes());
        bad_outer[8..16].copy_from_slice(&(-1i64).to_le_bytes());
        env.mm
            .copy_out(env.as_handle, outer_req_va, &bad_outer)
            .unwrap();

        // Inner handler nanosleep: short 2 ms sleep.
        let mut inner_ts = [0u8; 16];
        inner_ts[0..8].copy_from_slice(&0i64.to_le_bytes());
        inner_ts[8..16].copy_from_slice(&2_000_000i64.to_le_bytes());
        env.mm
            .copy_out(env.as_handle, inner_req_va, &inner_ts)
            .unwrap();

        let handler_va = 0x0000_0000_0040_8000u64;
        let outer_svc_pc = 0x0000_0000_0040_2000u64;
        let outer_post_pc = outer_svc_pc + 4;
        let inner_post_pc = handler_va + 4;

        env.tasks
            .sigaction(
                env.thread_group,
                SIGUSR1,
                Some(KernelSigAction {
                    handler: handler_va,
                    flags: SA_RESTART,
                    restorer: 0,
                    mask: SigSet::EMPTY,
                }),
                &env.thread,
            )
            .unwrap();

        // Arm outer RestartRecord with a 60 ms deadline and sentinel arg.
        let outer_deadline = env
            .tasks
            .clock_rebase()
            .deadline_after(ClockId::Monotonic, 60_000_000);
        {
            let mut r = Regs::default();
            r.pt.sp = ARM64_LAYOUT.default_stack_top - 64;
            r.pt.pc = outer_post_pc;
            r.pt.x[0] = outer_req_va;
            r.pt.x[1] = 0;
            r.pt.x[8] = syscall::SYS_NANOSLEEP;
            r.orig_x0 = outer_req_va;
            env.tasks.store_general_regs(env.owner.as_mut().unwrap(), r);

            let rec = env.tasks.restart_record_mut(env.owner.as_mut().unwrap());
            rec.arm(
                syscall::SYS_NANOSLEEP,
                rvisor_kernel_task::RestartKind::Sys,
                1,
            );
            rec.pinned_aux = outer_post_pc;
            rec.args[0] = 0xABCD_1234;
            rec.args[2] = 0;
            rec.set_deadline(outer_deadline);
        }

        env.tasks
            .queue_task_signal(env.task, SIGUSR1, SigInfo::default(), &env.thread)
            .unwrap();
        let delivery = deliver_pending_signals(
            &env.mm,
            &env.tasks,
            env.owner.as_mut().unwrap(),
            env.thread_group,
            env.as_handle,
            &env.thread,
            Some(RestartKind::Sys),
        );
        assert!(matches!(
            delivery,
            SignalDeliveryResult::DeliveredHandler { .. }
        ));

        let pspace = env.mm.platform_space(env.as_handle).unwrap();
        let vcpu = env
            .platform
            .new_vcpu(&VcpuConfig {
                id: common::next_vcpu_id(),
                cpu_features: Default::default(),
            })
            .unwrap();

        // Step 1: Signal handler calls `nanosleep(2ms)` from `inner_post_pc != outer_post_pc`.
        env.platform.push_step(vcpu, move |_, regs| {
            assert_eq!(regs.pt.pc, handler_va);
            regs.pt.pc = inner_post_pc;
            regs.pt.x[0] = inner_req_va;
            regs.pt.x[1] = 0;
            regs.pt.x[8] = syscall::SYS_NANOSLEEP;
            Exit::Syscall
        });
        // Step 2: Handler's `nanosleep` completed BEFORE `outer_deadline` expired!
        //         Return from handler via `rt_sigreturn`.
        env.platform.push_step(vcpu, move |_, regs| {
            assert_eq!(regs.pt.x[0], 0, "handler nanosleep must succeed");
            assert!(
                !outer_deadline.is_expired(),
                "handler nanosleep must NOT have reused the 60ms outer deadline"
            );
            regs.pt.x[8] = syscall::SYS_RT_SIGRETURN;
            Exit::Syscall
        });
        // Step 3: Back at rewound `outer_svc_pc`! Re-execute `nanosleep` at `outer_post_pc`.
        env.platform.push_step(vcpu, move |_, regs| {
            assert_eq!(regs.pt.pc, outer_svc_pc);
            assert_eq!(regs.pt.x[0], outer_req_va);
            regs.pt.pc = outer_post_pc;
            regs.pt.x[8] = syscall::SYS_NANOSLEEP;
            Exit::Syscall
        });
        // Step 4: Outer `nanosleep` completed reusing preserved `outer_deadline` (without
        //         re-reading corrupted `outer_req_va`) -> exit_group(0).
        env.platform.push_step(vcpu, move |_, regs| {
            assert_eq!(
                regs.pt.x[0], 0,
                "outer restarted nanosleep must reuse outer RestartRecord and return 0"
            );
            assert!(
                outer_deadline.is_expired(),
                "outer nanosleep must complete only after outer_deadline expires"
            );
            regs.pt.x[0] = 0;
            regs.pt.x[8] = syscall::SYS_EXIT_GROUP;
            Exit::Syscall
        });

        #[derive(Default)]
        struct PcHooks {
            entries: Vec<(u64, bool)>, // (post_svc_pc, bypass_seccomp)
        }
        impl RunLoopHooks for PcHooks {
            fn on_syscall_enter(
                &mut self,
                nr: u64,
                _args: &SyscallArgs,
                regs: &Regs,
                bypass_seccomp: bool,
            ) {
                if nr == syscall::SYS_NANOSLEEP {
                    self.entries.push((regs.pt.pc, bypass_seccomp));
                }
            }
        }

        let mut hooks = PcHooks::default();
        let owner = env.owner.take().unwrap();
        let out = run_task_loop_with_hooks(
            env.platform.as_ref(),
            &env.mm,
            &env.tasks,
            vcpu,
            pspace,
            owner,
            env.thread_group,
            env.as_handle,
            &mut env.thread,
            &mut hooks,
        )
        .expect("run_task_loop_with_hooks");
        env.owner = Some(out.owner);
        assert_eq!(out.exit, TaskExit::GroupExited(0));
        assert_eq!(
            hooks.entries,
            vec![(inner_post_pc, false), (outer_post_pc, true)],
            "handler nanosleep at different PC must NOT bypass seccomp; outer restart MUST"
        );
        assert!(!env.tasks.restart_record(env.owner_ref()).is_active());
        env.teardown();
    }

    // Part B: `siglongjmp` out of a signal handler to an unrelated PC invoking the SAME
    //         syscall must NEVER inherit `bypass_seccomp = true` from the stale outer record.
    {
        let mut env = TestKernelEnv::new_stub();
        {
            let rec = env.tasks.restart_record_mut(env.owner.as_mut().unwrap());
            rec.arm(syscall::SYS_GETPID, rvisor_kernel_task::RestartKind::Sys, 0);
            rec.pinned_aux = 0x0000_0000_0040_3004;
            rec.set_bypass_seccomp(true);
        }

        let pspace = env.mm.platform_space(env.as_handle).unwrap();
        let vcpu = env
            .platform
            .new_vcpu(&VcpuConfig {
                id: common::next_vcpu_id(),
                cpu_features: Default::default(),
            })
            .unwrap();

        // After siglongjmp, guest executes SYS_GETPID at a DIFFERENT PC (0x40_9004).
        env.platform.push_step(vcpu, |_, regs| {
            regs.pt.pc = 0x0000_0000_0040_9004;
            regs.pt.x[8] = syscall::SYS_GETPID;
            Exit::Syscall
        });
        env.platform.push_step(vcpu, |_, regs| {
            regs.pt.x[0] = 0;
            regs.pt.x[8] = syscall::SYS_EXIT_GROUP;
            Exit::Syscall
        });

        #[derive(Default)]
        struct JmpHooks {
            getpid_bypass: Vec<bool>,
        }
        impl RunLoopHooks for JmpHooks {
            fn on_syscall_enter(
                &mut self,
                nr: u64,
                _args: &SyscallArgs,
                _regs: &Regs,
                bypass_seccomp: bool,
            ) {
                if nr == syscall::SYS_GETPID {
                    self.getpid_bypass.push(bypass_seccomp);
                }
            }
        }

        let mut hooks = JmpHooks::default();
        let owner = env.owner.take().unwrap();
        let out = run_task_loop_with_hooks(
            env.platform.as_ref(),
            &env.mm,
            &env.tasks,
            vcpu,
            pspace,
            owner,
            env.thread_group,
            env.as_handle,
            &mut env.thread,
            &mut hooks,
        )
        .expect("run_task_loop_with_hooks");
        env.owner = Some(out.owner);
        assert_eq!(out.exit, TaskExit::GroupExited(0));
        assert_eq!(hooks.getpid_bypass, vec![false]);
        env.teardown();
    }
}

#[test]
fn stw_parked_nanosleep_with_pending_sigterm_writes_rem_and_returns_eintr() {
    let mut env = TestKernelEnv::new_stub();
    env.mm
        .map_stack(
            &env.thread,
            env.as_handle,
            ARM64_LAYOUT.default_stack_top,
            DEFAULT_STACK_SIZE,
        )
        .unwrap();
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
        .unwrap();
    let req_va = arg_page;
    let rem_va = arg_page + 64;

    // Request a 500 ms sleep; zero `rem_va` so we prove `rem` is written on SIGTERM!
    let mut req_bytes = [0u8; 16];
    req_bytes[0..8].copy_from_slice(&0i64.to_le_bytes());
    req_bytes[8..16].copy_from_slice(&500_000_000i64.to_le_bytes());
    env.mm.copy_out(env.as_handle, req_va, &req_bytes).unwrap();
    env.mm.copy_out(env.as_handle, rem_va, &[0u8; 16]).unwrap();

    // Install caught SIGTERM handler WITH SA_RESTART: per Linux nanosleep(2),
    // nanosleep MUST still return -EINTR and populate `rem`!
    let handler_va = 0x0000_0000_0040_9000u64;
    env.tasks
        .sigaction(
            env.thread_group,
            SIGTERM,
            Some(KernelSigAction {
                handler: handler_va,
                flags: SA_RESTART,
                restorer: 0,
                mask: SigSet::EMPTY,
            }),
            &env.thread,
        )
        .unwrap();

    let svc_pc = 0x0000_0000_0040_2000u64;
    let post_svc_pc = svc_pc + 4;
    let mut init_regs = Regs::default();
    init_regs.pt.pc = svc_pc;
    init_regs.pt.sp = ARM64_LAYOUT.default_stack_top - 128;
    init_regs.pt.x[0] = req_va;
    init_regs.pt.x[1] = rem_va;
    init_regs.pt.x[8] = syscall::SYS_NANOSLEEP;
    env.tasks
        .store_general_regs(env.owner.as_mut().unwrap(), init_regs);

    let pspace = env.mm.platform_space(env.as_handle).unwrap();
    let vcpu_id = common::next_vcpu_id();
    let vcpu = env
        .platform
        .new_vcpu(&VcpuConfig {
            id: vcpu_id,
            cpu_features: Default::default(),
        })
        .unwrap();

    // Step 1: Initial nanosleep `svc #0` at `svc_pc` -> advances pc to `post_svc_pc`.
    env.platform.push_step(vcpu, move |_, regs| {
        assert_eq!(regs.pt.pc, svc_pc);
        regs.pt.pc = post_svc_pc;
        Exit::Syscall
    });
    // Step 2: Re-entry after STW unpark (BEFORE delivering SIGTERM!) at rewound `svc_pc`.
    env.platform.push_step(vcpu, move |_, regs| {
        assert_eq!(
            regs.pt.pc, svc_pc,
            "STW unpark must re-enter rewound nanosleep before delivering SIGTERM"
        );
        assert_eq!(regs.pt.x[0], req_va);
        regs.pt.pc = post_svc_pc;
        Exit::Syscall
    });
    // Step 3: SIGTERM handler entered after nanosleep observed SIGTERM and wrote `rem`!
    env.platform.push_step(vcpu, move |_, regs| {
        assert_eq!(regs.pt.pc, handler_va);
        assert_eq!(regs.pt.x[0], SIGTERM as u64);
        regs.pt.x[8] = syscall::SYS_RT_SIGRETURN;
        Exit::Syscall
    });
    // Step 4: Returned from SIGTERM handler via rt_sigreturn -> MUST be at `post_svc_pc`
    //         with `x[0] == -EINTR` (NOT rewound to restart nanosleep!).
    env.platform.push_step(vcpu, move |_, regs| {
        assert_eq!(
            regs.pt.pc, post_svc_pc,
            "nanosleep interrupted by SIGTERM during STW must NOT rewind pc"
        );
        assert_eq!(
            regs.pt.x[0],
            Errno::EINTR.to_syscall_ret(),
            "nanosleep interrupted by SIGTERM during STW must return -EINTR"
        );
        regs.pt.x[0] = 0;
        regs.pt.x[8] = syscall::SYS_EXIT_GROUP;
        Exit::Syscall
    });

    #[derive(Default)]
    struct StwSigHooks {
        nanosleep_entries: Vec<bool>,
    }
    impl RunLoopHooks for StwSigHooks {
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

    let tasks_bg = Arc::clone(&env.tasks);
    let plat_bg = Arc::clone(&env.platform);
    let quiescence_bg = Arc::clone(&env.quiescence);
    let task_h = env.task;
    let tg_h = env.thread_group;

    let mut hooks = StwSigHooks::default();
    let owner = env.owner.take().unwrap();
    let out = thread::scope(|s| {
        let coord = s.spawn(move || {
            let coord_thread = quiescence_bg.register();
            let dl = std::time::Instant::now() + Duration::from_secs(5);
            while !tasks_bg.waiters().is_in_interruptible_wait(task_h) {
                assert!(std::time::Instant::now() < dl);
                thread::yield_now();
            }

            // Park task in StopTheWorld while sleeping in nanosleep.
            tasks_bg.request_stop_all();
            assert!(tasks_bg.wait_all_parked(Some(&coord_thread), Duration::from_secs(5)));

            // Deliver SIGTERM (and kick vCPU, matching TaskControl::send_sigterm) WHILE PARKED!
            tasks_bg
                .queue_group_signal(tg_h, SIGTERM, SigInfo::default(), &coord_thread)
                .expect("queue SIGTERM while parked");
            let _ = plat_bg.kick(vcpu_id);

            tasks_bg.unpark_all();
        });

        let res = run_task_loop_with_hooks(
            env.platform.as_ref(),
            &env.mm,
            &env.tasks,
            vcpu,
            pspace,
            owner,
            env.thread_group,
            env.as_handle,
            &mut env.thread,
            &mut hooks,
        )
        .expect("run_task_loop_with_hooks");
        coord.join().expect("coord join");
        res
    });

    env.owner = Some(out.owner);
    assert_eq!(out.exit, TaskExit::GroupExited(0));
    assert_eq!(hooks.nanosleep_entries, vec![false, true]);
    assert_eq!(out.stats.signals_delivered, 1);
    assert!(out.stats.stop_parks >= 1);
    assert!(!env.tasks.restart_record(env.owner_ref()).is_active());

    // Verify `rem_va` was populated with a valid positive remaining duration!
    let mut rem_raw = [0u8; 16];
    env.mm.copy_in(env.as_handle, rem_va, &mut rem_raw).unwrap();
    let rem_ts = Timespec {
        tv_sec: i64::from_le_bytes(rem_raw[0..8].try_into().unwrap()),
        tv_nsec: i64::from_le_bytes(rem_raw[8..16].try_into().unwrap()),
    };
    assert!(rem_ts.is_valid(), "rem must be a valid Timespec");
    let rem_nanos = (rem_ts.tv_sec as u64) * (NANOS_PER_SEC as u64) + (rem_ts.tv_nsec as u64);
    assert!(
        rem_nanos > 0 && rem_nanos <= 500_000_000,
        "rem_nanos {rem_nanos} must lie in (0, 500ms]"
    );

    env.teardown();
}

#[test]
fn sigstop_stays_stopped_across_stw_and_unrelated_signal_until_sigcont() {
    for block_sigcont in [false, true] {
        let mut env = TestKernelEnv::new_stub();
        env.mm
            .map_stack(
                &env.thread,
                env.as_handle,
                ARM64_LAYOUT.default_stack_top,
                DEFAULT_STACK_SIZE,
            )
            .unwrap();

        let initial_mask = if block_sigcont {
            SigSet::of(SIGCONT)
        } else {
            SigSet::EMPTY
        };
        env.tasks
            .set_blocked_mask(env.owner.as_mut().unwrap(), initial_mask);

        // Install a caught SIGUSR1 handler so sending SIGUSR1 while stopped tests BOTH:
        // (1) SIGUSR1 does NOT resume or spin the stopped task, and
        // (2) SIGUSR1 stays pending and runs as soon as SIGCONT resumes the task!
        let usr1_handler_va = 0x0000_0000_0040_7000u64;
        env.tasks
            .sigaction(
                env.thread_group,
                SIGUSR1,
                Some(KernelSigAction {
                    handler: usr1_handler_va,
                    flags: 0,
                    restorer: 0,
                    mask: SigSet::EMPTY,
                }),
                &env.thread,
            )
            .unwrap();

        let mut init_regs = Regs::default();
        init_regs.pt.sp = ARM64_LAYOUT.default_stack_top - 64;
        init_regs.pt.pc = 0x0000_0000_0040_1000;
        env.tasks
            .store_general_regs(env.owner.as_mut().unwrap(), init_regs);

        // Queue SIGSTOP before entering the run loop so task immediately stops.
        env.tasks
            .queue_group_signal(env.thread_group, SIGSTOP, SigInfo::default(), &env.thread)
            .unwrap();

        let pspace = env.mm.platform_space(env.as_handle).unwrap();
        let vcpu = env
            .platform
            .new_vcpu(&VcpuConfig {
                id: common::next_vcpu_id(),
                cpu_features: Default::default(),
            })
            .unwrap();

        let guest_resumed = Arc::new(AtomicBool::new(false));
        let guest_resumed_vcpu = Arc::clone(&guest_resumed);
        let sigcont_sent = Arc::new(AtomicBool::new(false));
        let sigcont_sent_vcpu = Arc::clone(&sigcont_sent);

        // Once resumed by SIGCONT, SIGUSR1 is delivered first so pc == usr1_handler_va.
        env.platform.push_step(vcpu, move |_, regs| {
            assert!(
                sigcont_sent_vcpu.load(Ordering::Acquire),
                "guest MUST NOT resume before SIGCONT (block_sigcont={block_sigcont})"
            );
            guest_resumed_vcpu.store(true, Ordering::Release);
            assert_eq!(regs.pt.pc, usr1_handler_va);
            assert_eq!(regs.pt.x[0], SIGUSR1 as u64);
            regs.pt.x[0] = 7;
            regs.pt.x[8] = syscall::SYS_EXIT_GROUP;
            Exit::Syscall
        });

        let tasks_bg = Arc::clone(&env.tasks);
        let quiescence_bg = Arc::clone(&env.quiescence);
        let task_h = env.task;
        let tg_h = env.thread_group;
        let guest_resumed_bg = Arc::clone(&guest_resumed);
        let sigcont_sent_bg = Arc::clone(&sigcont_sent);

        let owner = env.owner.take().unwrap();
        let out = thread::scope(|s| {
            let coord = s.spawn(move || {
                let coord_thread = quiescence_bg.register();
                let wait_stopped = || {
                    let dl = std::time::Instant::now() + Duration::from_secs(5);
                    while !tasks_bg.waiters().is_in_interruptible_wait(task_h) {
                        assert!(
                            std::time::Instant::now() < dl,
                            "timed out waiting for task to enter stopped wait (block_sigcont={block_sigcont})"
                        );
                        thread::yield_now();
                    }
                };

                // 1. Wait until task is blocked in `wait_while_stopped`.
                wait_stopped();
                assert!(!guest_resumed_bg.load(Ordering::Acquire));

                // 2. Trigger stop-the-world while stopped, inspect real `blocked_mask`, and unpark!
                tasks_bg.request_stop_all();
                assert!(tasks_bg.wait_all_parked(Some(&coord_thread), Duration::from_secs(5)));
                {
                    let claim = tasks_bg
                        .try_claim_task(task_h)
                        .expect("stopped task must be claimable during STW");
                    assert_eq!(
                        tasks_bg.private_state_claimed(&claim).blocked_sigset(),
                        initial_mask,
                        "STW park during job-control stop must expose the task's real blocked_mask"
                    );
                }
                tasks_bg.unpark_all();

                // 3. Verify task RE-ENTERED stopped wait after STW unpark (did NOT resume)!
                wait_stopped();
                assert!(!guest_resumed_bg.load(Ordering::Acquire));

                // 4. Send an unrelated unblocked signal (SIGUSR1) AND a redundant SIGSTOP
                //    while stopped -> task MUST stay stopped!
                tasks_bg
                    .queue_group_signal(tg_h, SIGUSR1, SigInfo::default(), &coord_thread)
                    .expect("queue SIGUSR1 while stopped");
                tasks_bg
                    .queue_group_signal(tg_h, SIGSTOP, SigInfo::default(), &coord_thread)
                    .expect("queue redundant SIGSTOP while stopped");
                thread::sleep(Duration::from_millis(15));
                assert!(
                    !guest_resumed_bg.load(Ordering::Acquire),
                    "unrelated SIGUSR1 and redundant SIGSTOP must NOT resume a stopped task"
                );
                wait_stopped();

                // 5. Finally send SIGCONT (even when SIGCONT is blocked!) -> task MUST resume!
                sigcont_sent_bg.store(true, Ordering::Release);
                tasks_bg
                    .queue_group_signal(tg_h, SIGCONT, SigInfo::default(), &coord_thread)
                    .expect("queue SIGCONT");
            });

            let res = run_task_loop(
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
            coord.join().expect("coord join");
            res
        });

        env.owner = Some(out.owner);
        assert_eq!(out.exit, TaskExit::GroupExited(7));
        assert!(guest_resumed.load(Ordering::Acquire));
        assert!(out.stats.stop_parks >= 1);
        assert_eq!(out.stats.signals_delivered, 1);
        // The original `SIGCONT` blocked bit is preserved. The continue happens when
        // `SIGCONT` is generated; an uncaught one stays pending only while blocked
        // (Linux `sig_ignored`).
        assert_eq!(
            env.tasks.blocked_mask(env.owner_ref()),
            initial_mask.union(SigSet::of(SIGUSR1))
        );
        assert_eq!(
            env.tasks
                .pending_signals(env.owner_ref(), &env.thread)
                .contains(SIGCONT),
            block_sigcont,
            "an uncaught SIGCONT is pending after the continue only while blocked"
        );
        env.teardown();
    }
}

#[test]
fn audit_medium_and_minor_regressions_atomic_copyout_sigaction_ss_onstack_and_exit_status() {
    // 1. MEDIUM #4: `deliver_pending_signals` stack-overflow `copy_out` failure does NOT
    //    pre-mutate `owner` before invoking an `SA_ONSTACK` `SIGSEGV` handler!
    {
        let mut env = TestKernelEnv::new_stub();
        let alt_base = env
            .mm
            .mmap_anonymous_abi(
                &env.thread,
                env.as_handle,
                0,
                4 * PAGE_U64,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
            )
            .unwrap();
        let alt_size = 4 * PAGE_U64;
        env.tasks
            .sigaltstack(
                env.owner.as_mut().unwrap(),
                Some(SignalStack {
                    sp: alt_base,
                    flags: 0,
                    _pad: 0,
                    size: alt_size,
                }),
                0x2000,
            )
            .unwrap();

        // SIGUSR1 has SA_RESTART (WITHOUT SA_ONSTACK); SIGSEGV has SA_ONSTACK (WITHOUT SA_RESTART).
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
        env.tasks
            .sigaction(
                env.thread_group,
                SIGSEGV,
                Some(KernelSigAction {
                    handler: 0x40_6000,
                    flags: SA_ONSTACK,
                    restorer: 0,
                    mask: SigSet::EMPTY,
                }),
                &env.thread,
            )
            .unwrap();

        {
            let mut r = Regs::default();
            r.pt.sp = 0x2000; // unmapped main stack -> SIGUSR1 copy_out faults!
            r.pt.pc = 0x0000_0000_0040_1004;
            r.pt.x[0] = 0x5555;
            r.pt.x[8] = syscall::SYS_GETPID;
            r.orig_x0 = 0x5555;
            env.tasks.store_general_regs(env.owner.as_mut().unwrap(), r);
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
        match res {
            SignalDeliveryResult::DeliveredHandler { signo, layout } => {
                assert_eq!(signo, SIGSEGV);
                assert!(
                    layout.frame_addr >= alt_base && layout.frame_addr < alt_base + alt_size,
                    "SIGSEGV handler must land on SA_ONSTACK altstack"
                );
            }
            other => panic!("expected DeliveredHandler(SIGSEGV), got {other:?}"),
        }
        // SIGSEGV did NOT have SA_RESTART: verify RestartRecord was cleared and saved
        // frame has pc == 0x40_1004 (NOT rewound by failed SIGUSR1!) and x[0] == -EINTR!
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
        let restored = env.tasks.general_regs(env.owner_ref());
        assert_eq!(restored.pc, 0x0000_0000_0040_1004);
        assert_eq!(restored.x[0], Errno::EINTR.to_syscall_ret());

        // MEDIUM #6: `SS_ONSTACK` boundary at exact `cur_sp == alt_base + alt_size`!
        {
            let g = env.tasks.general_regs_mut(env.owner.as_mut().unwrap());
            g.sp = alt_base + alt_size;
            g.pc = 0x0000_0000_0040_2000;
        }
        env.tasks
            .queue_task_signal(env.task, SIGSEGV, SigInfo::default(), &env.thread)
            .unwrap();
        let res_boundary = deliver_pending_signals(
            &env.mm,
            &env.tasks,
            env.owner.as_mut().unwrap(),
            env.thread_group,
            env.as_handle,
            &env.thread,
            None,
        );
        let frame_addr = match res_boundary {
            SignalDeliveryResult::DeliveredHandler { signo, layout } => {
                assert_eq!(signo, SIGSEGV);
                layout.frame_addr
            }
            other => panic!("expected DeliveredHandler(SIGSEGV), got {other:?}"),
        };
        let mut frame = [0u8; RT_SIGFRAME_SIZE];
        env.mm
            .copy_in(env.as_handle, frame_addr, &mut frame)
            .unwrap();
        let parsed = parse_rt_sigframe_at(frame_addr, &frame, 0).expect("parse rt_sigframe");
        assert_ne!(
            parsed.altstack.flags & SS_ONSTACK,
            0,
            "cur_sp == altstack.sp + altstack.size must report SS_ONSTACK"
        );
        env.teardown();
    }

    // 2. MEDIUM #5: `rt_sigaction(SIG_IGN)` with faulting `oldact_ptr` returns `-EFAULT`
    //    WITHOUT discarding pending signals!
    {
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
            .unwrap();
        let mut ign_act = [0u8; 32];
        ign_act[0..8].copy_from_slice(&SIG_IGN.to_le_bytes());
        env.mm.copy_out(env.as_handle, buf_va, &ign_act).unwrap();

        env.tasks
            .queue_task_signal(env.task, SIGUSR1, SigInfo::default(), &env.thread)
            .unwrap();
        assert!(
            env.tasks
                .pending_signals(env.owner_ref(), &env.thread)
                .contains(SIGUSR1)
        );
        {
            let mut ctx = env.make_ctx();
            assert_eq!(
                dispatch_syscall_arm64(
                    syscall::SYS_RT_SIGACTION as usize,
                    &mut ctx,
                    &SyscallArgs {
                        args: [SIGUSR1 as u64, buf_va, 0x1000, 8, 0, 0]
                    }
                ),
                SyscallOutcome::Error(Errno::EFAULT)
            );
        }
        assert_eq!(
            env.tasks
                .sigaction(env.thread_group, SIGUSR1, None, &env.thread)
                .unwrap()
                .handler,
            SIG_DFL
        );
        assert!(
            env.tasks
                .pending_signals(env.owner_ref(), &env.thread)
                .contains(SIGUSR1),
            "failed rt_sigaction(SIG_IGN) with bad oldact must NOT discard pending SIGUSR1"
        );
        env.teardown();
    }

    // 3. MINOR #8 & #9: `wait_exit(Duration::MAX)` does not panic, and fatal signal exit
    //    does NOT collide with `exit_group(128 + signo)`!
    {
        let mut env = TestKernelEnv::new_stub();
        let vcpu_id = common::next_vcpu_id();
        let control = TaskControl::new(
            Arc::clone(&env.platform) as Arc<dyn Platform>,
            Arc::clone(&env.tasks),
            env.thread_group,
            vcpu_id,
        );
        control.notify_exited(TaskExit::GroupExited(143));
        assert_eq!(
            control.wait_exit(Duration::MAX),
            Some(TaskExit::GroupExited(143))
        );

        // Fatal SIGTERM initiates group exit with tagged status; a sibling hitting
        // `is_group_exiting` in `run_task_loop` must observe `TaskExit::Signaled(SIGTERM)`.
        env.tasks
            .queue_group_signal(env.thread_group, SIGTERM, SigInfo::default(), &env.thread)
            .unwrap();
        let term = deliver_pending_signals(
            &env.mm,
            &env.tasks,
            env.owner.as_mut().unwrap(),
            env.thread_group,
            env.as_handle,
            &env.thread,
            None,
        );
        assert_eq!(
            term,
            SignalDeliveryResult::Terminated {
                signo: SIGTERM,
                core_dump: false
            }
        );

        let pspace = env.mm.platform_space(env.as_handle).unwrap();
        let vcpu = env
            .platform
            .new_vcpu(&VcpuConfig {
                id: vcpu_id,
                cpu_features: Default::default(),
            })
            .unwrap();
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
        env.owner = Some(out.owner);
        assert_eq!(
            out.exit,
            TaskExit::Signaled {
                signo: SIGTERM,
                core_dump: false
            },
            "group exit from fatal SIGTERM must decode as Signaled(SIGTERM), not GroupExited(143)"
        );
        env.teardown();

        // Conversely, `exit_group(143)` (`128 + SIGTERM`) must decode as `GroupExited(143)`!
        let mut env2 = TestKernelEnv::new_stub();
        env2.tasks.initiate_group_exit(env2.thread_group, 143);
        let pspace2 = env2.mm.platform_space(env2.as_handle).unwrap();
        let vcpu2 = env2
            .platform
            .new_vcpu(&VcpuConfig {
                id: common::next_vcpu_id(),
                cpu_features: Default::default(),
            })
            .unwrap();
        let owner2 = env2.owner.take().unwrap();
        let out2 = run_task_loop(
            env2.platform.as_ref(),
            &env2.mm,
            &env2.tasks,
            vcpu2,
            pspace2,
            owner2,
            env2.thread_group,
            env2.as_handle,
            &mut env2.thread,
        )
        .expect("run_task_loop");
        env2.owner = Some(out2.owner);
        assert_eq!(out2.exit, TaskExit::GroupExited(143));
        env2.teardown();
    }
}

#[test]
fn audit_fp_lazy_sync_signal_delivery_stw_park_and_faulting_sigreturn() {
    use rvisor_kernel_arch::arm64::FpState;

    let mut env = TestKernelEnv::new_stub();
    let stack_top = env
        .mm
        .map_stack(
            &env.thread,
            env.as_handle,
            ARM64_LAYOUT.default_stack_top,
            16 * PAGE_U64,
        )
        .unwrap()
        .end()
        .unwrap();
    let alt_base = env
        .mm
        .mmap_anonymous_abi(
            &env.thread,
            env.as_handle,
            0,
            4 * PAGE_U64,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    let handler_va = 0x5500_0000u64;
    let segv_handler_va = 0x5500_1000u64;
    let main_pc = 0x4400_0000u64;

    // Install caught SIGUSR1 and caught SA_ONSTACK SIGSEGV handlers.
    env.tasks
        .sigaction(
            env.thread_group,
            SIGUSR1,
            Some(KernelSigAction {
                handler: handler_va,
                flags: 0,
                restorer: 0,
                mask: SigSet::EMPTY,
            }),
            &env.thread,
        )
        .unwrap();
    env.tasks
        .sigaction(
            env.thread_group,
            SIGSEGV,
            Some(KernelSigAction {
                handler: segv_handler_va,
                flags: SA_ONSTACK,
                restorer: 0,
                mask: SigSet::EMPTY,
            }),
            &env.thread,
        )
        .unwrap();
    env.tasks
        .sigaltstack(
            env.owner.as_mut().unwrap(),
            Some(SignalStack {
                sp: alt_base,
                flags: 0,
                _pad: 0,
                size: 4 * PAGE_U64,
            }),
            stack_top - 64,
        )
        .unwrap();

    // Start guest with default/zeroed TaskFpState in the table.
    let mut init_regs = Regs::default();
    init_regs.pt.pc = main_pc;
    init_regs.pt.sp = stack_top - 64;
    init_regs.pt.x[0] = 0xCAFE_BABE;
    env.tasks
        .store_regs(env.owner.as_mut().unwrap(), init_regs, FpState::default());

    let pspace = env.mm.platform_space(env.as_handle).unwrap();
    let vcpu = env
        .platform
        .new_vcpu(&VcpuConfig {
            id: common::next_vcpu_id(),
            cpu_features: Default::default(),
        })
        .unwrap();

    // Build two distinct live FP states to mutate directly on the vCPU (bypassing TaskFpState).
    let mut live_fp_1 = FpState::default();
    live_fp_1.vregs[0] = [0x1122_3344_5566_7788, 0x99AA_BBCC_DDEE_FF00];
    live_fp_1.vregs[31] = [0xDEAD_BEEF_CAFE_BABE, 0x0123_4567_89AB_CDEF];
    live_fp_1.fpsr = 0x15;
    live_fp_1.fpcr = 0x0300_0000;

    let mut live_fp_2 = FpState::default();
    live_fp_2.vregs[3] = [0xA5A5_5A5A_F0F0_0F0F, 0x1357_2468_ACE0_BDF1];
    live_fp_2.fpsr = 0x07;

    let live_fp_1_bytes = live_fp_1.to_le_bytes();
    let live_fp_2_bytes = live_fp_2.to_le_bytes();

    let tasks_s1 = Arc::clone(&env.tasks);
    let tg = env.thread_group;
    let domain_s1 = Arc::clone(&env.quiescence);
    let plat_s1 = Arc::clone(&env.platform);
    // Step 1: guest mutates live vCPU FP to `live_fp_1`, then receives SIGUSR1.
    env.platform.push_step(vcpu, move |_, regs| {
        assert_eq!(regs.pt.pc, main_pc);
        plat_s1.set_fp_state(vcpu, &live_fp_1_bytes).unwrap();
        let reg = domain_s1.register();
        tasks_s1
            .queue_group_signal(tg, SIGUSR1, SigInfo::default(), &reg)
            .unwrap();
        Exit::Kicked
    });

    // Step 2: inside SIGUSR1 handler -> vCPU FP must be clean default; return via rt_sigreturn!
    let plat_s2 = Arc::clone(&env.platform);
    env.platform.push_step(vcpu, move |_, regs| {
        assert_eq!(regs.pt.pc, handler_va);
        assert_eq!(
            plat_s2.read_fp_state(vcpu),
            FpState::default(),
            "signal handler must enter with clean default FP state"
        );
        regs.pt.x[8] = syscall::SYS_RT_SIGRETURN;
        Exit::Syscall
    });

    // Step 3: back in main_pc -> live vCPU FP must equal `live_fp_1`! Now mutate live vCPU FP
    // to `live_fp_2` and trigger a FAULTING rt_sigreturn (misaligned SP) -> live vCPU FP must
    // NOT be clobbered with stale `live_fp_1`, so the SA_ONSTACK SIGSEGV handler's sigframe
    // captures `live_fp_2`!
    let plat_s3 = Arc::clone(&env.platform);
    env.platform.push_step(vcpu, move |_, regs| {
        assert_eq!(regs.pt.pc, main_pc);
        assert_eq!(regs.pt.x[0], 0xCAFE_BABE);
        assert_eq!(
            plat_s3.read_fp_state(vcpu),
            live_fp_1,
            "rt_sigreturn must restore live_fp_1 captured lazily via Platform::get_fp_state"
        );
        plat_s3.set_fp_state(vcpu, &live_fp_2_bytes).unwrap();
        regs.pt.sp = stack_top - 63; // misaligned SP -> rt_sigreturn faults with SIGSEGV!
        regs.pt.x[8] = syscall::SYS_RT_SIGRETURN;
        Exit::Syscall
    });

    // Step 4: inside SA_ONSTACK SIGSEGV handler -> parse its rt_sigframe and verify `live_fp_2`
    // was preserved (NOT clobbered back to `live_fp_1` by the failed rt_sigreturn!).
    let captured_segv_sp = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let cap_sp = Arc::clone(&captured_segv_sp);
    env.platform.push_step(vcpu, move |_, regs| {
        assert_eq!(regs.pt.pc, segv_handler_va);
        cap_sp.store(regs.pt.sp, Ordering::Release);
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
    env.owner = Some(out.owner);
    assert_eq!(out.exit, TaskExit::GroupExited(0));

    let segv_frame_sp = captured_segv_sp.load(Ordering::Acquire);
    assert!(segv_frame_sp >= alt_base && segv_frame_sp < alt_base + 4 * PAGE_U64);
    let mut frame_bytes = [0u8; RT_SIGFRAME_SIZE];
    env.mm
        .copy_in(env.as_handle, segv_frame_sp, &mut frame_bytes)
        .unwrap();
    let parsed = parse_rt_sigframe_at(segv_frame_sp, &frame_bytes, 0).unwrap();
    assert_eq!(
        parsed.fp, live_fp_2,
        "faulting rt_sigreturn must NOT clobber live vCPU FP state before SIGSEGV delivery"
    );
    env.teardown();
}

#[test]
fn run_loop_imprecise_accerr_retries_stale_fault_and_delivers_genuine_sigsegv() {
    // 1. Stale imprecise `Access::UNKNOWN` fault on a page already mapped RW
    //    (e.g. concurrent vCPU mapped it first): retries once without spurious
    //    SIGSEGV and lets the task proceed to `exit_group(0)`.
    {
        let mut env = TestKernelEnv::new_stub();
        let pspace = env.mm.platform_space(env.as_handle).unwrap();
        let vcpu = env
            .platform
            .new_vcpu(&VcpuConfig {
                id: common::next_vcpu_id(),
                cpu_features: Default::default(),
            })
            .unwrap();
        let page_va = env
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
        // Simulate another vCPU already having resolved the demand-zero page.
        env.mm
            .handle_fault(env.as_handle, page_va, Access::UNKNOWN)
            .unwrap();

        env.platform.push_step(vcpu, move |_, regs| {
            regs.pt.pc = 0x40_1000;
            Exit::Fault {
                addr: page_va + 16,
                access: Access::UNKNOWN,
            }
        });
        env.platform.push_step(vcpu, |_, regs| {
            regs.pt.pc = 0x40_1004;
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
        env.owner = Some(out.owner);
        assert_eq!(out.exit, TaskExit::GroupExited(0));
        assert_eq!(out.stats.faults, 1);
        env.teardown();
    }

    // 2. Genuine permission violation on an imprecise platform (two consecutive
    //    `Access::UNKNOWN` `SEGV_ACCERR` faults at the same `(pc, page_va)`):
    //    delivers fatal SIGSEGV on the second fault instead of looping forever.
    {
        let mut env = TestKernelEnv::new_stub();
        let pspace = env.mm.platform_space(env.as_handle).unwrap();
        let vcpu = env
            .platform
            .new_vcpu(&VcpuConfig {
                id: common::next_vcpu_id(),
                cpu_features: Default::default(),
            })
            .unwrap();
        let page_va = env
            .mm
            .mmap_anonymous_abi(
                &env.thread,
                env.as_handle,
                0,
                PAGE_U64,
                PROT_READ,
                MAP_PRIVATE | MAP_ANONYMOUS,
            )
            .unwrap();
        env.mm
            .handle_fault(env.as_handle, page_va, Access::UNKNOWN)
            .unwrap();

        for _ in 0..2 {
            env.platform.push_step(vcpu, move |_, regs| {
                regs.pt.pc = 0x40_2000;
                Exit::Fault {
                    addr: page_va + 8,
                    access: Access::UNKNOWN,
                }
            });
        }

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
        env.owner = Some(out.owner);
        assert_eq!(
            out.exit,
            TaskExit::Signaled {
                signo: SIGSEGV,
                core_dump: true
            }
        );
        assert_eq!(out.stats.faults, 2);
        env.teardown();
    }
}

/// Issue #2544: `deliver_ptrace_substitute_signal` delivers unblocked
/// substitute signals directly according to disposition (ignored `SIGTSTP`,
/// caught `SIGCONT` even if `SIGTSTP` arrives afterwards, fatal `SIGTERM`,
/// stop `SIGSTOP`) without job-control generation side effects, and requeues
/// blocked substitute signals thread-directed with full job-control side effects.
#[test]
fn ptrace_substitute_signal_direct_delivery_and_blocked_requeue() {
    use rvisor_kernel_abi::signal::{SIG_IGN, SIGCONT, SIGSTOP, SIGTSTP};
    use rvisor_kernel_sys::deliver_ptrace_substitute_signal;
    use rvisor_kernel_task::{ForkOptions, GroupStop};

    let env = TestKernelEnv::new_stub();
    let tracer_tg = env.thread_group;
    let mut child = env
        .tasks
        .fork_process(env.owner_ref(), ForkOptions::default(), &env.thread)
        .unwrap();
    let child_tg = child.thread_group;
    // Map a guest stack so caught-signal sigframe copy_out succeeds.
    env.mm
        .map_stack(
            &env.thread,
            env.as_handle,
            ARM64_LAYOUT.default_stack_top,
            DEFAULT_STACK_SIZE,
        )
        .unwrap();
    {
        let g = env.tasks.general_regs_mut(&mut child.owner);
        g.sp = ARM64_LAYOUT.default_stack_top - 64;
        g.pc = 0x40_1000;
    }
    env.tasks.ptrace_traceme(child_tg).unwrap();

    let enter_and_cont = |tasks: &rvisor_kernel_task::TaskTables,
                          sig: i32,
                          thread: &rvisor_kernel_table::RegisteredThread| {
        let trap = tasks.ptrace_prepare_exec_stop(child_tg).unwrap();
        assert_eq!(
            tasks.enter_task_group_stop(child_tg, child.task, trap, false, thread),
            GroupStop::Started
        );
        tasks
            .ptrace_cont(tracer_tg, child_tg, sig, false, thread)
            .unwrap();
    };

    // 1. Ignored, unblocked SIGTSTP with SIGCONT pending: dropped directly, SIGCONT preserved.
    let ignore = KernelSigAction {
        handler: SIG_IGN,
        flags: 0,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    env.tasks
        .sigaction(child_tg, SIGTSTP, Some(ignore), &env.thread)
        .unwrap();
    env.tasks
        .set_blocked_mask(&mut child.owner, SigSet::of(SIGCONT));
    env.tasks
        .queue_group_signal(child_tg, SIGCONT, SigInfo::default(), &env.thread)
        .unwrap();
    enter_and_cont(&env.tasks, SIGTSTP, &env.thread);
    let res = deliver_ptrace_substitute_signal(
        &env.mm,
        &env.tasks,
        &mut child.owner,
        child_tg,
        env.as_handle,
        &env.thread,
        None,
    );
    assert_eq!(res, SignalDeliveryResult::None);
    assert!(
        env.tasks
            .pending_signals(&child.owner, &env.thread)
            .contains(SIGCONT),
        "ignored unblocked substitute SIGTSTP must not discard pending SIGCONT"
    );

    // 2. Blocked SIGTSTP with SIGCONT pending: requeued privately, discards SIGCONT.
    env.tasks.set_blocked_mask(
        &mut child.owner,
        SigSet::of(SIGCONT).union(SigSet::of(SIGTSTP)),
    );
    enter_and_cont(&env.tasks, SIGTSTP, &env.thread);
    let res = deliver_ptrace_substitute_signal(
        &env.mm,
        &env.tasks,
        &mut child.owner,
        child_tg,
        env.as_handle,
        &env.thread,
        None,
    );
    assert_eq!(res, SignalDeliveryResult::None);
    let pend = env.tasks.pending_signals(&child.owner, &env.thread);
    assert!(pend.contains(SIGTSTP));
    assert!(!pend.contains(SIGCONT));

    // 3. Caught, unblocked SIGCONT: delivered directly to handler even if a stop signal
    //    is generated after PTRACE_CONT before delivery.
    let cont_handler = 0x0040_7000u64;
    env.tasks
        .sigaction(
            child_tg,
            SIGCONT,
            Some(KernelSigAction {
                handler: cont_handler,
                flags: 0,
                restorer: 0,
                mask: SigSet::EMPTY,
            }),
            &env.thread,
        )
        .unwrap();
    env.tasks
        .set_blocked_mask(&mut child.owner, SigSet::of(SIGTSTP));
    enter_and_cont(&env.tasks, SIGCONT, &env.thread);
    // A subsequent SIGTSTP arrives before the tracee delivers the substitute SIGCONT.
    let _ = env
        .tasks
        .queue_group_signal(child_tg, SIGTSTP, SigInfo::default(), &env.thread)
        .unwrap();
    let res = deliver_ptrace_substitute_signal(
        &env.mm,
        &env.tasks,
        &mut child.owner,
        child_tg,
        env.as_handle,
        &env.thread,
        None,
    );
    assert!(
        matches!(
            res,
            SignalDeliveryResult::DeliveredHandler { signo: SIGCONT, .. }
        ),
        "caught unblocked substitute SIGCONT must be delivered directly, got {res:?}"
    );
    assert_eq!(env.tasks.general_regs(&child.owner).pc, cont_handler);

    // 4. Unblocked SIGSTOP with SIGCONT pending: stops directly without discarding SIGCONT.
    env.tasks
        .set_blocked_mask(&mut child.owner, SigSet::of(SIGCONT));
    env.tasks
        .queue_group_signal(child_tg, SIGCONT, SigInfo::default(), &env.thread)
        .unwrap();
    enter_and_cont(&env.tasks, SIGSTOP, &env.thread);
    let res = deliver_ptrace_substitute_signal(
        &env.mm,
        &env.tasks,
        &mut child.owner,
        child_tg,
        env.as_handle,
        &env.thread,
        None,
    );
    assert_eq!(res, SignalDeliveryResult::Stopped { signo: SIGSTOP });
    assert!(
        env.tasks
            .pending_signals(&child.owner, &env.thread)
            .contains(SIGCONT),
        "direct substitute SIGSTOP must not discard pending SIGCONT"
    );

    // 5. Fatal SIGTERM terminates the tracee's thread group.
    env.tasks.set_blocked_mask(&mut child.owner, SigSet::EMPTY);
    enter_and_cont(&env.tasks, SIGTERM, &env.thread);
    let res = deliver_ptrace_substitute_signal(
        &env.mm,
        &env.tasks,
        &mut child.owner,
        child_tg,
        env.as_handle,
        &env.thread,
        None,
    );
    assert_eq!(
        res,
        SignalDeliveryResult::Terminated {
            signo: SIGTERM,
            core_dump: false,
        }
    );

    env.tasks.exit_task(child.owner, 0, &env.thread);
    env.teardown();
}
