use rvisor_kernel_abi::errno::Errno;

use crate::abi::{IPPROTO_IPV6, net_errno};
use crate::sockopt::{SockoptTarget, read_i32};

pub const LEVEL: i32 = IPPROTO_IPV6;
pub const OPTNAME: i32 = 67;
pub const NAME: &str = "IPV6_TCLASS";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    if !target.supports_ipv6_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    let bytes = i32::from(target.options().ipv6_tclass).to_ne_bytes();
    let n = out.len().min(bytes.len());
    out[..n].copy_from_slice(&bytes[..n]);
    Ok(n)
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if !target.supports_ipv6_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    let v = read_i32(val)?;
    let tc = if v == -1 {
        0u8
    } else if (0..=255).contains(&v) {
        v as u8
    } else {
        return Err(Errno::EINVAL);
    };
    target.options_mut().ipv6_tclass = tc;
    Ok(())
}
