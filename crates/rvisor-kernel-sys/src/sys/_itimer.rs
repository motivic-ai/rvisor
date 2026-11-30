//! `struct itimerval` coding and arming for `getitimer`, `setitimer` and `alarm`.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_task::ItimerValue;

use crate::SyscallCtx;
use crate::sys::_task::timeval_bytes;

pub(crate) const ITIMERVAL_SIZE: usize = 32;

/// `{ it_interval, it_value }`, each a 16-byte `struct timeval`.
pub(crate) fn itimerval_bytes(v: ItimerValue) -> [u8; ITIMERVAL_SIZE] {
    let mut buf = [0u8; ITIMERVAL_SIZE];
    buf[..16].copy_from_slice(&timeval_bytes(v.interval_ns));
    buf[16..].copy_from_slice(&timeval_bytes(v.value_ns));
    buf
}

fn timeval_nanos(b: &[u8]) -> Result<u64, Errno> {
    let sec = i64::from_le_bytes(b[..8].try_into().unwrap_or_default());
    let usec = i64::from_le_bytes(b[8..16].try_into().unwrap_or_default());
    if sec < 0 || !(0..1_000_000).contains(&usec) {
        return Err(Errno::EINVAL);
    }
    Ok((sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(usec as u64 * 1_000))
}

/// Read and validate a guest `struct itimerval`.
pub(crate) fn read_itimerval(ctx: &SyscallCtx<'_>, addr: u64) -> Result<ItimerValue, Errno> {
    let mut buf = [0u8; ITIMERVAL_SIZE];
    ctx.copy_in(addr, &mut buf)?;
    Ok(ItimerValue {
        interval_ns: timeval_nanos(&buf[..16])?,
        value_ns: timeval_nanos(&buf[16..])?,
    })
}

/// Set the caller's timer `which` and have the ticker fire it; returns the old setting.
pub(crate) fn arm(
    ctx: &SyscallCtx<'_>,
    which: u32,
    new: ItimerValue,
) -> Result<ItimerValue, Errno> {
    let old = ctx.tasks.set_itimer(ctx.thread_group, which, new)?;
    if new.value_ns != 0
        && let Some(k) = ctx.kernel
    {
        k.watch_itimers(ctx.thread_group);
    }
    Ok(old)
}
