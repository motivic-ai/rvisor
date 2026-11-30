use rvisor_kernel_abi::errno::Errno;

use crate::abi::{AF_NETLINK, net_errno};
use crate::sockopt::{SockoptTarget, read_only_err};

/// Linux `SOL_NETLINK` (`270`, `include/linux/socket.h`).
pub const LEVEL: i32 = 270;
pub const OPTNAME: i32 = 9;
pub const NAME: &str = "NETLINK_LIST_MEMBERSHIPS";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    if target.domain() != i32::from(AF_NETLINK) {
        return Err(net_errno::EOPNOTSUPP);
    }
    let groups = target.netlink_groups();
    if groups == 0 {
        return Ok(0);
    }
    if out.len() < 4 {
        return Ok(0);
    }
    out[..4].copy_from_slice(&groups.to_le_bytes());
    Ok(4)
}

pub fn set(_target: &mut dyn SockoptTarget, _val: &[u8]) -> Result<(), Errno> {
    read_only_err()
}
