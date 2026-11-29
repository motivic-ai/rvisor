#![forbid(unsafe_code)]

//! Syscall tree, run loop, ELF loader, process lifecycle, and signal delivery.
//!
//! Syscall implementations live one-file-per-item under `src/sys/`. `build.rs`
//! scans that directory at build time to emit the module list and static
//! [`sys::SYSCALL_TABLE_ARM64`], [`sys::SYSCALL_TABLE_X86_64`],
//! [`sys::SYSCALL_TABLE`], and [`sys::REGISTERED_SYSCALLS`], rejecting
//! duplicate or out-of-range syscall numbers on every host architecture at
//! compile time without any shared hand-edited registration file.

use rvisor_kernel_abi::errno::Errno;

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
/// Package R7a may evolve the context parameter when introducing the task run loop;
/// all files under `src/sys/` are compiled against the table signature defined here.
pub type SyscallHandler = fn(&SyscallArgs) -> SyscallOutcome;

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
pub fn dispatch_syscall_arm64(nr: usize, args: &SyscallArgs) -> SyscallOutcome {
    match lookup_syscall_arm64(nr) {
        Some(entry) => (entry.handler)(args),
        None => SyscallOutcome::Error(Errno::ENOSYS),
    }
}

/// Dispatch an x86-64 syscall number through [`sys::SYSCALL_TABLE_X86_64`].
///
/// Unregistered or out-of-range syscall numbers return `SyscallOutcome::Error(Errno::ENOSYS)`.
pub fn dispatch_syscall_x86_64(nr: usize, args: &SyscallArgs) -> SyscallOutcome {
    match lookup_syscall_x86_64(nr) {
        Some(entry) => (entry.handler)(args),
        None => SyscallOutcome::Error(Errno::ENOSYS),
    }
}

/// Dispatch a syscall number through the active architecture's build-time generated table.
///
/// Unregistered or out-of-range syscall numbers return `SyscallOutcome::Error(Errno::ENOSYS)`.
pub fn dispatch_syscall(nr: usize, args: &SyscallArgs) -> SyscallOutcome {
    match lookup_syscall(nr) {
        Some(entry) => (entry.handler)(args),
        None => SyscallOutcome::Error(Errno::ENOSYS),
    }
}
