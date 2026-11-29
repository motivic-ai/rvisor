#![forbid(unsafe_code)]

//! Error and fault-resolution types for `rvisor-kernel-mm`.

use core::fmt;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    BUS_ADRALN, BUS_ADRERR, SEGV_ACCERR, SEGV_MAPERR, SIGBUS, SIGSEGV, SigInfo,
};
use rvisor_kernel_core::{HostError, PlatformError, Prot};
use rvisor_kernel_frames::FrameError;

/// Errors returned by address-space mapping, file content, and virtual-address guest copy operations.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum MmError {
    /// Target `Handle<AddressSpace>` is invalid or stale.
    InvalidAddressSpace,
    /// Target `Handle<FileContent>` is invalid or stale.
    InvalidFileContent,
    /// Target `FileContent` still has active mappings in its reverse map and cannot be destroyed.
    Busy,
    /// Invalid syscall/API argument (zero length, unaligned address, invalid prot/flags, overflow).
    InvalidArgument,
    /// Requested virtual range violates Rule H2 (`low_reserved`, `vdso_reserved`, `stub_reserved`,
    /// or outside `user_mappable`).
    RuleH2Violation,
    /// Attempted to modify or unmap an immutable kernel mapping (e.g., the signal-return trampoline).
    ImmutableMapping,
    /// Range contains an unmapped hole where a full mapping is required (e.g., `mprotect`).
    NotMapped,
    /// `mprotect` would add `PROT_WRITE` to a shared mapping of a read-only file (`EACCES`).
    PermissionDenied,
    /// Target range already overlaps an existing mapping (`MAP_FIXED_NOREPLACE` or ELF segment load).
    Exists,
    /// Exhausted guest virtual address space or host backing memory.
    OutOfMemory,
    /// Virtual-address guest copy encountered an unmapped or non-accessible page (`EFAULT`).
    Fault { addr: u64, copied: usize },
    /// Virtual-address guest copy encountered a file-backed page beyond current EOF (`SIGBUS`/`EFAULT`).
    BusError { addr: u64, copied: usize },
    /// Underlying lazy file backing failed during page-in (`EIO`).
    BackingIo,
    /// Operation or flag combination is not supported.
    Unsupported,
    /// Platform reported an invalid Rule H2 `AddressSpaceLayout` or trampoline configuration.
    InvalidLayout,
    /// Underlying [`rvisor_kernel_core::Host`] error.
    Host(HostError),
    /// Underlying [`rvisor_kernel_frames::ExtentPool`] error.
    Frame(FrameError),
    /// Underlying [`rvisor_kernel_core::Platform`] error.
    Platform(PlatformError),
}

impl MmError {
    /// Map this error onto the corresponding Linux syscall [`Errno`].
    pub const fn to_errno(self) -> Errno {
        match self {
            Self::InvalidAddressSpace
            | Self::InvalidFileContent
            | Self::InvalidArgument
            | Self::InvalidLayout => Errno::EINVAL,
            Self::Busy => Errno::EBUSY,
            Self::RuleH2Violation => Errno::EINVAL,
            Self::ImmutableMapping | Self::PermissionDenied => Errno::EACCES,
            Self::NotMapped | Self::OutOfMemory => Errno::ENOMEM,
            Self::Exists => Errno::EEXIST,
            Self::Fault { .. } | Self::BusError { .. } => Errno::EFAULT,
            Self::BackingIo => Errno::EIO,
            Self::Unsupported => Errno::EINVAL,
            Self::Host(HostError::OutOfMemory)
            | Self::Frame(FrameError::Host(HostError::OutOfMemory))
            | Self::Platform(PlatformError::OutOfMemory) => Errno::ENOMEM,
            Self::Host(_) | Self::Frame(_) | Self::Platform(_) => Errno::EINVAL,
        }
    }

    /// Returns `true` if this error represents a guest memory fault (`Fault` or `BusError`).
    #[inline]
    pub const fn is_fault(self) -> bool {
        matches!(self, Self::Fault { .. } | Self::BusError { .. })
    }
}

impl From<HostError> for MmError {
    fn from(err: HostError) -> Self {
        match err {
            HostError::OutOfMemory => Self::OutOfMemory,
            other => Self::Host(other),
        }
    }
}

impl From<FrameError> for MmError {
    fn from(err: FrameError) -> Self {
        match err {
            FrameError::Host(HostError::OutOfMemory) => Self::OutOfMemory,
            other => Self::Frame(other),
        }
    }
}

impl From<PlatformError> for MmError {
    fn from(err: PlatformError) -> Self {
        match err {
            PlatformError::OutOfMemory => Self::OutOfMemory,
            PlatformError::InvalidAddress => Self::RuleH2Violation,
            other => Self::Platform(other),
        }
    }
}

impl fmt::Display for MmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidAddressSpace => write!(f, "invalid or stale address-space handle"),
            Self::InvalidFileContent => write!(f, "invalid or stale file-content handle"),
            Self::Busy => write!(f, "file content still has active mappings"),
            Self::InvalidArgument => write!(f, "invalid memory-management argument"),
            Self::RuleH2Violation => {
                write!(
                    f,
                    "address range violates Rule H2 guest address-space layout"
                )
            }
            Self::ImmutableMapping => write!(f, "cannot alter immutable kernel mapping"),
            Self::NotMapped => write!(f, "address range contains an unmapped hole"),
            Self::PermissionDenied => write!(f, "shared mapping of a read-only file"),
            Self::Exists => write!(f, "target address range overlaps an existing mapping"),
            Self::OutOfMemory => write!(f, "out of guest virtual space or host memory"),
            Self::Fault { addr, copied } => {
                write!(
                    f,
                    "guest memory fault at {addr:#x} after copying {copied} bytes"
                )
            }
            Self::BusError { addr, copied } => {
                write!(
                    f,
                    "guest bus error (past EOF) at {addr:#x} after copying {copied} bytes"
                )
            }
            Self::BackingIo => write!(f, "file backing I/O error during page-in"),
            Self::Unsupported => write!(f, "unsupported memory-management operation"),
            Self::InvalidLayout => write!(f, "invalid platform layout or trampoline configuration"),
            Self::Host(e) => write!(f, "host error: {e}"),
            Self::Frame(e) => write!(f, "frame pool error: {e}"),
            Self::Platform(e) => write!(f, "platform error: {e}"),
        }
    }
}

impl std::error::Error for MmError {}

/// Outcome of successfully resolving a guest page fault via `MmManager::handle_fault`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum FaultResolution {
    /// Mapped a previously uninstalled page (demand-zero or existing backing) into the platform.
    Mapped { page_va: u64, installed_prot: Prot },
    /// Broke copy-on-write sharing into a fresh private extent and mapped the writable page.
    CowBroken { page_va: u64, installed_prot: Prot },
    /// Upgraded platform protection on an already-unshared backing page via `Platform::protect`.
    Upgraded { page_va: u64, installed_prot: Prot },
    /// Precise fault access was already satisfied by the currently installed protection.
    AlreadyMapped { page_va: u64, installed_prot: Prot },
}

impl FaultResolution {
    /// Returns the guest virtual page address resolved by this fault.
    #[inline]
    pub const fn page_va(self) -> u64 {
        match self {
            Self::Mapped { page_va, .. }
            | Self::CowBroken { page_va, .. }
            | Self::Upgraded { page_va, .. }
            | Self::AlreadyMapped { page_va, .. } => page_va,
        }
    }

    /// Returns the hardware/platform protection now installed on the page.
    #[inline]
    pub const fn installed_prot(self) -> Prot {
        match self {
            Self::Mapped { installed_prot, .. }
            | Self::CowBroken { installed_prot, .. }
            | Self::Upgraded { installed_prot, .. }
            | Self::AlreadyMapped { installed_prot, .. } => installed_prot,
        }
    }

    /// Returns `true` if resolving this fault broke copy-on-write sharing.
    #[inline]
    pub const fn cow_broken(self) -> bool {
        matches!(self, Self::CowBroken { .. })
    }
}

/// Errors returned by guest page-fault resolution.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum FaultError {
    /// Target `Handle<AddressSpace>` is invalid or stale.
    InvalidAddressSpace,
    /// Guest access is not permitted by any mapping; deliver `SIGSEGV` with `code`
    /// (`SEGV_MAPERR` for unmapped address, `SEGV_ACCERR` for permission violation).
    SigSegv { code: i32, addr: u64 },
    /// Guest access targeted a file-backed page completely beyond current file EOF
    /// (or failed backing I/O); deliver `SIGBUS` with `code` (`BUS_ADRERR`).
    SigBus { code: i32, addr: u64 },
    /// Out of host memory while allocating a demand-zero or CoW page.
    OutOfMemory,
    /// Underlying [`rvisor_kernel_frames::ExtentPool`] error.
    Frame(FrameError),
    /// Underlying [`rvisor_kernel_core::Platform`] error.
    Platform(PlatformError),
}

impl FaultError {
    /// Construct a `SIGSEGV` (`SEGV_MAPERR`) error for an unmapped faulting address.
    #[inline]
    pub const fn map_error(addr: u64) -> Self {
        Self::SigSegv {
            code: SEGV_MAPERR,
            addr,
        }
    }

    /// Construct a `SIGSEGV` (`SEGV_ACCERR`) error for a permissions violation.
    #[inline]
    pub const fn access_error(addr: u64) -> Self {
        Self::SigSegv {
            code: SEGV_ACCERR,
            addr,
        }
    }

    /// Construct a `SIGBUS` (`BUS_ADRERR`) error for a file-backed fault past EOF or I/O failure.
    #[inline]
    pub const fn bus_error(addr: u64) -> Self {
        Self::SigBus {
            code: BUS_ADRERR,
            addr,
        }
    }

    /// Convert a `SigSegv` or `SigBus` fault error into a Linux [`SigInfo`] ready for signal delivery.
    pub fn to_siginfo(self) -> Option<SigInfo> {
        match self {
            Self::SigSegv { code, addr } => Some(SigInfo::fault(SIGSEGV, code, addr)),
            Self::SigBus { code, addr } => Some(SigInfo::fault(SIGBUS, code, addr)),
            _ => None,
        }
    }
}

impl From<FrameError> for FaultError {
    fn from(err: FrameError) -> Self {
        match err {
            FrameError::Host(HostError::OutOfMemory) => Self::OutOfMemory,
            other => Self::Frame(other),
        }
    }
}

impl From<PlatformError> for FaultError {
    fn from(err: PlatformError) -> Self {
        match err {
            PlatformError::OutOfMemory => Self::OutOfMemory,
            other => Self::Platform(other),
        }
    }
}

impl fmt::Display for FaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidAddressSpace => write!(f, "invalid or stale address-space handle"),
            Self::SigSegv { code, addr } => {
                let kind = if *code == SEGV_MAPERR {
                    "SEGV_MAPERR"
                } else if *code == SEGV_ACCERR {
                    "SEGV_ACCERR"
                } else {
                    "SIGSEGV"
                };
                write!(f, "guest fault {kind} at {addr:#x}")
            }
            Self::SigBus { code, addr } => {
                let kind = if *code == BUS_ADRERR {
                    "BUS_ADRERR"
                } else if *code == BUS_ADRALN {
                    "BUS_ADRALN"
                } else {
                    "SIGBUS"
                };
                write!(f, "guest fault {kind} at {addr:#x}")
            }
            Self::OutOfMemory => write!(f, "out of memory while resolving guest fault"),
            Self::Frame(e) => write!(f, "frame pool error during fault: {e}"),
            Self::Platform(e) => write!(f, "platform error during fault: {e}"),
        }
    }
}

impl std::error::Error for FaultError {}
