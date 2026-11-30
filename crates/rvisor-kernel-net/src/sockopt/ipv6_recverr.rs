use rvisor_kernel_abi::errno::Errno;

use crate::abi::{IPPROTO_IPV6, net_errno};
use crate::sockopt::{SockoptTarget, read_bool_i32, write_bool_i32};

pub const LEVEL: i32 = IPPROTO_IPV6;
pub const OPTNAME: i32 = 25;
pub const NAME: &str = "IPV6_RECVERR";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    if !target.supports_ipv6_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    write_bool_i32(out, target.options().ipv6_recverr)
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if !target.supports_ipv6_opts() {
        return Err(if target.supports_ip_opts() {
            net_errno::ENOPROTOOPT
        } else {
            net_errno::EOPNOTSUPP
        });
    }
    target.options_mut().ipv6_recverr = read_bool_i32(val)?;
    Ok(())
}
