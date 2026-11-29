use rvisor_kernel_abi::errno::Errno;

use crate::abi::{IPPROTO_TCP, net_errno};
use crate::sockopt::{SockoptTarget, read_i32, write_i32};

pub const LEVEL: i32 = IPPROTO_TCP;
pub const OPTNAME: i32 = 2;
pub const NAME: &str = "TCP_MAXSEG";

const MIN_TCP_MAXSEG: i32 = 88;
const MAX_TCP_MAXSEG: i32 = 65_535;

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    if !target.supports_tcp_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    write_i32(out, target.options().tcp_maxseg)
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if !target.supports_tcp_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    let v = read_i32(val)?;
    if !(MIN_TCP_MAXSEG..=MAX_TCP_MAXSEG).contains(&v) {
        return Err(Errno::EINVAL);
    }
    target.options_mut().tcp_maxseg = v;
    Ok(())
}
