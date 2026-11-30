use rvisor_kernel_abi::errno::Errno;

use crate::abi::{IPPROTO_IP, net_errno};
use crate::sockopt::{SockoptTarget, read_i32, write_i32};

pub const LEVEL: i32 = IPPROTO_IP;
pub const OPTNAME: i32 = 10;
pub const NAME: &str = "IP_MTU_DISCOVER";

/// `IP_PMTUDISC_DONT` (0) through `IP_PMTUDISC_OMIT` (5).
const IP_PMTUDISC_DONT: i32 = 0;
const IP_PMTUDISC_OMIT: i32 = 5;

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    if !target.supports_ip_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    write_i32(out, target.options().ip_mtu_discover)
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if !target.supports_ip_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    let v = read_i32(val)?;
    if !(IP_PMTUDISC_DONT..=IP_PMTUDISC_OMIT).contains(&v) {
        return Err(Errno::EINVAL);
    }
    target.options_mut().ip_mtu_discover = v;
    Ok(())
}
