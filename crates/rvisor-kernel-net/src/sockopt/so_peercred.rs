use rvisor_kernel_abi::errno::Errno;

use crate::abi::{PeerCredentials, SOL_SOCKET};
use crate::sockopt::{SockoptTarget, read_only_err};

pub const LEVEL: i32 = SOL_SOCKET;
pub const OPTNAME: i32 = 17;
pub const NAME: &str = "SO_PEERCRED";

pub fn get(target: &mut dyn SockoptTarget, out: &mut [u8]) -> Result<usize, Errno> {
    if out.len() < PeerCredentials::WIRE_LEN {
        return Err(Errno::EINVAL);
    }
    let creds = target.peer_credentials().unwrap_or(PeerCredentials {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    });
    out[..PeerCredentials::WIRE_LEN].copy_from_slice(&creds.to_le_bytes());
    Ok(PeerCredentials::WIRE_LEN)
}

pub fn set(_target: &mut dyn SockoptTarget, _val: &[u8]) -> Result<(), Errno> {
    read_only_err()
}
