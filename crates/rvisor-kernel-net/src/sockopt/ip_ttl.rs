use rvisor_kernel_abi::errno::Errno;

use crate::abi::{IPPROTO_IP, net_errno};
use crate::sockopt::{DEFAULT_IP_TTL, SockoptTarget, read_i32, write_i32};

pub const LEVEL: i32 = IPPROTO_IP;
pub const OPTNAME: i32 = 2;
pub const NAME: &str = "IP_TTL";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    if !target.supports_ip_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    write_i32(out, target.options().ip_ttl)
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if !target.supports_ip_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    let v = read_i32(val)?;
    let ttl = if v == -1 {
        DEFAULT_IP_TTL
    } else if (1..=255).contains(&v) {
        v
    } else {
        return Err(Errno::EINVAL);
    };
    target.options_mut().ip_ttl = ttl;
    Ok(())
}
