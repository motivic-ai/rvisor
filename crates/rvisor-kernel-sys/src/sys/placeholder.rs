//! Step-0 placeholder syscall proving build-time directory registration works.
//!
//! Adding any new `.rs` file in `src/sys/` exporting `SYSCALL_NR`,
//! `SYSCALL_NAME`, and `handle` automatically registers it in `SYSCALL_TABLE`
//! without editing any shared file. Claiming a `SYSCALL_NR` already claimed by
//! another file fails compilation.

use crate::{PLACEHOLDER_SYSCALL_NR, SyscallArgs};
use rvisor_kernel_abi::errno::Errno;

pub const SYSCALL_NR: usize = PLACEHOLDER_SYSCALL_NR;
pub const SYSCALL_NAME: &str = "placeholder";

pub fn handle(args: &SyscallArgs) -> Result<u64, Errno> {
    if args.args[0] == 0 {
        Err(Errno::ENOSYS)
    } else {
        Ok(args.args[0])
    }
}
