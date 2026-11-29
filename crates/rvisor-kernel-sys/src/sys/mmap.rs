//! `mmap(2)` — anonymous guest memory mapping enforcing Rule H2 and alignment.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::MAP_ANONYMOUS;
use rvisor_kernel_arch::arm64::syscall::SYS_MMAP;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "mmap";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_MMAP as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(9);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let addr = args.args[0];
    let len = args.args[1];
    let Ok(prot) = u32::try_from(args.args[2]) else {
        return Errno::EINVAL.into();
    };
    let Ok(flags) = u32::try_from(args.args[3]) else {
        return Errno::EINVAL.into();
    };
    let fd = args.args[4] as i32;
    let offset = args.args[5];

    if len == 0 {
        return Errno::EINVAL.into();
    }
    if !offset.is_multiple_of(ctx.mm.layout().page_size) {
        return Errno::EINVAL.into();
    }
    if (flags & MAP_ANONYMOUS) == 0 {
        return if fd < 0 {
            Errno::EBADF.into()
        } else {
            Errno::ENOSYS.into()
        };
    }

    match ctx
        .mm
        .mmap_anonymous_abi(ctx.thread, ctx.address_space, addr, len, prot, flags)
    {
        Ok(mapped_addr) => SyscallOutcome::Return(mapped_addr),
        Err(err) => err.to_errno().into(),
    }
}
