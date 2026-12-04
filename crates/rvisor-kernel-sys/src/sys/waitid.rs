//! `waitid(2)` — wait for a child process and report it as a `siginfo_t`.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGCHLD, SIGCONT};
use rvisor_kernel_arch::arm64::syscall::SYS_WAITID as SYS_WAITID_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_WAITID as SYS_WAITID_X86_64;
use rvisor_kernel_task::{
    CLD_CONTINUED, CLD_STOPPED, ExitStatus, WALL, WCLONE, WCONTINUED, WEXITED, WNOHANG, WNOTHREAD,
    WNOWAIT, WSKIP_EXITED, WSTOPPED, wifcontinued, wifstopped, wstopsig,
};

use crate::process::wait_child;
use crate::sys::getrusage::rusage_bytes;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "waitid";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_WAITID_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_WAITID_X86_64 as usize);

const P_ALL: u64 = 0;
const P_PID: u64 = 1;
const P_PGID: u64 = 2;
const SIGINFO_SIZE: usize = 128;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let [idtype, id, infop, options, rusage_ptr, _] = args.args;
    let options = options as u32;
    let valid = WNOHANG | WEXITED | WSTOPPED | WCONTINUED | WNOWAIT | WNOTHREAD | WALL | WCLONE;
    if options & !valid != 0 || options & (WEXITED | WSTOPPED | WCONTINUED) == 0 {
        return Errno::EINVAL.into();
    }
    let pid = match idtype {
        P_ALL => -1,
        P_PID if id as i32 > 0 => id as i32,
        P_PGID if id as i32 >= 0 => -(id as i32),
        _ => return Errno::EINVAL.into(),
    };
    let options = if options & WEXITED == 0 {
        options | WSKIP_EXITED
    } else {
        options & !WEXITED
    };
    let found = match wait_child(ctx, pid, options) {
        Ok(f) => f,
        Err(outcome) => return outcome,
    };
    let mut info = [0u8; SIGINFO_SIZE];
    let cpu = found.map(|c| c.cpu).unwrap_or_default();
    if let Some(child) = found {
        let ws = child.wstatus;
        let (code, status) = if wifcontinued(ws) {
            (CLD_CONTINUED, SIGCONT)
        } else if wifstopped(ws) {
            (CLD_STOPPED, wstopsig(ws))
        } else {
            ExitStatus::RawWstatus(ws).sigchld_code_and_status()
        };
        info[0..4].copy_from_slice(&SIGCHLD.to_le_bytes());
        info[8..12].copy_from_slice(&code.to_le_bytes());
        info[16..20].copy_from_slice(&(child.pid as i32).to_le_bytes());
        info[24..28].copy_from_slice(&status.to_le_bytes());
    }
    if infop != 0
        && let Err(e) = ctx.copy_out(infop, &info)
    {
        return e.into();
    }
    if rusage_ptr != 0
        && let Err(e) = ctx.copy_out(rusage_ptr, &rusage_bytes(cpu))
    {
        return e.into();
    }
    SyscallOutcome::Return(0)
}
