use rvisor_kernel_abi::errno::Errno;

use crate::abi::{IPPROTO_TCP, net_errno};
use crate::sockopt::{SockoptTarget, read_i32, write_i32};

pub const LEVEL: i32 = IPPROTO_TCP;
pub const OPTNAME: i32 = 7;
pub const NAME: &str = "TCP_SYNCNT";

const MAX_TCP_SYNCNT: i32 = 127;

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    if !target.supports_tcp_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    write_i32(out, i32::from(target.options().tcp_syncnt))
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if !target.supports_tcp_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    let v = read_i32(val)?;
    if !(1..=MAX_TCP_SYNCNT).contains(&v) {
        return Err(Errno::EINVAL);
    }
    target.options_mut().tcp_syncnt = v as u8;
    Ok(())
}
