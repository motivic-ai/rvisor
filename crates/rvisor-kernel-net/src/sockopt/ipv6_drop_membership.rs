use rvisor_kernel_abi::errno::Errno;

use crate::abi::{IPPROTO_IPV6, net_errno};
use crate::sockopt::{SockoptTarget, read_only_err};

pub const LEVEL: i32 = IPPROTO_IPV6;
pub const OPTNAME: i32 = 21;
pub const NAME: &str = "IPV6_DROP_MEMBERSHIP";

pub fn get(_target: &mut dyn SockoptTarget, _out: &mut [u8]) -> Result<usize, Errno> {
    read_only_err()?;
    unreachable!()
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if !target.supports_ipv6_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    // `struct ipv6_mreq` (20 bytes: 16B `ipv6mr_multiaddr` + 4B `ipv6mr_interface`).
    if val.len() < 20 {
        return Err(Errno::EINVAL);
    }
    let mut group = [0u8; 16];
    group.copy_from_slice(&val[0..16]);
    let ifindex = u32::from_ne_bytes([val[16], val[17], val[18], val[19]]);
    target.drop_ipv6_membership(group, ifindex)
}
