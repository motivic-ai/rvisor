use rvisor_kernel_abi::errno::Errno;

use crate::abi::SOL_SOCKET;
use crate::sockopt::{EDOM, SocketTimeout, SockoptTarget};

pub const LEVEL: i32 = SOL_SOCKET;
pub const OPTNAME: i32 = 21;
pub const NAME: &str = "SO_SNDTIMEO";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    if out.len() < 16 {
        return Err(Errno::EINVAL);
    }
    let tv = target.options().sndtimeo;
    out[0..8].copy_from_slice(&tv.tv_sec.to_ne_bytes());
    out[8..16].copy_from_slice(&tv.tv_usec.to_ne_bytes());
    Ok(16)
}

pub fn set(target: &mut dyn SockoptTarget, val: &[u8]) -> Result<(), Errno> {
    if val.len() < 16 {
        return Err(Errno::EINVAL);
    }
    let tv_sec = i64::from_ne_bytes([
        val[0], val[1], val[2], val[3], val[4], val[5], val[6], val[7],
    ]);
    let tv_usec = i64::from_ne_bytes([
        val[8], val[9], val[10], val[11], val[12], val[13], val[14], val[15],
    ]);
    if !(0..1_000_000).contains(&tv_usec) {
        return Err(EDOM);
    }
    target.options_mut().sndtimeo = if tv_sec < 0 {
        // Linux `sock_set_timeout` sets `sk_sndtimeo = 0` jiffies on negative `tv_sec`,
        // causing immediate `EAGAIN` on blocking send/write (whereas `(0, 0)` means
        // infinite timeout). Store 1 µs so the syscall layer enforces immediate expiry.
        SocketTimeout {
            tv_sec: 0,
            tv_usec: 1,
        }
    } else {
        SocketTimeout { tv_sec, tv_usec }
    };
    Ok(())
}
