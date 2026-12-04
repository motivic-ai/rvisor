#![forbid(unsafe_code)]

//! Syscall tree, run loop, static ELF64 loader, process lifecycle, and signal delivery.
//!
//! Syscall implementations live one-file-per-item under `src/sys/`. `build.rs`
//! scans that directory at build time to emit the module list and static
//! [`sys::SYSCALL_TABLE_ARM64`], [`sys::SYSCALL_TABLE_X86_64`],
//! [`sys::SYSCALL_TABLE`], and [`sys::REGISTERED_SYSCALLS`], rejecting
//! duplicate or out-of-range syscall numbers on every host architecture at
//! compile time without any shared hand-edited registration file.

use rvisor_kernel_abi::errno::Errno;

pub mod arch_regs;
pub mod ctx;
pub mod elf;
mod itimer;
pub mod process;
pub mod runloop;
pub mod script;
pub mod signal;

pub use arch_regs::{
    load_x86_64_fp_state, load_x86_64_general_regs, load_x86_64_regs, set_x86_64_fs_base,
    set_x86_64_gs_base, store_x86_64_fp_state, store_x86_64_general_regs, store_x86_64_regs,
    syscall_insn_len, task_fp_to_x86_64_fp, task_general_regs_to_x86_64, x86_64_fp_to_task_fp,
    x86_64_fs_base, x86_64_gs_base, x86_64_to_task_general_regs,
};
pub use ctx::{GuestMm, GuestMmProcView, SyscallCtx};
pub use elf::{
    DEFAULT_STACK_SIZE, ElfImage, ElfLoadError, ElfLoadSpec, ElfMm, InterpResolver, LoadedElf,
    NoInterp, load_elf64, load_elf64_for_arch, load_static_elf64, load_static_elf64_for_arch,
};
pub use process::{
    CloneArgs, Executable, Kernel, KernelConfig, NewTask, SyscallTrace, TaskSpawner, VcpuRegistry,
    do_clone, do_execve, run_guest_task,
};
pub use runloop::{
    NoopHooks, RunLoopError, RunLoopHooks, RunLoopOutcome, RunLoopServices, RunLoopStats,
    TaskControl, TaskExit, run_task_loop, run_task_loop_with_hooks, run_task_loop_with_services,
};
pub use signal::{
    SignalDeliveryResult, arm_syscall_restart_for_arch, deliver_pending_signals,
    deliver_ptrace_substitute_signal, handle_rt_sigreturn,
};

/// Upper bound (exclusive) for direct-indexed Linux syscall numbers.
pub const MAX_SYSCALL_NR: usize = 512;

/// Sentinel syscall slot used by the step-0 placeholder item (`src/sys/placeholder.rs`).
/// Sits above all real Linux arm64 and x86-64 syscall numbers so G1 packages never collide with it.
pub const PLACEHOLDER_SYSCALL_NR: usize = MAX_SYSCALL_NR - 1;

/// Raw syscall argument registers passed to a syscall handler.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct SyscallArgs {
    pub args: [u64; 6],
}

/// Syscall restart semantics when a blocking syscall is interrupted by a signal
/// or a transparent stop-the-world request.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum RestartKind {
    /// Linux `ERESTARTSYS`: restart if the caught signal has `SA_RESTART`, else `-EINTR`.
    Sys,
    /// Linux `ERESTARTNOINTR`: restart unconditionally after signal delivery.
    NoIntr,
    /// Linux `ERESTARTNOHAND`: restart only if no user handler is invoked, else `-EINTR`.
    NoHand,
    /// Linux `ERESTART_RESTARTBLOCK`: restart via per-syscall restart block.
    RestartBlock,
    /// Transparent unwind and restart for snapshot/move/upgrade without exposing a signal.
    StopTheWorld,
}

impl RestartKind {
    /// Convert to `rvisor_kernel_task::RestartKind` for persisting in `RestartRecord`.
    #[inline]
    pub const fn to_task_kind(self) -> rvisor_kernel_task::RestartKind {
        match self {
            Self::Sys => rvisor_kernel_task::RestartKind::Sys,
            Self::NoIntr => rvisor_kernel_task::RestartKind::NoIntr,
            Self::NoHand => rvisor_kernel_task::RestartKind::NoHand,
            Self::RestartBlock => rvisor_kernel_task::RestartKind::RestartBlock,
            Self::StopTheWorld => rvisor_kernel_task::RestartKind::StopTheWorld,
        }
    }

    /// Convert from `rvisor_kernel_task::RestartKind`, returning `None` for `RestartKind::None`.
    #[inline]
    pub const fn from_task_kind(kind: rvisor_kernel_task::RestartKind) -> Option<Self> {
        match kind {
            rvisor_kernel_task::RestartKind::None => None,
            rvisor_kernel_task::RestartKind::Sys => Some(Self::Sys),
            rvisor_kernel_task::RestartKind::NoIntr => Some(Self::NoIntr),
            rvisor_kernel_task::RestartKind::NoHand => Some(Self::NoHand),
            rvisor_kernel_task::RestartKind::RestartBlock => Some(Self::RestartBlock),
            rvisor_kernel_task::RestartKind::StopTheWorld => Some(Self::StopTheWorld),
        }
    }
}

/// Outcome returned by a syscall handler to the task run loop.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum SyscallOutcome {
    /// Write value to the guest syscall return register (`x0`/`rax`).
    Return(u64),
    /// Write `-errno` to the guest syscall return register.
    Error(Errno),
    /// Do not overwrite the return register (essential for `rt_sigreturn` so
    /// the restored guest `x0`/`rax` is preserved).
    NoWriteReturn,
    /// Terminate the current task with the given status.
    ExitTask(i32),
    /// Terminate the entire thread group with the given exit code.
    ExitGroup(i32),
    /// Unwind and restart the syscall according to [`RestartKind`] rules.
    Restart(RestartKind),
}

impl From<Errno> for SyscallOutcome {
    fn from(err: Errno) -> Self {
        Self::Error(err)
    }
}

impl From<Result<u64, Errno>> for SyscallOutcome {
    fn from(res: Result<u64, Errno>) -> Self {
        match res {
            Ok(val) => Self::Return(val),
            Err(err) => Self::Error(err),
        }
    }
}

impl From<RestartKind> for SyscallOutcome {
    fn from(kind: RestartKind) -> Self {
        Self::Restart(kind)
    }
}

/// Signature of a generated-table syscall handler.
///
/// All files under `src/sys/` are compiled against this non-generic signature.
pub type SyscallHandler = fn(&mut SyscallCtx<'_>, &SyscallArgs) -> SyscallOutcome;

/// Single entry in an architecture's build-time generated syscall dispatch table.
#[derive(Copy, Clone)]
pub struct SyscallEntry {
    pub nr: usize,
    pub name: &'static str,
    pub handler: SyscallHandler,
}

impl core::fmt::Debug for SyscallEntry {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SyscallEntry")
            .field("nr", &self.nr)
            .field("name", &self.name)
            .finish()
    }
}

/// Metadata for a registered syscall file across all supported architectures.
#[derive(Copy, Clone)]
pub struct SyscallSpec {
    pub name: &'static str,
    pub nr_arm64: Option<usize>,
    pub nr_x86_64: Option<usize>,
    pub handler: SyscallHandler,
}

impl core::fmt::Debug for SyscallSpec {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SyscallSpec")
            .field("name", &self.name)
            .field("nr_arm64", &self.nr_arm64)
            .field("nr_x86_64", &self.nr_x86_64)
            .finish()
    }
}

/// Build-time generated syscall module list and multi-arch dispatch tables.
pub mod sys {
    pub(crate) mod _caps;
    pub(crate) mod _cputime;
    pub(crate) mod _fs;
    pub(crate) mod _itimer;
    pub(crate) mod _sock;
    pub(crate) mod _task;
    pub(crate) mod _tty;

    include!(concat!(env!("OUT_DIR"), "/sys_generated.rs"));
}

/// Look up a registered arm64 syscall entry by number in O(1) time.
pub const fn lookup_syscall_arm64(nr: usize) -> Option<SyscallEntry> {
    if nr < MAX_SYSCALL_NR {
        sys::SYSCALL_TABLE_ARM64[nr]
    } else {
        None
    }
}

/// Look up a registered x86-64 syscall entry by number in O(1) time.
pub const fn lookup_syscall_x86_64(nr: usize) -> Option<SyscallEntry> {
    if nr < MAX_SYSCALL_NR {
        sys::SYSCALL_TABLE_X86_64[nr]
    } else {
        None
    }
}

/// Look up a registered syscall entry by number in O(1) time for the active architecture.
pub const fn lookup_syscall(nr: usize) -> Option<SyscallEntry> {
    if nr < MAX_SYSCALL_NR {
        sys::SYSCALL_TABLE[nr]
    } else {
        None
    }
}

/// Dispatch an arm64 syscall number through [`sys::SYSCALL_TABLE_ARM64`].
///
/// Unregistered or out-of-range syscall numbers return `SyscallOutcome::Error(Errno::ENOSYS)`.
pub fn dispatch_syscall_arm64(
    nr: usize,
    ctx: &mut SyscallCtx<'_>,
    args: &SyscallArgs,
) -> SyscallOutcome {
    ctx.syscall_nr = nr as u64;
    match lookup_syscall_arm64(nr) {
        Some(entry) => (entry.handler)(ctx, args),
        None => SyscallOutcome::Error(Errno::ENOSYS),
    }
}

/// Dispatch an x86-64 syscall number through [`sys::SYSCALL_TABLE_X86_64`].
///
/// Unregistered or out-of-range syscall numbers return `SyscallOutcome::Error(Errno::ENOSYS)`.
pub fn dispatch_syscall_x86_64(
    nr: usize,
    ctx: &mut SyscallCtx<'_>,
    args: &SyscallArgs,
) -> SyscallOutcome {
    ctx.syscall_nr = nr as u64;
    match lookup_syscall_x86_64(nr) {
        Some(entry) => (entry.handler)(ctx, args),
        None => SyscallOutcome::Error(Errno::ENOSYS),
    }
}

/// Dispatch a syscall number through the active architecture's build-time generated table.
///
/// Unregistered or out-of-range syscall numbers return `SyscallOutcome::Error(Errno::ENOSYS)`.
pub fn dispatch_syscall(nr: usize, ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    ctx.syscall_nr = nr as u64;
    match lookup_syscall(nr) {
        Some(entry) => (entry.handler)(ctx, args),
        None => SyscallOutcome::Error(Errno::ENOSYS),
    }
}
