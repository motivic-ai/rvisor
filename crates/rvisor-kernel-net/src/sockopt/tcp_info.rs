use rvisor_kernel_abi::errno::Errno;

use crate::abi::{IPPROTO_TCP, net_errno};
use crate::sockopt::{SockoptTarget, TcpInfo, read_only_err};

pub const LEVEL: i32 = IPPROTO_TCP;
pub const OPTNAME: i32 = 11;
pub const NAME: &str = "TCP_INFO";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    if !target.supports_tcp_opts() {
        return Err(net_errno::EOPNOTSUPP);
    }
    let info = target.tcp_info().unwrap_or_default();
    let bytes = info.to_le_bytes();
    let copy_len = out.len().min(TcpInfo::WIRE_LEN);
    out[..copy_len].copy_from_slice(&bytes[..copy_len]);
    Ok(copy_len)
}

pub fn set(_target: &mut dyn SockoptTarget, _val: &[u8]) -> Result<(), Errno> {
    read_only_err()
}
