use rvisor_kernel_abi::errno::Errno;

use crate::abi::{IPPROTO_TCP, net_errno};
use crate::sockopt::{MIN_SO_RCVBUF, SockoptTarget, read_i32, write_i32};

pub const LEVEL: i32 = IPPROTO_TCP;
pub const OPTNAME: i32 = 10;
pub const NAME: &str = "TCP_WINDOW_CLAMP";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    if !target.supports_tcp_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    write_i32(out, target.options().tcp_window_clamp as i32)
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if !target.supports_tcp_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    let v = read_i32(val)? as u32;
    let clamped = if v == 0 {
        0
    } else {
        v.max(MIN_SO_RCVBUF / 2)
    };
    target.options_mut().tcp_window_clamp = clamped;
    Ok(())
}
