use rvisor_kernel_abi::errno::Errno;

use crate::abi::SOL_SOCKET;
use crate::sockopt::{Linger, SockoptTarget};

pub const LEVEL: i32 = SOL_SOCKET;
pub const OPTNAME: i32 = 13;
pub const NAME: &str = "SO_LINGER";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    if out.len() < 8 {
        return Err(Errno::EINVAL);
    }
    let linger = target.options().linger;
    out[0..4].copy_from_slice(&i32::from(linger.onoff).to_ne_bytes());
    out[4..8].copy_from_slice(&linger.linger_secs.to_ne_bytes());
    Ok(8)
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if val.len() < 8 {
        return Err(Errno::EINVAL);
    }
    let onoff = i32::from_ne_bytes([val[0], val[1], val[2], val[3]]) != 0;
    let linger_secs = i32::from_ne_bytes([val[4], val[5], val[6], val[7]]);
    target.options_mut().linger = Linger { onoff, linger_secs };
    Ok(())
}
