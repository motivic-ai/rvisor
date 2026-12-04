//! `socketpair(2)` — create a connected pair of sockets (`AF_UNIX`) and write `[fd0, fd1]`.

use rvisor_kernel_arch::arm64::syscall::SYS_SOCKETPAIR as SYS_SOCKETPAIR_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SOCKETPAIR as SYS_SOCKETPAIR_X86_64;

use crate::sys::_sock::{caller_creds, require_net};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "socketpair";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SOCKETPAIR_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SOCKETPAIR_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table, net) = match require_net(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    let domain = args.args[0] as i32;
    let sock_type = args.args[1] as i32;
    let protocol = args.args[2] as i32;
    let sv_ptr = args.args[3];
    let creds = caller_creds(ctx);

    let (fd0, fd1) = match net.socketpair_with_creds(
        vfs, ctx.thread, fd_table, domain, sock_type, protocol, creds,
    ) {
        Ok(pair) => pair,
        Err(err) => return err.into(),
    };

    let mut out = [0u8; 8];
    out[0..4].copy_from_slice(&(fd0 as i32).to_le_bytes());
    out[4..8].copy_from_slice(&(fd1 as i32).to_le_bytes());
    if let Err(err) = ctx.copy_out(sv_ptr, &out) {
        let _ = vfs.close(ctx.thread, fd_table, fd0);
        let _ = vfs.close(ctx.thread, fd_table, fd1);
        return err.into();
    }

    SyscallOutcome::Return(0)
}
