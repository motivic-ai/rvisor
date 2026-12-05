//! Object-safe [`Platform`] trait and the plain types it exchanges with kernel crates.

use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, CpuFeatures, FpStateLayout, Regs};

use crate::RegionId;

/// Opaque identifier of a guest address space managed by a [`Platform`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct SpaceId(pub u64);

/// Contiguous run of bytes inside a shareable host backing region.
///
/// `region` MUST refer to a shareable backing region (from [`crate::Host::alloc_backing`]
/// or a registered read-only backing source); passing a private region from
/// [`crate::Host::alloc_region`] returns [`PlatformError::InvalidArgument`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ExtentRun {
    pub region: RegionId,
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
///
/// `id` is a caller-supplied hint/requested identifier. Backends may either
/// echo `cfg.id` (rejecting duplicates with [`PlatformError::InvalidArgument`])
/// or allocate a backend-chosen [`VcpuId`]; callers MUST always use the
/// [`VcpuId`] returned by [`Platform::new_vcpu`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct VcpuConfig {
    pub id: VcpuId,
    /// Guest-observable CPU feature baseline descriptor.
    pub cpu_features: CpuFeatures,
}

/// Capabilities reported by a [`Platform`] implementation.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PlatformCaps {
    pub arch: ArchKind,
    pub cpu_feature_masking: bool,
    pub native_dirty_tracking: bool,
    pub precise_fault_access: bool,
    /// Whether this backend supports [`MapSource::Device`] eager MMIO mappings.
    pub device_mapping: bool,
    /// Whether a [`VcpuId`] created on one OS thread may be driven by [`Platform::run`]
    /// from a different OS thread (false for tracer-pinned `ptrace` backends).
    pub vcpu_thread_movable: bool,
    /// Byte size, alignment, and feature mask of the FP/SIMD/XSAVE state buffer
    /// transferred by [`Platform::get_fp_state`] and [`Platform::set_fp_state`].
    pub fp_state: FpStateLayout,
}

/// Contiguous dirty 4 KiB page range inside a shareable backing [`RegionId`].
///
/// Native dirty-tracking backends (e.g. KVM) translate internal guest-physical
/// frame logs back to `(region, page_offset, page_count)` before returning them
/// to kernel crates; kernel crates never observe guest-physical addresses.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct DirtyRange {
    pub region: RegionId,
    /// Starting 4 KiB page index within `region`.
    pub page_offset: u64,
    /// Number of contiguous dirty 4 KiB pages starting at `page_offset`.
    pub page_count: u64,
}

/// VM-wide dirty memory ranges returned by platforms with native dirty logging.
///
/// Backends without native dirty tracking return `None` from
/// [`Platform::take_dirty`] and rely on write-protection faults.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DirtyFrames {
    pub ranges: Vec<DirtyRange>,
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

/// Object-safe execution platform boundary implemented by `ptrace`, KVM, and
/// `seccomp-trap` in `rvisor-kernel-platform`.
///
/// Invariants:
/// - [`Self::layout`] MUST match the architecture's fixed Rule H2 layout.
/// - [`Self::protect`], [`Self::protect_batch`], and [`Self::unmap`] return only
///   once no vCPU can observe the previous mapping.
/// - [`Self::map`] accepts only shareable backing regions (never private regions
///   from [`crate::Host::alloc_region`]), returning [`PlatformError::InvalidArgument`]
///   otherwise.
/// - [`Self::run`] transfers general registers only; FP/SIMD/XSAVE state is
///   transferred separately via [`Self::get_fp_state`] / [`Self::set_fp_state`].
/// - [`Self::run`] returning reports what the vCPU thread wrote to shared state
///   and does **not** prove the thread is stopped unless the backend enforces it
///   (for example `ptrace` stops and KVM vCPU ioctl returns are kernel-enforced,
///   whereas userspace shared-memory backends such as `seccomp-trap` cannot trust
///   a guest-writable state word alone). Callers that require guest memory to be
///   quiescent before reading or copying it (such as stop-the-world snapshot
///   capture) MUST call [`Self::quiesce`] for each address space after every
///   `run()` on that space has returned.
/// - Whenever [`Self::run`] returns `Ok(Exit::Syscall)`, `Arch::syscall_nr(&regs)`
///   MUST already hold the guest's syscall number (on x86-64, `regs.orig_rax`,
///   populated natively by `ptrace` or via `UserRegs::save_orig_rax()` by KVM /
///   seccomp-trap backends; on arm64, `regs.pt.x[8]`).
/// - Guest memory reads and writes do not pass through `Platform`: the warden
///   accesses backing extents directly through `rvisor-kernel-mm` and
///   `rvisor-kernel-frames` (recording software dirty bits on every write).
/// - If `!self.caps().vcpu_thread_movable`, callers MUST call [`Self::run`],
///   [`Self::get_fp_state`], [`Self::set_fp_state`], [`Self::reset_vcpu`], and
///   [`Self::destroy_vcpu`] from the same OS thread that called [`Self::new_vcpu`].
pub trait Platform: Send + Sync {
    fn caps(&self) -> PlatformCaps;
    fn layout(&self) -> AddressSpaceLayout;
    fn new_address_space(&self) -> Result<SpaceId, PlatformError>;
    fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError>;
    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError>;
    fn destroy_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError>;

    /// Make `vcpu` as [`Self::new_vcpu`] returned it, with the same id and
    /// configuration, so that it can run a different guest task.
    ///
    /// Afterwards nothing an earlier task could leave on the vCPU reaches the next
    /// one: no register or segment state, no cached address space, no latched
    /// [`Self::kick`]. The vCPU holds nothing in any address space it ran in. The
    /// one exception is its FP/SIMD/XSAVE state, which may still be the earlier
    /// task's: the caller calls [`Self::set_fp_state`] before the next [`Self::run`].
    /// The backend may keep host resources that carry no guest state.
    ///
    /// The caller guarantees that no thread is inside [`Self::run`] on `vcpu`, and
    /// makes `vcpu` a target of [`Self::kick`] again only after this returns.
    ///
    /// A backend that returns [`PlatformError::Unsupported`], as the default does,
    /// leaves the vCPU unchanged; the caller destroys it and creates another. After
    /// any other error the vCPU's state is unspecified and the caller destroys it.
    fn reset_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let _ = vcpu;
        Err(PlatformError::Unsupported)
    }

    fn map(
        &self,
        space: SpaceId,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError>;

    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError>;

    /// Update guest page protections for every `(range, prot)` entry in `ops`,
    /// returning only once no vCPU in `space` can observe any previous mapping.
    ///
    /// Semantics match calling [`Self::protect`] on each entry in order, except
    /// backends with out-of-process MM threads (such as `seccomp-trap`) may
    /// amortize IPC round-trips by applying multiple `mprotect` syscalls per
    /// RPC. An empty `ops` slice is a no-op on a valid space. If an entry fails
    /// validation or `mprotect`, an error is returned; earlier entries in `ops`
    /// may already have taken effect.
    fn protect_batch(
        &self,
        space: SpaceId,
        ops: &[(GuestRange, Prot)],
    ) -> Result<(), PlatformError> {
        for &(at, prot) in ops {
            self.protect(space, at, prot)?;
        }
        Ok(())
    }

    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError>;

    fn run(&self, vcpu: VcpuId, space: SpaceId, regs: &mut Regs) -> Result<Exit, PlatformError>;

    /// Prove that no guest vCPU thread in `space` is executing guest code (and
    /// that none can resume executing until the caller next invokes
    /// [`Self::run`]).
    ///
    /// The caller guarantees that no thread is inside [`Self::run`] for any
    /// vCPU in `space` when calling this method and that none will enter
    /// `run()` until the quiescent window ends.
    ///
    /// Backends whose [`Self::run`] return is already kernel-enforced (such as
    /// `ptrace` and KVM) inherit the default no-op implementation. Backends
    /// that exchange exit status over guest-writable memory (such as
    /// `seccomp-trap`) verify via kernel-maintained thread state that every
    /// live vCPU thread in `space` is parked in the stub's wait state and tear
    /// down the space fail-closed if a hostile guest forged an exit while
    /// continuing to execute.
    fn quiesce(&self, space: SpaceId) -> Result<(), PlatformError> {
        let _ = space;
        Ok(())
    }

    /// Copy the vCPU's live FP/SIMD/XSAVE state into `out`.
    ///
    /// `out.len()` MUST be at least `self.caps().fp_state.size as usize`.
    fn get_fp_state(&self, vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError>;

    /// Load `data` into the vCPU's live FP/SIMD/XSAVE state.
    ///
    /// `data.len()` MUST be at least `self.caps().fp_state.size as usize`.
    fn set_fp_state(&self, vcpu: VcpuId, data: &[u8]) -> Result<(), PlatformError>;

    /// Force an in-flight [`Self::run`] on `vcpu` to return [`Exit::Kicked`].
    ///
    /// Backends MUST latch a kick that arrives before the target vCPU enters
    /// [`Self::run`] so the next `run` returns [`Exit::Kicked`] promptly rather
    /// than losing the wakeup across a stop-the-world or signal-delivery race.
    fn kick(&self, vcpu: VcpuId) -> Result<(), PlatformError>;

    /// Enable or disable platform-native dirty page tracking (e.g. KVM dirty logging
    /// during snapshot/pass windows). Backends without native dirty tracking return
    /// [`PlatformError::Unsupported`].
    fn set_dirty_tracking(&self, enabled: bool) -> Result<(), PlatformError>;

    /// Drain platform-native dirty memory ranges (VM-wide, mapped back to
    /// `(region, page_offset, page_count)`), or return `None` when dirty tracking
    /// is disabled or driven by write-protection faults.
    fn take_dirty(&self) -> Option<DirtyFrames>;
}
