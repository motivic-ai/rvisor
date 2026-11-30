use rvisor_kernel_abi::errno::Errno;

use crate::abi::{IPPROTO_IPV6, net_errno};
use crate::sockopt::{SockoptTarget, read_bool_i32, write_bool_i32};

pub const LEVEL: i32 = IPPROTO_IPV6;
pub const OPTNAME: i32 = 74;
pub const NAME: &str = "IPV6_RECVORIGDSTADDR";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    if !target.supports_ipv6_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    write_bool_i32(out, target.options().ipv6_recvorigdstaddr)
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if !target.supports_ipv6_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    target.options_mut().ipv6_recvorigdstaddr = read_bool_i32(val)?;
    Ok(())
}
