//! Arm64 guest signal delivery, `rt_sigreturn` context restoration, and
//! syscall restart machinery shared by signals and stop-the-world pauses.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    SA_NODEFER, SA_RESTART, SEGV_MAPERR, SI_KERNEL, SIGSEGV, SS_DISABLE, SS_ONSTACK, SigInfo,
    SigSet, SignalStack,
};
use rvisor_kernel_arch::SignalFrameLayout;
use rvisor_kernel_arch::arm64::{
    FpState, RT_SIGFRAME_SIZE, SYSCALL_INSN_LEN, build_rt_sigframe_into, parse_rt_sigframe_at,
    validate_frame_addr,
};
use rvisor_kernel_core::kind::{AddressSpace, Task, ThreadGroup};
use rvisor_kernel_mm::MmError;
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::{
    DefaultSignalAction, RESTART_FLAG_ACTIVE, RestartRecord, SignalDisposition, TaskTables,
};

use crate::{GuestMm, RestartKind, SyscallCtx, SyscallOutcome, TaskExit};

/// High-bit tag in `TaskTables::initiate_group_exit`'s `i32` status distinguishing
/// fatal-signal group termination from normal `exit_group(0..=255)`.
const GROUP_EXIT_SIGNAL_FLAG: i32 = 1 << 16;
const GROUP_EXIT_COREDUMP_FLAG: i32 = 1 << 17;

/// Encode a fatal-signal termination into `TaskTables::initiate_group_exit`'s
/// `i32` status without colliding with normal `exit_group(0..=255)`.
#[inline]
pub(crate) const fn encode_signal_exit_status(signo: i32, core_dump: bool) -> i32 {
    let mut raw = GROUP_EXIT_SIGNAL_FLAG | (signo & 0xFF);
    if core_dump {
        raw |= GROUP_EXIT_COREDUMP_FLAG;
    }
    raw
}

/// Decode a stored `TaskTables::thread_group_exit_status` value back into [`TaskExit`].
#[inline]
pub(crate) const fn decode_group_exit_status(raw: i32) -> TaskExit {
    if (raw & GROUP_EXIT_SIGNAL_FLAG) != 0 {
        TaskExit::Signaled {
            signo: raw & 0xFF,
            core_dump: (raw & GROUP_EXIT_COREDUMP_FLAG) != 0,
        }
    } else {
        TaskExit::GroupExited(raw & 0xFF)
    }
}

/// Returns `true` if `rec` is active and matches both the syscall number and
/// the expected post-`svc` PC stored in `rec.pinned_aux`.
///
/// Matching `(syscall_nr, post_svc_pc)` guarantees that a signal handler (or a
/// `siglongjmp` target) invoking the same syscall from a different call site
/// never inherits a spurious `bypass_seccomp` flag, never reuses an outer
/// deadline, and never clobbers the outer `RestartRecord`.
#[inline]
pub(crate) const fn restart_record_matches(
    rec: &RestartRecord,
    syscall_nr: u64,
    post_svc_pc: u64,
) -> bool {
    rec.is_active() && rec.syscall_nr == syscall_nr && rec.pinned_aux == post_svc_pc
}

enum RestartCommit {
    Arm {
        kind: RestartKind,
        syscall_nr: u64,
        post_svc_pc: u64,
    },
    Clear,
}

/// Result of attempting to deliver pending signals (and resolve any pending
/// syscall restart) before returning to guest execution.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SignalDeliveryResult {
    /// No signal frame was pushed and the task did not terminate or stop.
    None,
    /// A caught user signal handler frame was pushed onto the guest stack and
    /// guest registers/mask were updated to enter the handler.
    DeliveredHandler {
        signo: i32,
        layout: SignalFrameLayout,
    },
    /// A fatal default-action signal terminated the thread group.
    Terminated { signo: i32, core_dump: bool },
    /// A job-control stop signal stopped the task (`SIGSTOP`/`SIGTSTP`/`SIGTTIN`/`SIGTTOU`).
    Stopped { signo: i32 },
}

/// Dequeue deliverable signals, apply syscall restart semantics when
/// `pending_restart` is `Some`, build and copy out arm64 `rt_sigframe`s
/// (setting `x30` to `action.restorer` when `SA_RESTORER` is set or
/// `ARM64_LAYOUT.sigreturn_trampoline_addr` otherwise), and update the task's
/// registers and blocked signal mask.
///
/// Fast path: performs a single lock-free `has_deliverable_signal` check when
/// no syscall restart is pending.
#[allow(clippy::too_many_arguments)]
pub fn deliver_pending_signals(
    mm: &dyn GuestMm,
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
    thread_group: Handle<ThreadGroup>,
    address_space: Handle<AddressSpace>,
    thread: &RegisteredThread,
    pending_restart: Option<RestartKind>,
) -> SignalDeliveryResult {
    // Fast lock-free exit when no restart and no deliverable signal are pending.
    if pending_restart.is_none() && !tasks.has_deliverable_signal(owner, thread) {
        if tasks.private_state(owner).has_saved_sigmask != 0 {
            let _ = tasks.restore_saved_sigmask(owner);
        }
        return SignalDeliveryResult::None;
    }

    // Transparent stop-the-world unwind: rewind pc by 4, restore orig_x0, keep
    // RestartRecord armed with bypass_seccomp (and any armed deadline/saved_sigmask),
    // and let the caller park immediately at a safe point without exposing a signal.
    if pending_restart == Some(RestartKind::StopTheWorld) {
        arm_syscall_restart(tasks, owner, RestartKind::StopTheWorld);
        return SignalDeliveryResult::None;
    }

    let mut restart = pending_restart;

    loop {
        let Some(sig) = tasks.dequeue_deliverable_signal(owner, thread) else {
            if let Some(kind) = restart {
                // No user handler (or fatal/stop action) intervened: restart syscall seamlessly.
                arm_syscall_restart(tasks, owner, kind);
            } else if tasks.private_state(owner).has_saved_sigmask != 0 {
                // Normal return without signal handler: restore temporarily swapped sigmask.
                let _ = tasks.restore_saved_sigmask(owner);
            }
            return SignalDeliveryResult::None;
        };

        match sig.disposition {
            SignalDisposition::Default(DefaultSignalAction::Ignore)
            | SignalDisposition::Default(DefaultSignalAction::Continue) => {
                continue;
            }
            SignalDisposition::Default(DefaultSignalAction::Terminate) => {
                tasks.restart_record_mut(owner).clear();
                tasks
                    .initiate_group_exit(thread_group, encode_signal_exit_status(sig.signo, false));
                return SignalDeliveryResult::Terminated {
                    signo: sig.signo,
                    core_dump: false,
                };
            }
            SignalDisposition::Default(DefaultSignalAction::CoreDump) => {
                tasks.restart_record_mut(owner).clear();
                tasks.initiate_group_exit(thread_group, encode_signal_exit_status(sig.signo, true));
                return SignalDeliveryResult::Terminated {
                    signo: sig.signo,
                    core_dump: true,
                };
            }
            SignalDisposition::Default(DefaultSignalAction::Stop) => {
                if let Some(kind) = restart.take() {
                    arm_syscall_restart(tasks, owner, kind);
                }
                return SignalDeliveryResult::Stopped { signo: sig.signo };
            }
            SignalDisposition::Caught => {
                // Compute any syscall restart / -EINTR adjustment on a local copy of
                // `interrupted` regs WITHOUT mutating `owner` yet, so a stack-overflow
                // `copy_out` failure never leaves `owner` half-mutated for a forced
                // `SA_ONSTACK` `SIGSEGV` handler.
                let (mut interrupted, interrupted_fp) = tasks.load_regs(owner);
                let restart_commit = if let Some(kind) = restart {
                    let should_restart = match kind {
                        RestartKind::NoIntr | RestartKind::StopTheWorld => true,
                        RestartKind::Sys => (sig.action.flags & SA_RESTART) != 0,
                        RestartKind::NoHand | RestartKind::RestartBlock => false,
                    };
                    if should_restart {
                        let syscall_nr = interrupted.pt.x[8];
                        let post_svc_pc = interrupted.pt.pc;
                        interrupted.pt.pc = interrupted.pt.pc.wrapping_sub(SYSCALL_INSN_LEN);
                        interrupted.pt.x[0] = interrupted.orig_x0;
                        Some(RestartCommit::Arm {
                            kind,
                            syscall_nr,
                            post_svc_pc,
                        })
                    } else {
                        interrupted.pt.x[0] = Errno::EINTR.to_syscall_ret();
                        Some(RestartCommit::Clear)
                    }
                } else {
                    None
                };

                // Determine the signal mask saved into `ucontext.uc_sigmask`:
                // if `rt_sigsuspend`/`ppoll` installed a temporary mask, save the
                // original `saved_sigmask` so `rt_sigreturn` restores it automatically.
                let (old_mask_for_frame, had_saved_sigmask) = {
                    let st = tasks.private_state(owner);
                    if st.has_saved_sigmask != 0 {
                        (SigSet(st.saved_sigmask).without_uncatchable(), true)
                    } else {
                        (st.blocked_sigset(), false)
                    }
                };

                // Align `SS_ONSTACK` boundary with `rvisor-kernel-arch` (`select_sigframe_addr`):
                // inclusive of `altstack.sp + altstack.size` (checked_add).
                let mut altstack = tasks.private_state(owner).signal_stack();
                let cur_sp = interrupted.pt.sp;
                let on_sig_stack = (altstack.flags & SS_DISABLE) == 0
                    && altstack.size > 0
                    && altstack
                        .sp
                        .checked_add(altstack.size)
                        .is_some_and(|end| cur_sp >= altstack.sp && cur_sp <= end);
                if on_sig_stack {
                    altstack.flags |= SS_ONSTACK;
                }

                let mut frame_buf = [0u8; RT_SIGFRAME_SIZE];
                let (layout, handler_regs) = match build_rt_sigframe_into(
                    &interrupted,
                    &interrupted_fp,
                    &sig.info,
                    &sig.action,
                    old_mask_for_frame,
                    altstack,
                    &mut frame_buf,
                ) {
                    Ok(res) => res,
                    Err(_) => {
                        if sig.signo == SIGSEGV {
                            tasks.restart_record_mut(owner).clear();
                            tasks.initiate_group_exit(
                                thread_group,
                                encode_signal_exit_status(SIGSEGV, true),
                            );
                            return SignalDeliveryResult::Terminated {
                                signo: SIGSEGV,
                                core_dump: true,
                            };
                        }
                        let _ = tasks.force_task_signal(
                            owner,
                            SIGSEGV,
                            SigInfo::fault(SIGSEGV, SEGV_MAPERR, cur_sp),
                            thread,
                        );
                        continue;
                    }
                };

                // Copy serialized `rt_sigframe` onto the guest stack strictly via
                // `rvisor-kernel-mm` so CoW sharing is broken and R2 dirty bits are marked.
                if let Err(err) = mm.copy_out(address_space, layout.frame_addr, &frame_buf) {
                    if sig.signo == SIGSEGV {
                        tasks.restart_record_mut(owner).clear();
                        tasks.initiate_group_exit(
                            thread_group,
                            encode_signal_exit_status(SIGSEGV, true),
                        );
                        return SignalDeliveryResult::Terminated {
                            signo: SIGSEGV,
                            core_dump: true,
                        };
                    }
                    let fault_addr = match err {
                        MmError::Fault { addr, .. } => addr,
                        _ => layout.frame_addr,
                    };
                    let _ = tasks.force_task_signal(
                        owner,
                        SIGSEGV,
                        SigInfo::fault(SIGSEGV, SEGV_MAPERR, fault_addr),
                        thread,
                    );
                    continue;
                }

                // `copy_out` succeeded: atomically commit `RestartRecord`, handler entry
                // registers (with clean default FP state), and updated blocked mask.
                let _ = restart.take();
                match restart_commit {
                    Some(RestartCommit::Arm {
                        kind,
                        syscall_nr,
                        post_svc_pc,
                    }) => {
                        let rec = tasks.restart_record_mut(owner);
                        rec.syscall_nr = syscall_nr;
                        rec.pinned_aux = post_svc_pc;
                        rec.flags |= RESTART_FLAG_ACTIVE;
                        rec.restart_kind = kind.to_task_kind().to_u32();
                        rec.set_bypass_seccomp(true);
                    }
                    Some(RestartCommit::Clear) => {
                        tasks.restart_record_mut(owner).clear();
                    }
                    None => {}
                }

                tasks.store_regs(owner, handler_regs, FpState::default());
                let cur_blocked = tasks.blocked_mask(owner);
                let mut handler_mask = cur_blocked.union(sig.action.mask);
                if (sig.action.flags & SA_NODEFER) == 0 {
                    handler_mask = handler_mask.union(SigSet::of(sig.signo));
                }
                tasks.set_blocked_mask(owner, handler_mask);

                if had_saved_sigmask {
                    let st = tasks.private_state_mut(owner);
                    st.has_saved_sigmask = 0;
                    st.saved_sigmask = 0;
                }

                return SignalDeliveryResult::DeliveredHandler {
                    signo: sig.signo,
                    layout,
                };
            }
        }
    }
}

/// Rewind `pc` by one arm64 `svc #0` instruction (`4` bytes), restore `x0` from
/// `orig_x0`, and populate `RestartRecord` with the syscall number (`x[8]`),
/// expected post-`svc` PC (`pinned_aux`), active flag, restart kind, and
/// seccomp bypass.
#[inline]
pub fn arm_syscall_restart(tasks: &TaskTables, owner: &mut PrivateOwner<Task>, kind: RestartKind) {
    let (syscall_nr, post_svc_pc) = {
        let g = tasks.general_regs_mut(owner);
        let nr = g.x[8];
        let post_pc = g.pc;
        g.prepare_syscall_restart();
        (nr, post_pc)
    };
    let rec = tasks.restart_record_mut(owner);
    rec.syscall_nr = syscall_nr;
    rec.pinned_aux = post_svc_pc;
    rec.flags |= RESTART_FLAG_ACTIVE;
    rec.restart_kind = kind.to_task_kind().to_u32();
    rec.set_bypass_seccomp(true);
}

/// Handle Linux arm64 `rt_sigreturn(2)` (syscall 139):
///
/// 1. Validates 16-byte stack pointer alignment and reads `RT_SIGFRAME_SIZE`
///    (4688 bytes) from guest `sp` via `rvisor-kernel-mm`.
/// 2. Parses and validates `ucontext_t`, `PSTATE` forbidden bits, and the
///    `fpsimd_context` extension record via `rvisor-kernel-arch`.
/// 3. Restores full `TaskGeneralRegs` (including `x0`, `pc`, `sp`, `pstate`),
///    separate `TaskFpState`, and the blocked signal mask (stripping
///    `SIGKILL`/`SIGSTOP`), preserving `tpidr_el0`.
/// 4. On any copy fault or corrupt frame/PSTATE, forces `SIGSEGV` without
///    mutating guest registers.
/// 5. Always returns [`SyscallOutcome::NoWriteReturn`] so the restored `x0` is
///    never overwritten by a synthetic syscall return value.
pub fn handle_rt_sigreturn(ctx: &mut SyscallCtx<'_>) -> SyscallOutcome {
    let (sp, tpidr_el0) = {
        let g = ctx.tasks.general_regs(ctx.owner);
        (g.sp, g.tpidr_el0)
    };

    if validate_frame_addr(sp).is_err() {
        let _ = ctx.tasks.force_task_signal(
            ctx.owner,
            SIGSEGV,
            SigInfo::fault(SIGSEGV, SI_KERNEL, sp),
            ctx.thread,
        );
        return SyscallOutcome::NoWriteReturn;
    }

    let mut frame = [0u8; RT_SIGFRAME_SIZE];
    if let Err(err) = ctx.mm.copy_in(ctx.address_space, sp, &mut frame) {
        let fault_addr = match err {
            MmError::Fault { addr, .. } => addr,
            _ => sp,
        };
        let _ = ctx.tasks.force_task_signal(
            ctx.owner,
            SIGSEGV,
            SigInfo::fault(SIGSEGV, SEGV_MAPERR, fault_addr),
            ctx.thread,
        );
        return SyscallOutcome::NoWriteReturn;
    }

    let restored = match parse_rt_sigframe_at(sp, &frame, tpidr_el0) {
        Ok(state) => state,
        Err(_) => {
            let _ = ctx.tasks.force_task_signal(
                ctx.owner,
                SIGSEGV,
                SigInfo::fault(SIGSEGV, SI_KERNEL, sp),
                ctx.thread,
            );
            return SyscallOutcome::NoWriteReturn;
        }
    };

    ctx.tasks.store_regs(ctx.owner, restored.regs, restored.fp);
    ctx.fp_restored = true;
    ctx.tasks.set_blocked_mask(ctx.owner, restored.sigmask);

    // Best-effort altstack restoration (masking runtime-only SS_ONSTACK flag).
    let restored_ss = SignalStack {
        flags: restored.altstack.flags & !SS_ONSTACK,
        ..restored.altstack
    };
    let _ = ctx
        .tasks
        .sigaltstack(ctx.owner, Some(restored_ss), restored.regs.pt.sp);

    SyscallOutcome::NoWriteReturn
}
