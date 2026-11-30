use rvisor_kernel_abi::errno::Errno;

use crate::abi::SOL_SOCKET;
use crate::sockopt::{SockoptTarget, read_i32, write_i32};

pub const LEVEL: i32 = SOL_SOCKET;
pub const OPTNAME: i32 = 18;
pub const NAME: &str = "SO_RCVLOWAT";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    write_i32(out, target.options().rcvlowat)
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    let raw = read_i32(val)?;
    // Linux `sock_setsockopt(SO_RCVLOWAT)`: negative values clamp to `i32::MAX`,
    // and `0` clamps to `1`.
    let clamped = if raw < 0 {
        i32::MAX
    } else if raw == 0 {
        1
    } else {
        raw
    };
    target.options_mut().rcvlowat = clamped;
    Ok(())
}
