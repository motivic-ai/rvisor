use rvisor_kernel_abi::errno::Errno;

use crate::abi::SOL_SOCKET;
use crate::sockopt::{SockoptTarget, read_bool_i32, write_bool_i32};

pub const LEVEL: i32 = SOL_SOCKET;
pub const OPTNAME: i32 = 15;
pub const NAME: &str = "SO_REUSEPORT";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    write_bool_i32(out, target.options().reuse_port)
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    target.options_mut().reuse_port = read_bool_i32(val)?;
    Ok(())
}
