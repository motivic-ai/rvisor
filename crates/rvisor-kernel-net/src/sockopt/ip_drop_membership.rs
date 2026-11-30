use rvisor_kernel_abi::errno::Errno;

use crate::abi::{IPPROTO_IP, net_errno};
use crate::sockopt::{SockoptTarget, read_only_err};

pub const LEVEL: i32 = IPPROTO_IP;
pub const OPTNAME: i32 = 36;
pub const NAME: &str = "IP_DROP_MEMBERSHIP";

pub fn get(_target: &mut dyn SockoptTarget, _out: &mut [u8]) -> Result<usize, Errno> {
    read_only_err()?;
    unreachable!()
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if !target.supports_ip_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    // Accepts `struct ip_mreq` (8 B) or `struct ip_mreqn` (12 B).
    if val.len() < 8 {
        return Err(Errno::EINVAL);
    }
    let group = [val[0], val[1], val[2], val[3]];
    let iface = [val[4], val[5], val[6], val[7]];
    let ifindex = if val.len() >= 12 {
        i32::from_ne_bytes([val[8], val[9], val[10], val[11]])
    } else {
        0
    };
    target.drop_ip_membership(group, iface, ifindex)
}
