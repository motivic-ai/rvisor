use rvisor_kernel_abi::errno::Errno;

use crate::abi::{IPPROTO_TCP, net_errno};
use crate::sockopt::{SockoptTarget, read_bool_i32, write_bool_i32};

pub const LEVEL: i32 = IPPROTO_TCP;
pub const OPTNAME: i32 = 3;
pub const NAME: &str = "TCP_CORK";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    if !target.supports_tcp_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    write_bool_i32(out, target.options().tcp_cork)
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if !target.supports_tcp_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    target.options_mut().tcp_cork = read_bool_i32(val)?;
    Ok(())
}
