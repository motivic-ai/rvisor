//! `fcntl(2)` — descriptor and open file status flag manipulation
//! (`F_DUPFD`, `F_DUPFD_CLOEXEC`, `F_GETFD`, `F_SETFD`, `F_GETFL`, `F_SETFL`,
//! `F_GETPIPE_SZ`, `F_SETPIPE_SZ`) and record locks (`F_GETLK`, `F_SETLK`,
//! `F_SETLKW`, `F_OFD_GETLK`, `F_OFD_SETLK`, `F_OFD_SETLKW`). `struct flock` is the
//! same 32 bytes on x86-64 and arm64, and neither 64-bit ABI has `F_GETLK64`.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::fcntl::{
    F_DUPFD, F_DUPFD_CLOEXEC, F_GETFD, F_GETFL, F_SETFD, F_SETFL, O_ACCMODE, O_APPEND, O_NONBLOCK,
    O_PATH,
};
use rvisor_kernel_arch::ArchKind;
use rvisor_kernel_arch::arm64::syscall::SYS_FCNTL as SYS_FCNTL_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_FCNTL as SYS_FCNTL_X86_64;
use rvisor_kernel_fs::{
    F_GETLK, F_GETPIPE_SZ, F_OFD_GETLK, F_OFD_SETLK, F_OFD_SETLKW, F_SETLK, F_SETLKW,
    F_SETPIPE_SZ, FLOCK_LEN, FdTable, Flock, OpenFlags, Vfs,
};

use crate::sys::_sock::{fd_exists, fd_from_arg, require_vfs};
use crate::{RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "fcntl";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_FCNTL_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_FCNTL_X86_64 as usize);

fn encode_status_flags_for_arch(arch: ArchKind, flags: OpenFlags) -> u32 {
    let raw = flags.bits();
    let mut out = raw & (O_ACCMODE | O_APPEND | O_NONBLOCK | O_PATH);
    let (dir, largefile, direct) = match arch {
        ArchKind::Arm64 => (
            rvisor_kernel_abi::arm64::O_DIRECTORY,
            rvisor_kernel_abi::arm64::O_LARGEFILE,
            rvisor_kernel_abi::arm64::O_DIRECT,
        ),
        ArchKind::X86_64 => (
            rvisor_kernel_abi::x86_64::O_DIRECTORY,
            rvisor_kernel_abi::x86_64::O_LARGEFILE,
            rvisor_kernel_abi::x86_64::O_DIRECT,
        ),
    };
    for (flag, guest) in [
        (OpenFlags::DIRECTORY, dir),
        (OpenFlags::LARGEFILE, largefile),
        (OpenFlags::DIRECT, direct),
    ] {
        if flags.contains(flag) {
            out |= guest;
        }
    }
    out
}

fn decode_setfl_flags_for_arch(arch: ArchKind, raw: u32) -> OpenFlags {
    let mut out = raw & (O_APPEND | O_NONBLOCK);
    let arch_direct = match arch {
        ArchKind::Arm64 => rvisor_kernel_abi::arm64::O_DIRECT,
        ArchKind::X86_64 => rvisor_kernel_abi::x86_64::O_DIRECT,
    };
    if (raw & arch_direct) != 0 {
        out |= rvisor_kernel_fs::O_DIRECT;
    }
    OpenFlags::from_bits(out)
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = match require_vfs(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    let fd = match fd_from_arg(args.args[0]) {
        Ok(f) => f,
        Err(err) => return err.into(),
    };
    let cmd = args.args[1] as i32;
    let arg = args.args[2];

    match cmd {
        F_DUPFD | F_DUPFD_CLOEXEC => {
            let Ok(min_fd) = u32::try_from(arg as i64) else {
                return Errno::EINVAL.into();
            };
            let cloexec = cmd == F_DUPFD_CLOEXEC;
            match fd_table.dup_from(ctx.thread, vfs.file_table(), fd, min_fd, cloexec) {
                Ok(new_fd) => SyscallOutcome::Return(u64::from(new_fd)),
                Err(err) => err.into(),
            }
        }
        F_GETFD => match fd_table.get_fd_flags(fd) {
            Ok(flags) => SyscallOutcome::Return(u64::from(flags)),
            Err(err) => err.into(),
        },
        F_SETFD => match fd_table.set_fd_flags(fd, arg as u32) {
            Ok(()) => SyscallOutcome::Return(0),
            Err(err) => err.into(),
        },
        F_GETFL => {
            let pinned = match fd_table.get_and_pin(ctx.thread, vfs.file_table(), fd) {
                Ok(p) => p,
                Err(err) => return err.into(),
            };
            let flags = {
                let pin = ctx.thread.pin();
                vfs.file_table().status_flags(&pin, pinned.handle())
            };
            vfs.unpin_file(ctx.thread, pinned);
            match flags {
                Some(f) => SyscallOutcome::Return(u64::from(encode_status_flags_for_arch(
                    ctx.arch(),
                    f,
                ))),
                None => Errno::EBADF.into(),
            }
        }
        F_SETFL => {
            let decoded = decode_setfl_flags_for_arch(ctx.arch(), arg as u32);
            let pinned = match fd_table.get_and_pin(ctx.thread, vfs.file_table(), fd) {
                Ok(p) => p,
                Err(err) => return err.into(),
            };
            let res = {
                let pin = ctx.thread.pin();
                match vfs.file_table().status_flags(&pin, pinned.handle()) {
                    Some(cur) if cur.contains(OpenFlags::PATH) => Err(Errno::EBADF),
                    Some(_) => vfs
                        .file_table()
                        .set_status_flags(&pin, pinned.handle(), decoded),
                    None => Err(Errno::EBADF),
                }
            };
            vfs.unpin_file(ctx.thread, pinned);
            match res {
                Ok(()) => SyscallOutcome::Return(0),
                Err(err) => err.into(),
            }
        }
        F_GETPIPE_SZ => match vfs.pipe_get_size(ctx.thread, fd_table, fd) {
            Ok(sz) => SyscallOutcome::Return(sz as u64),
            Err(err) => err.into(),
        },
        F_SETPIPE_SZ => {
            let Ok(sz) = usize::try_from(arg) else {
                return Errno::EINVAL.into();
            };
            match vfs.pipe_set_size(ctx.thread, fd_table, fd, sz) {
                Ok(actual) => SyscallOutcome::Return(actual as u64),
                Err(err) => err.into(),
            }
        }
        F_GETLK | F_SETLK | F_SETLKW | F_OFD_GETLK | F_OFD_SETLK | F_OFD_SETLKW => {
            record_lock(ctx, vfs, fd_table, fd, cmd, arg)
        }
        _ => Errno::EINVAL.into(),
    }
}

fn record_lock(
    ctx: &mut SyscallCtx<'_>,
    vfs: &Vfs,
    fd_table: &FdTable,
    fd: u32,
    cmd: i32,
    addr: u64,
) -> SyscallOutcome {
    if !fd_exists(fd_table, fd) {
        return Errno::EBADF.into();
    }
    let mut raw = [0u8; FLOCK_LEN];
    if let Err(err) = ctx.copy_in(addr, &mut raw) {
        return err.into();
    }
    let mut fl = Flock::decode(&raw);
    let pid = ctx
        .tasks
        .task_meta(ctx.thread, ctx.owner.handle())
        .map_or(0, |m| m.tgid as i32);
    match vfs.fcntl_lock(fd_table, fd, cmd, &mut fl, pid, ctx.owner, ctx.thread) {
        Ok(()) => {}
        Err(Errno::EINTR) => return RestartKind::Sys.into(),
        Err(Errno::ERESTARTNOINTR) => return RestartKind::StopTheWorld.into(),
        Err(err) => return err.into(),
    }
    if matches!(cmd, F_GETLK | F_OFD_GETLK)
        && let Err(err) = ctx.copy_out(addr, &fl.encode())
    {
        return err.into();
    }
    SyscallOutcome::Return(0)
}
