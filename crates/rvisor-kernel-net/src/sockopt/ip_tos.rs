use rvisor_kernel_abi::errno::Errno;

use crate::abi::{IPPROTO_IP, net_errno};
use crate::sockopt::SockoptTarget;

pub const LEVEL: i32 = IPPROTO_IP;
pub const OPTNAME: i32 = 1;
pub const NAME: &str = "IP_TOS";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    if !target.supports_ip_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    let tos = target.options().ip_tos;
    if out.len() >= 4 {
        out[..4].copy_from_slice(&i32::from(tos).to_ne_bytes());
        Ok(4)
    } else if !out.is_empty() {
        out[0] = tos;
        Ok(1)
    } else {
        Ok(0)
    }
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if !target.supports_ip_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    let v = if val.len() >= 4 {
        i32::from_ne_bytes([val[0], val[1], val[2], val[3]]) as u8
    } else if !val.is_empty() {
        val[0]
    } else {
        return Ok(());
    };
    target.options_mut().ip_tos = v;
    Ok(())
}
