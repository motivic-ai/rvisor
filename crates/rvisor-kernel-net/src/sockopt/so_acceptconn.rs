use rvisor_kernel_abi::errno::Errno;

use crate::abi::SOL_SOCKET;
use crate::sockopt::{SockoptTarget, read_only_err, write_bool_i32};

pub const LEVEL: i32 = SOL_SOCKET;
pub const OPTNAME: i32 = 30;
pub const NAME: &str = "SO_ACCEPTCONN";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    write_bool_i32(out, target.is_listening())
}

pub fn set(_target: &mut dyn SockoptTarget, _val: &[u8]) -> Result<(), Errno> {
    read_only_err()
}
