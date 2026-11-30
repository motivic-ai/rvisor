//! `capget(2)` / `capset(2)` header decoding (`struct __user_cap_header_struct`).

use rvisor_kernel_abi::errno::Errno;

use crate::SyscallCtx;

const LINUX_CAPABILITY_VERSION_1: u32 = 0x1998_0330;
const LINUX_CAPABILITY_VERSION_2: u32 = 0x2007_1026;
const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;

/// `sizeof(struct __user_cap_data_struct)`: `effective`, `permitted`, `inheritable`.
pub(crate) const CAP_DATA_SIZE: usize = 12;

/// Linux `cap_validate_magic`: the number of data structs the version uses. An
/// unknown version is answered with the preferred one, written back, and `EINVAL`.
pub(crate) fn validate_version(ctx: &SyscallCtx<'_>, header: u64) -> Result<usize, Errno> {
    match ctx.read_u32(header)? {
        LINUX_CAPABILITY_VERSION_1 => Ok(1),
        LINUX_CAPABILITY_VERSION_2 | LINUX_CAPABILITY_VERSION_3 => Ok(2),
        _ => {
            ctx.write_u32(header, LINUX_CAPABILITY_VERSION_3)?;
            Err(Errno::EINVAL)
        }
    }
}
