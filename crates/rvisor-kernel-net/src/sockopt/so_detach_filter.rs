use rvisor_kernel_abi::errno::Errno;

use crate::abi::SOL_SOCKET;
use crate::sockopt::{SockoptTarget, read_only_err};

pub const LEVEL: i32 = SOL_SOCKET;
pub const OPTNAME: i32 = 27;
pub const NAME: &str = "SO_DETACH_FILTER";

pub fn get(_target: &mut dyn SockoptTarget, _out: &mut [u8]) -> Result<usize, Errno> {
    read_only_err()?;
    unreachable!()
}

pub fn set(target: &mut dyn SockoptTarget, _val: &[u8]) -> Result<(), Errno> {
    let opts = target.options_mut();
    if !opts.has_bpf_filter {
        return Err(Errno::ENOENT);
    }
    opts.has_bpf_filter = false;
    Ok(())
}
