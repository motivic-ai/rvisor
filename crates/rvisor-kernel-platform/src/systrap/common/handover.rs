//! Arch-neutral live stub handover wire constants, slot descriptor, and fd
//! verification helpers shared across systrap backends.

use rvisor_kernel_core::PlatformError;

use super::{errno_to_platform_error, pidfd_exited, try_pidfd_open};
use crate::host::OwnedFd;
use crate::sys;

/// Magic header for `LiveStubExportV1` binary serialization.
// Mirrors `rvisor_protocol::magic::LIVE_STUB_EXPORT_MAGIC` (`"RVSE"`); kernel-platform does not
// depend on `rvisor-protocol` (Rule 1).
pub const LIVE_STUB_EXPORT_MAGIC: [u8; 4] = *b"RVSE";
/// Current wire format version for `LiveStubExportV1`.
pub const LIVE_STUB_EXPORT_VERSION: u16 = 1;
/// Architecture tag for Linux arm64 (`aarch64`) in `LiveStubExportV1`.
pub const LIVE_STUB_ARCH_ARM64: u8 = 1;
/// Architecture tag for Linux x86-64 (`x86_64`) in `LiveStubExportV1`.
pub const LIVE_STUB_ARCH_X86_64: u8 = 2;
/// Lifeline mode 1: MM-thread timed futex + `recvfrom(MSG_PEEK | MSG_DONTWAIT)` on `parent_sock`.
pub const LIVE_STUB_LIFELINE_SOCKET_PEEK: u8 = 1;

/// One parked vCPU thread slot inside a live stub process.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LiveStubSlotV1 {
    pub index: u32,
    pub tid: i32,
}

pub(crate) fn dup_cloexec_std(fd: i32) -> Result<std::os::fd::OwnedFd, PlatformError> {
    use std::os::fd::FromRawFd;
    let dup = sys::fcntl_dupfd_cloexec(fd).map_err(errno_to_platform_error)?;
    // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` just returned a fresh owned file descriptor.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(dup) })
}

pub(crate) fn parse_pidfd_pid(pidfd: i32) -> Result<i32, PlatformError> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{pidfd}"))
        .map_err(|_| PlatformError::InvalidArgument)?;
    info.lines()
        .find_map(|l| l.strip_prefix("Pid:"))
        .map(str::trim)
        .and_then(|v| v.parse::<i32>().ok())
        .filter(|&pid| pid > 0)
        .ok_or(PlatformError::InvalidArgument)
}

pub(crate) fn stat_regular_fd(fd: i32, expected_size: usize) -> Result<u64, PlatformError> {
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::MetadataExt;
    // SAFETY: `fd` is a valid open descriptor owned by the caller; `ManuallyDrop` ensures
    // `File` never closes it.
    let file = core::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
    let meta = file
        .metadata()
        .map_err(|_| PlatformError::InvalidArgument)?;
    if !meta.file_type().is_file() || meta.len() != expected_size as u64 {
        return Err(PlatformError::InvalidArgument);
    }
    Ok(meta.ino())
}

pub(crate) fn verify_socket_fd(fd: i32) -> Result<(), PlatformError> {
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::FileTypeExt;
    // SAFETY: `fd` is a valid open descriptor owned by the caller; `ManuallyDrop` ensures
    // `File` never closes it.
    let file = core::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
    let meta = file
        .metadata()
        .map_err(|_| PlatformError::InvalidArgument)?;
    if !meta.file_type().is_socket() {
        return Err(PlatformError::InvalidArgument);
    }
    Ok(())
}

pub(crate) fn verify_adopted_vcpu_process(stub_pid: i32, tid: i32) -> Option<OwnedFd> {
    let pidfd = try_pidfd_open(tid)?;
    let status = std::fs::read_to_string(format!("/proc/{tid}/status")).ok()?;
    let field = |key: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .map(str::trim)
            .and_then(|v| v.parse::<i32>().ok())
    };
    let ours =
        field("Tgid:") == Some(tid) && field("PPid:") == Some(stub_pid) && !pidfd_exited(&pidfd);
    ours.then_some(pidfd)
}
