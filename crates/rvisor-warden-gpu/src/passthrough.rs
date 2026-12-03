//! Passthrough device framework.
//!
//! Mediates untrusted guest device operations (`open`, `close`, `ioctl`,
//! transient DMA mirror mappings, and edge-triggered poll latches) across the
//! warden/broker boundary without ever exposing guest-writable memory to host
//! device drivers.
//!
//! # TOCTOU Invariant
//!
//! Every `ioctl` follows a strict four-stage pipeline:
//! 1. **Copy-In**: Copy the parameter block once from untrusted [`GuestMemory`]
//!    into a private warden-owned buffer (bounded by [`MAX_IOCTL_PARAM_BYTES`]).
//! 2. **Validate & Translate**: Inspect and rewrite the private copy only.
//! 3. **Broker Dispatch**: Issue the ioctl through [`BrokerTransport`] against
//!    the private buffer staged in the broker's parameter arena.
//! 4. **Copy-Out**: Filter/translate the response in the private buffer and
//!    copy it back to [`GuestMemory`].
//!
//! Concurrent guest writes to the guest virtual address while the ioctl is in
//! flight cannot alter the bytes seen by the validator or the host driver.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use rvisor_kernel_core::{ExtentRun, Prot};

use crate::pinned::AddressSpaceId;

/// Hard upper bound on a single ioctl parameter block (1 MiB).
///
/// Refuses oversized debug controls (such as 1 GiB driver dump ioctls) before
/// reading guest memory or touching the broker.
pub const MAX_IOCTL_PARAM_BYTES: usize = 1024 * 1024;

/// Guest-visible file descriptor referencing a proxied device node.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct GuestFd(pub u32);

/// Host-side descriptor number inside the per-sandbox device broker.
///
/// Broker descriptors live exclusively in the warden's host-resource side
/// table and are never persisted as raw FDs inside kernel tables.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct BrokerFdId(pub u32);

/// Identifier for a transient extent mirror mapping inside the broker.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct TransientMapId(pub u64);

/// Descriptor of a transient extent mirror mapping inside the broker address space.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TransientMapping {
    pub id: TransientMapId,
    /// Virtual address inside the broker process where the extent is mirrored.
    pub broker_va: u64,
    /// Mapped length in bytes.
    pub len: u64,
}

/// Bitmask of enabled device capabilities for capability-segmented ioctl filtering.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct CapabilityMask(pub u32);

impl CapabilityMask {
    pub const NONE: Self = Self(0);
    pub const COMPUTE: Self = Self(1 << 0);
    pub const UTILITY: Self = Self(1 << 1);
    pub const GRAPHICS: Self = Self(1 << 2);
    pub const VIDEO: Self = Self(1 << 3);
    pub const MIG: Self = Self(1 << 4);
    pub const PROFILING: Self = Self(1 << 5);

    /// Default capability set enabled for compute GPU sandboxes.
    pub const DEFAULT_COMPUTE: Self = Self(Self::COMPUTE.0 | Self::UTILITY.0);

    /// Returns the union of two capability masks.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns `true` if `self` includes all bits in `required`.
    pub const fn contains(self, required: Self) -> bool {
        (self.0 & required.0) == required.0
    }

    /// Returns `true` if `self` and `other` share at least one capability bit.
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    /// Returns `true` if no capabilities are set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// Kind of virtualized passthrough character device exposed to the guest.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum VirtualDeviceKind {
    /// Control device (`/dev/nvidiactl`).
    NvidiaCtl,
    /// Per-GPU frontend device (`/dev/nvidia<virtual_minor>`).
    NvidiaGpu { virtual_minor: u32 },
    /// Unified virtual memory device (`/dev/nvidia-uvm`).
    NvidiaUvm,
    /// MIG capability device (`/dev/nvidia-caps/nvidia-cap<cap_minor>`).
    NvidiaCaps { cap_minor: u32 },
    /// Generic passthrough character device for extensibility.
    Custom { kind_id: u32, virtual_minor: u32 },
}

/// Direction policy for copying ioctl parameter blocks across the guest boundary.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct IoctlCopyPolicy {
    pub copy_in: bool,
    pub copy_out: bool,
}

impl IoctlCopyPolicy {
    pub const NONE: Self = Self {
        copy_in: false,
        copy_out: false,
    };
    pub const WRITE_ONLY: Self = Self {
        copy_in: true,
        copy_out: false,
    };
    pub const READ_ONLY: Self = Self {
        copy_in: false,
        copy_out: true,
    };
    pub const READ_WRITE: Self = Self {
        copy_in: true,
        copy_out: true,
    };
}

/// Active vs standby attachment role of a warden against the device broker.
///
/// During blue-green warden upgrades, the standby warden may receive descriptors
/// and inspect state, but MUST NOT issue ioctls or take latched poll events
/// until commit.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BrokerRole {
    Active,
    Standby,
}

/// Side-table entry mapping a guest device FD to its broker handle and metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PassthroughFd {
    pub guest_fd: GuestFd,
    pub broker_fd: BrokerFdId,
    pub device_kind: VirtualDeviceKind,
    pub virtual_minor: u32,
    pub capabilities: CapabilityMask,
    pub open_flags: u32,
    /// Marks a descriptor whose state cannot be checkpointed.
    pub non_savable: bool,
    /// Marks a `/dev/nvidia-uvm` descriptor that had live mappings before a warden upgrade
    /// whose `MappingHold`s were not transferred.
    pub uvm_mappings_untracked: bool,
}

/// Errors returned by the passthrough device framework and broker boundary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PassthroughError {
    /// Guest virtual address range could not be read or written.
    GuestMemoryFault { addr: u64, len: usize },
    /// Parameter block exceeds [`MAX_IOCTL_PARAM_BYTES`] or broker arena capacity.
    ParamTooLarge { len: usize, max: usize },
    /// Broker arena is temporarily exhausted by concurrent in-flight ioctls.
    ArenaExhausted { requested: usize, capacity: usize },
    /// Guest file descriptor does not exist in the passthrough side table.
    UnknownGuestFd(GuestFd),
    /// Broker file descriptor does not exist.
    UnknownBrokerFd(BrokerFdId),
    /// Device path or minor is not assigned to this sandbox.
    DeviceNotAssigned(String),
    /// Ioctl command is not on the allowlist or requires a missing capability.
    IoctlDenied {
        request: u64,
        required: CapabilityMask,
    },
    /// Validation of the copied-in parameter block failed before dispatch.
    ValidationFailed(String),
    /// Broker rejected the operation or returned an OS errno.
    BrokerErrno { op: &'static str, errno: i32 },
    /// Operation is forbidden while attached to the broker in [`BrokerRole::Standby`].
    StandbyRoleViolation(&'static str),
    /// Warden connection was demoted or is no longer the active broker attachment.
    BrokerNotActive(&'static str),
    /// Lease-deadline fence fired; wait aborted immediately without hanging.
    Fenced,
    /// Quiesced wait for in-flight ioctls timed out.
    DrainTimedOut { remaining: usize },
    /// Invalid or malformed request argument.
    InvalidArgument(String),
}

impl fmt::Display for PassthroughError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GuestMemoryFault { addr, len } => {
                write!(f, "guest memory fault at 0x{addr:x} (len {len})")
            }
            Self::ParamTooLarge { len, max } => {
                write!(
                    f,
                    "ioctl parameter block too large: {len} bytes exceeds cap of {max} bytes"
                )
            }
            Self::ArenaExhausted {
                requested,
                capacity,
            } => write!(
                f,
                "broker parameter arena exhausted: requested {requested} bytes (capacity {capacity})"
            ),
            Self::UnknownGuestFd(fd) => write!(f, "unknown guest passthrough fd {}", fd.0),
            Self::UnknownBrokerFd(fd) => write!(f, "unknown broker fd {}", fd.0),
            Self::DeviceNotAssigned(dev) => write!(f, "device not assigned to sandbox: {dev}"),
            Self::IoctlDenied { request, required } => write!(
                f,
                "ioctl 0x{request:x} denied (required capabilities: 0x{:x})",
                required.0
            ),
            Self::ValidationFailed(msg) => write!(f, "ioctl parameter validation failed: {msg}"),
            Self::BrokerErrno { op, errno } => {
                write!(f, "broker operation `{op}` failed with errno {errno}")
            }
            Self::StandbyRoleViolation(op) => {
                write!(f, "operation `{op}` forbidden while attached as standby")
            }
            Self::BrokerNotActive(op) => {
                write!(
                    f,
                    "operation `{op}` rejected because warden is no longer active"
                )
            }
            Self::Fenced => write!(f, "passthrough device fenced by lease deadline"),
            Self::DrainTimedOut { remaining } => {
                write!(
                    f,
                    "timed out waiting for {remaining} in-flight device ioctl(s)"
                )
            }
            Self::InvalidArgument(msg) => write!(f, "invalid passthrough argument: {msg}"),
        }
    }
}

impl std::error::Error for PassthroughError {}

/// Safe boundary representing untrusted guest virtual memory.
///
/// Implementations may be concurrently mutated by hostile guest threads at any
/// time. All passthrough code MUST copy parameter bytes out of `GuestMemory`
/// exactly once into a private buffer before validating them.
pub trait GuestMemory: Send + Sync {
    /// Copy `buf.len()` bytes starting at guest virtual address `addr`.
    fn read_bytes(&self, addr: u64, buf: &mut [u8]) -> Result<(), PassthroughError>;

    /// Copy `data` into guest virtual memory starting at `addr`.
    fn write_bytes(&self, addr: u64, data: &[u8]) -> Result<(), PassthroughError>;

    /// Pins the page-aligned guest range `[addr, addr + len)` for a driver that keeps its
    /// pages for DMA through a broker mapping (`write`: the pin needs write access). Until
    /// the returned pin is dropped, the range's backing is its one extent, shared with no
    /// other mapping (copy-on-write broken before returning), and a munmap, fork, move or
    /// snapshot of the range must neither move nor reuse those pages.
    fn pin_backing(&self, addr: u64, len: u64, write: bool) -> Result<GuestPin, PassthroughError> {
        let _ = (addr, len, write);
        Err(PassthroughError::InvalidArgument(
            "guest memory has no region backing".into(),
        ))
    }

    /// Pins the page-aligned guest range `[addr, addr + len)` as an ordered sequence of
    /// one or more contiguous backing [`GuestPin`] runs whose lengths sum to `len`.
    ///
    /// Implementations that back a guest VMA across multiple regions or non-contiguous
    /// offsets override this to return each pinned extent run in virtual-address order.
    /// The default delegates to [`Self::pin_backing`] for single-extent ranges.
    fn pin_backing_runs(
        &self,
        addr: u64,
        len: u64,
        write: bool,
    ) -> Result<Vec<GuestPin>, PassthroughError> {
        Ok(vec![self.pin_backing(addr, len, write)?])
    }
}

/// A pinned guest range ([`GuestMemory::pin_backing`]); dropping it releases the pin.
pub struct GuestPin {
    pub extent: ExtentRun,
    pub space: AddressSpaceId,
    release: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl GuestPin {
    /// `release` runs once, when the pin is dropped.
    pub fn new(
        extent: ExtentRun,
        space: AddressSpaceId,
        release: impl FnOnce() + Send + Sync + 'static,
    ) -> Self {
        Self {
            extent,
            space,
            release: Some(Box::new(release)),
        }
    }
}

impl Drop for GuestPin {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

impl fmt::Debug for GuestPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GuestPin")
            .field("extent", &self.extent)
            .field("space", &self.space)
            .finish_non_exhaustive()
    }
}

/// Blocking source of broker poll-readiness notifications. It does not borrow the
/// transport, so a thread waiting on it never keeps the broker connection open.
pub trait PollNotifier: Send {
    /// Blocks until the broker may have latched readiness on some armed descriptor;
    /// `false` once no further notification can arrive (the broker connection ended).
    fn wait(&mut self) -> bool;
}

/// Maps a descriptor number a guest embedded in an ioctl struct to the passthrough
/// descriptor it names in the calling task's descriptor table.
pub trait GuestFdTable {
    fn resolve(&self, guest_fd: i32) -> Option<GuestFd>;
}

impl<F: Fn(i32) -> Option<GuestFd>> GuestFdTable for F {
    fn resolve(&self, guest_fd: i32) -> Option<GuestFd> {
        self(guest_fd)
    }
}

/// [`GuestFdTable`] for callers whose guest descriptor numbers are the [`GuestFd`]s themselves.
pub fn identity_fd_table(guest_fd: i32) -> Option<GuestFd> {
    u32::try_from(guest_fd).ok().map(GuestFd)
}

/// A broker descriptor the broker writes as a 4-byte `int` at `offset` of a [`StagedIoctl`]
/// block, on its private copy only.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct FdPatch {
    pub offset: usize,
    pub fd: BrokerFdId,
}

/// Offset of the nested struct in a staged `[primary | nested]` block.
pub const fn staged_nested_offset(primary_len: usize) -> usize {
    primary_len.next_multiple_of(64)
}

/// Ioctl parameters staged as one block: `primary`, then (at
/// [`staged_nested_offset`]) the optional nested struct its 8-byte pointer field
/// references.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StagedIoctl {
    pub primary: Vec<u8>,
    /// `(pointer field offset in primary, nested bytes)`.
    pub nested: Option<(usize, Vec<u8>)>,
    /// Block offset (primary or nested) of a broker descriptor written by the broker.
    pub fd_patch: Option<FdPatch>,
}

impl StagedIoctl {
    /// Total staged block length.
    pub fn block_len(&self) -> usize {
        match &self.nested {
            Some((_, n)) => staged_nested_offset(self.primary.len()) + n.len(),
            None => self.primary.len(),
        }
    }

    /// Checks field ranges and returns `(pointer range, fd range)` inside the block.
    pub fn ranges(&self) -> Result<StagedRanges, PassthroughError> {
        let invalid =
            |what: &str| PassthroughError::InvalidArgument(format!("staged ioctl {what}"));
        if self.primary.is_empty() {
            return Err(invalid("needs a non-empty primary struct"));
        }
        let ptr = match &self.nested {
            Some((off, _)) if off % 8 == 0 && off + 8 <= self.primary.len() => Some(*off..off + 8),
            Some(_) => return Err(invalid("pointer field outside primary")),
            None => None,
        };
        let fd = match self.fd_patch {
            Some(p) if p.offset % 4 == 0 && p.offset + 4 <= self.block_len() => {
                Some(p.offset..p.offset + 4)
            }
            Some(_) => return Err(invalid("descriptor field outside block")),
            None => None,
        };
        if let (Some(p), Some(f)) = (&ptr, &fd)
            && p.start < f.end
            && f.start < p.end
        {
            return Err(invalid("descriptor overlaps pointer field"));
        }
        Ok(StagedRanges { ptr, fd })
    }

    /// Splits a staged block back into `primary` and `nested`.
    pub fn read_back(&mut self, block: &[u8]) {
        let p = self.primary.len();
        self.primary.copy_from_slice(&block[..p]);
        if let Some((_, nested)) = &mut self.nested {
            let off = staged_nested_offset(p);
            let n = nested.len();
            nested.copy_from_slice(&block[off..off + n]);
        }
    }

    /// Lays `primary` and `nested` out as one block (pointer and descriptor fields untouched).
    pub fn to_block(&self) -> Vec<u8> {
        let mut block = vec![0u8; self.block_len()];
        block[..self.primary.len()].copy_from_slice(&self.primary);
        if let Some((_, nested)) = &self.nested {
            let off = staged_nested_offset(self.primary.len());
            block[off..off + nested.len()].copy_from_slice(nested);
        }
        block
    }
}

/// Ioctl parameters staged as one block whose structs point at each other: for each
/// `(field, target)` in `ptrs`, the 8-byte field at block offset `field` holds the broker
/// address of block offset `target`, only in what the driver sees.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StagedBlock {
    pub bytes: Vec<u8>,
    pub ptrs: Vec<(usize, usize)>,
}

impl StagedBlock {
    pub fn new(primary: Vec<u8>) -> Self {
        Self {
            bytes: primary,
            ptrs: Vec::new(),
        }
    }

    /// Appends `buf` (64-byte aligned) as the target of the pointer field at `field`
    /// and returns its block offset.
    pub fn push(&mut self, field: usize, buf: &[u8]) -> usize {
        let off = self.bytes.len().next_multiple_of(64);
        self.bytes.resize(off, 0);
        self.bytes.extend_from_slice(buf);
        self.ptrs.push((field, off));
        off
    }

    /// Every pointer field must lie inside the block, 8-byte aligned, apart from the others.
    pub fn check(&self) -> Result<(), PassthroughError> {
        let len = self.bytes.len();
        let mut fields: Vec<usize> = self.ptrs.iter().map(|p| p.0).collect();
        fields.sort_unstable();
        let apart = fields.windows(2).all(|w| w[0] + 8 <= w[1]);
        let inside = self
            .ptrs
            .iter()
            .all(|&(f, t)| f % 8 == 0 && f.checked_add(8).is_some_and(|e| e <= len) && t < len);
        if len == 0 || !apart || !inside {
            return Err(PassthroughError::InvalidArgument(
                "staged block pointer field out of place".into(),
            ));
        }
        Ok(())
    }
}

/// Validated byte ranges of a [`StagedIoctl`]'s pointer and descriptor fields.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StagedRanges {
    pub ptr: Option<std::ops::Range<usize>>,
    pub fd: Option<std::ops::Range<usize>>,
}

/// Safe abstraction over the per-sandbox device broker (`rvisor-warden-gpuio` or mock).
///
/// The broker knows no driver ABI: it holds host device descriptors, maps the
/// shared parameter arena at a fixed address, creates transient extent mirrors
/// for pinning ioctls, and latches edge-triggered poll readiness.
pub trait BrokerTransport: Send + Sync {
    /// Abandon the connection of a killed sandbox. The default does nothing.
    /// The gpuio transport permanently closes its attached client and interrupts
    /// outstanding control calls and ring ioctls.
    fn abandon_broker(&self) {}

    /// Open a host device node inside the broker process.
    fn open_device(&self, path: &str, flags: u32) -> Result<BrokerFdId, PassthroughError>;

    /// Close a broker-held file descriptor.
    fn close_fd(&self, fd: BrokerFdId) -> Result<(), PassthroughError>;

    /// Issue an ioctl on `fd` using the private parameter bytes staged at `arena_offset`.
    ///
    /// On success, `param_buf` contains the driver's output parameter bytes and
    /// the return value is the ioctl's non-negative return code.
    fn ioctl(
        &self,
        fd: BrokerFdId,
        request: u64,
        arena_offset: u64,
        param_buf: &mut [u8],
    ) -> Result<i32, PassthroughError>;

    /// Import an external descriptor token into the broker's descriptor table.
    fn import_fd(&self, external_fd: u32) -> Result<BrokerFdId, PassthroughError>;

    /// Export a broker descriptor token to the warden or stub.
    fn export_fd(&self, fd: BrokerFdId) -> Result<u32, PassthroughError>;

    /// A duplicate of the broker's descriptor `fd` for the platform to map into a guest
    /// (`MapSource::Device`); brokers that cannot hand one out refuse.
    #[cfg(unix)]
    fn export_device_fd(&self, fd: BrokerFdId) -> Result<std::os::fd::OwnedFd, PassthroughError> {
        Err(PassthroughError::UnknownBrokerFd(fd))
    }

    /// Mirror an extent into the broker's address space for the duration of a pin ioctl.
    fn map_transient(
        &self,
        extent: ExtentRun,
        prot: Prot,
    ) -> Result<TransientMapping, PassthroughError>;

    /// Mirror an ordered sequence of extents contiguously into a single virtual
    /// address span inside the broker's address space.
    ///
    /// Transports backed by `rvisor-warden-gpuio` map multi-extent ranges into one
    /// contiguous broker VA via `MapTransientScatter` and single-extent ranges via
    /// `MapTransient`.
    fn map_transient_runs(
        &self,
        extents: &[ExtentRun],
        prot: Prot,
    ) -> Result<TransientMapping, PassthroughError> {
        match extents {
            [single] => self.map_transient(*single, prot),
            [] => Err(PassthroughError::InvalidArgument(
                "map_transient_runs requires at least one extent".into(),
            )),
            _ => Err(PassthroughError::InvalidArgument(
                "broker transport does not support multi-extent transient mappings".into(),
            )),
        }
    }

    /// Tear down a transient extent mirror mapping immediately after pinning completes.
    fn unmap_transient(&self, id: TransientMapId) -> Result<(), PassthroughError>;

    /// Arm an edge-triggered poll watch on `fd` for the given event mask.
    fn arm_poll(&self, fd: BrokerFdId, events: u32) -> Result<(), PassthroughError>;

    /// Take (read and clear) the latched poll readiness bits for `fd`.
    fn take_poll_latch(&self, fd: BrokerFdId) -> Result<u32, PassthroughError>;

    /// Notifications that some [`Self::arm_poll`] latch may be set: `Ok(None)` if this transport
    /// does not supply them. At most one per transport; a second call fails.
    fn poll_notifier(&self) -> Result<Option<Box<dyn PollNotifier>>, PassthroughError> {
        Ok(None)
    }

    /// Fixed base virtual address where the broker maps its shared parameter arena.
    fn arena_base(&self) -> u64;

    /// Capacity in bytes of the broker's shared parameter arena.
    fn arena_capacity(&self) -> usize;

    /// Issue an ioctl whose `primary` struct embeds a 64-bit user pointer at
    /// `ptr_field_offset` pointing to `nested`.
    ///
    /// Stages `[primary | aligned_nested]` contiguously in the broker's
    /// fixed-address arena, writes the exact broker-space VA of `nested` (or
    /// `0` when `nested` is empty) into the pointer field, executes the ioctl,
    /// copies back `primary` and `nested` only when `ret >= 0`, and restores
    /// `primary`'s original pointer field so broker VAs never escape.
    fn ioctl_with_nested_arena(
        &self,
        fd: BrokerFdId,
        request: u64,
        primary: &mut [u8],
        ptr_field_offset: usize,
        nested: &mut [u8],
    ) -> Result<i32, PassthroughError> {
        let ptr_end = ptr_field_offset.checked_add(8).ok_or_else(|| {
            PassthroughError::InvalidArgument("nested pointer field offset overflow".into())
        })?;
        if ptr_end > primary.len() {
            return Err(PassthroughError::InvalidArgument(format!(
                "nested pointer field [{ptr_field_offset}..{ptr_end}) out of bounds for primary len {}",
                primary.len()
            )));
        }
        let mut orig_ptr = [0u8; 8];
        orig_ptr.copy_from_slice(&primary[ptr_field_offset..ptr_end]);

        let effective_cap = MAX_IOCTL_PARAM_BYTES.min(self.arena_capacity());
        let (nested_rel_offset, total_len) = if nested.is_empty() {
            (0usize, primary.len())
        } else {
            let rel = primary.len().checked_next_multiple_of(64).ok_or(
                PassthroughError::ParamTooLarge {
                    len: primary.len(),
                    max: effective_cap,
                },
            )?;
            let total = rel
                .checked_add(nested.len())
                .ok_or(PassthroughError::ParamTooLarge {
                    len: usize::MAX,
                    max: effective_cap,
                })?;
            (rel, total)
        };
        if total_len > effective_cap {
            return Err(PassthroughError::ParamTooLarge {
                len: total_len,
                max: effective_cap,
            });
        }

        let mut combined = vec![0u8; total_len];
        combined[..primary.len()].copy_from_slice(primary);
        let nested_va = if nested.is_empty() {
            0u64
        } else {
            combined[nested_rel_offset..nested_rel_offset + nested.len()].copy_from_slice(nested);
            self.arena_base()
                .checked_add(nested_rel_offset as u64)
                .ok_or_else(|| {
                    PassthroughError::InvalidArgument("nested arena VA overflow".into())
                })?
        };
        combined[ptr_field_offset..ptr_end].copy_from_slice(&nested_va.to_le_bytes());

        let ret = self.ioctl(fd, request, 0, &mut combined)?;
        if ret >= 0 {
            primary.copy_from_slice(&combined[..primary.len()]);
            primary[ptr_field_offset..ptr_end].copy_from_slice(&orig_ptr);
            if !nested.is_empty() {
                nested.copy_from_slice(
                    &combined[nested_rel_offset..nested_rel_offset + nested.len()],
                );
            }
        }
        Ok(ret)
    }

    /// Issue an ioctl on a [`StagedIoctl`] block: the nested pointer field holds the
    /// nested struct's broker VA and the descriptor field holds `fd_patch.fd`, both
    /// only in what the driver sees. When `ret >= 0`, `staged` receives the driver's
    /// output with both fields restored to the caller's original bytes.
    ///
    /// The default emulates the broker in-process for mocks.
    fn ioctl_staged(
        &self,
        fd: BrokerFdId,
        request: u64,
        staged: &mut StagedIoctl,
    ) -> Result<i32, PassthroughError> {
        let ranges = staged.ranges()?;
        let cap = MAX_IOCTL_PARAM_BYTES.min(self.arena_capacity());
        let len = staged.block_len();
        if len > cap {
            return Err(PassthroughError::ParamTooLarge { len, max: cap });
        }
        let orig = staged.to_block();
        let mut block = orig.clone();
        if let Some(r) = &ranges.ptr {
            let va = self.arena_base() + staged_nested_offset(staged.primary.len()) as u64;
            block[r.clone()].copy_from_slice(&va.to_le_bytes());
        }
        if let (Some(r), Some(p)) = (&ranges.fd, staged.fd_patch) {
            block[r.clone()].copy_from_slice(&p.fd.0.to_le_bytes());
        }
        let ret = self.ioctl(fd, request, 0, &mut block)?;
        if ret >= 0 {
            for r in [ranges.ptr, ranges.fd].into_iter().flatten() {
                block[r.clone()].copy_from_slice(&orig[r]);
            }
            staged.read_back(&block);
        }
        Ok(ret)
    }

    /// Issue an ioctl on a [`StagedBlock`]. When `ret >= 0`, `block.bytes` receives the
    /// driver's output with every pointer field restored to the caller's bytes; otherwise
    /// it is left as it was.
    ///
    /// The default emulates the broker in-process for mocks.
    fn ioctl_block(
        &self,
        fd: BrokerFdId,
        request: u64,
        block: &mut StagedBlock,
    ) -> Result<i32, PassthroughError> {
        block.check()?;
        let cap = MAX_IOCTL_PARAM_BYTES.min(self.arena_capacity());
        let len = block.bytes.len();
        if len > cap {
            return Err(PassthroughError::ParamTooLarge { len, max: cap });
        }
        let mut staged = block.bytes.clone();
        for &(field, target) in &block.ptrs {
            let va = self.arena_base() + target as u64;
            staged[field..field + 8].copy_from_slice(&va.to_le_bytes());
        }
        let ret = self.ioctl(fd, request, 0, &mut staged)?;
        if ret >= 0 {
            for &(field, _) in &block.ptrs {
                staged[field..field + 8].copy_from_slice(&block.bytes[field..field + 8]);
            }
            block.bytes = staged;
        }
        Ok(ret)
    }
}

/// Hook invoked by [`PassthroughDevice::dispatch_ioctl`] to check allowlists,
/// validate/translate the private copy-in buffer, and post-process the driver's
/// response before copy-out.
pub trait IoctlTranslator {
    /// Check allowlist & capabilities and return the copy policy for this ioctl.
    fn check_allowed(
        &mut self,
        fd: &PassthroughFd,
        request: u64,
        param_len: usize,
    ) -> Result<IoctlCopyPolicy, PassthroughError>;

    /// Validate and translate the private copy-in parameter block before broker dispatch.
    ///
    /// `arena_va` is the broker virtual address (`arena_base + arena_offset`) at
    /// which this parameter block is staged.
    fn translate_in(
        &mut self,
        fd: &PassthroughFd,
        request: u64,
        arena_va: u64,
        param_buf: &mut [u8],
    ) -> Result<(), PassthroughError>;

    /// Filter and translate the driver's output parameter block before copy-out.
    fn translate_out(
        &mut self,
        fd: &PassthroughFd,
        request: u64,
        ioctl_ret: i32,
        param_buf: &mut [u8],
    ) -> Result<(), PassthroughError>;
}

/// Simple capability-based ioctl filter table mapping `(device_kind_tag, request)`
/// to required capabilities and copy policy.
#[derive(Clone, Debug, Default)]
pub struct CapabilityIoctlFilter {
    rules: BTreeMap<u64, (CapabilityMask, IoctlCopyPolicy)>,
}

impl CapabilityIoctlFilter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Allow `request` when the open descriptor holds all bits in `required`.
    pub fn allow(&mut self, request: u64, required: CapabilityMask, policy: IoctlCopyPolicy) {
        self.rules.insert(request, (required, policy));
    }

    /// Check whether `request` is allowed for `held_caps`.
    pub fn check(
        &self,
        request: u64,
        held_caps: CapabilityMask,
    ) -> Result<IoctlCopyPolicy, PassthroughError> {
        let Some(&(required, policy)) = self.rules.get(&request) else {
            return Err(PassthroughError::IoctlDenied {
                request,
                required: CapabilityMask::NONE,
            });
        };
        if !held_caps.contains(required) {
            return Err(PassthroughError::IoctlDenied { request, required });
        }
        Ok(policy)
    }
}

/// RAII guard that guarantees a transient broker mirror mapping is unmapped
/// even on error or panic.
pub struct TransientMirrorGuard<'a, B: BrokerTransport> {
    broker: &'a B,
    mapping: TransientMapping,
    released: bool,
}

impl<'a, B: BrokerTransport> TransientMirrorGuard<'a, B> {
    /// Return the underlying transient mapping metadata (including broker VA).
    pub const fn mapping(&self) -> TransientMapping {
        self.mapping
    }

    /// Explicitly unmap the transient mirror and propagate any broker error.
    pub fn unmap(mut self) -> Result<(), PassthroughError> {
        self.released = true;
        self.broker.unmap_transient(self.mapping.id)
    }
}

impl<B: BrokerTransport> Drop for TransientMirrorGuard<'_, B> {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.broker.unmap_transient(self.mapping.id);
        }
    }
}

/// Contiguous free-list allocator for non-overlapping slices inside the broker's
/// shared parameter arena, ensuring concurrent in-flight ioctls never collide.
#[derive(Debug)]
struct ArenaAllocator {
    capacity: usize,
    /// Sorted list of free `[start, len)` intervals.
    free: Vec<(usize, usize)>,
}

impl ArenaAllocator {
    fn new(capacity: usize) -> Self {
        let free = if capacity > 0 {
            vec![(0, capacity)]
        } else {
            Vec::new()
        };
        Self { capacity, free }
    }

    fn alloc(&mut self, size: usize) -> Result<(usize, usize), PassthroughError> {
        // Align allocations to 64 bytes (cache-line / pointer-safe alignment), min 64 bytes.
        let aligned =
            size.max(64)
                .checked_next_multiple_of(64)
                .ok_or(PassthroughError::ParamTooLarge {
                    len: size,
                    max: self.capacity,
                })?;
        for idx in 0..self.free.len() {
            let (start, len) = self.free[idx];
            if len >= aligned {
                if len == aligned {
                    self.free.remove(idx);
                } else {
                    self.free[idx] = (start + aligned, len - aligned);
                }
                return Ok((start, aligned));
            }
        }
        Err(PassthroughError::ArenaExhausted {
            requested: aligned,
            capacity: self.capacity,
        })
    }

    fn release(&mut self, start: usize, len: usize) {
        if len == 0 {
            return;
        }
        let pos = self
            .free
            .binary_search_by_key(&start, |&(s, _)| s)
            .unwrap_or_else(|p| p);
        self.free.insert(pos, (start, len));

        // Coalesce with next interval.
        if pos + 1 < self.free.len() {
            let (s0, l0) = self.free[pos];
            let (s1, l1) = self.free[pos + 1];
            if s0 + l0 == s1 {
                self.free[pos] = (s0, l0 + l1);
                self.free.remove(pos + 1);
            }
        }
        // Coalesce with previous interval.
        if pos > 0 {
            let (s0, l0) = self.free[pos - 1];
            let (s1, l1) = self.free[pos];
            if s0 + l0 == s1 {
                self.free[pos - 1] = (s0, l0 + l1);
                self.free.remove(pos);
            }
        }
    }
}

struct ArenaLease<'a> {
    alloc: &'a Mutex<ArenaAllocator>,
    offset: usize,
    len: usize,
}

impl Drop for ArenaLease<'_> {
    fn drop(&mut self) {
        let mut guard = self.alloc.lock().unwrap_or_else(|e| e.into_inner());
        guard.release(self.offset, self.len);
    }
}

/// Bitmask bits for [`InFlightTracker::fence_bits`].
const LEASE_FENCE_BIT: u8 = 1 << 0;
const UPGRADE_FENCE_BIT: u8 = 1 << 1;
const ABANDONED_FENCE_BIT: u8 = 1 << 2;

/// Tracks in-flight host driver ioctls and distinguishes:
/// - **Quiesced snapshot drain**: waits for in-flight non-restartable ioctls to finish.
/// - **Urgent lease-deadline fence**: wakes all waiters immediately and refuses new ioctls.
/// - **Blue-green upgrade quiesce fence**: independently fences new ioctls during warden
///   handover without ever clearing a concurrent lease-deadline fence.
#[derive(Debug)]
pub struct InFlightTracker {
    state: Mutex<InFlightState>,
    cv: Condvar,
    fence_bits: AtomicU8,
}

#[derive(Debug, Default)]
struct InFlightState {
    in_flight: usize,
}

impl Default for InFlightTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl InFlightTracker {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(InFlightState { in_flight: 0 }),
            cv: Condvar::new(),
            fence_bits: AtomicU8::new(0),
        }
    }

    /// Returns `true` if any fence is active.
    pub fn is_fenced(&self) -> bool {
        self.fence_bits.load(Ordering::Acquire) != 0
    }

    /// Returns `true` if the lease is fenced or the sandbox was permanently abandoned.
    pub fn is_lease_fenced(&self) -> bool {
        (self.fence_bits.load(Ordering::Acquire) & (LEASE_FENCE_BIT | ABANDONED_FENCE_BIT)) != 0
    }

    /// Returns `true` if an upgrade quiesce fence is currently active.
    pub fn is_upgrade_fenced(&self) -> bool {
        (self.fence_bits.load(Ordering::Acquire) & UPGRADE_FENCE_BIT) != 0
    }

    /// Number of host ioctls currently in flight inside the broker.
    pub fn in_flight_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .in_flight
    }

    /// Trigger an urgent lease-deadline fence.
    ///
    /// Never waits for blocked driver ioctls: flips the lease fence bit
    /// immediately, rejects subsequent ioctls, and wakes any thread waiting
    /// for drain (including snapshot or upgrade drains).
    pub fn trigger_lease_fence(&self) {
        self.trigger_fence(LEASE_FENCE_BIT);
    }

    fn trigger_fence(&self, bit: u8) {
        self.fence_bits.fetch_or(bit, Ordering::Release);
        let _guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.cv.notify_all();
    }

    /// Clear a previous lease-deadline fence after the control plane confirms a
    /// fresh lease. Does not disturb an active upgrade quiesce fence.
    pub fn clear_fence(&self) {
        self.fence_bits
            .fetch_and(!LEASE_FENCE_BIT, Ordering::Release);
    }

    /// Clear a previous blue-green upgrade quiesce fence (for example after an
    /// aborted handover). Never clears a concurrent lease-deadline fence.
    pub fn clear_upgrade_fence(&self) {
        self.fence_bits
            .fetch_and(!UPGRADE_FENCE_BIT, Ordering::Release);
    }

    /// Enter an in-flight ioctl section; returns an RAII guard that decrements on drop.
    pub fn enter(&self) -> Result<InFlightGuard<'_>, PassthroughError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_fenced() {
            return Err(PassthroughError::Fenced);
        }
        state.in_flight += 1;
        Ok(InFlightGuard { tracker: self })
    }

    /// Wait for all in-flight host ioctls to complete (quiesced snapshot freeze),
    /// aborting immediately if a fence fires or `timeout` elapses.
    pub fn wait_quiesced_drain(&self, timeout: Duration) -> Result<(), PassthroughError> {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while state.in_flight > 0 {
            if self.is_fenced() {
                return Err(PassthroughError::Fenced);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(PassthroughError::DrainTimedOut {
                    remaining: state.in_flight,
                });
            }
            let (new_state, wait_res) = self
                .cv
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            state = new_state;
            if self.is_fenced() {
                return Err(PassthroughError::Fenced);
            }
            if wait_res.timed_out() && state.in_flight > 0 {
                return Err(PassthroughError::DrainTimedOut {
                    remaining: state.in_flight,
                });
            }
        }
        if self.is_fenced() {
            return Err(PassthroughError::Fenced);
        }
        Ok(())
    }

    /// Atomically arm the upgrade quiesce fence so no new operations may enter,
    /// then wait up to `timeout` for all already-in-flight operations to drain
    /// to zero.
    ///
    /// Used by blue-green warden handover (`quiesce_and_export_upgrade_state`)
    /// to establish a race-free quiesced boundary. Unlike
    /// [`Self::wait_quiesced_drain`] (which aborts when any fence fires during
    /// snapshot drain), this method sets `UPGRADE_FENCE_BIT` itself and drains
    /// existing callers behind it while still aborting immediately if a
    /// concurrent `LEASE_FENCE_BIT` fires.
    ///
    /// Returns [`PassthroughError::Fenced`] without clearing any existing
    /// lease fence if a fence was already armed or if a lease fence fires
    /// during drain. If draining times out, clears only `UPGRADE_FENCE_BIT`
    /// (preserving any concurrent lease fence) and returns
    /// [`PassthroughError::DrainTimedOut`].
    pub fn fence_and_drain(&self, timeout: Duration) -> Result<(), PassthroughError> {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_fenced() {
            return Err(PassthroughError::Fenced);
        }
        self.fence_bits
            .fetch_or(UPGRADE_FENCE_BIT, Ordering::Release);
        // Wake any concurrent `wait_quiesced_drain` waiter so it sees the fence.
        self.cv.notify_all();
        while state.in_flight > 0 {
            if self.is_lease_fenced() {
                self.clear_upgrade_fence();
                return Err(PassthroughError::Fenced);
            }
            let now = Instant::now();
            if now >= deadline {
                let lease_fired = self.is_lease_fenced();
                self.clear_upgrade_fence();
                if lease_fired {
                    return Err(PassthroughError::Fenced);
                }
                return Err(PassthroughError::DrainTimedOut {
                    remaining: state.in_flight,
                });
            }
            let (new_state, wait_res) = self
                .cv
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            state = new_state;
            if self.is_lease_fenced() {
                self.clear_upgrade_fence();
                return Err(PassthroughError::Fenced);
            }
            if wait_res.timed_out() && state.in_flight > 0 {
                let lease_fired = self.is_lease_fenced();
                self.clear_upgrade_fence();
                if lease_fired {
                    return Err(PassthroughError::Fenced);
                }
                return Err(PassthroughError::DrainTimedOut {
                    remaining: state.in_flight,
                });
            }
        }
        if self.is_lease_fenced() {
            self.clear_upgrade_fence();
            return Err(PassthroughError::Fenced);
        }
        Ok(())
    }
}

/// RAII guard for a single in-flight broker ioctl.
pub struct InFlightGuard<'a> {
    tracker: &'a InFlightTracker,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.tracker.state.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight = state.in_flight.saturating_sub(1);
        if state.in_flight == 0 {
            self.tracker.cv.notify_all();
        }
    }
}

/// Warden-side passthrough device controller backed by a [`BrokerTransport`].
///
/// Owns the guest-FD-to-broker-FD side table, enforces the 1 MiB parameter cap
/// and capability filter, manages non-overlapping broker arena leases, and
/// executes the TOCTOU-immune Copy-In -> Validate -> Dispatch -> Copy-Out pipeline.
pub struct PassthroughDevice<B: BrokerTransport> {
    broker: B,
    role: RwLock<BrokerRole>,
    max_param_bytes: usize,
    fds: RwLock<BTreeMap<GuestFd, PassthroughFd>>,
    next_guest_fd: AtomicU32,
    arena: Mutex<ArenaAllocator>,
    in_flight: InFlightTracker,
    dispatched_ioctls: AtomicU64,
}

impl<B: BrokerTransport> PassthroughDevice<B> {
    /// Create an active passthrough device with the default 1 MiB parameter cap.
    pub fn new(broker: B) -> Self {
        Self::with_config(broker, BrokerRole::Active, MAX_IOCTL_PARAM_BYTES)
    }

    /// Create a passthrough device with an explicit broker attachment role and
    /// parameter block cap (clamped to [`MAX_IOCTL_PARAM_BYTES`]).
    pub fn with_config(broker: B, role: BrokerRole, max_param_bytes: usize) -> Self {
        let capacity = broker.arena_capacity();
        let capped_max = max_param_bytes.min(MAX_IOCTL_PARAM_BYTES);
        Self {
            broker,
            role: RwLock::new(role),
            max_param_bytes: capped_max,
            fds: RwLock::new(BTreeMap::new()),
            next_guest_fd: AtomicU32::new(100),
            arena: Mutex::new(ArenaAllocator::new(capacity)),
            in_flight: InFlightTracker::new(),
            dispatched_ioctls: AtomicU64::new(0),
        }
    }

    /// Access the underlying broker transport.
    pub fn broker(&self) -> &B {
        &self.broker
    }

    /// Permanently fence in-flight tracking and abandon this device's broker connection.
    pub fn abandon_broker(&self) {
        self.in_flight.trigger_fence(ABANDONED_FENCE_BIT);
        self.broker.abandon_broker();
    }

    /// Maximum parameter block length accepted by this device.
    pub const fn max_param_bytes(&self) -> usize {
        self.max_param_bytes
    }

    /// Current broker attachment role.
    pub fn role(&self) -> BrokerRole {
        *self.role.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Commit a standby warden to active role during blue-green handover.
    pub fn commit_active(&self) {
        *self.role.write().unwrap_or_else(|e| e.into_inner()) = BrokerRole::Active;
    }

    /// Access the in-flight ioctl / lease-fence tracker.
    pub fn in_flight_tracker(&self) -> &InFlightTracker {
        &self.in_flight
    }

    /// Total number of ioctls dispatched to the broker.
    pub fn dispatched_ioctl_count(&self) -> u64 {
        self.dispatched_ioctls.load(Ordering::Relaxed)
    }

    fn ensure_active(&self, op: &'static str) -> Result<(), PassthroughError> {
        if self.role() != BrokerRole::Active {
            return Err(PassthroughError::StandbyRoleViolation(op));
        }
        if self.in_flight.is_fenced() {
            return Err(PassthroughError::Fenced);
        }
        Ok(())
    }

    /// Open a host device node in the broker and insert it into the guest FD side table.
    pub fn open_device_node(
        &self,
        host_path: &str,
        device_kind: VirtualDeviceKind,
        virtual_minor: u32,
        capabilities: CapabilityMask,
        flags: u32,
        non_savable: bool,
    ) -> Result<PassthroughFd, PassthroughError> {
        self.ensure_active("open_device")?;
        let _in_flight = self.in_flight.enter()?;
        let broker_fd = self.broker.open_device(host_path, flags)?;
        let guest_fd = GuestFd(self.next_guest_fd.fetch_add(1, Ordering::Relaxed));
        let entry = PassthroughFd {
            guest_fd,
            broker_fd,
            device_kind,
            virtual_minor,
            capabilities,
            open_flags: flags,
            non_savable,
            uvm_mappings_untracked: false,
        };
        self.fds
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(guest_fd, entry.clone());
        Ok(entry)
    }

    /// Register an already-opened or imported broker descriptor in the side table.
    ///
    /// Permitted in both [`BrokerRole::Active`] and [`BrokerRole::Standby`]
    /// so a standby warden can rebuild its side table before commit.
    pub fn register_broker_fd(
        &self,
        broker_fd: BrokerFdId,
        device_kind: VirtualDeviceKind,
        virtual_minor: u32,
        capabilities: CapabilityMask,
        open_flags: u32,
        non_savable: bool,
    ) -> PassthroughFd {
        let guest_fd = GuestFd(self.next_guest_fd.fetch_add(1, Ordering::Relaxed));
        let entry = PassthroughFd {
            guest_fd,
            broker_fd,
            device_kind,
            virtual_minor,
            capabilities,
            open_flags,
            non_savable,
            uvm_mappings_untracked: false,
        };
        self.fds
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(guest_fd, entry.clone());
        entry
    }

    /// Restore exact guest-to-broker FD side-table entries on a freshly
    /// constructed device during a blue-green warden handover.
    ///
    /// Rejects duplicate `GuestFd`s, duplicate `BrokerFdId`s, non-empty tables,
    /// or `GuestFd(u32::MAX)` (which cannot advance `next_guest_fd`).
    pub fn restore_fds(&self, fds: Vec<PassthroughFd>) -> Result<(), PassthroughError> {
        let mut table = self.fds.write().unwrap_or_else(|e| e.into_inner());
        if !table.is_empty() {
            return Err(PassthroughError::InvalidArgument(
                "cannot restore_fds into a non-empty PassthroughDevice".into(),
            ));
        }
        let mut seen_broker_fds = std::collections::BTreeSet::new();
        let mut max_guest_fd = 99u32;
        for entry in &fds {
            if !seen_broker_fds.insert(entry.broker_fd) {
                return Err(PassthroughError::InvalidArgument(format!(
                    "duplicate broker_fd {} in upgrade state",
                    entry.broker_fd.0
                )));
            }
            if entry.guest_fd.0 == u32::MAX {
                return Err(PassthroughError::InvalidArgument(
                    "guest_fd u32::MAX cannot advance allocator".into(),
                ));
            }
            if entry.guest_fd.0 > max_guest_fd {
                max_guest_fd = entry.guest_fd.0;
            }
        }
        for entry in fds {
            if table.insert(entry.guest_fd, entry.clone()).is_some() {
                table.clear();
                return Err(PassthroughError::InvalidArgument(format!(
                    "duplicate guest_fd {} in upgrade state",
                    entry.guest_fd.0
                )));
            }
        }
        let next = max_guest_fd.checked_add(1).ok_or_else(|| {
            PassthroughError::InvalidArgument("guest_fd allocator overflow".into())
        })?;
        self.next_guest_fd.store(next.max(100), Ordering::Relaxed);
        Ok(())
    }

    /// Look up a guest FD in the side table.
    pub fn lookup_fd(&self, guest_fd: GuestFd) -> Option<PassthroughFd> {
        self.fds
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&guest_fd)
            .cloned()
    }

    /// Snapshot all currently open passthrough FDs.
    pub fn open_fds(&self) -> Vec<PassthroughFd> {
        self.fds
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// Close a guest FD and its underlying broker FD.
    pub fn close_fd(&self, guest_fd: GuestFd) -> Result<PassthroughFd, PassthroughError> {
        self.ensure_active("close_fd")?;
        let _in_flight = self.in_flight.enter()?;
        let removed = self
            .fds
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&guest_fd)
            .ok_or(PassthroughError::UnknownGuestFd(guest_fd))?;
        self.broker.close_fd(removed.broker_fd)?;
        Ok(removed)
    }

    /// Create a transient mirror mapping inside the broker wrapped in an RAII guard
    /// that guarantees teardown once the pinning ioctl finishes.
    pub fn map_transient_guarded(
        &self,
        extent: ExtentRun,
        prot: Prot,
    ) -> Result<TransientMirrorGuard<'_, B>, PassthroughError> {
        self.map_transient_runs_guarded(&[extent], prot)
    }

    /// Create a contiguous multi-extent transient mirror mapping inside the broker
    /// wrapped in an RAII guard that guarantees teardown on error or drop.
    pub fn map_transient_runs_guarded(
        &self,
        extents: &[ExtentRun],
        prot: Prot,
    ) -> Result<TransientMirrorGuard<'_, B>, PassthroughError> {
        self.ensure_active("map_transient")?;
        let mapping = self.broker.map_transient_runs(extents, prot)?;
        Ok(TransientMirrorGuard {
            broker: &self.broker,
            mapping,
            released: false,
        })
    }

    /// Arm edge-triggered poll watch on the broker FD behind `guest_fd`.
    pub fn arm_poll(&self, guest_fd: GuestFd, events: u32) -> Result<(), PassthroughError> {
        self.ensure_active("arm_poll")?;
        let entry = self
            .lookup_fd(guest_fd)
            .ok_or(PassthroughError::UnknownGuestFd(guest_fd))?;
        self.broker.arm_poll(entry.broker_fd, events)
    }

    /// Take and clear latched poll readiness bits for `guest_fd`.
    pub fn take_poll_latch(&self, guest_fd: GuestFd) -> Result<u32, PassthroughError> {
        self.ensure_active("take_poll_latch")?;
        let entry = self
            .lookup_fd(guest_fd)
            .ok_or(PassthroughError::UnknownGuestFd(guest_fd))?;
        self.broker.take_poll_latch(entry.broker_fd)
    }

    /// Execute a TOCTOU-immune passthrough ioctl:
    /// **Copy-In to private buffer -> Validate & Translate -> Broker Dispatch -> Copy-Out**.
    pub fn dispatch_ioctl<M: GuestMemory, T: IoctlTranslator>(
        &self,
        guest_fd: GuestFd,
        request: u64,
        guest_param_addr: u64,
        param_len: usize,
        guest_mem: &M,
        translator: &mut T,
    ) -> Result<i32, PassthroughError> {
        self.ensure_active("ioctl")?;

        // Enforce the strict parameter cap (default 1 MiB) before touching guest memory or broker.
        let effective_cap = self.max_param_bytes.min(self.broker.arena_capacity());
        if param_len > effective_cap {
            return Err(PassthroughError::ParamTooLarge {
                len: param_len,
                max: effective_cap,
            });
        }

        let fd = self
            .lookup_fd(guest_fd)
            .ok_or(PassthroughError::UnknownGuestFd(guest_fd))?;

        // Capability & allowlist check before reading guest memory.
        let copy_policy = translator.check_allowed(&fd, request, param_len)?;

        // Stage 1: Copy-In ONCE into a private warden-owned buffer.
        // Guest threads cannot see or mutate `private_buf`.
        let mut private_buf = vec![0u8; param_len];
        if copy_policy.copy_in && param_len > 0 {
            guest_mem.read_bytes(guest_param_addr, &mut private_buf)?;
        }

        // Reserve a non-overlapping slice in the broker parameter arena.
        let (arena_offset, arena_len) = {
            let mut alloc = self.arena.lock().unwrap_or_else(|e| e.into_inner());
            alloc.alloc(param_len)?
        };
        let _arena_lease = ArenaLease {
            alloc: &self.arena,
            offset: arena_offset,
            len: arena_len,
        };
        let arena_va = self
            .broker
            .arena_base()
            .checked_add(arena_offset as u64)
            .ok_or_else(|| PassthroughError::InvalidArgument("arena VA overflow".into()))?;

        // Stage 2: Validate & Translate strictly against the private copy.
        translator.translate_in(&fd, request, arena_va, &mut private_buf)?;

        // Stage 3: Broker Dispatch (tracked for quiesced freeze and lease fence).
        let _in_flight_guard = self.in_flight.enter()?;
        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let ioctl_ret =
            self.broker
                .ioctl(fd.broker_fd, request, arena_offset as u64, &mut private_buf)?;
        drop(_in_flight_guard);

        // Stage 4a: Filter & Translate response in the private buffer.
        translator.translate_out(&fd, request, ioctl_ret, &mut private_buf)?;

        // Stage 4b: Copy-Out back to guest memory only when the ioctl succeeded.
        // Skipping copy-out on negative return codes prevents untranslated host
        // parameter bytes from leaking back into guest memory on driver errors.
        if ioctl_ret >= 0 && copy_policy.copy_out && param_len > 0 {
            guest_mem.write_bytes(guest_param_addr, &private_buf)?;
        }

        Ok(ioctl_ret)
    }

    /// Dispatch an already copied-in and translated [`StagedIoctl`] on `fd`'s broker
    /// descriptor (tracked for quiesced freeze and lease fence like [`Self::dispatch_ioctl`]).
    pub fn dispatch_staged(
        &self,
        fd: &PassthroughFd,
        request: u64,
        staged: &mut StagedIoctl,
    ) -> Result<i32, PassthroughError> {
        self.ensure_active("ioctl")?;
        let cap = self.max_param_bytes.min(self.broker.arena_capacity());
        let len = staged.block_len();
        if len > cap {
            return Err(PassthroughError::ParamTooLarge { len, max: cap });
        }
        let _in_flight_guard = self.in_flight.enter()?;
        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        self.broker.ioctl_staged(fd.broker_fd, request, staged)
    }

    /// [`Self::dispatch_staged`] for a [`StagedBlock`].
    pub fn dispatch_block(
        &self,
        fd: &PassthroughFd,
        request: u64,
        block: &mut StagedBlock,
    ) -> Result<i32, PassthroughError> {
        self.ensure_active("ioctl")?;
        let cap = self.max_param_bytes.min(self.broker.arena_capacity());
        let len = block.bytes.len();
        if len > cap {
            return Err(PassthroughError::ParamTooLarge { len, max: cap });
        }
        let _in_flight_guard = self.in_flight.enter()?;
        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        self.broker.ioctl_block(fd.broker_fd, request, block)
    }
}

/// Thread-safe byte-addressable [`GuestMemory`] backed by atomics.
///
/// Useful in unit and acceptance tests to run concurrent hostile guest mutator
/// threads without any `unsafe` code.
pub struct AtomicGuestMemory {
    base_addr: u64,
    bytes: Vec<std::sync::atomic::AtomicU8>,
}

impl AtomicGuestMemory {
    /// Allocate a zeroed guest memory region `[base_addr, base_addr + len)`.
    pub fn new(base_addr: u64, len: usize) -> Self {
        let mut bytes = Vec::with_capacity(len);
        for _ in 0..len {
            bytes.push(std::sync::atomic::AtomicU8::new(0));
        }
        Self { base_addr, bytes }
    }

    /// Return the base guest virtual address.
    pub const fn base_addr(&self) -> u64 {
        self.base_addr
    }

    /// Return the length in bytes.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Returns `true` if empty.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    fn bounds(&self, addr: u64, len: usize) -> Result<std::ops::Range<usize>, PassthroughError> {
        let rel = addr
            .checked_sub(self.base_addr)
            .ok_or(PassthroughError::GuestMemoryFault { addr, len })?;
        let start =
            usize::try_from(rel).map_err(|_| PassthroughError::GuestMemoryFault { addr, len })?;
        let end = start
            .checked_add(len)
            .ok_or(PassthroughError::GuestMemoryFault { addr, len })?;
        if end > self.bytes.len() {
            return Err(PassthroughError::GuestMemoryFault { addr, len });
        }
        Ok(start..end)
    }

    /// Store a single byte with `Relaxed` ordering (for concurrent mutator threads).
    pub fn store_byte(&self, addr: u64, val: u8) -> Result<(), PassthroughError> {
        let range = self.bounds(addr, 1)?;
        self.bytes[range.start].store(val, Ordering::Relaxed);
        Ok(())
    }

    /// Load a single byte with `Relaxed` ordering.
    pub fn load_byte(&self, addr: u64) -> Result<u8, PassthroughError> {
        let range = self.bounds(addr, 1)?;
        Ok(self.bytes[range.start].load(Ordering::Relaxed))
    }
}

impl GuestMemory for AtomicGuestMemory {
    fn read_bytes(&self, addr: u64, buf: &mut [u8]) -> Result<(), PassthroughError> {
        let range = self.bounds(addr, buf.len())?;
        for (dst, src) in buf.iter_mut().zip(&self.bytes[range]) {
            *dst = src.load(Ordering::Relaxed);
        }
        Ok(())
    }

    fn write_bytes(&self, addr: u64, data: &[u8]) -> Result<(), PassthroughError> {
        let range = self.bounds(addr, data.len())?;
        for (dst, &src) in self.bytes[range].iter().zip(data.iter()) {
            dst.store(src, Ordering::Relaxed);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arena_allocator_allocates_and_coalesces() {
        let mut alloc = ArenaAllocator::new(4096);
        let a = alloc.alloc(100).unwrap();
        assert_eq!(a, (0, 128));
        let b = alloc.alloc(256).unwrap();
        assert_eq!(b, (128, 256));
        let c = alloc.alloc(64).unwrap();
        assert_eq!(c, (384, 64));

        alloc.release(b.0, b.1);
        alloc.release(a.0, a.1);
        alloc.release(c.0, c.1);
        assert_eq!(alloc.free, vec![(0, 4096)]);
    }

    #[test]
    fn capability_filter_enforces_bits() {
        let mut filter = CapabilityIoctlFilter::new();
        filter.allow(0x2A, CapabilityMask::COMPUTE, IoctlCopyPolicy::READ_WRITE);
        filter.allow(0x99, CapabilityMask::GRAPHICS, IoctlCopyPolicy::READ_WRITE);

        assert_eq!(
            filter.check(0x2A, CapabilityMask::DEFAULT_COMPUTE),
            Ok(IoctlCopyPolicy::READ_WRITE)
        );
        assert!(matches!(
            filter.check(0x99, CapabilityMask::DEFAULT_COMPUTE),
            Err(PassthroughError::IoctlDenied { request: 0x99, .. })
        ));
        assert!(matches!(
            filter.check(0xDEAD, CapabilityMask::DEFAULT_COMPUTE),
            Err(PassthroughError::IoctlDenied {
                request: 0xDEAD,
                ..
            })
        ));
    }

    #[test]
    fn atomic_guest_memory_bounds_check() {
        let mem = AtomicGuestMemory::new(0x1000, 64);
        mem.write_bytes(0x1000, &[1, 2, 3, 4]).unwrap();
        let mut out = [0u8; 4];
        mem.read_bytes(0x1000, &mut out).unwrap();
        assert_eq!(out, [1, 2, 3, 4]);
        assert!(matches!(
            mem.read_bytes(0x0FF0, &mut out),
            Err(PassthroughError::GuestMemoryFault { .. })
        ));
        assert!(matches!(
            mem.write_bytes(0x103E, &[0; 4]),
            Err(PassthroughError::GuestMemoryFault { .. })
        ));
    }
}
