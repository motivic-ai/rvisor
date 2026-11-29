use rvisor_kernel_abi::errno::Errno;

use crate::abi::{IPPROTO_TCP, net_errno};
use crate::sockopt::{SockoptTarget, read_i32, write_i32};

pub const LEVEL: i32 = IPPROTO_TCP;
pub const OPTNAME: i32 = 4;
pub const NAME: &str = "TCP_KEEPIDLE";

const MAX_TCP_KEEPIDLE: i32 = 32_767;

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    if !target.supports_tcp_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    write_i32(out, target.options().tcp_keepidle)
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if !target.supports_tcp_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    let v = read_i32(val)?;
    if !(1..=MAX_TCP_KEEPIDLE).contains(&v) {
        return Err(Errno::EINVAL);
    }
    target.options_mut().tcp_keepidle = v;
    Ok(())
}
