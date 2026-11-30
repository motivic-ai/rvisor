use rvisor_kernel_abi::errno::Errno;

use crate::abi::{IPPROTO_IP, net_errno};
use crate::sockopt::{SockoptTarget, read_i32, write_i32};

pub const LEVEL: i32 = IPPROTO_IP;
pub const OPTNAME: i32 = 33;
pub const NAME: &str = "IP_MULTICAST_TTL";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    if !target.supports_ip_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    let ttl = target.options().ip_multicast_ttl;
    if out.len() >= 4 {
        write_i32(out, i32::from(ttl))
    } else if !out.is_empty() {
        out[0] = ttl;
        Ok(1)
    } else {
        Err(Errno::EINVAL)
    }
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if !target.supports_ip_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    let ttl = if val.len() >= 4 {
        let v = read_i32(val)?;
        if v == -1 {
            1u8
        } else if (0..=255).contains(&v) {
            v as u8
        } else {
            return Err(Errno::EINVAL);
        }
    } else if val.len() == 1 {
        val[0]
    } else {
        return Err(Errno::EINVAL);
    };
    target.options_mut().ip_multicast_ttl = ttl;
    Ok(())
}
