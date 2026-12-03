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

use core::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SEGV_ACCERR, SIGCONT, SIGKILL, SIGSTOP, SIGTERM, SigInfo, SigSet};
use rvisor_kernel_arch::arm64::{
    Arm64, FpState as Arm64FpState, Regs as Arm64Regs,
    syscall::{SYS_CLONE as SYS_CLONE_ARM64, SYS_CLONE3 as SYS_CLONE3_ARM64},
};
use rvisor_kernel_arch::x86_64::{
    FpState as X86_64FpState, Regs as X86_64Regs, X86_64,
    syscall::{
        SYS_CLONE as SYS_CLONE_X86_64, SYS_CLONE3 as SYS_CLONE3_X86_64,
        SYS_FORK as SYS_FORK_X86_64, SYS_VFORK as SYS_VFORK_X86_64,
    },
    xsave_image,
};
use rvisor_kernel_arch::{Arch, ArchKind, Regs as PlatformRegs, SignalFrameLayout};
use rvisor_kernel_core::kind::{AddressSpace, FsContext, Task, ThreadGroup};
use rvisor_kernel_core::{Exit, Platform, PlatformError, SpaceId, VcpuId};
use rvisor_kernel_fs::{FdTable, Vfs};
use rvisor_kernel_mm::FaultError;
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, RegisteredThread, held_lock_count};
use rvisor_kernel_task::{DeferredAction, FpExtState, GroupStop, TaskTables, WaitKind, WaitResult};

use crate::arch_regs::{
    load_x86_64_fp_state, load_x86_64_general_regs, store_x86_64_fp_state,
    store_x86_64_general_regs, syscall_insn_len,
};
use crate::process::{Kernel, VcpuRegistry};
use crate::signal::{
    SignalDeliveryResult, arm_syscall_restart_for_arch, decode_group_exit_status,
    deliver_pending_signals_sparing, encode_signal_exit_status, restart_record_matches,
};
use crate::{
    GuestMm, RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome, dispatch_syscall_arm64,
    dispatch_syscall_x86_64,
};

/// Terminal reason a guest task exited the execution loop.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum TaskExit {
    /// Task exited via `exit(code)` (exit status `code & 0xFF`).
    Exited(i32),
    /// Thread group exited via `exit_group(code)` (exit status `code & 0xFF`).
    GroupExited(i32),
    /// Thread group terminated due to an uncaught fatal signal (`signo`).
    Signaled { signo: i32, core_dump: bool },
}

impl TaskExit {
    /// Return the exit code (`0..=255` for normal exit) or fatal signal number.
    #[inline]
    pub const fn code_or_signal(self) -> i32 {
        match self {
            Self::Exited(c) | Self::GroupExited(c) => c,
            Self::Signaled { signo, .. } => signo,
        }
    }

    /// Returns `true` if the task terminated due to an uncaught signal.
    #[inline]
    pub const fn is_signaled(self) -> bool {
        matches!(self, Self::Signaled { .. })
    }
}

/// Execution counters collected over the lifetime of a task run loop.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct RunLoopStats {
    pub syscalls: u64,
    pub faults: u64,
    pub traps: u64,
    pub kicks: u64,
    pub signals_delivered: u64,
    pub deferred_drained: u64,
    pub stop_parks: u64,
}

/// Result returned when a task exits [`run_task_loop`] or [`run_task_loop_with_hooks`].
pub struct RunLoopOutcome {
    /// Exit reason and code/signal.
    pub exit: TaskExit,
    /// Returned private-row owner token so callers may inspect final state
    /// before calling `TaskTables::exit_task`.
    pub owner: PrivateOwner<Task>,
    /// Execution statistics gathered during the run loop.
    pub stats: RunLoopStats,
}

/// Fatal host/platform error returned if the task run loop cannot continue.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum RunLoopError {
    Platform(PlatformError),
    Fault(FaultError),
}

impl fmt::Display for RunLoopError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Platform(e) => write!(f, "platform error in task run loop: {e}"),
            Self::Fault(e) => write!(f, "unrecoverable fault error in task run loop: {e}"),
        }
    }
}

impl std::error::Error for RunLoopError {}

impl From<PlatformError> for RunLoopError {
    fn from(err: PlatformError) -> Self {
        Self::Platform(err)
    }
}

impl From<FaultError> for RunLoopError {
    fn from(err: FaultError) -> Self {
        Self::Fault(err)
    }
}

/// Optional zero-cost observability callbacks for [`run_task_loop_with_hooks`].
pub trait RunLoopHooks {
    /// Invoked right before dispatching a guest syscall.
    ///
    /// `bypass_seccomp` is `true` when this entry is a kernel-restarted syscall
    /// (`RESTART_FLAG_BYPASS_SECCOMP`) that must not be re-evaluated by a guest
    /// seccomp filter.
    fn on_syscall_enter(
        &mut self,
        _nr: u64,
        _args: &SyscallArgs,
        _regs: &Arm64Regs,
        _bypass_seccomp: bool,
    ) {
    }

    /// Invoked right before dispatching an x86-64 guest syscall with native
    /// [`X86_64Regs`] (in addition to [`Self::on_syscall_enter`]).
    fn on_x86_64_syscall_enter(
        &mut self,
        _nr: u64,
        _args: &SyscallArgs,
        _regs: &X86_64Regs,
        _bypass_seccomp: bool,
    ) {
    }

    /// Invoked right after a syscall handler returns its [`SyscallOutcome`].
    fn on_syscall_exit(&mut self, _nr: u64, _outcome: SyscallOutcome) {}

    /// Invoked right after a caught signal handler frame is written to guest memory
    /// and handler entry registers are installed.
    fn on_signal_delivered(
        &mut self,
        _signo: i32,
        _layout: &SignalFrameLayout,
        _handler_regs: &Arm64Regs,
    ) {
    }

    /// Invoked right after a caught signal handler frame is delivered to an x86-64
    /// guest with native [`X86_64Regs`] (in addition to [`Self::on_signal_delivered`]).
    fn on_x86_64_signal_delivered(
        &mut self,
        _signo: i32,
        _layout: &SignalFrameLayout,
        _handler_regs: &X86_64Regs,
    ) {
    }

    /// Invoked for each non-internal [`DeferredAction`] drained with zero kernel locks held.
    fn on_deferred_action(&mut self, _action: DeferredAction) {}
}

/// Zero-sized default [`RunLoopHooks`] implementation (monomorphizes to zero overhead).
#[derive(Copy, Clone, Debug, Default)]
pub struct NoopHooks;

impl RunLoopHooks for NoopHooks {}

#[derive(Debug, Default)]
struct ExitNotify {
    state: Mutex<Option<TaskExit>>,
    cv: Condvar,
}

impl ExitNotify {
    fn new() -> Self {
        Self::default()
    }

    fn set(&self, exit: TaskExit) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(exit);
            self.cv.notify_all();
        }
    }

    fn get(&self) -> Option<TaskExit> {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait_timeout(&self, timeout: Duration) -> Option<TaskExit> {
        let deadline = Instant::now().checked_add(timeout);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(exit) = *guard {
                return Some(exit);
            }
            match deadline {
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        return None;
                    }
                    let (new_guard, _) = self
                        .cv
                        .wait_timeout(guard, dl.saturating_duration_since(now))
                        .unwrap_or_else(|e| e.into_inner());
                    guard = new_guard;
                }
                None => {
                    guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    }
}

/// Thread-safe control handle allowing a control thread (`rvisor-warden` or a
/// test harness) to deliver signals, kick the guest vCPU, and perform graceful
/// `SIGTERM` -> `SIGKILL` termination.
#[derive(Clone)]
pub struct TaskControl {
    platform: Arc<dyn Platform>,
    tasks: Arc<TaskTables>,
    thread_group: Handle<ThreadGroup>,
    vcpu_id: VcpuId,
    exited: Arc<ExitNotify>,
    vcpus: Option<Arc<VcpuRegistry>>,
}

impl TaskControl {
    /// Create a control handle bound to `thread_group` and `vcpu_id`.
    pub fn new(
        platform: Arc<dyn Platform>,
        tasks: Arc<TaskTables>,
        thread_group: Handle<ThreadGroup>,
        vcpu_id: VcpuId,
    ) -> Self {
        Self {
            platform,
            tasks,
            thread_group,
            vcpu_id,
            exited: Arc::new(ExitNotify::new()),
            vcpus: None,
        }
    }

    /// Kick every task of the thread group through `vcpus` (multi-task sandboxes)
    /// instead of the single `vcpu_id`.
    pub fn with_vcpus(mut self, vcpus: Arc<VcpuRegistry>) -> Self {
        self.vcpus = Some(vcpus);
        self
    }

    /// Queue a thread-group signal (`signo`) and kick the target vCPU so it
    /// exits guest execution promptly to deliver the signal.
    pub fn send_group_signal(
        &self,
        signo: i32,
        info: SigInfo,
        ctrl_thread: &RegisteredThread,
    ) -> Result<bool, Errno> {
        let queued = self
            .tasks
            .queue_group_signal(self.thread_group, signo, info, ctrl_thread)?;
        let _ = self.kick();
        Ok(queued)
    }

    /// Deliver `SIGTERM` to the guest thread group and kick the running vCPU.
    pub fn send_sigterm(&self, ctrl_thread: &RegisteredThread) -> Result<bool, Errno> {
        self.send_group_signal(SIGTERM, SigInfo::default(), ctrl_thread)
    }

    /// Deliver `SIGKILL` to the guest thread group and kick the running vCPU.
    pub fn send_sigkill(&self, ctrl_thread: &RegisteredThread) -> Result<bool, Errno> {
        self.send_group_signal(SIGKILL, SigInfo::default(), ctrl_thread)
    }

    /// Interrupt an in-flight [`Platform::run`] on the target vCPU.
    pub fn kick(&self) -> Result<(), PlatformError> {
        match &self.vcpus {
            Some(v) => {
                v.kick_thread_group(&self.tasks, self.thread_group);
                Ok(())
            }
            None => self.platform.kick(self.vcpu_id),
        }
    }

    /// Record that the task has exited the run loop, waking any `wait_exit` /
    /// `terminate_graceful` callers.
    pub fn notify_exited(&self, exit: TaskExit) {
        self.exited.set(exit);
    }

    /// Non-blocking query of the recorded exit status, if the task has exited.
    pub fn exit_status(&self) -> Option<TaskExit> {
        self.exited.get()
    }

    /// Wait up to `timeout` for the task to record its [`TaskExit`].
    pub fn wait_exit(&self, timeout: Duration) -> Option<TaskExit> {
        self.exited.wait_timeout(timeout)
    }

    /// Deliver `SIGTERM` + kick, wait up to `grace` for graceful exit, and
    /// escalate to `SIGKILL` + kick if the guest has not exited within `grace`.
    ///
    /// Returns the observed [`TaskExit`] if the task exits before the grace
    /// period (or within a short post-`SIGKILL` wait).
    pub fn terminate_graceful(
        &self,
        grace: Duration,
        ctrl_thread: &RegisteredThread,
    ) -> Option<TaskExit> {
        if let Some(exit) = self.exited.get() {
            return Some(exit);
        }
        let _ = self.send_sigterm(ctrl_thread);
        if let Some(exit) = self.exited.wait_timeout(grace) {
            return Some(exit);
        }
        let _ = self.send_sigkill(ctrl_thread);
        self.exited.wait_timeout(Duration::from_secs(5))
    }
}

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

/// Optional kernel services attached to [`SyscallCtx`] by [`run_task_loop_with_services`].
#[derive(Copy, Clone, Default)]
pub struct RunLoopServices<'a> {
    pub vfs: Option<&'a Vfs>,
    pub fd_table: Option<&'a Arc<FdTable>>,
    pub fs_ctx: Option<Handle<FsContext>>,
    pub net: Option<&'a Arc<NetSubsystem>>,
    pub kernel: Option<&'a Arc<Kernel>>,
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

        // 3. Deliver any pending unblocked signal before entering guest execution.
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
        if !defer_signals_for_stw_restart {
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
                        let (returned_owner, maybe_exit) = wait_while_stopped(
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
                        owner = returned_owner;
                        if let Some(exit) = maybe_exit {
                            drain_task_deferred_with_hooks(
                                tasks, &mut owner, thread, hooks, &mut stats,
                            );
                            thread.quiesce();
                            return Ok(RunLoopOutcome { exit, owner, stats });
                        }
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
                            let (returned_owner, maybe_exit) = wait_while_stopped(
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
                            owner = returned_owner;
                            if let Some(exit) = maybe_exit {
                                drain_task_deferred_with_hooks(
                                    tasks, &mut owner, thread, hooks, &mut stats,
                                );
                                thread.quiesce();
                                return Ok(RunLoopOutcome { exit, owner, stats });
                            }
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
                                let (returned_owner, maybe_exit) = wait_while_stopped(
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
                                owner = returned_owner;
                                if let Some(exit) = maybe_exit {
                                    drain_task_deferred_with_hooks(
                                        tasks, &mut owner, thread, hooks, &mut stats,
                                    );
                                    thread.quiesce();
                                    return Ok(RunLoopOutcome { exit, owner, stats });
                                }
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

#[inline]
fn set_syscall_return(
    arch: ArchKind,
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
    val: u64,
) {
    match arch {
        ArchKind::Arm64 | ArchKind::X86_64 => {
            // `x[0]` stores `x0` on arm64 and `rax` on x86-64.
            tasks.general_regs_mut(owner).x[0] = val;
        }
    }
}

#[inline]
fn notify_signal_delivered_hooks<H: RunLoopHooks>(
    hooks: &mut H,
    guest_arch: ArchKind,
    tasks: &TaskTables,
    owner: &PrivateOwner<Task>,
    signo: i32,
    layout: &SignalFrameLayout,
) {
    let compat_regs = tasks.general_regs(owner).to_arch();
    hooks.on_signal_delivered(signo, layout, &compat_regs);
    if guest_arch == ArchKind::X86_64 {
        let x86_regs = load_x86_64_general_regs(tasks, owner);
        hooks.on_x86_64_signal_delivered(signo, layout, &x86_regs);
    }
}

#[inline]
fn is_spawn_syscall(arch: ArchKind, nr: u64) -> bool {
    match arch {
        ArchKind::Arm64 => nr == SYS_CLONE_ARM64 || nr == SYS_CLONE3_ARM64,
        ArchKind::X86_64 => {
            nr == SYS_CLONE_X86_64
                || nr == SYS_CLONE3_X86_64
                || nr == SYS_FORK_X86_64
                || nr == SYS_VFORK_X86_64
        }
    }
}

/// Pull live FP/SIMD state from `vcpu` into `TaskFpState` (and `FpExtState` on
/// x86-64 XSAVE platforms) using the platform's architecture-native layout.
#[inline]
pub(crate) fn sync_fp_from_platform(
    platform: &dyn Platform,
    vcpu: VcpuId,
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
) -> Result<(), PlatformError> {
    fetch_fp_from_platform(platform, vcpu, tasks, owner).map(drop)
}

/// [`sync_fp_from_platform`], also returning the platform's whole image when it holds
/// more than `TaskFpState` does (x86-64 XSAVE: `TaskFpState` gets the FXSAVE part).
/// Signal delivery saves it in the guest's frame; a park hands it back on resume.
#[inline]
fn fetch_fp_from_platform(
    platform: &dyn Platform,
    vcpu: VcpuId,
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
) -> Result<Option<Vec<u8>>, PlatformError> {
    let caps = platform.caps();
    match caps.arch {
        ArchKind::Arm64 => {
            if caps.fp_state.size as usize == Arm64FpState::SIZE {
                let mut buf = [0u8; Arm64FpState::SIZE];
                platform.get_fp_state(vcpu, &mut buf)?;
                tasks.store_fp_state(owner, Arm64FpState::from_le_bytes(&buf));
            }
        }
        ArchKind::X86_64 => {
            let sz = caps.fp_state.size as usize;
            if sz == X86_64FpState::FXSAVE_SIZE {
                let mut buf = [0u8; X86_64FpState::FXSAVE_SIZE];
                platform.get_fp_state(vcpu, &mut buf)?;
                store_x86_64_fp_state(tasks, owner, X86_64FpState::from_le_bytes(&buf));
                tasks.clear_fp_ext_state(owner);
            } else if sz >= X86_64FpState::FXSAVE_SIZE + rvisor_kernel_task::MIN_FP_EXT_TAIL_BYTES
                && caps.fp_state.feature_mask != 0
            {
                let mut buf = vec![0u8; sz];
                platform.get_fp_state(vcpu, &mut buf)?;
                let fx: [u8; X86_64FpState::FXSAVE_SIZE] =
                    buf[..X86_64FpState::FXSAVE_SIZE].try_into().unwrap();
                store_x86_64_fp_state(tasks, owner, X86_64FpState::from_le_bytes(&fx));
                tasks.set_fp_ext_state(
                    owner,
                    Some(FpExtState {
                        feature_mask: caps.fp_state.feature_mask,
                        tail: buf[X86_64FpState::FXSAVE_SIZE..].to_vec(),
                    }),
                );
                return Ok(Some(buf));
            }
        }
    }
    Ok(None)
}

/// Push `TaskFpState` onto `vcpu` using the platform's architecture-native
/// layout (528-byte arm64 FPSIMD or 512-byte x86-64 FXSAVE).
///
/// On an x86-64 XSAVE layout the components `TaskFpState` cannot hold come from
/// `x86_64_xstate` (an image of the platform's layout), and are initialised when it is
/// `None`: start-up, handler entry, `execve`.
#[inline]
fn sync_fp_to_platform(
    platform: &dyn Platform,
    vcpu: VcpuId,
    tasks: &TaskTables,
    owner: &PrivateOwner<Task>,
    x86_64_xstate: Option<&[u8]>,
) -> Result<(), PlatformError> {
    let caps = platform.caps();
    match caps.arch {
        ArchKind::Arm64 => {
            if caps.fp_state.size as usize == Arm64FpState::SIZE {
                let fp = tasks.fp_state(owner).to_arch();
                platform.set_fp_state(vcpu, &fp.to_le_bytes())?;
            }
        }
        ArchKind::X86_64 => {
            let sz = caps.fp_state.size as usize;
            let fp = load_x86_64_fp_state(tasks, owner);
            if sz == X86_64FpState::FXSAVE_SIZE {
                platform.set_fp_state(vcpu, &fp.to_le_bytes())?;
            } else if sz >= X86_64FpState::FXSAVE_SIZE + rvisor_kernel_task::MIN_FP_EXT_TAIL_BYTES
                && caps.fp_state.feature_mask != 0
            {
                if let Some(ext) = x86_64_xstate {
                    platform.set_fp_state(vcpu, &xsave_image(&fp, Some(ext), sz))?;
                } else if let Some(ext) = tasks.fp_ext_state(owner) {
                    let mut full = vec![0u8; X86_64FpState::FXSAVE_SIZE + ext.tail.len()];
                    full[X86_64FpState::FXSAVE_SIZE..].copy_from_slice(&ext.tail);
                    platform.set_fp_state(vcpu, &xsave_image(&fp, Some(&full), sz))?;
                } else {
                    platform.set_fp_state(vcpu, &xsave_image(&fp, None, sz))?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn arm64_to_platform_regs(regs: Arm64Regs) -> PlatformRegs {
    regs
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn apply_platform_to_arm64_regs(dst: &mut Arm64Regs, src: &PlatformRegs) {
    *dst = *src;
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn x86_64_to_platform_regs(regs: X86_64Regs) -> PlatformRegs {
    crate::arch_regs::x86_64_to_task_general_regs(regs).to_arch()
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn platform_to_x86_64_regs(src: &PlatformRegs) -> X86_64Regs {
    let g = rvisor_kernel_task::TaskGeneralRegs::from_arch(*src);
    crate::arch_regs::task_general_regs_to_x86_64(&g)
}

/// On x86-64 hosts, `Platform::run` exchanges `x86_64::UserRegs` (`ActiveArch::Regs`)
/// while portable arm64 mock platforms store arm64 `TaskGeneralRegs`. Project the
/// syscall / control registers cleanly across the boundary so portable arm64 mock
/// platforms run identically on x86-64 hosts.
#[cfg(target_arch = "x86_64")]
#[inline]
fn arm64_to_platform_regs(regs: Arm64Regs) -> PlatformRegs {
    PlatformRegs {
        rdi: regs.pt.x[0],
        rsi: regs.pt.x[1],
        rdx: regs.pt.x[2],
        r10: regs.pt.x[3],
        r8: regs.pt.x[4],
        r9: regs.pt.x[5],
        rax: regs.pt.x[0],
        orig_rax: regs.pt.x[8],
        rbp: regs.pt.x[29],
        r15: regs.pt.x[30],
        rip: regs.pt.pc,
        rsp: regs.pt.sp,
        eflags: regs.pt.pstate,
        fs_base: regs.tpidr_el0,
        gs_base: regs.orig_x0,
        ..PlatformRegs::default()
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn apply_platform_to_arm64_regs(dst: &mut Arm64Regs, src: &PlatformRegs) {
    dst.pt.x[0] = src.rdi;
    dst.pt.x[1] = src.rsi;
    dst.pt.x[2] = src.rdx;
    dst.pt.x[3] = src.r10;
    dst.pt.x[4] = src.r8;
    dst.pt.x[5] = src.r9;
    dst.pt.x[8] = src.orig_rax;
    dst.pt.x[29] = src.rbp;
    dst.pt.x[30] = src.r15;
    dst.pt.pc = src.rip;
    dst.pt.sp = src.rsp;
    dst.pt.pstate = src.eflags;
    dst.tpidr_el0 = src.fs_base;
    dst.orig_x0 = src.gs_base;
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn x86_64_to_platform_regs(regs: X86_64Regs) -> PlatformRegs {
    regs
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn platform_to_x86_64_regs(src: &PlatformRegs) -> X86_64Regs {
    *src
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

/// Keep a job-control-stopped (`SIGSTOP`/`SIGTSTP`/`SIGTTIN`/`SIGTTOU`) task
/// stopped until its thread group is continued (`SIGCONT` generated, whatever
/// its disposition or the task's mask), `SIGKILL`, or thread-group exit.
///
/// A stop is group state: the first thread to stop the group tells the parent
/// (`SIGCHLD` `CLD_STOPPED`, `WUNTRACED`) and makes every other thread stop; the
/// continue is reported when `SIGCONT` is generated. A terminal stop signal does
/// not stop a member of an orphaned process group: nobody could continue it.
///
/// Stop-the-world pauses (`WaitResult::InterruptedByStop`) park the task at a
/// clean safe point (with its real `blocked_mask` restored for inspection /
/// snapshotting) and then RE-ENTER the stopped wait after unparking.
#[allow(clippy::too_many_arguments)]
fn wait_while_stopped(
    platform: &dyn Platform,
    vcpu: VcpuId,
    tasks: &TaskTables,
    mut owner: PrivateOwner<Task>,
    thread_group: Handle<ThreadGroup>,
    thread: &mut RegisteredThread,
    stats: &mut RunLoopStats,
    signo: i32,
    kernel: Option<&Arc<Kernel>>,
    is_ptrace: bool,
) -> Result<(PrivateOwner<Task>, Option<TaskExit>), PlatformError> {
    if !is_ptrace
        && signo != SIGSTOP
        && tasks
            .thread_group_pgid_sid(thread_group)
            .is_some_and(|(pgid, _)| tasks.is_orphaned_process_group(pgid))
    {
        return Ok((owner, None));
    }
    match tasks.enter_task_group_stop(thread_group, owner.handle(), signo, !is_ptrace, thread) {
        GroupStop::Cancelled => return Ok((owner, None)),
        GroupStop::Joined => {}
        GroupStop::Started => {
            if let Some(k) = kernel {
                k.group_stop_started(thread_group);
            }
        }
    }
    let saved_blocked = tasks.blocked_mask(&owner);
    // Unrelated signals stay queued while stopped. `SIGCONT` keeps the guest's own
    // mask, so a generated `SIGCONT` stays pending exactly when the guest blocks
    // it; the continue itself wakes the task explicitly.
    let stop_wait_mask = SigSet(!SigSet::of(SIGCONT).0)
        .union(saved_blocked)
        .without_uncatchable();

    loop {
        // 1. Restore real blocked mask before parking at STW safe point so
        //    snapshots / claims observe the guest's true signal mask, and keep
        //    `park_if_stop_requested` inside the request check so live vCPU FP
        //    is always captured before parking.
        tasks.set_blocked_mask(&mut owner, saved_blocked);
        if thread.domain().is_park_requested() || tasks.is_task_stop_requested(owner.handle()) {
            let xstate = fetch_fp_from_platform(platform, vcpu, tasks, &mut owner)?;
            let (returned_owner, parked) = tasks.park_if_stop_requested(owner, thread);
            owner = returned_owner;
            if parked {
                stats.stop_parks += 1;
                sync_fp_to_platform(platform, vcpu, tasks, &owner, xstate.as_deref())?;
            }
        }

        // 2. Install `stop_wait_mask` and capture the wait ticket BEFORE checking
        //    group exit, the continue and `SIGKILL`, so no wake-up is lost.
        tasks.set_blocked_mask(&mut owner, stop_wait_mask);
        let ticket = tasks.prepare_wait(owner.handle());

        if tasks.is_group_exiting(thread_group) || !tasks.is_group_stopped(thread_group) {
            tasks.set_blocked_mask(&mut owner, saved_blocked);
            return Ok((owner, None));
        }

        let pending = tasks.pending_signals(&owner, thread);
        if pending.contains(SIGKILL) {
            tasks.set_blocked_mask(&mut owner, saved_blocked);
            return Ok((owner, None));
        }
        if pending.contains(SIGSTOP) {
            // Already stopped: a further `SIGSTOP` has nothing to do.
            while let Some(sig) = tasks.dequeue_deliverable_signal(&owner, thread) {
                if sig.signo == SIGKILL {
                    tasks.set_blocked_mask(&mut owner, saved_blocked);
                    tasks.initiate_group_exit(
                        thread_group,
                        encode_signal_exit_status(SIGKILL, false),
                    );
                    return Ok((
                        owner,
                        Some(TaskExit::Signaled {
                            signo: SIGKILL,
                            core_dump: false,
                        }),
                    ));
                }
            }
            continue;
        }

        match tasks.wait_with_ticket(&owner, thread, ticket, WaitKind::Interruptible, None) {
            WaitResult::InterruptedByStop
            | WaitResult::InterruptedBySignal
            | WaitResult::Woken
            | WaitResult::TimedOut => continue,
        }
    }
}
