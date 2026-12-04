//! Linux DAC (discretionary access control) permission checks for VFS operations.
//!
//! Matches Linux `generic_permission` (`fs/namei.c`):
//! - Owner/group/other mode bits are selected by matching `fsuid == uid`, else
//!   `fsgid == gid`, else other.
//! - On directories: `CAP_DAC_OVERRIDE` grants `MAY_READ | MAY_WRITE | MAY_EXEC`;
//!   `CAP_DAC_READ_SEARCH` grants `MAY_READ | MAY_EXEC`.
//! - On non-directories: `CAP_DAC_READ_SEARCH` grants `MAY_READ` only;
//!   `CAP_DAC_OVERRIDE` grants `MAY_READ | MAY_WRITE`, and grants `MAY_EXEC` only
//!   if at least one execute bit (`0o111`) is set.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_task::{CAP_DAC_OVERRIDE, CAP_DAC_READ_SEARCH, CAP_FOWNER, CAP_FSETID, CapSets};

use crate::abi::is_dir;
use crate::walk::LookupFlags;

/// Execute / directory search permission (`X_OK`).
pub const MAY_EXEC: u32 = 1;
/// Write permission (`W_OK`).
pub const MAY_WRITE: u32 = 2;
/// Read permission (`R_OK`).
pub const MAY_READ: u32 = 4;

/// Caller DAC credentials and relevant filesystem capabilities.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DacCred {
    pub fsuid: u32,
    pub fsgid: u32,
    pub cap_dac_override: bool,
    pub cap_dac_read_search: bool,
    pub cap_fowner: bool,
    pub cap_fsetid: bool,
}

impl DacCred {
    /// Privileged root caller with full DAC, `CAP_FOWNER`, and `CAP_FSETID` capabilities.
    pub const ROOT: Self = Self {
        fsuid: 0,
        fsgid: 0,
        cap_dac_override: true,
        cap_dac_read_search: true,
        cap_fowner: true,
        cap_fsetid: true,
    };

    /// Root caller (`uid=0, gid=0`) with DAC, `CAP_FOWNER`, and `CAP_FSETID` capabilities dropped.
    pub const NO_DAC_CAPS: Self = Self {
        fsuid: 0,
        fsgid: 0,
        cap_dac_override: false,
        cap_dac_read_search: false,
        cap_fowner: false,
        cap_fsetid: false,
    };

    /// Construct from a task's effective capability sets (sandbox runs as `uid=0, gid=0`).
    #[inline]
    pub const fn from_caps(caps: CapSets) -> Self {
        Self::from_caps_and_ids(caps, 0, 0)
    }

    /// Construct from a task's effective capability sets and `(fsuid, fsgid)`.
    #[inline]
    pub const fn from_caps_and_ids(caps: CapSets, fsuid: u32, fsgid: u32) -> Self {
        Self {
            fsuid,
            fsgid,
            cap_dac_override: caps.has_effective(CAP_DAC_OVERRIDE),
            cap_dac_read_search: caps.has_effective(CAP_DAC_READ_SEARCH),
            cap_fowner: caps.has_effective(CAP_FOWNER),
            cap_fsetid: caps.has_effective(CAP_FSETID),
        }
    }

    /// Whether path traversal must check `MAY_EXEC` on intermediate directories.
    #[inline]
    pub const fn needs_search_check(self) -> bool {
        !self.cap_dac_override && !self.cap_dac_read_search
    }

    /// Extra [`LookupFlags`] required during path walks for this caller.
    #[inline]
    pub const fn lookup_flags(self) -> LookupFlags {
        if self.needs_search_check() {
            LookupFlags::CHECK_DAC_SEARCH
        } else {
            LookupFlags::EMPTY
        }
    }

    /// Linux `generic_permission`: check `mask` (`MAY_READ` / `MAY_WRITE` / `MAY_EXEC`)
    /// against an inode's `(mode, uid, gid)`.
    #[inline]
    pub const fn check_inode(self, mode: u32, uid: u32, gid: u32, mask: u32) -> Result<(), Errno> {
        let mask = mask & 0o7;
        if mask == 0 {
            return Ok(());
        }
        let perm_bits = if self.fsuid == uid {
            (mode >> 6) & 0o7
        } else if self.fsgid == gid {
            (mode >> 3) & 0o7
        } else {
            mode & 0o7
        };
        if (mask & !perm_bits) == 0 {
            return Ok(());
        }
        if is_dir(mode) {
            if self.cap_dac_override {
                return Ok(());
            }
            if self.cap_dac_read_search && (mask & MAY_WRITE) == 0 {
                return Ok(());
            }
        } else {
            if self.cap_dac_read_search && mask == MAY_READ {
                return Ok(());
            }
            if self.cap_dac_override && ((mask & MAY_EXEC) == 0 || (mode & 0o111) != 0) {
                return Ok(());
            }
        }
        Err(Errno::EACCES)
    }

    /// Linux `check_sticky` (`fs/namei.c`): when `S_ISVTX` is set on `dir_mode`, only the
    /// directory owner, the entry owner, or a caller with `CAP_FOWNER` may unlink, rmdir, or
    /// rename/replace/exchange the entry.
    #[inline]
    pub const fn check_sticky(
        self,
        dir_mode: u32,
        dir_uid: u32,
        entry_uid: u32,
    ) -> Result<(), Errno> {
        if (dir_mode & crate::abi::S_ISVTX) == 0 {
            return Ok(());
        }
        if self.cap_fowner || self.fsuid == dir_uid || self.fsuid == entry_uid {
            return Ok(());
        }
        Err(Errno::EPERM)
    }
}

/// Clear `S_ISUID` (and `S_ISGID` when `S_IXGRP` is set) on non-directory modes
/// (Linux `should_remove_suid` / `ATTR_KILL_SUID | ATTR_KILL_SGID`).
#[inline]
pub const fn clear_suid_sgid_bits(mode: u32) -> u32 {
    if is_dir(mode) {
        return mode;
    }
    let mut cleared = mode & !crate::abi::S_ISUID;
    if (cleared & 0o010) != 0 {
        cleared &= !crate::abi::S_ISGID;
    }
    cleared
}
