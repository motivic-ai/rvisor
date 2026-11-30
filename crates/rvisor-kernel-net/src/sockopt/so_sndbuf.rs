use rvisor_kernel_abi::errno::Errno;

use crate::abi::SOL_SOCKET;
use crate::sockopt::{MAX_SO_BUF, MIN_SO_SNDBUF, SockoptTarget, read_i32, write_i32};

pub const LEVEL: i32 = SOL_SOCKET;
pub const OPTNAME: i32 = 7;
pub const NAME: &str = "SO_SNDBUF";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    write_i32(out, target.options().sndbuf as i32)
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    // Linux `sock_setsockopt(SO_SNDBUF)` clamps `val` as unsigned `u32` against
    // `sysctl_wmem_max`, so `0xffffffff` (`-1i32`) clamps to `MAX_SO_BUF`.
    let req = read_i32(val)? as u32;
    let effective = req.saturating_mul(2).clamp(MIN_SO_SNDBUF, MAX_SO_BUF);
    target.options_mut().sndbuf = effective;
    target.options_mut().sndbuf_locked = true;
    target.on_set_sndbuf(effective);
    Ok(())
}
