#![forbid(unsafe_code)]

//! Syscall tree, run loop, ELF loader, process lifecycle, and signal delivery.
//!
//! Syscall implementations live one-file-per-item under `src/sys/`. `build.rs`
//! scans that directory at build time to emit the module list and static
//! [`sys::SYSCALL_TABLE`], rejecting duplicate syscall numbers at compile time
//! without any shared hand-edited registration file.

use rvisor_kernel_abi::errno::Errno;

/// Upper bound (exclusive) for direct-indexed Linux syscall numbers.
pub const MAX_SYSCALL_NR: usize = 512;

/// Sentinel syscall slot used by the step-0 placeholder item (`src/sys/placeholder.rs`).
/// Sits above all real Linux arm64 syscall numbers so G1 packages never collide with it.
pub const PLACEHOLDER_SYSCALL_NR: usize = MAX_SYSCALL_NR - 1;

/// Raw syscall argument registers passed to a syscall handler.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct SyscallArgs {
    pub args: [u64; 6],
}

/// Signature of a generated-table syscall handler.
///
/// Package R7a may evolve the context parameter when introducing the task run loop;
/// all files under `src/sys/` are compiled against the table signature defined here.
pub type SyscallHandler = fn(&SyscallArgs) -> Result<u64, Errno>;

/// Single entry in the build-time generated syscall dispatch table.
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

/// Build-time generated syscall module list and dispatch table.
pub mod sys {
    include!(concat!(env!("OUT_DIR"), "/sys_generated.rs"));
}

/// Look up a registered syscall entry by number in O(1) time.
pub const fn lookup_syscall(nr: usize) -> Option<SyscallEntry> {
    if nr < MAX_SYSCALL_NR {
        sys::SYSCALL_TABLE[nr]
    } else {
        None
    }
}

/// Dispatch a syscall number through the build-time generated table.
///
/// Unregistered or out-of-range syscall numbers return `Err(Errno::ENOSYS)`.
pub fn dispatch_syscall(nr: usize, args: &SyscallArgs) -> Result<u64, Errno> {
    match lookup_syscall(nr) {
        Some(entry) => (entry.handler)(args),
        None => Err(Errno::ENOSYS),
    }
}
