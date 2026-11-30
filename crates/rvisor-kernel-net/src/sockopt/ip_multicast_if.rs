use rvisor_kernel_abi::errno::Errno;

use crate::abi::{IPPROTO_IP, net_errno};
use crate::sockopt::SockoptTarget;

pub const LEVEL: i32 = IPPROTO_IP;
pub const OPTNAME: i32 = 32;
pub const NAME: &str = "IP_MULTICAST_IF";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    if !target.supports_ip_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    if out.len() < 4 {
        return Err(Errno::EINVAL);
    }
    out[..4].copy_from_slice(&target.options().ip_multicast_if);
    Ok(4)
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if !target.supports_ip_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    // Linux accepts `struct in_addr` (4B), `struct ip_mreq` (8B: imr_multiaddr + imr_interface),
    // or `struct ip_mreqn` (12B: imr_multiaddr + imr_address + imr_ifindex).
    let (addr, ifindex): ([u8; 4], i32) = if val.len() >= 12 {
        (
            [val[4], val[5], val[6], val[7]],
            i32::from_ne_bytes([val[8], val[9], val[10], val[11]]),
        )
    } else if val.len() >= 8 {
        ([val[4], val[5], val[6], val[7]], 0)
    } else if val.len() >= 4 {
        ([val[0], val[1], val[2], val[3]], 0)
    } else {
        return Err(Errno::EINVAL);
    };
    let opts = target.options_mut();
    opts.ip_multicast_if = addr;
    opts.ip_multicast_ifindex = ifindex;
    Ok(())
}
