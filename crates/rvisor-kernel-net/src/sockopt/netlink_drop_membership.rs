use rvisor_kernel_abi::errno::Errno;

use crate::abi::{AF_NETLINK, net_errno};
use crate::sockopt::{SockoptTarget, read_i32, read_only_err};

/// Linux `SOL_NETLINK` (`270`, `include/linux/socket.h`).
pub const LEVEL: i32 = 270;
pub const OPTNAME: i32 = 2;
pub const NAME: &str = "NETLINK_DROP_MEMBERSHIP";

pub fn get(_target: &mut dyn SockoptTarget, _out: &mut [u8]) -> Result<usize, Errno> {
    read_only_err()?;
    unreachable!()
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if target.domain() != i32::from(AF_NETLINK) {
        return Err(net_errno::EOPNOTSUPP);
    }
    let group = read_i32(val)?;
    if group <= 0 {
        return Err(Errno::EINVAL);
    }
    target.set_netlink_group(group, false);
    Ok(())
}
