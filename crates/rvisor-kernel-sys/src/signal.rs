//! Multi-architecture (`arm64` and `x86_64`) guest signal delivery,
//! `rt_sigreturn` context restoration, and syscall restart machinery shared
//! by signals and stop-the-world pauses.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    SA_NODEFER, SA_ONSTACK, SA_RESTART, SEGV_MAPERR, SI_KERNEL, SIGKILL, SIGSEGV, SS_DISABLE,
    SS_ONSTACK, SigInfo, SigSet, SignalStack,
};
use rvisor_kernel_arch::arm64::{
    FpState as Arm64FpState, RT_SIGFRAME_SIZE as ARM64_RT_SIGFRAME_SIZE,
    SYSCALL_INSN_LEN as ARM64_SYSCALL_INSN_LEN, build_rt_sigframe_into as build_arm64_sigframe,
    parse_rt_sigframe_at as parse_arm64_sigframe, validate_frame_addr as validate_arm64_frame_addr,
};
use rvisor_kernel_arch::x86_64::{
    FP_SW_FRAME_OFFSET, FP_XSTATE_MAGIC1, FP_XSTATE_MAGIC2_SIZE, FpState as X86_64FpState,
    FpxSwBytes, SYSCALL_INSN_LEN as X86_64_SYSCALL_INSN_LEN, UContext as X86_64UContext,
    XSTATE_MIN_SIZE, build_rt_sigframe as build_x86_64_sigframe,
    build_rt_sigframe_xsave as build_x86_64_sigframe_xsave,
    is_guest_user_addr as is_x86_64_guest_user_addr,
    parse_rt_sigframe_split as parse_x86_64_sigframe_split, xsave_image_from_sigframe,
};
use rvisor_kernel_arch::{ArchKind, SignalFrameLayout};
use rvisor_kernel_core::kind::{AddressSpace, Task, ThreadGroup};
use rvisor_kernel_mm::MmError;
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::{
    DefaultSignalAction, RESTART_FLAG_ACTIVE, RestartRecord, SignalDisposition, TaskTables,
    group_exit_wstatus, wcoredump, wexitstatus, wifsignaled, wtermsig,
};

use crate::arch_regs::{load_x86_64_general_regs, load_x86_64_regs, store_x86_64_regs};
use crate::{GuestMm, RestartKind, SyscallCtx, SyscallOutcome, TaskExit};

/// Upper bound on guest-claimed x86-64 `FpxSwBytes::extended_size` copied in
/// during `rt_sigreturn` to prevent DoS allocations from a hostile sigframe.
const MAX_X86_64_FPSTATE_SIZE: usize = 16 * 1024;

pub(crate) use rvisor_kernel_task::group_exit_signaled as encode_signal_exit_status;

/// The [`TaskExit`] a dead group's Linux `wstatus` stands for.
#[inline]
pub(crate) const fn decode_wait_status(wstatus: i32) -> TaskExit {
    if wifsignaled(wstatus) {
        TaskExit::Signaled {
            signo: wtermsig(wstatus),
            core_dump: wcoredump(wstatus),
        }
    } else {
        TaskExit::GroupExited(wexitstatus(wstatus))
    }
}

/// Decode a stored `TaskTables::thread_group_exit_status` value back into [`TaskExit`].
#[inline]
pub(crate) const fn decode_group_exit_status(raw: i32) -> TaskExit {
    decode_wait_status(group_exit_wstatus(raw))
}

/// Returns `true` if `rec` is active and matches both the syscall number and
/// the expected post-syscall PC stored in `rec.pinned_aux`.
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
/// `pending_restart` is `Some`, build and copy out architecture-native
/// `rt_sigframe`s (`arm64` or `x86_64`, routing handlers without `SA_RESTORER`
/// through the fixed Rule H2 trampoline page), and update the task's registers
/// and blocked signal mask.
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
    deliver_pending_signals_sparing(
        mm,
        tasks,
        owner,
        thread_group,
        address_space,
        thread,
        pending_restart,
        &|| false,
        None,
    )
}

/// [`deliver_pending_signals`], except that a dequeued `SIGKILL` for which
/// `spare_kill()` is true is consumed without killing the group (the wake-up
/// `SIGKILL` of a thread killed by a sibling's `execve`).
///
/// `x86_64_xstate` is the task's whole XSAVE image when the platform carries one
/// (`TaskFpState` holds only its FXSAVE part); the frame of a caught signal then saves it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn deliver_pending_signals_sparing(
    mm: &dyn GuestMm,
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
    thread_group: Handle<ThreadGroup>,
    address_space: Handle<AddressSpace>,
    thread: &RegisteredThread,
    pending_restart: Option<RestartKind>,
    spare_kill: &dyn Fn() -> bool,
    x86_64_xstate: Option<&[u8]>,
) -> SignalDeliveryResult {
    let arch = mm.arch();

    // Fast lock-free exit when no restart and no deliverable signal are pending.
    if pending_restart.is_none() && !tasks.has_deliverable_signal(owner, thread) {
        if tasks.private_state(owner).has_saved_sigmask != 0 {
            let _ = tasks.restore_saved_sigmask(owner);
        }
        return SignalDeliveryResult::None;
    }

    // Transparent stop-the-world unwind: rewind PC/RIP by one syscall instruction
    // (4 bytes on arm64, 2 bytes on x86-64), restore orig_x0/orig_rax, keep
    // RestartRecord armed with bypass_seccomp (and any armed deadline/saved_sigmask),
    // and let the caller park immediately at a safe point without exposing a signal.
    if pending_restart == Some(RestartKind::StopTheWorld) {
        arm_syscall_restart_for_arch(arch, tasks, owner, RestartKind::StopTheWorld);
        return SignalDeliveryResult::None;
    }

    let mut restart = pending_restart;

    loop {
        let Some(sig) = tasks.dequeue_deliverable_signal(owner, thread) else {
            if let Some(kind) = restart {
                // No user handler (or fatal/stop action) intervened: restart syscall seamlessly.
                arm_syscall_restart_for_arch(arch, tasks, owner, kind);
            } else if tasks.private_state(owner).has_saved_sigmask != 0 {
                // Normal return without signal handler: restore temporarily swapped sigmask.
                let _ = tasks.restore_saved_sigmask(owner);
            }
            return SignalDeliveryResult::None;
        };

        if let Some(done) = deliver_resolved_signal(
            arch,
            mm,
            tasks,
            owner,
            thread_group,
            address_space,
            thread,
            &sig,
            &mut restart,
            spare_kill,
            x86_64_xstate,
        ) {
            return done;
        }
    }
}

/// Consume and deliver any signal substituted for `owner` by a tracer's
/// `PTRACE_CONT` / `PTRACE_DETACH` (Linux `ptrace_signal()`).
///
/// - If `SIGKILL` is already pending, discards the substitute signal and
///   returns `SignalDeliveryResult::None` so normal delivery handles `SIGKILL`.
/// - If the substitute signal is blocked by `owner`, requeues it onto `owner`'s
///   thread-directed queue with full job-control generation side effects and
///   returns `SignalDeliveryResult::None`.
/// - If unblocked, delivers it directly for its disposition without touching
///   pending queues or job-control generation counters.
#[allow(clippy::too_many_arguments)]
pub fn deliver_ptrace_substitute_signal(
    mm: &dyn GuestMm,
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
    thread_group: Handle<ThreadGroup>,
    address_space: Handle<AddressSpace>,
    thread: &RegisteredThread,
    x86_64_xstate: Option<&[u8]>,
) -> SignalDeliveryResult {
    if tasks.ptrace_resume_sig(owner) == 0 {
        return SignalDeliveryResult::None;
    }
    if tasks.pending_signals(owner, thread).contains(SIGKILL) {
        tasks.clear_ptrace_resume_sig(owner);
        return SignalDeliveryResult::None;
    }
    let Some(sig) = tasks.resolve_ptrace_substitute_signal(owner, thread) else {
        return SignalDeliveryResult::None;
    };
    let mut no_restart = None;
    deliver_resolved_signal(
        mm.arch(),
        mm,
        tasks,
        owner,
        thread_group,
        address_space,
        thread,
        &sig,
        &mut no_restart,
        &|| false,
        x86_64_xstate,
    )
    .unwrap_or(SignalDeliveryResult::None)
}

#[allow(clippy::too_many_arguments)]
fn deliver_resolved_signal(
    arch: ArchKind,
    mm: &dyn GuestMm,
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
    thread_group: Handle<ThreadGroup>,
    address_space: Handle<AddressSpace>,
    thread: &RegisteredThread,
    sig: &rvisor_kernel_task::DeliveredSignal,
    restart: &mut Option<RestartKind>,
    spare_kill: &dyn Fn() -> bool,
    x86_64_xstate: Option<&[u8]>,
) -> Option<SignalDeliveryResult> {
    match sig.disposition {
        SignalDisposition::Default(DefaultSignalAction::Ignore)
        | SignalDisposition::Default(DefaultSignalAction::Continue) => None,
        SignalDisposition::Default(DefaultSignalAction::Terminate) => {
            if sig.signo == SIGKILL && spare_kill() {
                return Some(SignalDeliveryResult::None);
            }
            tasks.restart_record_mut(owner).clear();
            tasks.initiate_group_exit(thread_group, encode_signal_exit_status(sig.signo, false));
            Some(SignalDeliveryResult::Terminated {
                signo: sig.signo,
                core_dump: false,
            })
        }
        SignalDisposition::Default(DefaultSignalAction::CoreDump) => {
            tasks.restart_record_mut(owner).clear();
            tasks.initiate_group_exit(thread_group, encode_signal_exit_status(sig.signo, true));
            Some(SignalDeliveryResult::Terminated {
                signo: sig.signo,
                core_dump: true,
            })
        }
        SignalDisposition::Default(DefaultSignalAction::Stop) => {
            if let Some(kind) = restart.take() {
                arm_syscall_restart_for_arch(arch, tasks, owner, kind);
            }
            Some(SignalDeliveryResult::Stopped { signo: sig.signo })
        }
        SignalDisposition::Caught => match arch {
            ArchKind::Arm64 => deliver_caught_arm64(
                mm,
                tasks,
                owner,
                thread_group,
                address_space,
                thread,
                sig,
                restart,
            ),
            ArchKind::X86_64 => deliver_caught_x86_64(
                mm,
                tasks,
                owner,
                thread_group,
                address_space,
                thread,
                sig,
                restart,
                x86_64_xstate,
            ),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn deliver_caught_arm64(
    mm: &dyn GuestMm,
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
    thread_group: Handle<ThreadGroup>,
    address_space: Handle<AddressSpace>,
    thread: &RegisteredThread,
    sig: &rvisor_kernel_task::DeliveredSignal,
    restart: &mut Option<RestartKind>,
) -> Option<SignalDeliveryResult> {
    // Compute any syscall restart / -EINTR adjustment on a local copy of
    // `interrupted` regs WITHOUT mutating `owner` yet, so a stack-overflow
    // `copy_out` failure never leaves `owner` half-mutated for a forced
    // `SA_ONSTACK` `SIGSEGV` handler.
    let (mut interrupted, interrupted_fp) = tasks.load_regs(owner);
    let restart_commit = if let Some(kind) = *restart {
        let should_restart = match kind {
            RestartKind::NoIntr | RestartKind::StopTheWorld => true,
            RestartKind::Sys => (sig.action.flags & SA_RESTART) != 0,
            RestartKind::NoHand | RestartKind::RestartBlock => false,
        };
        if should_restart {
            let syscall_nr = interrupted.pt.x[8];
            let post_svc_pc = interrupted.pt.pc;
            interrupted.pt.pc = interrupted.pt.pc.wrapping_sub(ARM64_SYSCALL_INSN_LEN);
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

    let (old_mask_for_frame, had_saved_sigmask) = saved_sigmask_for_frame(tasks, owner);

    let mut altstack = tasks.private_state(owner).signal_stack();
    let cur_sp = interrupted.pt.sp;
    if on_sig_stack(altstack, cur_sp) {
        altstack.flags |= SS_ONSTACK;
    }

    let mut frame_buf = [0u8; ARM64_RT_SIGFRAME_SIZE];
    let (layout, handler_regs) = match build_arm64_sigframe(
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
            return handle_sigframe_delivery_failure(
                tasks,
                owner,
                thread_group,
                thread,
                sig.signo,
                cur_sp,
            );
        }
    };

    // Copy serialized `rt_sigframe` onto the guest stack strictly via
    // `rvisor-kernel-mm` so CoW sharing is broken and R2 dirty bits are marked.
    if let Err(err) = mm.copy_out(address_space, layout.frame_addr, &frame_buf) {
        let fault_addr = match err {
            MmError::Fault { addr, .. } => addr,
            _ => layout.frame_addr,
        };
        return handle_sigframe_delivery_failure(
            tasks,
            owner,
            thread_group,
            thread,
            sig.signo,
            fault_addr,
        );
    }

    // `copy_out` succeeded: atomically commit `RestartRecord`, handler entry
    // registers (with clean default FP state), and updated blocked mask.
    let _ = restart.take();
    commit_restart_record(tasks, owner, restart_commit);
    tasks.store_regs(owner, handler_regs, Arm64FpState::default());
    finish_handler_mask_update(tasks, owner, sig, had_saved_sigmask);

    Some(SignalDeliveryResult::DeliveredHandler {
        signo: sig.signo,
        layout,
    })
}

#[allow(clippy::too_many_arguments)]
fn deliver_caught_x86_64(
    mm: &dyn GuestMm,
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
    thread_group: Handle<ThreadGroup>,
    address_space: Handle<AddressSpace>,
    thread: &RegisteredThread,
    sig: &rvisor_kernel_task::DeliveredSignal,
    restart: &mut Option<RestartKind>,
    xstate: Option<&[u8]>,
) -> Option<SignalDeliveryResult> {
    let (mut interrupted, interrupted_fp) = load_x86_64_regs(tasks, owner);
    let restart_commit = if let Some(kind) = *restart {
        let should_restart = match kind {
            RestartKind::NoIntr | RestartKind::StopTheWorld => true,
            RestartKind::Sys => (sig.action.flags & SA_RESTART) != 0,
            RestartKind::NoHand | RestartKind::RestartBlock => false,
        };
        if should_restart {
            let syscall_nr = interrupted.orig_rax;
            let post_svc_pc = interrupted.rip;
            interrupted.prepare_syscall_restart();
            Some(RestartCommit::Arm {
                kind,
                syscall_nr,
                post_svc_pc,
            })
        } else {
            interrupted.rax = Errno::EINTR.to_syscall_ret();
            Some(RestartCommit::Clear)
        }
    } else {
        None
    };

    let (old_mask_for_frame, had_saved_sigmask) = saved_sigmask_for_frame(tasks, owner);

    let mut altstack = tasks.private_state(owner).signal_stack();
    let alt_enabled = (altstack.flags & SS_DISABLE) == 0 && altstack.size > 0;
    let cur_sp = interrupted.rsp;
    let on_alt = on_sig_stack(altstack, cur_sp);
    let switch_to_altstack = (sig.action.flags & SA_ONSTACK) != 0 && alt_enabled && !on_alt;
    if on_alt {
        altstack.flags |= SS_ONSTACK;
    }

    let built = match xstate {
        Some(xstate) => build_x86_64_sigframe_xsave(
            &interrupted,
            xstate,
            mm.fp_layout().feature_mask,
            &sig.action,
            &sig.info,
            old_mask_for_frame,
            altstack,
        ),
        None => build_x86_64_sigframe(
            &interrupted,
            &interrupted_fp,
            &sig.action,
            &sig.info,
            old_mask_for_frame,
            altstack,
        ),
    };
    let built = match built {
        Ok(res) => res,
        Err(err) => {
            let fault_addr = match err {
                rvisor_kernel_arch::SignalFrameError::InvalidAddress(bad) => bad,
                _ => cur_sp,
            };
            return handle_sigframe_delivery_failure(
                tasks,
                owner,
                thread_group,
                thread,
                sig.signo,
                fault_addr,
            );
        }
    };

    // Copy serialized x86-64 `rt_sigframe` (pretcode + ucontext + siginfo +
    // 64B-aligned _xstate FP frame) onto the guest stack via `rvisor-kernel-mm`.
    if let Err(err) = mm.copy_out(address_space, built.frame_sp, &built.bytes) {
        let fault_addr = match err {
            MmError::Fault { addr, .. } => addr,
            _ => built.frame_sp,
        };
        return handle_sigframe_delivery_failure(
            tasks,
            owner,
            thread_group,
            thread,
            sig.signo,
            fault_addr,
        );
    }

    let restorer_addr = u64::from_le_bytes(built.bytes[0..8].try_into().unwrap());
    let layout = SignalFrameLayout {
        frame_addr: built.frame_sp,
        frame_size: built.bytes.len(),
        info_addr: built.siginfo_addr,
        ucontext_addr: built.ucontext_addr,
        restorer_addr,
        on_altstack: on_alt || switch_to_altstack,
    };

    let _ = restart.take();
    commit_restart_record(tasks, owner, restart_commit);
    store_x86_64_regs(tasks, owner, built.handler_regs, built.handler_fp);
    tasks.clear_fp_ext_state(owner);
    finish_handler_mask_update(tasks, owner, sig, had_saved_sigmask);

    Some(SignalDeliveryResult::DeliveredHandler {
        signo: sig.signo,
        layout,
    })
}

#[inline]
/// Linux `on_sig_stack()` for descending stacks: `sp` in `(ss_sp, ss_sp + ss_size]`, the
/// same rule `TaskTables::sigaltstack` applies.
fn on_sig_stack(altstack: SignalStack, sp: u64) -> bool {
    (altstack.flags & SS_DISABLE) == 0
        && altstack.size > 0
        && sp > altstack.sp
        && sp - altstack.sp <= altstack.size
}

#[cfg(test)]
#[test]
fn on_sig_stack_excludes_base_and_includes_top() {
    let ss = SignalStack {
        sp: 0x10_000,
        size: 0x4000,
        ..SignalStack::default()
    };
    assert!(!on_sig_stack(ss, ss.sp));
    assert!(on_sig_stack(ss, ss.sp + 1));
    assert!(on_sig_stack(ss, ss.sp + ss.size));
    assert!(!on_sig_stack(ss, ss.sp + ss.size + 1));
    let disabled = SignalStack {
        flags: SS_DISABLE,
        ..ss
    };
    assert!(!on_sig_stack(disabled, ss.sp + 1));
}

fn saved_sigmask_for_frame(tasks: &TaskTables, owner: &PrivateOwner<Task>) -> (SigSet, bool) {
    let st = tasks.private_state(owner);
    if st.has_saved_sigmask != 0 {
        (SigSet(st.saved_sigmask).without_uncatchable(), true)
    } else {
        (st.blocked_sigset(), false)
    }
}

#[inline]
fn handle_sigframe_delivery_failure(
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
    thread_group: Handle<ThreadGroup>,
    thread: &RegisteredThread,
    signo: i32,
    fault_addr: u64,
) -> Option<SignalDeliveryResult> {
    if signo == SIGSEGV {
        tasks.restart_record_mut(owner).clear();
        tasks.initiate_group_exit(thread_group, encode_signal_exit_status(SIGSEGV, true));
        return Some(SignalDeliveryResult::Terminated {
            signo: SIGSEGV,
            core_dump: true,
        });
    }
    let _ = tasks.force_task_signal(
        owner,
        SIGSEGV,
        SigInfo::fault(SIGSEGV, SEGV_MAPERR, fault_addr),
        thread,
    );
    None
}

#[inline]
fn commit_restart_record(
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
    commit: Option<RestartCommit>,
) {
    match commit {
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
}

#[inline]
fn finish_handler_mask_update(
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
    sig: &rvisor_kernel_task::DeliveredSignal,
    had_saved_sigmask: bool,
) {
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
}

/// Rewind `pc` by one arm64 `svc #0` instruction (`4` bytes), restore `x0` from
/// `orig_x0`, and populate `RestartRecord` with the syscall number (`x[8]`),
/// expected post-`svc` PC (`pinned_aux`), active flag, restart kind, and
/// seccomp bypass.
#[inline]
pub fn arm_syscall_restart(tasks: &TaskTables, owner: &mut PrivateOwner<Task>, kind: RestartKind) {
    arm_syscall_restart_for_arch(ArchKind::Arm64, tasks, owner, kind);
}

/// Architecture-aware syscall restart helper:
/// - `ArchKind::Arm64`: rewinds `pc` by 4 bytes (`svc #0`), restores `x[0] = orig_x0`,
///   and records `syscall_nr = x[8]` and `post_pc = pc`.
/// - `ArchKind::X86_64`: rewinds `rip` by 2 bytes (`syscall`), restores `rax = orig_rax`,
///   and records `syscall_nr = orig_rax` and `post_pc = rip`.
#[inline]
pub fn arm_syscall_restart_for_arch(
    arch: ArchKind,
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
    kind: RestartKind,
) {
    let (syscall_nr, post_svc_pc) = match arch {
        ArchKind::Arm64 => {
            let g = tasks.general_regs_mut(owner);
            let nr = g.x[8];
            let post_pc = g.pc;
            g.prepare_syscall_restart();
            (nr, post_pc)
        }
        ArchKind::X86_64 => {
            let g = tasks.general_regs_mut(owner);
            let nr = g.orig_x0;
            let post_pc = g.pc;
            g.pc = g.pc.wrapping_sub(X86_64_SYSCALL_INSN_LEN);
            g.x[0] = g.orig_x0;
            (nr, post_pc)
        }
    };
    let rec = tasks.restart_record_mut(owner);
    rec.syscall_nr = syscall_nr;
    rec.pinned_aux = post_svc_pc;
    rec.flags |= RESTART_FLAG_ACTIVE;
    rec.restart_kind = kind.to_task_kind().to_u32();
    rec.set_bypass_seccomp(true);
}

/// Handle Linux `rt_sigreturn(2)` (arm64 syscall 139 / x86-64 syscall 15):
///
/// - Dispatches on `ctx.mm.arch()` (`ArchKind::Arm64` vs `ArchKind::X86_64`).
/// - Reads and validates the architecture-native `rt_sigframe`, processor flags,
///   and FP/SIMD (`fpsimd_context` on arm64, FXSAVE/`_xstate` on x86-64) state.
/// - Restores full general registers, separate `TaskFpState` (setting
///   `ctx.fp_restored = true` ONLY on success), blocked signal mask (stripping
///   `SIGKILL`/`SIGSTOP`), and preserves TLS (`tpidr_el0` / `fs_base` & `gs_base`).
/// - On any copy fault or corrupt frame, forces `SIGSEGV` without mutating guest
///   registers or setting `ctx.fp_restored`.
/// - Always returns [`SyscallOutcome::NoWriteReturn`] so the restored `x0`/`rax`
///   is never clobbered.
pub fn handle_rt_sigreturn(ctx: &mut SyscallCtx<'_>) -> SyscallOutcome {
    match ctx.mm.arch() {
        ArchKind::Arm64 => handle_rt_sigreturn_arm64(ctx),
        ArchKind::X86_64 => handle_rt_sigreturn_x86_64(ctx),
    }
}

fn handle_rt_sigreturn_arm64(ctx: &mut SyscallCtx<'_>) -> SyscallOutcome {
    let (sp, tpidr_el0) = {
        let g = ctx.tasks.general_regs(ctx.owner);
        (g.sp, g.tpidr_el0)
    };

    if validate_arm64_frame_addr(sp).is_err() {
        let _ = ctx.tasks.force_task_signal(
            ctx.owner,
            SIGSEGV,
            SigInfo::fault(SIGSEGV, SI_KERNEL, sp),
            ctx.thread,
        );
        return SyscallOutcome::NoWriteReturn;
    }

    let mut frame = [0u8; ARM64_RT_SIGFRAME_SIZE];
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

    let restored = match parse_arm64_sigframe(sp, &frame, tpidr_el0) {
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

fn handle_rt_sigreturn_x86_64(ctx: &mut SyscallCtx<'_>) -> SyscallOutcome {
    let current_regs = load_x86_64_general_regs(ctx.tasks, ctx.owner);
    let ucontext_addr = current_regs.rsp;

    if !is_x86_64_guest_user_addr(ucontext_addr) {
        let _ = ctx.tasks.force_task_signal(
            ctx.owner,
            SIGSEGV,
            SigInfo::fault(SIGSEGV, SI_KERNEL, ucontext_addr),
            ctx.thread,
        );
        return SyscallOutcome::NoWriteReturn;
    }

    let mut uc_bytes = [0u8; X86_64UContext::SIZE];
    if let Err(err) = ctx
        .mm
        .copy_in(ctx.address_space, ucontext_addr, &mut uc_bytes)
    {
        let fault_addr = match err {
            MmError::Fault { addr, .. } => addr,
            _ => ucontext_addr,
        };
        let _ = ctx.tasks.force_task_signal(
            ctx.owner,
            SIGSEGV,
            SigInfo::fault(SIGSEGV, SEGV_MAPERR, fault_addr),
            ctx.thread,
        );
        return SyscallOutcome::NoWriteReturn;
    }

    let uc = X86_64UContext::from_le_bytes(&uc_bytes);
    let fpstate_ptr = uc.uc_mcontext.fpstate;

    let fp_buf: Option<Vec<u8>> = if fpstate_ptr == 0 {
        None
    } else {
        if !is_x86_64_guest_user_addr(fpstate_ptr) || !fpstate_ptr.is_multiple_of(16) {
            let _ = ctx.tasks.force_task_signal(
                ctx.owner,
                SIGSEGV,
                SigInfo::fault(SIGSEGV, SI_KERNEL, fpstate_ptr),
                ctx.thread,
            );
            return SyscallOutcome::NoWriteReturn;
        }

        let mut fx_buf = [0u8; X86_64FpState::FXSAVE_SIZE];
        if let Err(err) = ctx.mm.copy_in(ctx.address_space, fpstate_ptr, &mut fx_buf) {
            let fault_addr = match err {
                MmError::Fault { addr, .. } => addr,
                _ => fpstate_ptr,
            };
            let _ = ctx.tasks.force_task_signal(
                ctx.owner,
                SIGSEGV,
                SigInfo::fault(SIGSEGV, SEGV_MAPERR, fault_addr),
                ctx.thread,
            );
            return SyscallOutcome::NoWriteReturn;
        }

        let sw_arr: &[u8; FpxSwBytes::SIZE] = fx_buf
            [FP_SW_FRAME_OFFSET..X86_64FpState::FXSAVE_SIZE]
            .try_into()
            .unwrap();
        let sw = FpxSwBytes::from_le_bytes(sw_arr);
        if sw.magic1 == FP_XSTATE_MAGIC1 {
            let xstate_size = sw.xstate_size as usize;
            let extended_size = sw.extended_size as usize;
            let expected_ext = xstate_size.checked_add(FP_XSTATE_MAGIC2_SIZE);
            let fp_end_valid = fpstate_ptr
                .checked_add(extended_size as u64)
                .is_some_and(is_x86_64_guest_user_addr);
            if xstate_size < XSTATE_MIN_SIZE
                || expected_ext != Some(extended_size)
                || extended_size > MAX_X86_64_FPSTATE_SIZE
                || !fp_end_valid
            {
                let _ = ctx.tasks.force_task_signal(
                    ctx.owner,
                    SIGSEGV,
                    SigInfo::fault(SIGSEGV, SI_KERNEL, fpstate_ptr),
                    ctx.thread,
                );
                return SyscallOutcome::NoWriteReturn;
            }

            let mut ext = vec![0u8; extended_size];
            ext[..X86_64FpState::FXSAVE_SIZE].copy_from_slice(&fx_buf);
            let tail_addr = fpstate_ptr + X86_64FpState::FXSAVE_SIZE as u64;
            if let Err(err) = ctx.mm.copy_in(
                ctx.address_space,
                tail_addr,
                &mut ext[X86_64FpState::FXSAVE_SIZE..],
            ) {
                let fault_addr = match err {
                    MmError::Fault { addr, .. } => addr,
                    _ => tail_addr,
                };
                let _ = ctx.tasks.force_task_signal(
                    ctx.owner,
                    SIGSEGV,
                    SigInfo::fault(SIGSEGV, SEGV_MAPERR, fault_addr),
                    ctx.thread,
                );
                return SyscallOutcome::NoWriteReturn;
            }
            Some(ext)
        } else if sw.magic1 == 0 {
            Some(fx_buf.to_vec())
        } else {
            let _ = ctx.tasks.force_task_signal(
                ctx.owner,
                SIGSEGV,
                SigInfo::fault(SIGSEGV, SI_KERNEL, fpstate_ptr),
                ctx.thread,
            );
            return SyscallOutcome::NoWriteReturn;
        }
    };

    let restored = match parse_x86_64_sigframe_split(&current_regs, &uc_bytes, fp_buf.as_deref()) {
        Ok(state) => state,
        Err(_) => {
            let _ = ctx.tasks.force_task_signal(
                ctx.owner,
                SIGSEGV,
                SigInfo::fault(SIGSEGV, SI_KERNEL, ucontext_addr),
                ctx.thread,
            );
            return SyscallOutcome::NoWriteReturn;
        }
    };

    store_x86_64_regs(ctx.tasks, ctx.owner, restored.regs, restored.fp);
    ctx.fp_restored = true;
    let fp_layout = ctx.mm.fp_layout();
    if fp_layout.size as usize
        >= X86_64FpState::FXSAVE_SIZE + rvisor_kernel_task::MIN_FP_EXT_TAIL_BYTES
        && fp_layout.feature_mask != 0
    {
        let img = xsave_image_from_sigframe(fp_buf.as_deref(), &restored.fp, fp_layout);
        ctx.tasks.set_fp_ext_state(
            ctx.owner,
            Some(rvisor_kernel_task::FpExtState {
                feature_mask: fp_layout.feature_mask,
                tail: img[X86_64FpState::FXSAVE_SIZE..].to_vec(),
            }),
        );
        ctx.fp_xstate = Some(img);
    } else {
        ctx.tasks.clear_fp_ext_state(ctx.owner);
    }
    ctx.tasks.set_blocked_mask(ctx.owner, restored.sigmask);

    // Best-effort altstack restoration (masking runtime-only SS_ONSTACK flag).
    let restored_ss = SignalStack {
        flags: restored.altstack.flags & !SS_ONSTACK,
        ..restored.altstack
    };
    let _ = ctx
        .tasks
        .sigaltstack(ctx.owner, Some(restored_ss), restored.regs.rsp);

    SyscallOutcome::NoWriteReturn
}
