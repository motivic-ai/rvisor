use rvisor_kernel_abi::errno::Errno;

use crate::abi::{IPPROTO_IPV6, net_errno};
use crate::sockopt::{DEFAULT_IPV6_MULTICAST_HOPS, SockoptTarget, read_i32, write_i32};

pub const LEVEL: i32 = IPPROTO_IPV6;
pub const OPTNAME: i32 = 18;
pub const NAME: &str = "IPV6_MULTICAST_HOPS";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    if !target.supports_ipv6_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    write_i32(out, target.options().ipv6_multicast_hops)
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if !target.supports_ipv6_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    let v = read_i32(val)?;
    let hops = if v == -1 {
        DEFAULT_IPV6_MULTICAST_HOPS
    } else if (0..=255).contains(&v) {
        v
    } else {
        return Err(Errno::EINVAL);
    };
    target.options_mut().ipv6_multicast_hops = hops;
    Ok(())
}
