use rvisor_kernel_abi::errno::Errno;

use crate::abi::SOL_SOCKET;
use crate::sockopt::{SockoptTarget, read_only_err};

pub const LEVEL: i32 = SOL_SOCKET;
pub const OPTNAME: i32 = 26;
pub const NAME: &str = "SO_ATTACH_FILTER";

/// Linux 64-bit `struct sock_fprog` is 16 bytes (`u16 len` + 6B pad + `u64 filter`).
const SOCK_FPROG_LEN: usize = 16;

pub fn get(_target: &mut dyn SockoptTarget, _out: &mut [u8]) -> Result<usize, Errno> {
    read_only_err()?;
    unreachable!()
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if val.len() < SOCK_FPROG_LEN {
        return Err(Errno::EINVAL);
    }
    let len = u16::from_ne_bytes([val[0], val[1]]);
    if len == 0 {
        return Err(Errno::EINVAL);
    }
    target.options_mut().has_bpf_filter = true;
    Ok(())
}
