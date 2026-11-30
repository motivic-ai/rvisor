use rvisor_kernel_abi::errno::Errno;

use crate::abi::{IPPROTO_IP, net_errno};
use crate::sockopt::{SockoptTarget, read_bool_i32, write_bool_i32};

pub const LEVEL: i32 = IPPROTO_IP;
pub const OPTNAME: i32 = 34;
pub const NAME: &str = "IP_MULTICAST_LOOP";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    if !target.supports_ip_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    let enabled = target.options().ip_multicast_loop;
    if out.len() >= 4 {
        write_bool_i32(out, enabled)
    } else if !out.is_empty() {
        out[0] = u8::from(enabled);
        Ok(1)
    } else {
        Err(Errno::EINVAL)
    }
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if !target.supports_ip_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    let enabled = if val.len() >= 4 {
        read_bool_i32(val)?
    } else if val.len() == 1 {
        val[0] != 0
    } else {
        return Err(Errno::EINVAL);
    };
    target.options_mut().ip_multicast_loop = enabled;
    Ok(())
}
