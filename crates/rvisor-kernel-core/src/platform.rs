//! [`Platform`] trait and the plain types it exchanges with kernel crates.

use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs};

/// Opaque identifier of a host memory backing (such as a memfd or cached blob fd).
///
/// Plain data rather than a table handle so `Platform` creates no dependency on
/// `rvisor-kernel-table` or `rvisor-kernel-frames`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct BackingId(pub u64);

/// Contiguous run of bytes inside a host backing region.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ExtentRun {
    pub backing: BackingId,
    pub offset: u64,
    pub len: u64,
}

/// Caching attribute for device MMIO mappings (used when GPU passthrough arrives).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum CacheMode {
    WriteBack = 0,
    WriteCombining = 1,
    Uncached = 2,
}

/// Contiguous device range mapped whole and eagerly (not backed by extents).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DeviceRange {
    pub device_id: u32,
    pub offset: u64,
    pub len: u64,
    pub cache_mode: CacheMode,
}

/// Backing source for [`Platform::map`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum MapSource {
    Extents(ExtentRun),
    Device(DeviceRange),
}

/// Page-aligned guest virtual address range `[start, start + len)`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct GuestRange {
    pub start: u64,
    pub len: u64,
}

impl GuestRange {
    pub const fn new(start: u64, len: u64) -> Self {
        Self { start, len }
    }

    pub const fn end(self) -> Option<u64> {
        self.start.checked_add(self.len)
    }

    pub const fn is_page_aligned(self, page_size: u64) -> bool {
        page_size != 0 && self.start.is_multiple_of(page_size) && self.len.is_multiple_of(page_size)
    }

    pub const fn contains(self, addr: u64) -> bool {
        match self.end() {
            Some(end) => addr >= self.start && addr < end,
            None => false,
        }
    }
}

/// Guest page protection bitmask.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct Prot(pub u8);

impl Prot {
    pub const NONE: Self = Self(0);
    pub const READ: Self = Self(1 << 0);
    pub const WRITE: Self = Self(1 << 1);
    pub const EXEC: Self = Self(1 << 2);

    pub const fn read(self) -> bool {
        self.0 & Self::READ.0 != 0
    }

    pub const fn write(self) -> bool {
        self.0 & Self::WRITE.0 != 0
    }

    pub const fn exec(self) -> bool {
        self.0 & Self::EXEC.0 != 0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

/// Access kind reported on a guest page fault.
///
/// Backends such as `ptrace` cannot distinguish read faults from write faults
/// and report [`Access::UNKNOWN`]; the address space infers writes when the
/// faulting page is already mapped readable.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct Access(pub u8);

impl Access {
    pub const UNKNOWN: Self = Self(0);
    pub const READ: Self = Self(1 << 0);
    pub const WRITE: Self = Self(1 << 1);
    pub const EXEC: Self = Self(1 << 2);

    pub const fn is_imprecise(self) -> bool {
        self.0 == 0
    }
}

/// Signal details surfaced by a platform trap (`SA_SIGINFO` fields).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct SignalInfo {
    pub signo: i32,
    pub code: i32,
    pub addr: u64,
}

/// Reason [`Platform::run`] returned from executing guest code.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Exit {
    /// Guest executed a system call instruction.
    Syscall,
    /// Guest faulted accessing `addr` (`access` may be [`Access::UNKNOWN`]).
    Fault { addr: u64, access: Access },
    /// Guest received a synchronous trap or signal carrying `SignalInfo`.
    Signal(SignalInfo),
    /// Another thread interrupted execution via [`Platform::kick`].
    Kicked,
}

/// Identifier of a virtual CPU context within a [`Platform`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct VcpuId(pub u32);

/// Configuration for creating a new virtual CPU context.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct VcpuConfig {
    pub id: VcpuId,
    /// Guest-observable CPU feature baseline mask.
    pub cpu_feature_mask: [u64; 4],
}

/// Capabilities reported by a [`Platform`] implementation.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PlatformCaps {
    pub arch: ArchKind,
    pub cpu_feature_masking: bool,
    pub native_dirty_tracking: bool,
    pub precise_fault_access: bool,
}

/// Per-VM dirty frame indices returned by platforms with native dirty logging.
///
/// Backends without native dirty tracking return `None` from
/// [`Platform::take_dirty`] and rely on write-protection faults.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DirtyFrames {
    pub frames: Vec<u64>,
}

/// Errors returned by [`Platform`] operations.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PlatformError {
    Unsupported,
    OutOfMemory,
    InvalidAddress,
    InvalidArgument,
    Backend(i32),
}

impl core::fmt::Display for PlatformError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Unsupported => write!(f, "platform operation unsupported"),
            Self::OutOfMemory => write!(f, "platform out of memory"),
            Self::InvalidAddress => write!(f, "guest address violates Rule H2 layout or alignment"),
            Self::InvalidArgument => write!(f, "invalid platform argument"),
            Self::Backend(e) => write!(f, "platform backend error (errno {e})"),
        }
    }
}

impl std::error::Error for PlatformError {}

/// Execution platform boundary implemented by `ptrace`, KVM, and `seccomp-trap`
/// in `rvisor-kernel-platform`.
///
/// Invariants:
/// - [`Self::layout`] MUST match the architecture's fixed Rule H2 layout.
/// - [`Self::protect`] and [`Self::unmap`] return only once no vCPU can observe
///   the previous mapping.
/// - Guest memory reads and writes do not pass through `Platform`: the warden
///   accesses backing extents directly through `rvisor-kernel-mm` and
///   `rvisor-kernel-frames` (recording software dirty bits on every write).
pub trait Platform: Send + Sync {
    type AddressSpace: Send + Sync;
    type Vcpu: Send;

    fn caps(&self) -> PlatformCaps;
    fn layout(&self) -> AddressSpaceLayout;
    fn new_address_space(&self) -> Result<Self::AddressSpace, PlatformError>;
    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<Self::Vcpu, PlatformError>;

    fn map(
        &self,
        space: &Self::AddressSpace,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError>;

    fn protect(
        &self,
        space: &Self::AddressSpace,
        at: GuestRange,
        prot: Prot,
    ) -> Result<(), PlatformError>;

    fn unmap(&self, space: &Self::AddressSpace, at: GuestRange) -> Result<(), PlatformError>;

    fn run(
        &self,
        vcpu: &mut Self::Vcpu,
        space: &Self::AddressSpace,
        regs: &mut Regs,
    ) -> Result<Exit, PlatformError>;

    /// Force an in-flight [`Self::run`] on `vcpu` to return [`Exit::Kicked`].
    ///
    /// Backends MUST latch a kick that arrives before the target vCPU enters
    /// [`Self::run`] so the next `run` returns [`Exit::Kicked`] promptly rather
    /// than losing the wakeup across a stop-the-world or signal-delivery race.
    fn kick(&self, vcpu: VcpuId) -> Result<(), PlatformError>;

    /// Drain platform-native dirty frame logs (VM-wide), or return `None` when
    /// dirty tracking is driven by write-protection faults.
    fn take_dirty(&self) -> Option<DirtyFrames>;
}
