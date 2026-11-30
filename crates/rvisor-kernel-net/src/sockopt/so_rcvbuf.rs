use rvisor_kernel_abi::errno::Errno;

use crate::abi::SOL_SOCKET;
use crate::sockopt::{MAX_SO_BUF, MIN_SO_RCVBUF, SockoptTarget, read_i32, write_i32};

pub const LEVEL: i32 = SOL_SOCKET;
pub const OPTNAME: i32 = 8;
pub const NAME: &str = "SO_RCVBUF";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    write_i32(out, target.options().rcvbuf as i32)
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    // Linux `sock_setsockopt(SO_RCVBUF)` clamps `val` as unsigned `u32` against
    // `sysctl_rmem_max`, so `0xffffffff` (`-1i32`) clamps to `MAX_SO_BUF`.
    let req = read_i32(val)? as u32;
    let effective = req.saturating_mul(2).clamp(MIN_SO_RCVBUF, MAX_SO_BUF);
    target.options_mut().rcvbuf = effective;
    target.options_mut().rcvbuf_locked = true;
    target.on_set_rcvbuf(effective);
    Ok(())
}
