//! Task execution loop (`run_task_loop`) and thread-safe sandbox control
//! handle (`TaskControl`) for `rvisor-warden` and tests.
//!
//! # Invariants
//! - Supports both `ArchKind::Arm64` and `ArchKind::X86_64` guests cleanly.
//! - Accepts the object-safe [`Platform`] boundary (`&dyn Platform`) and opaque
//!   [`SpaceId`] / [`VcpuId`] handles alongside [`GuestMm`].
//! - Marks the host task thread **offline** for quiescence via
//!   `RegisteredThread::while_offline` around `Platform::run` while **retaining**
//!   `PrivateOwner<Task>` (`OwnershipState::Running`).
//! - Transfers only general registers on every `Platform::run` trap and syncs
//!   floating-point / SIMD state lazily via `Platform::get_fp_state` and
//!   `Platform::set_fp_state` at startup, signal delivery, `rt_sigreturn`, and
//!   stop-the-world park/unpark boundaries.
//! - Dispatches syscalls strictly through the build-time generated table matching
//!   `platform.caps().arch` (`SYSCALL_TABLE_ARM64` / `SYSCALL_TABLE_X86_64`).
//! - Drains the task's table-backed `DeferredList` on syscall exit with
//!   `held_lock_count() == 0` and passes a quiescent point (`thread.quiesce()`).

mod control;
mod fp_regs;
mod stop;
#[cfg(test)]
mod tests;

use rvisor_kernel_abi::signal::{SEGV_ACCERR, SIGKILL, SigInfo};
use rvisor_kernel_arch::arm64::Arm64;
use rvisor_kernel_arch::x86_64::X86_64;
use rvisor_kernel_arch::{Arch, ArchKind};
use rvisor_kernel_core::kind::{AddressSpace, Task, ThreadGroup};
use rvisor_kernel_core::{Exit, Platform, SpaceId, VcpuId};
use rvisor_kernel_mm::FaultError;
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, RegisteredThread, held_lock_count};
use rvisor_kernel_task::TaskTables;

use crate::arch_regs::{load_x86_64_general_regs, store_x86_64_general_regs, syscall_insn_len};
use crate::signal::{
    SignalDeliveryResult, arm_syscall_restart_for_arch, decode_group_exit_status,
    deliver_pending_signals_sparing, deliver_ptrace_substitute_signal, restart_record_matches,
};
use crate::{
    GuestMm, RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome, dispatch_syscall_arm64,
    dispatch_syscall_x86_64,
};

pub use control::{
    NoopHooks, RunLoopError, RunLoopHooks, RunLoopOutcome, RunLoopServices, RunLoopStats,
    TaskControl, TaskExit,
};
pub(crate) use fp_regs::sync_fp_from_platform;

use fp_regs::{
    apply_platform_to_arm64_regs, arm64_to_platform_regs, fetch_fp_from_platform, is_spawn_syscall,
    notify_signal_delivered_hooks, platform_to_x86_64_regs, set_syscall_return,
    sync_fp_to_platform, x86_64_to_platform_regs,
};
use stop::wait_while_stopped;

/// Drive a guest task through [`Platform::run`] until it exits via `exit`,
/// `exit_group`, or an uncaught fatal signal.
#[allow(clippy::too_many_arguments)]
pub fn run_task_loop(
    platform: &dyn Platform,
    mm: &dyn GuestMm,
    tasks: &TaskTables,
    vcpu: VcpuId,
    space: SpaceId,
    owner: PrivateOwner<Task>,
    thread_group: Handle<ThreadGroup>,
    address_space: Handle<AddressSpace>,
    thread: &mut RegisteredThread,
) -> Result<RunLoopOutcome, RunLoopError> {
    let mut hooks = NoopHooks;
    run_task_loop_with_hooks(
        platform,
        mm,
        tasks,
        vcpu,
        space,
        owner,
        thread_group,
        address_space,
        thread,
        &mut hooks,
    )
}

/// Drive a guest task through [`Platform::run`] with observability [`RunLoopHooks`].
#[allow(clippy::too_many_arguments)]
pub fn run_task_loop_with_hooks<H: RunLoopHooks>(
    platform: &dyn Platform,
    mm: &dyn GuestMm,
    tasks: &TaskTables,
    vcpu: VcpuId,
    space: SpaceId,
    owner: PrivateOwner<Task>,
    thread_group: Handle<ThreadGroup>,
    address_space: Handle<AddressSpace>,
    thread: &mut RegisteredThread,
    hooks: &mut H,
) -> Result<RunLoopOutcome, RunLoopError> {
    run_task_loop_with_services(
        platform,
        mm,
        tasks,
        vcpu,
        space,
        owner,
        thread_group,
        address_space,
        thread,
        hooks,
        RunLoopServices::default(),
    )
}

/// Drive a guest task through [`Platform::run`] with observability [`RunLoopHooks`]
/// and optional VFS / FD table / networking [`RunLoopServices`].
#[allow(clippy::too_many_arguments)]
pub fn run_task_loop_with_services<H: RunLoopHooks>(
    platform: &dyn Platform,
    mm: &dyn GuestMm,
    tasks: &TaskTables,
    vcpu: VcpuId,
    mut space: SpaceId,
    mut owner: PrivateOwner<Task>,
    thread_group: Handle<ThreadGroup>,
    mut address_space: Handle<AddressSpace>,
    thread: &mut RegisteredThread,
    hooks: &mut H,
    services: RunLoopServices<'_>,
) -> Result<RunLoopOutcome, RunLoopError> {
    let guest_arch = platform.caps().arch;
    let insn_len = syscall_insn_len(guest_arch);
    let page_mask = !(mm.layout().page_size - 1);
    let mut stats = RunLoopStats::default();
    // On imprecise platforms (e.g. `ptrace`, which reports `Access::UNKNOWN`),
    // a concurrent vCPU in the same `AddressSpace` can map or upgrade a page
    // (or its fault-around window) between hardware trap and `handle_fault`
    // acquiring `active_lock`. `handle_fault` then sees `cur_prot.contains(safe_prot)`
    // and returns `SEGV_ACCERR`. Track `(pc, page_va)` so a stale concurrent
    // fault retries once and succeeds, while a genuine permission fault
    // immediately faults again at the same `(pc, page_va)` and delivers `SIGSEGV`.
    let mut imprecise_accerr_retry: Option<(u64, u64)> = None;
    let mut fd_table = services
        .kernel
        .and_then(|k| k.task_fd_table(owner.handle()))
        .or_else(|| services.fd_table.cloned());

    // Bind `/proc/self` to this task's TGID for the lifetime of its run loop.
    let _proc_tgid_guard = tasks
        .task_meta(thread, owner.handle())
        .map(|m| rvisor_kernel_fs::enter_proc_tgid(m.tgid));

    // Load any initial or restored FP/SIMD state from the task's `TaskFpState`
    // column into the vCPU once before entering the execution loop.
    sync_fp_to_platform(platform, vcpu, tasks, &owner, None)?;
    let task = owner.handle();
    tasks.cpu_clock_start(task);

    loop {
        // 0. A sibling's `execve` killed this thread.
        if is_zapped(&services, &owner, thread_group) {
            let _ = sync_fp_from_platform(platform, vcpu, tasks, &mut owner);
            drain_task_deferred_with_hooks(tasks, &mut owner, thread, hooks, &mut stats);
            return Ok(RunLoopOutcome {
                exit: TaskExit::Exited(0),
                owner,
                stats,
            });
        }

        // 1. Safe point: park for stop-the-world or per-task stop if requested.
        //    Keep `park_if_stop_requested` INSIDE the request check so a stop
        //    request racing after the check cannot park without first capturing
        //    live vCPU FP state via `sync_fp_from_platform` (and subsequently
        //    clobbering vCPU FP with stale `TaskFpState` on unpark).
        if thread.domain().is_park_requested() || tasks.is_task_stop_requested(owner.handle()) {
            let xstate = fetch_fp_from_platform(platform, vcpu, tasks, &mut owner)?;
            let (returned_owner, parked) = tasks.park_if_stop_requested(owner, thread);
            owner = returned_owner;
            if parked {
                stats.stop_parks += 1;
                sync_fp_to_platform(platform, vcpu, tasks, &owner, xstate.as_deref())?;
            }
        }

        // 2. Check if another thread or fatal signal initiated thread-group exit.
        if tasks.is_group_exiting(thread_group) {
            let _ = sync_fp_from_platform(platform, vcpu, tasks, &mut owner);
            drain_task_deferred_with_hooks(tasks, &mut owner, thread, hooks, &mut stats);
            let exit = tasks
                .thread_group_exit_status(thread_group)
                .map_or(TaskExit::GroupExited(0), |(_, raw)| {
                    decode_group_exit_status(raw)
                });
            return Ok(RunLoopOutcome { exit, owner, stats });
        }

        // 2b. A `CLONE_VFORK` parent waits for its child to exec or exit.
        if let Some(k) = services.kernel
            && k.has_vfork_child(owner.handle())
            && !k.wait_vfork(&mut owner, thread_group, thread)
        {
            continue;
        }

        // 3a. Consume any ptrace substitute signal recorded by `PTRACE_CONT` /
        //     `PTRACE_DETACH` before checking pending queues, matching Linux's
        //     `ptrace_signal()` substitution on the trapped thread's own mask.
        let mut ptrace_delivered_handler = false;
        if tasks.ptrace_resume_sig(&owner) != 0 {
            if is_zapped(&services, &owner, thread_group) {
                tasks.clear_ptrace_resume_sig(&owner);
                continue;
            }
            let xstate = fetch_fp_from_platform(platform, vcpu, tasks, &mut owner)?;
            match deliver_ptrace_substitute_signal(
                mm,
                tasks,
                &mut owner,
                thread_group,
                address_space,
                thread,
                xstate.as_deref(),
            ) {
                SignalDeliveryResult::None => {}
                SignalDeliveryResult::DeliveredHandler { signo, layout } => {
                    stats.signals_delivered += 1;
                    sync_fp_to_platform(platform, vcpu, tasks, &owner, None)?;
                    notify_signal_delivered_hooks(hooks, guest_arch, tasks, &owner, signo, &layout);
                    ptrace_delivered_handler = true;
                }
                SignalDeliveryResult::Terminated { signo, core_dump } => {
                    drain_task_deferred_with_hooks(tasks, &mut owner, thread, hooks, &mut stats);
                    return Ok(RunLoopOutcome {
                        exit: TaskExit::Signaled { signo, core_dump },
                        owner,
                        stats,
                    });
                }
                SignalDeliveryResult::Stopped { signo } => {
                    owner = wait_while_stopped(
                        platform,
                        vcpu,
                        tasks,
                        owner,
                        thread_group,
                        thread,
                        &mut stats,
                        signo,
                        services.kernel,
                        false,
                    )?;
                    continue;
                }
            }
        }

        // 3b. Deliver any pending unblocked signal before entering guest execution.
        //
        // When unparking from a transparent `RestartKind::StopTheWorld` unwind
        // with the PC/RIP still positioned on the rewound syscall instruction
        // (and no uncatchable `SIGKILL` pending), let the rewound syscall
        // re-enter BEFORE delivering non-fatal caught signals. That way a
        // syscall like `nanosleep` immediately observes the pending signal,
        // writes `rem`, and returns `-EINTR` cleanly per Linux `nanosleep(2)`
        // instead of restarting after the handler returns.
        let defer_signals_for_stw_restart = {
            let rec = tasks.restart_record(&owner);
            let cur_pc = tasks.general_regs(&owner).pc;
            rec.is_active()
                && rec.kind() == rvisor_kernel_task::RestartKind::StopTheWorld
                && cur_pc == rec.pinned_aux.wrapping_sub(insn_len)
                && !tasks.pending_signals(&owner, thread).contains(SIGKILL)
        };
        if !ptrace_delivered_handler && !defer_signals_for_stw_restart {
            if tasks.has_deliverable_signal(&owner, thread) {
                // The `SIGKILL` that woke an exec-killed thread must not reach the group.
                if is_zapped(&services, &owner, thread_group) {
                    continue;
                }
                let xstate = fetch_fp_from_platform(platform, vcpu, tasks, &mut owner)?;
                let me = owner.handle();
                let zapped = || {
                    services
                        .kernel
                        .is_some_and(|k| k.is_zapped(me, thread_group))
                };
                match deliver_pending_signals_sparing(
                    mm,
                    tasks,
                    &mut owner,
                    thread_group,
                    address_space,
                    thread,
                    None,
                    &zapped,
                    xstate.as_deref(),
                ) {
                    SignalDeliveryResult::None if zapped() => continue,
                    SignalDeliveryResult::None => {}
                    SignalDeliveryResult::DeliveredHandler { signo, layout } => {
                        stats.signals_delivered += 1;
                        // Signal handler enters with clean default FP/SIMD state.
                        sync_fp_to_platform(platform, vcpu, tasks, &owner, None)?;
                        notify_signal_delivered_hooks(
                            hooks, guest_arch, tasks, &owner, signo, &layout,
                        );
                    }
                    SignalDeliveryResult::Terminated { signo, core_dump } => {
                        drain_task_deferred_with_hooks(
                            tasks, &mut owner, thread, hooks, &mut stats,
                        );
                        return Ok(RunLoopOutcome {
                            exit: TaskExit::Signaled { signo, core_dump },
                            owner,
                            stats,
                        });
                    }
                    SignalDeliveryResult::Stopped { signo } => {
                        owner = wait_while_stopped(
                            platform,
                            vcpu,
                            tasks,
                            owner,
                            thread_group,
                            thread,
                            &mut stats,
                            signo,
                            services.kernel,
                            false,
                        )?;
                        continue;
                    }
                }
            } else if tasks.private_state(&owner).has_saved_sigmask != 0 {
                let _ = tasks.restore_saved_sigmask(&mut owner);
            }
        }

        // 4. Drain any pending deferred work with zero kernel locks held and quiesce.
        drain_task_deferred_with_hooks(tasks, &mut owner, thread, hooks, &mut stats);
        thread.quiesce();

        // 5. Run guest code while marked OFFLINE for quiescence (retaining PrivateOwner!).
        //    Only general registers cross `Platform::run`; FP state stays lazy on the vCPU.
        debug_assert_eq!(
            held_lock_count(),
            0,
            "task thread must hold zero kernel locks before entering Platform::run"
        );
        let exit = match guest_arch {
            ArchKind::Arm64 => {
                let mut regs = tasks.general_regs(&owner).to_arch();
                let mut plat_regs = arm64_to_platform_regs(regs);
                let exit = tasks.in_user_mode(task, || {
                    thread.while_offline(|| platform.run(vcpu, space, &mut plat_regs))
                })?;
                apply_platform_to_arm64_regs(&mut regs, &plat_regs);
                tasks.store_general_regs(&mut owner, regs);
                exit
            }
            ArchKind::X86_64 => {
                let regs = load_x86_64_general_regs(tasks, &owner);
                let mut plat_regs = x86_64_to_platform_regs(regs);
                let exit = tasks.in_user_mode(task, || {
                    thread.while_offline(|| platform.run(vcpu, space, &mut plat_regs))
                })?;
                let out_regs = platform_to_x86_64_regs(&plat_regs);
                store_x86_64_general_regs(tasks, &mut owner, out_regs);
                exit
            }
        };

        // 6. Handle the platform exit reason.
        match exit {
            Exit::Syscall => {
                imprecise_accerr_retry = None;
                stats.syscalls += 1;

                let (nr, args, orig_arg0, post_svc_pc, bypass_seccomp) = match guest_arch {
                    ArchKind::Arm64 => {
                        tasks.general_regs_mut(&mut owner).save_orig_x0();
                        let regs = tasks.general_regs(&owner).to_arch();
                        let nr = Arm64::syscall_nr(&regs);
                        let args = SyscallArgs {
                            args: Arm64::syscall_args(&regs),
                        };
                        let orig_arg0 = regs.pt.x[0];
                        let post_svc_pc = regs.pt.pc;
                        let bypass_seccomp = {
                            let rec = tasks.restart_record(&owner);
                            restart_record_matches(rec, nr, post_svc_pc) && rec.bypass_seccomp()
                        };
                        hooks.on_syscall_enter(nr, &args, &regs, bypass_seccomp);
                        (nr, args, orig_arg0, post_svc_pc, bypass_seccomp)
                    }
                    ArchKind::X86_64 => {
                        // On x86-64, `Platform::run` returning `Exit::Syscall` guarantees
                        // `orig_rax` already holds the syscall number (stored in `orig_x0`).
                        let x86_regs = load_x86_64_general_regs(tasks, &owner);
                        let nr = X86_64::syscall_nr(&x86_regs);
                        let args = SyscallArgs {
                            args: X86_64::syscall_args(&x86_regs),
                        };
                        let orig_arg0 = x86_regs.rdi;
                        let post_svc_pc = x86_regs.rip;
                        let bypass_seccomp = {
                            let rec = tasks.restart_record(&owner);
                            restart_record_matches(rec, nr, post_svc_pc) && rec.bypass_seccomp()
                        };
                        let compat_regs = tasks.general_regs(&owner).to_arch();
                        hooks.on_syscall_enter(nr, &args, &compat_regs, bypass_seccomp);
                        hooks.on_x86_64_syscall_enter(nr, &args, &x86_regs, bypass_seccomp);
                        (nr, args, orig_arg0, post_svc_pc, bypass_seccomp)
                    }
                };
                let _ = bypass_seccomp;

                // Move the task's table-backed deferred list into the syscall context so
                // both pre-existing and newly queued deferred work drains on syscall exit.
                let mut deferred = core::mem::replace(
                    &mut tasks.private_state_mut(&mut owner).deferred,
                    DeferredList::new(),
                );

                // Capture live vCPU FP/SIMD/XSAVE state into `TaskTables` before
                // `fork`/`vfork`/`clone`/`clone3` copies parent state to the child.
                if is_spawn_syscall(guest_arch, nr) {
                    sync_fp_from_platform(platform, vcpu, tasks, &mut owner)?;
                }

                let nr_usize = usize::try_from(nr).unwrap_or(usize::MAX);
                let (outcome, fp_restored, fp_xstate, did_exec) = {
                    let mut ctx = SyscallCtx {
                        mm,
                        tasks,
                        owner: &mut owner,
                        thread_group,
                        address_space,
                        thread,
                        deferred: &mut deferred,
                        syscall_nr: nr,
                        orig_arg0,
                        fp_restored: false,
                        fp_xstate: None,
                        vfs: services.vfs,
                        fd_table: fd_table.as_ref(),
                        fs_ctx: services.fs_ctx,
                        net: services.net,
                        kernel: services.kernel,
                    };
                    let outcome = match guest_arch {
                        ArchKind::Arm64 => dispatch_syscall_arm64(nr_usize, &mut ctx, &args),
                        ArchKind::X86_64 => dispatch_syscall_x86_64(nr_usize, &mut ctx, &args),
                    };
                    let did_exec = ctx.address_space != address_space;
                    if did_exec {
                        address_space = ctx.address_space;
                        if let Ok(s) = mm.platform_space(address_space) {
                            space = s;
                        }
                    }
                    (outcome, ctx.fp_restored, ctx.fp_xstate, did_exec)
                };
                if did_exec {
                    fd_table = services
                        .kernel
                        .and_then(|k| k.task_fd_table(owner.handle()));
                }

                hooks.on_syscall_exit(nr, outcome);

                // Always drain deferred work on syscall exit with zero locks held.
                drain_deferred_list_with_hooks(tasks, &mut deferred, thread, hooks, &mut stats);
                drain_task_deferred_with_hooks(tasks, &mut owner, thread, hooks, &mut stats);

                match outcome {
                    SyscallOutcome::Return(val) => {
                        let rec = tasks.restart_record_mut(&mut owner);
                        if restart_record_matches(rec, nr, post_svc_pc) {
                            rec.clear();
                        }
                        set_syscall_return(guest_arch, tasks, &mut owner, val);
                    }
                    SyscallOutcome::Error(errno) => {
                        let rec = tasks.restart_record_mut(&mut owner);
                        if restart_record_matches(rec, nr, post_svc_pc) {
                            rec.clear();
                        }
                        set_syscall_return(guest_arch, tasks, &mut owner, errno.to_syscall_ret());
                    }
                    SyscallOutcome::NoWriteReturn => {
                        // Intentionally preserve restored `x0`/`rax` (`rt_sigreturn`) and keep
                        // any outer interrupted syscall's `RestartRecord` intact. Only push
                        // `TaskFpState` onto the live vCPU when `rt_sigreturn` actually
                        // parsed and restored FP state (a faulting `rt_sigreturn` leaves live
                        // vCPU FP untouched for any `SA_ONSTACK` `SIGSEGV` handler!).
                        if fp_restored {
                            sync_fp_to_platform(
                                platform,
                                vcpu,
                                tasks,
                                &owner,
                                fp_xstate.as_deref(),
                            )?;
                        }
                        if did_exec
                            && let Some(stop_sig) = tasks.ptrace_prepare_exec_stop(thread_group)
                        {
                            owner = wait_while_stopped(
                                platform,
                                vcpu,
                                tasks,
                                owner,
                                thread_group,
                                thread,
                                &mut stats,
                                stop_sig,
                                services.kernel,
                                true,
                            )?;
                        }
                    }
                    SyscallOutcome::ExitTask(code) => {
                        let _ = sync_fp_from_platform(platform, vcpu, tasks, &mut owner);
                        thread.quiesce();
                        return Ok(RunLoopOutcome {
                            exit: TaskExit::Exited(code),
                            owner,
                            stats,
                        });
                    }
                    SyscallOutcome::ExitGroup(code) => {
                        let _ = sync_fp_from_platform(platform, vcpu, tasks, &mut owner);
                        thread.quiesce();
                        return Ok(RunLoopOutcome {
                            exit: TaskExit::GroupExited(code),
                            owner,
                            stats,
                        });
                    }
                    SyscallOutcome::Restart(RestartKind::StopTheWorld) => {
                        arm_syscall_restart_for_arch(
                            guest_arch,
                            tasks,
                            &mut owner,
                            RestartKind::StopTheWorld,
                        );
                        let xstate = fetch_fp_from_platform(platform, vcpu, tasks, &mut owner)?;
                        let (returned_owner, parked) = tasks.park_if_stop_requested(owner, thread);
                        owner = returned_owner;
                        if parked {
                            stats.stop_parks += 1;
                            sync_fp_to_platform(platform, vcpu, tasks, &owner, xstate.as_deref())?;
                        }
                    }
                    SyscallOutcome::Restart(_) if is_zapped(&services, &owner, thread_group) => {
                        let _ = sync_fp_from_platform(platform, vcpu, tasks, &mut owner);
                        return Ok(RunLoopOutcome {
                            exit: TaskExit::Exited(0),
                            owner,
                            stats,
                        });
                    }
                    SyscallOutcome::Restart(kind) => {
                        // Slow interrupted-blocking-syscall path: always capture live vCPU
                        // FP/SIMD state before `deliver_pending_signals` so a concurrently
                        // arriving signal never builds a sigframe from stale `TaskFpState`.
                        let xstate = fetch_fp_from_platform(platform, vcpu, tasks, &mut owner)?;
                        let me = owner.handle();
                        let zapped = || {
                            services
                                .kernel
                                .is_some_and(|k| k.is_zapped(me, thread_group))
                        };
                        match deliver_pending_signals_sparing(
                            mm,
                            tasks,
                            &mut owner,
                            thread_group,
                            address_space,
                            thread,
                            Some(kind),
                            &zapped,
                            xstate.as_deref(),
                        ) {
                            SignalDeliveryResult::None if zapped() => {
                                return Ok(RunLoopOutcome {
                                    exit: TaskExit::Exited(0),
                                    owner,
                                    stats,
                                });
                            }
                            SignalDeliveryResult::None => {}
                            SignalDeliveryResult::DeliveredHandler { signo, layout } => {
                                stats.signals_delivered += 1;
                                sync_fp_to_platform(platform, vcpu, tasks, &owner, None)?;
                                notify_signal_delivered_hooks(
                                    hooks, guest_arch, tasks, &owner, signo, &layout,
                                );
                            }
                            SignalDeliveryResult::Terminated { signo, core_dump } => {
                                thread.quiesce();
                                return Ok(RunLoopOutcome {
                                    exit: TaskExit::Signaled { signo, core_dump },
                                    owner,
                                    stats,
                                });
                            }
                            SignalDeliveryResult::Stopped { signo } => {
                                owner = wait_while_stopped(
                                    platform,
                                    vcpu,
                                    tasks,
                                    owner,
                                    thread_group,
                                    thread,
                                    &mut stats,
                                    signo,
                                    services.kernel,
                                    false,
                                )?;
                            }
                        }
                    }
                }

                thread.quiesce();
            }

            Exit::Fault { addr, access } => {
                stats.faults += 1;
                match mm.handle_fault(address_space, addr, access) {
                    Ok(_) => {
                        imprecise_accerr_retry = None;
                    }
                    Err(err) => {
                        let is_imprecise_accerr = access.is_imprecise()
                            && matches!(err, FaultError::SigSegv { code, .. } if code == SEGV_ACCERR);
                        let pc = tasks.general_regs(&owner).pc;
                        let page_va = addr & page_mask;
                        if is_imprecise_accerr && imprecise_accerr_retry != Some((pc, page_va)) {
                            imprecise_accerr_retry = Some((pc, page_va));
                        } else {
                            imprecise_accerr_retry = None;
                            if let Some(siginfo) = err.to_siginfo() {
                                // If a synchronous fault occurs while attempting to re-execute a
                                // rewound `StopTheWorld` syscall instruction, clear the STW
                                // restart record so the fault signal is delivered immediately.
                                if tasks.restart_record(&owner).kind()
                                    == rvisor_kernel_task::RestartKind::StopTheWorld
                                {
                                    tasks.restart_record_mut(&mut owner).clear();
                                }
                                let _ = tasks.force_task_signal(
                                    &mut owner,
                                    siginfo.signo,
                                    siginfo,
                                    thread,
                                );
                            } else {
                                return Err(RunLoopError::Fault(err));
                            }
                        }
                    }
                }
                drain_task_deferred_with_hooks(tasks, &mut owner, thread, hooks, &mut stats);
                thread.quiesce();
            }

            Exit::Signal(siginfo) => {
                imprecise_accerr_retry = None;
                stats.traps += 1;
                if tasks.restart_record(&owner).kind()
                    == rvisor_kernel_task::RestartKind::StopTheWorld
                {
                    tasks.restart_record_mut(&mut owner).clear();
                }
                let abi_info = SigInfo::fault(siginfo.signo, siginfo.code, siginfo.addr);
                let _ = tasks.force_task_signal(&mut owner, siginfo.signo, abi_info, thread);
                drain_task_deferred_with_hooks(tasks, &mut owner, thread, hooks, &mut stats);
                thread.quiesce();
            }

            Exit::Kicked => {
                stats.kicks += 1;
                drain_task_deferred_with_hooks(tasks, &mut owner, thread, hooks, &mut stats);
                thread.quiesce();
            }
        }
    }
}

/// A sibling's `execve` killed this thread (its wakeup is a task-directed `SIGKILL`
/// that must not be delivered: that would take the whole group down).
#[inline]
fn is_zapped(
    services: &RunLoopServices<'_>,
    owner: &PrivateOwner<Task>,
    thread_group: Handle<ThreadGroup>,
) -> bool {
    services
        .kernel
        .is_some_and(|k| k.is_zapped(owner.handle(), thread_group))
}

fn drain_deferred_list_with_hooks<H: RunLoopHooks>(
    tasks: &TaskTables,
    deferred: &mut DeferredList,
    thread: &RegisteredThread,
    hooks: &mut H,
    stats: &mut RunLoopStats,
) {
    if deferred.is_empty() {
        return;
    }
    debug_assert_eq!(
        held_lock_count(),
        0,
        "deferred list must only be drained with zero kernel locks held"
    );
    let n = tasks.drain_deferred_list(deferred, thread, |action| {
        hooks.on_deferred_action(action);
    });
    stats.deferred_drained += n as u64;
}

fn drain_task_deferred_with_hooks<H: RunLoopHooks>(
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
    thread: &RegisteredThread,
    hooks: &mut H,
    stats: &mut RunLoopStats,
) {
    if tasks.private_state(owner).deferred.is_empty() {
        return;
    }
    debug_assert_eq!(
        held_lock_count(),
        0,
        "task deferred list must only be drained with zero kernel locks held"
    );
    let n = tasks.drain_task_deferred(owner, thread, |action| {
        hooks.on_deferred_action(action);
    });
    stats.deferred_drained += n as u64;
}
