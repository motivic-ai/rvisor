use rvisor_kernel_abi::errno::Errno;

use crate::abi::SOL_SOCKET;
use crate::sockopt::{SockoptTarget, read_only_err, write_i32};

pub const LEVEL: i32 = SOL_SOCKET;
pub const OPTNAME: i32 = 4;
pub const NAME: &str = "SO_ERROR";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    let err = target.options().last_error;
    let written = write_i32(out, err)?;
    target.options_mut().last_error = 0;
    Ok(written)
}

pub fn set(_target: &mut dyn SockoptTarget, _val: &[u8]) -> Result<(), Errno> {
    read_only_err()
}
