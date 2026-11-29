//! Experimental WSL2 `/dev/dxg` WDDM paravirtualized GPU passthrough driver (`DxgProxy`).
//!
//! Targets Microsoft's Linux `dxgkrnl` driver (`include/uapi/misc/d3dkmthk.h` /
//! `include/misc/d3dkmthk.h` in `microsoft/WSL2-Linux-Kernel`) over the
//! `rvisor-warden-gpuio` per-sandbox device broker with strictly zero `unsafe`
//! code (`#![forbid(unsafe_code)]`).
//!
//! # Architectural Scope (What Can vs. Cannot Be Proxied Across a Broker)
//!
//! In WSL2's `dxgkrnl`:
//! - `dxgk_open()` binds `file->private_data` to `current->tgid` and
//!   `dxgk_ioctl()` returns `-ENOTTY` if invoked from a different TGID.
//!   Because `rvisor-warden-gpuio` both opens `/dev/dxg` and executes all
//!   ioctls in its own process, control/query/lifecycle/escape ioctls work
//!   natively across the broker boundary.
//! - `dxgk_fops` implements **no `.mmap` operation**. Instead, compute/mapping
//!   ioctls (`LX_DXCREATEALLOCATION`, `LX_DXCREATEPAGINGQUEUE`,
//!   `LX_DXCREATESYNCHRONIZATIONOBJECT`, `LX_DXLOCK2`, `LX_DXCREATEHWQUEUE`,
//!   `LX_DXSUBMITCOMMANDTOHWQUEUE`, `LX_CREATENATIVEFENCE`, etc.) invoke
//!   `dxg_map_iospace()` -> `vm_mmap()` + `io_remap_pfn_range()` directly into
//!   the ioctl caller's `current->mm` and return raw CPU virtual addresses
//!   (`fence_cpu_virtual_address`, `data`, `queue_progress_fence_cpu_va`, etc.),
//!   or pin `existing_sysmem` from `current->mm`. Those virtual addresses exist
//!   only in the broker process's `mm_struct`, never in the guest address space.
//!
//! Consequently, `DxgProxy`:
//! 1. **Allows and proxies** control, enumeration, adapter info, VRAM budget,
//!    feature query, device lifecycle, and driver escape ioctls through the
//!    broker's fixed-address shared arena (exercising full nested `__u64`
//!    pointer relocation, multi-adapter LUID isolation, handle ownership
//!    tracking, TOCTOU immunity, and zero-downtime warden upgrades on live
//!    hardware).
//! 2. **Explicitly rejects** all `current->mm`-binding compute/mapping ioctls
//!    fail-closed with [`DxgError::UnsupportedMmBoundIoctl`] (`EOPNOTSUPP`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::mem::{align_of, offset_of, size_of};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::passthrough::{
    BrokerFdId, BrokerTransport, GuestMemory, MAX_IOCTL_PARAM_BYTES, PassthroughError,
};

// ---------------------------------------------------------------------------
// Constants & Linux ABI ioctl command numbers (microsoft/WSL2-Linux-Kernel)
// ---------------------------------------------------------------------------

/// Linux `/dev/dxg` device path opened inside the broker process.
pub const DXG_DEVICE_PATH: &str = "/dev/dxg";

/// Linux `O_RDWR` open flag (architecture-universal Linux ABI value).
pub const DXG_OPEN_RDWR: u32 = 0x2;

/// Linux `EACCES` errno returned for unauthorized adapter LUID access.
pub const ERRNO_EACCES: i32 = 13;
/// Linux `EINVAL` errno returned for malformed structs or invalid handles.
pub const ERRNO_EINVAL: i32 = 22;
/// Linux `ENOTTY` errno returned for unknown/non-allowlisted ioctls.
pub const ERRNO_ENOTTY: i32 = 25;
/// Linux `EOVERFLOW` errno returned by `LX_DXENUMADAPTERS3` when a non-null
/// guest buffer is too small (`STATUS_BUFFER_TOO_SMALL -> -EOVERFLOW`).
pub const ERRNO_EOVERFLOW: i32 = 75;
/// Linux `EOPNOTSUPP` errno returned for `current->mm`-binding compute ioctls.
pub const ERRNO_EOPNOTSUPP: i32 = 95;

/// `dxgkrnl` ioctl magic byte (`'G'`).
pub const DXG_IOCTL_MAGIC: u64 = 0x47;

/// Upper bound on adapters accepted in a single `LX_DXENUMADAPTERS3` call
/// (`D3DKMT_ADAPTERS_MAX` in `d3dkmthk.h`).
pub const D3DKMT_ADAPTERS_MAX: usize = 64;

/// Maximum nested payload length permitted in `/dev/dxg` ioctls (1 MiB).
pub const MAX_DXG_NESTED_BYTES: usize = MAX_IOCTL_PARAM_BYTES;

/// Alignment overhead reserved inside a contiguous `[primary | nested]` arena
/// lease (matches `crate::broker_transport::NESTED_ARENA_ALIGN`).
const NESTED_ARENA_HEADER_RESERVE: usize = 64;

// Allowlisted control/query/lifecycle/escape ioctls:

/// `_IOWR(0x47, 0x01, struct d3dkmt_openadapterfromluid)` (12 B).
pub const LX_DXOPENADAPTERFROMLUID: u64 = 0xc00c_4701;
/// `_IOWR(0x47, 0x02, struct d3dkmt_createdevice)` (64 B).
pub const LX_DXCREATEDEVICE: u64 = 0xc040_4702;
/// `_IOWR(0x47, 0x09, struct d3dkmt_queryadapterinfo)` (24 B).
pub const LX_DXQUERYADAPTERINFO: u64 = 0xc018_4709;
/// `_IOWR(0x47, 0x0a, struct d3dkmt_queryvideomemoryinfo)` (56 B).
pub const LX_DXQUERYVIDEOMEMORYINFO: u64 = 0xc038_470a;
/// `_IOWR(0x47, 0x0d, struct d3dkmt_escape)` (32 B).
pub const LX_DXESCAPE: u64 = 0xc020_470d;
/// `_IOWR(0x47, 0x15, struct d3dkmt_closeadapter)` (4 B).
pub const LX_DXCLOSEADAPTER: u64 = 0xc004_4715;
/// `_IOWR(0x47, 0x19, struct d3dkmt_destroydevice)` (4 B).
pub const LX_DXDESTROYDEVICE: u64 = 0xc004_4719;
/// `_IOWR(0x47, 0x3e, struct d3dkmt_enumadapters3)` (24 B).
pub const LX_DXENUMADAPTERS3: u64 = 0xc018_473e;
/// `_IOWR(0x47, 0x49, struct d3dkmt_isfeatureenabled)` (12 B).
pub const LX_ISFEATUREENABLED: u64 = 0xc00c_4749;

// Explicitly rejected `current->mm`-binding compute/mapping ioctls:

/// `_IOWR(0x47, 0x04, struct d3dkmt_createcontextvirtual)` (40 B).
pub const LX_DXCREATECONTEXTVIRTUAL: u64 = 0xc028_4704;
/// `_IOWR(0x47, 0x05, struct d3dkmt_destroycontext)` (4 B).
pub const LX_DXDESTROYCONTEXT: u64 = 0xc004_4705;
/// `_IOWR(0x47, 0x06, struct d3dkmt_createallocation)` (72 B).
pub const LX_DXCREATEALLOCATION: u64 = 0xc048_4706;
/// `_IOWR(0x47, 0x07, struct d3dkmt_createpagingqueue)` (32 B).
pub const LX_DXCREATEPAGINGQUEUE: u64 = 0xc020_4707;
/// `_IOWR(0x47, 0x08, struct d3dddi_reservegpuvirtualaddress)` (72 B).
pub const LX_DXRESERVEGPUVIRTUALADDRESS: u64 = 0xc048_4708;
/// `_IOWR(0x47, 0x0b, struct d3dddi_makeresident)` (48 B).
pub const LX_DXMAKERESIDENT: u64 = 0xc030_470b;
/// `_IOWR(0x47, 0x0c, struct d3dddi_mapgpuvirtualaddress)` (104 B).
pub const LX_DXMAPGPUVIRTUALADDRESS: u64 = 0xc068_470c;
/// `_IOWR(0x47, 0x0f, struct d3dkmt_submitcommand)` (384 B).
pub const LX_DXSUBMITCOMMAND: u64 = 0xc180_470f;
/// `_IOWR(0x47, 0x10, struct d3dkmt_createsynchronizationobject2)` (96 B).
pub const LX_DXCREATESYNCHRONIZATIONOBJECT: u64 = 0xc060_4710;
/// `_IOWR(0x47, 0x18, struct d3dkmt_createhwqueue)` (48 B).
pub const LX_DXCREATEHWQUEUE: u64 = 0xc030_4718;
/// `_IOWR(0x47, 0x25, struct d3dkmt_lock2)` (24 B).
pub const LX_DXLOCK2: u64 = 0xc018_4725;
/// `_IOWR(0x47, 0x34, struct d3dkmt_submitcommandtohwqueue)` (56 B).
pub const LX_DXSUBMITCOMMANDTOHWQUEUE: u64 = 0xc038_4734;
/// `_IOWR(0x47, 0x37, struct d3dkmt_unlock2)` (8 B).
pub const LX_DXUNLOCK2: u64 = 0xc008_4737;
/// `_IOWR(0x47, 0x39, struct d3dkmt_updategpuvirtualaddress)` (56 B).
pub const LX_DXUPDATEGPUVIRTUALADDRESS: u64 = 0xc038_4739;
/// `_IOWR(0x47, 0x40, struct d3dkmt_opensyncobjectfromnthandle2)` (88 B).
pub const LX_DXOPENSYNCOBJECTFROMNTHANDLE2: u64 = 0xc058_4740;
/// `_IOWR(0x47, 0x42, struct d3dkmt_openresourcefromnthandle)` (104 B).
pub const LX_DXOPENRESOURCEFROMNTHANDLE: u64 = 0xc068_4742;
/// `_IOWR(0x47, 0x47, struct d3dkmt_opensyncobjectfromsyncfile)` (40 B).
pub const LX_DXOPENSYNCOBJECTFROMSYNCFILE: u64 = 0xc028_4747;
/// `_IOWR(0x47, 0x4a, struct d3dkmt_createnativefence)` (216 B).
pub const LX_CREATENATIVEFENCE: u64 = 0xc0d8_474a;
/// `_IOWR(0x47, 0x4b, struct d3dkmt_opennativefencefromnthandle)` (176 B).
pub const LX_DXOPENNATIVEFENCEFROMNTHANDLE: u64 = 0xc0b0_474b;

// QueryAdapterInfo types (`enum kmtqueryadapterinfotype`):

/// Driver-private adapter query (`_KMTQAITYPE_UMDRIVERPRIVATE`).
pub const KMTQAITYPE_UMDRIVERPRIVATE: u32 = 0;
/// WDDM driver version query (`KMTQAITYPE_DRIVERVERSION`, returns 4-byte `u32`).
pub const KMTQAITYPE_DRIVERVERSION: u32 = 13;
/// Adapter capability/type bitmask (`_KMTQAITYPE_ADAPTERTYPE`, returns [`D3dkmtAdapterType`]).
pub const KMTQAITYPE_ADAPTERTYPE: u32 = 15;
/// Render adapter capability/type bitmask (`_KMTQAITYPE_ADAPTERTYPE_RENDER`).
pub const KMTQAITYPE_ADAPTERTYPE_RENDER: u32 = 57;

// QueryVideoMemoryInfo segment groups (`enum d3dkmt_memory_segment_group`):

/// Adapter-local VRAM segment group (`_D3DKMT_MEMORY_SEGMENT_GROUP_LOCAL`).
pub const D3DKMT_MEMORY_SEGMENT_GROUP_LOCAL: u32 = 0;
/// Non-local system memory segment group (`_D3DKMT_MEMORY_SEGMENT_GROUP_NON_LOCAL`).
pub const D3DKMT_MEMORY_SEGMENT_GROUP_NON_LOCAL: u32 = 1;

// EnumAdapters3 filter bits (`union d3dkmt_enumadapters_filter`):

/// Include compute-only (MCDM) adapters in `LX_DXENUMADAPTERS3`.
pub const D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_COMPUTE_ONLY: u64 = 1 << 0;
/// Include display-only adapters in `LX_DXENUMADAPTERS3`.
pub const D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_DISPLAY_ONLY: u64 = 1 << 1;

// IsFeatureEnabled feature IDs (`enum dxgk_feature_id`):

/// Hardware-accelerated GPU scheduling (`_DXGK_FEATURE_HWSCH`).
pub const DXGK_FEATURE_HWSCH: u32 = 0;
/// Page-based memory manager (`_DXGK_FEATURE_PAGE_BASED_MEMORY_MANAGER`).
pub const DXGK_FEATURE_PAGE_BASED_MEMORY_MANAGER: u32 = 32;
/// Kernel-mode testing (`_DXGK_FEATURE_KERNEL_MODE_TESTING`).
pub const DXGK_FEATURE_KERNEL_MODE_TESTING: u32 = 33;
/// Native GPU fence (`_DXGK_FEATURE_NATIVE_FENCE`).
pub const DXGK_FEATURE_NATIVE_FENCE: u32 = 36;

// Escape types & flags (`enum d3dkmt_escapetype`, `struct d3dddi_escapeflags`):

/// Driver-private escape (`_D3DKMT_ESCAPE_DRIVERPRIVATE`), the ONLY escape type
/// allowed by [`DxgProxy`].
pub const D3DKMT_ESCAPE_DRIVERPRIVATE: u32 = 0;
/// Kernel-mode DRT test escape (`_D3DKMT_ESCAPE_DRT_TEST`) — always denied.
pub const D3DKMT_ESCAPE_DRT_TEST: u32 = 8;

/// `d3dddi_escapeflags.hardware_access` (bit 0).
pub const D3DDDI_ESCAPE_FLAG_HARDWARE_ACCESS: u32 = 1 << 0;
/// `d3dddi_escapeflags.device_status_query` (bit 1).
pub const D3DDDI_ESCAPE_FLAG_DEVICE_STATUS_QUERY: u32 = 1 << 1;
/// `d3dddi_escapeflags.change_frame_latency` (bit 2).
pub const D3DDDI_ESCAPE_FLAG_CHANGE_FRAME_LATENCY: u32 = 1 << 2;
/// `d3dddi_escapeflags.no_adapter_synchronization` (bit 3).
pub const D3DDDI_ESCAPE_FLAG_NO_ADAPTER_SYNCHRONIZATION: u32 = 1 << 3;
/// `d3dddi_escapeflags.driver_known_escape` (bit 6) — FORBIDDEN because
/// `dxgkrnl` dereferences raw embedded pointers inside the broker's mm.
pub const D3DDDI_ESCAPE_FLAG_DRIVER_KNOWN_ESCAPE: u32 = 1 << 6;

/// Safe allowlisted `d3dddi_escapeflags` bitmask (bits 0..=3 only). Rejects
/// `reserved` (bit 4), `virtual_machine_data` (bit 5), `driver_known_escape`
/// (bit 6), `driver_common_escape` (bit 7), and all upper reserved bits.
const ALLOWED_ESCAPE_FLAGS_MASK: u32 = D3DDDI_ESCAPE_FLAG_HARDWARE_ACCESS
    | D3DDDI_ESCAPE_FLAG_DEVICE_STATUS_QUERY
    | D3DDDI_ESCAPE_FLAG_CHANGE_FRAME_LATENCY
    | D3DDDI_ESCAPE_FLAG_NO_ADAPTER_SYNCHRONIZATION;

/// Returns the ioctl name if `request` is a `current->mm`-binding compute or
/// mapping `/dev/dxg` ioctl that cannot safely proxy across a separate broker
/// process because `dxgkrnl` invokes `dxg_map_iospace()` -> `vm_mmap()` into
/// `current->mm` rather than supporting `mmap(fd)`.
pub const fn mm_bound_compute_ioctl_name(request: u64) -> Option<&'static str> {
    if ((request >> 8) & 0xFF) != DXG_IOCTL_MAGIC {
        return None;
    }
    match request & 0xFF {
        0x04 => Some("LX_DXCREATECONTEXTVIRTUAL"),
        0x05 => Some("LX_DXDESTROYCONTEXT"),
        0x06 => Some("LX_DXCREATEALLOCATION"),
        0x07 => Some("LX_DXCREATEPAGINGQUEUE"),
        0x08 => Some("LX_DXRESERVEGPUVIRTUALADDRESS"),
        0x0b => Some("LX_DXMAKERESIDENT"),
        0x0c => Some("LX_DXMAPGPUVIRTUALADDRESS"),
        0x0f => Some("LX_DXSUBMITCOMMAND"),
        0x10 => Some("LX_DXCREATESYNCHRONIZATIONOBJECT"),
        0x11 => Some("LX_DXSIGNALSYNCHRONIZATIONOBJECT"),
        0x12 => Some("LX_DXWAITFORSYNCHRONIZATIONOBJECT"),
        0x13 => Some("LX_DXDESTROYALLOCATION2"),
        0x18 => Some("LX_DXCREATEHWQUEUE"),
        0x1b => Some("LX_DXDESTROYHWQUEUE"),
        0x1c => Some("LX_DXDESTROYPAGINGQUEUE"),
        0x1d => Some("LX_DXDESTROYSYNCHRONIZATIONOBJECT"),
        0x1e => Some("LX_DXEVICT"),
        0x20 => Some("LX_DXFREEGPUVIRTUALADDRESS"),
        0x25 => Some("LX_DXLOCK2"),
        0x27 => Some("LX_DXOFFERALLOCATIONS"),
        0x2a => Some("LX_DXQUERYALLOCATIONRESIDENCY"),
        0x2c => Some("LX_DXRECLAIMALLOCATIONS2"),
        0x2e => Some("LX_DXSETALLOCATIONPRIORITY"),
        0x31 => Some("LX_DXSIGNALSYNCHRONIZATIONOBJECTFROMCPU"),
        0x32 => Some("LX_DXSIGNALSYNCHRONIZATIONOBJECTFROMGPU"),
        0x33 => Some("LX_DXSIGNALSYNCHRONIZATIONOBJECTFROMGPU2"),
        0x34 => Some("LX_DXSUBMITCOMMANDTOHWQUEUE"),
        0x35 => Some("LX_DXSUBMITSIGNALSYNCOBJECTSTOHWQUEUE"),
        0x36 => Some("LX_DXSUBMITWAITFORSYNCOBJECTSTOHWQUEUE"),
        0x37 => Some("LX_DXUNLOCK2"),
        0x38 => Some("LX_DXUPDATEALLOCPROPERTY"),
        0x39 => Some("LX_DXUPDATEGPUVIRTUALADDRESS"),
        0x3a => Some("LX_DXWAITFORSYNCHRONIZATIONOBJECTFROMCPU"),
        0x3b => Some("LX_DXWAITFORSYNCHRONIZATIONOBJECTFROMGPU"),
        0x3f => Some("LX_DXSHAREOBJECTS"),
        0x40 => Some("LX_DXOPENSYNCOBJECTFROMNTHANDLE2"),
        0x41 => Some("LX_DXQUERYRESOURCEINFOFROMNTHANDLE"),
        0x42 => Some("LX_DXOPENRESOURCEFROMNTHANDLE"),
        0x44 => Some("LX_DXSHAREOBJECTWITHHOST"),
        0x45 => Some("LX_DXCREATESYNCFILE"),
        0x46 => Some("LX_DXWAITSYNCFILE"),
        0x47 => Some("LX_DXOPENSYNCOBJECTFROMSYNCFILE"),
        0x4a => Some("LX_CREATENATIVEFENCE"),
        0x4b => Some("LX_DXOPENNATIVEFENCEFROMNTHANDLE"),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// Errors returned by the experimental `/dev/dxg` passthrough driver.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DxgError {
    /// `/dev/dxg` has not been opened yet (or was already closed).
    DeviceNotOpen,
    /// Guest requested an adapter LUID not in this sandbox's `assigned_luids`.
    PermissionDenied { luid: WinLuid },
    /// Guest passed a forged, foreign, or already-closed adapter handle.
    UnknownAdapterHandle(D3dkmtHandle),
    /// Guest passed a forged, foreign, or already-closed device handle.
    UnknownDeviceHandle(D3dkmtHandle),
    /// Guest invoked a `current->mm`-binding compute/mapping ioctl that cannot
    /// be proxied across a separate broker process (`EOPNOTSUPP`).
    UnsupportedMmBoundIoctl { request: u64, name: &'static str },
    /// Guest invoked an unknown or non-allowlisted ioctl (fail-closed).
    UnsupportedIoctl { request: u64 },
    /// Nested user buffer exceeds the 1 MiB cap or overflows length math.
    NestedBufferTooLarge { len: usize, max: usize },
    /// Input byte slice was shorter than the required ABI struct size.
    BufferTooShort { expected: usize, actual: usize },
    /// Malformed request argument or invalid upgrade state.
    InvalidArgument(String),
    /// Underlying passthrough/guest-memory/broker error.
    Passthrough(PassthroughError),
}

impl DxgError {
    /// Maps this error to a POSIX/Linux errno suitable for returning to a guest.
    pub const fn errno(&self) -> i32 {
        match self {
            Self::DeviceNotOpen => ERRNO_EINVAL,
            Self::PermissionDenied { .. } => ERRNO_EACCES,
            Self::UnknownAdapterHandle(_) | Self::UnknownDeviceHandle(_) => ERRNO_EINVAL,
            Self::UnsupportedMmBoundIoctl { .. } => ERRNO_EOPNOTSUPP,
            Self::UnsupportedIoctl { .. } => ERRNO_ENOTTY,
            Self::NestedBufferTooLarge { .. } => ERRNO_EINVAL,
            Self::BufferTooShort { .. } | Self::InvalidArgument(_) => ERRNO_EINVAL,
            Self::Passthrough(PassthroughError::BrokerErrno { errno, .. }) => *errno,
            Self::Passthrough(PassthroughError::GuestMemoryFault { .. }) => 14, // EFAULT
            Self::Passthrough(PassthroughError::DeviceNotAssigned(_)) => ERRNO_EACCES,
            Self::Passthrough(_) => ERRNO_EINVAL,
        }
    }
}

impl fmt::Display for DxgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DeviceNotOpen => write!(f, "/dev/dxg device descriptor is not open"),
            Self::PermissionDenied { luid } => {
                write!(f, "adapter LUID {luid} is not assigned to this sandbox")
            }
            Self::UnknownAdapterHandle(h) => {
                write!(
                    f,
                    "unknown or unauthorized dxg adapter handle 0x{:08x}",
                    h.v
                )
            }
            Self::UnknownDeviceHandle(h) => {
                write!(f, "unknown or unauthorized dxg device handle 0x{:08x}", h.v)
            }
            Self::UnsupportedMmBoundIoctl { request, name } => write!(
                f,
                "{name} (0x{request:08x}) is unsupported across a separate broker (dxgkrnl vm_mmap binds to current->mm; EOPNOTSUPP)"
            ),
            Self::UnsupportedIoctl { request } => {
                write!(f, "unsupported /dev/dxg ioctl 0x{request:08x}")
            }
            Self::NestedBufferTooLarge { len, max } => {
                write!(
                    f,
                    "/dev/dxg nested buffer length {len} exceeds cap of {max} bytes"
                )
            }
            Self::BufferTooShort { expected, actual } => {
                write!(
                    f,
                    "/dev/dxg ABI buffer too short: expected {expected} bytes, got {actual}"
                )
            }
            Self::InvalidArgument(msg) => write!(f, "invalid /dev/dxg argument: {msg}"),
            Self::Passthrough(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for DxgError {}

impl From<PassthroughError> for DxgError {
    fn from(err: PassthroughError) -> Self {
        Self::Passthrough(err)
    }
}

// ---------------------------------------------------------------------------
// Exact Verified C ABI Structs (d3dkmthk.h) + Safe Little-Endian Codecs
// ---------------------------------------------------------------------------

/// Windows locally unique identifier (`struct winluid`, 8 bytes, align 4).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct WinLuid {
    pub a: u32,
    pub b: u32,
}

impl WinLuid {
    pub const WIRE_LEN: usize = 8;

    pub const fn new(a: u32, b: u32) -> Self {
        Self { a, b }
    }

    pub fn from_bytes(src: &[u8]) -> Result<Self, DxgError> {
        check_len(src, Self::WIRE_LEN)?;
        Ok(Self {
            a: read_u32(src, 0),
            b: read_u32(src, 4),
        })
    }

    pub fn to_bytes(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        write_u32(&mut out, 0, self.a);
        write_u32(&mut out, 4, self.b);
        out
    }
}

impl fmt::Display for WinLuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LUID(0x{:08x}:0x{:08x})", self.b, self.a)
    }
}

/// Opaque kernel-mode WDDM handle (`struct d3dkmthandle`, 4 bytes, align 4).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct D3dkmtHandle {
    pub v: u32,
}

impl D3dkmtHandle {
    pub const WIRE_LEN: usize = 4;
    pub const NULL: Self = Self { v: 0 };

    pub const fn new(v: u32) -> Self {
        Self { v }
    }

    pub const fn is_null(self) -> bool {
        self.v == 0
    }
}

/// Adapter entry returned inside `LX_DXENUMADAPTERS3` (`struct d3dkmt_adapterinfo`, 20 B, align 4).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct D3dkmtAdapterInfo {
    pub adapter_handle: D3dkmtHandle,
    pub adapter_luid: WinLuid,
    pub num_sources: u32,
    pub present_move_regions_preferred: u32,
}

impl D3dkmtAdapterInfo {
    pub const WIRE_LEN: usize = 20;

    pub fn from_bytes(src: &[u8]) -> Result<Self, DxgError> {
        check_len(src, Self::WIRE_LEN)?;
        Ok(Self {
            adapter_handle: D3dkmtHandle::new(read_u32(src, 0)),
            adapter_luid: WinLuid::new(read_u32(src, 4), read_u32(src, 8)),
            num_sources: read_u32(src, 12),
            present_move_regions_preferred: read_u32(src, 16),
        })
    }

    pub fn to_bytes(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        write_u32(&mut out, 0, self.adapter_handle.v);
        write_u32(&mut out, 4, self.adapter_luid.a);
        write_u32(&mut out, 8, self.adapter_luid.b);
        write_u32(&mut out, 12, self.num_sources);
        write_u32(&mut out, 16, self.present_move_regions_preferred);
        out
    }
}

/// `LX_DXOPENADAPTERFROMLUID` (`struct d3dkmt_openadapterfromluid`, 12 B, align 4).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct D3dkmtOpenAdapterFromLuid {
    pub adapter_luid: WinLuid,
    pub adapter_handle: D3dkmtHandle,
}

impl D3dkmtOpenAdapterFromLuid {
    pub const WIRE_LEN: usize = 12;

    pub fn from_bytes(src: &[u8]) -> Result<Self, DxgError> {
        check_len(src, Self::WIRE_LEN)?;
        Ok(Self {
            adapter_luid: WinLuid::new(read_u32(src, 0), read_u32(src, 4)),
            adapter_handle: D3dkmtHandle::new(read_u32(src, 8)),
        })
    }

    pub fn to_bytes(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        write_u32(&mut out, 0, self.adapter_luid.a);
        write_u32(&mut out, 4, self.adapter_luid.b);
        write_u32(&mut out, 8, self.adapter_handle.v);
        out
    }
}

/// `LX_DXCLOSEADAPTER` (`struct d3dkmt_closeadapter`, 4 B, align 4).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct D3dkmtCloseAdapter {
    pub adapter_handle: D3dkmtHandle,
}

impl D3dkmtCloseAdapter {
    pub const WIRE_LEN: usize = 4;

    pub fn from_bytes(src: &[u8]) -> Result<Self, DxgError> {
        check_len(src, Self::WIRE_LEN)?;
        Ok(Self {
            adapter_handle: D3dkmtHandle::new(read_u32(src, 0)),
        })
    }

    pub fn to_bytes(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        write_u32(&mut out, 0, self.adapter_handle.v);
        out
    }
}

/// `LX_DXCREATEDEVICE` (`struct d3dkmt_createdevice`, 64 B, align 8).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct D3dkmtCreateDevice {
    pub adapter: D3dkmtHandle,
    pub reserved3: u32,
    pub flags: u32,
    pub device: D3dkmtHandle,
    pub command_buffer: u64,
    pub command_buffer_size: u32,
    pub reserved: u32,
    pub allocation_list: u64,
    pub allocation_list_size: u32,
    pub reserved1: u32,
    pub patch_location_list: u64,
    pub patch_location_list_size: u32,
    pub reserved2: u32,
}

impl D3dkmtCreateDevice {
    pub const WIRE_LEN: usize = 64;

    pub fn from_bytes(src: &[u8]) -> Result<Self, DxgError> {
        check_len(src, Self::WIRE_LEN)?;
        Ok(Self {
            adapter: D3dkmtHandle::new(read_u32(src, 0)),
            reserved3: read_u32(src, 4),
            flags: read_u32(src, 8),
            device: D3dkmtHandle::new(read_u32(src, 12)),
            command_buffer: read_u64(src, 16),
            command_buffer_size: read_u32(src, 24),
            reserved: read_u32(src, 28),
            allocation_list: read_u64(src, 32),
            allocation_list_size: read_u32(src, 40),
            reserved1: read_u32(src, 44),
            patch_location_list: read_u64(src, 48),
            patch_location_list_size: read_u32(src, 56),
            reserved2: read_u32(src, 60),
        })
    }

    pub fn to_bytes(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        write_u32(&mut out, 0, self.adapter.v);
        write_u32(&mut out, 4, self.reserved3);
        write_u32(&mut out, 8, self.flags);
        write_u32(&mut out, 12, self.device.v);
        write_u64(&mut out, 16, self.command_buffer);
        write_u32(&mut out, 24, self.command_buffer_size);
        write_u32(&mut out, 28, self.reserved);
        write_u64(&mut out, 32, self.allocation_list);
        write_u32(&mut out, 40, self.allocation_list_size);
        write_u32(&mut out, 44, self.reserved1);
        write_u64(&mut out, 48, self.patch_location_list);
        write_u32(&mut out, 56, self.patch_location_list_size);
        write_u32(&mut out, 60, self.reserved2);
        out
    }
}

/// `LX_DXDESTROYDEVICE` (`struct d3dkmt_destroydevice`, 4 B, align 4).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct D3dkmtDestroyDevice {
    pub device: D3dkmtHandle,
}

impl D3dkmtDestroyDevice {
    pub const WIRE_LEN: usize = 4;

    pub fn from_bytes(src: &[u8]) -> Result<Self, DxgError> {
        check_len(src, Self::WIRE_LEN)?;
        Ok(Self {
            device: D3dkmtHandle::new(read_u32(src, 0)),
        })
    }

    pub fn to_bytes(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        write_u32(&mut out, 0, self.device.v);
        out
    }
}

/// `struct d3dkmt_adaptertype` returned by `_KMTQAITYPE_ADAPTERTYPE` (4 B, align 4).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct D3dkmtAdapterType {
    pub value: u32,
}

impl D3dkmtAdapterType {
    pub const WIRE_LEN: usize = 4;

    pub const fn render_supported(self) -> bool {
        (self.value & (1 << 0)) != 0
    }

    pub const fn display_supported(self) -> bool {
        (self.value & (1 << 1)) != 0
    }

    pub const fn software_device(self) -> bool {
        (self.value & (1 << 2)) != 0
    }

    pub const fn hybrid_discrete(self) -> bool {
        (self.value & (1 << 4)) != 0
    }

    pub const fn hybrid_integrated(self) -> bool {
        (self.value & (1 << 5)) != 0
    }

    pub const fn paravirtualized(self) -> bool {
        (self.value & (1 << 7)) != 0
    }

    pub const fn compute_only(self) -> bool {
        (self.value & (1 << 11)) != 0
    }

    pub fn from_bytes(src: &[u8]) -> Result<Self, DxgError> {
        check_len(src, Self::WIRE_LEN)?;
        Ok(Self {
            value: read_u32(src, 0),
        })
    }

    pub fn to_bytes(&self) -> [u8; Self::WIRE_LEN] {
        self.value.to_le_bytes()
    }
}

/// `LX_DXQUERYADAPTERINFO` (`struct d3dkmt_queryadapterinfo`, 24 B, align 8).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct D3dkmtQueryAdapterInfo {
    pub adapter: D3dkmtHandle,
    pub info_type: u32,
    pub private_data: u64,
    pub private_data_size: u32,
    pub _pad: u32,
}

impl D3dkmtQueryAdapterInfo {
    pub const WIRE_LEN: usize = 24;
    pub const PRIVATE_DATA_OFFSET: usize = offset_of!(Self, private_data);

    pub fn from_bytes(src: &[u8]) -> Result<Self, DxgError> {
        check_len(src, Self::WIRE_LEN)?;
        Ok(Self {
            adapter: D3dkmtHandle::new(read_u32(src, 0)),
            info_type: read_u32(src, 4),
            private_data: read_u64(src, 8),
            private_data_size: read_u32(src, 16),
            _pad: 0,
        })
    }

    pub fn to_bytes(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        write_u32(&mut out, 0, self.adapter.v);
        write_u32(&mut out, 4, self.info_type);
        write_u64(&mut out, 8, self.private_data);
        write_u32(&mut out, 16, self.private_data_size);
        // Zero trailing padding bytes (`20..24`).
        out
    }
}

/// `LX_DXQUERYVIDEOMEMORYINFO` (`struct d3dkmt_queryvideomemoryinfo`, 56 B, align 8).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct D3dkmtQueryVideoMemoryInfo {
    pub process: u64,
    pub adapter: D3dkmtHandle,
    pub memory_segment_group: u32,
    pub budget: u64,
    pub current_usage: u64,
    pub current_reservation: u64,
    pub available_for_reservation: u64,
    pub physical_adapter_index: u32,
    pub _pad: u32,
}

impl D3dkmtQueryVideoMemoryInfo {
    pub const WIRE_LEN: usize = 56;

    pub fn from_bytes(src: &[u8]) -> Result<Self, DxgError> {
        check_len(src, Self::WIRE_LEN)?;
        Ok(Self {
            process: read_u64(src, 0),
            adapter: D3dkmtHandle::new(read_u32(src, 8)),
            memory_segment_group: read_u32(src, 12),
            budget: read_u64(src, 16),
            current_usage: read_u64(src, 24),
            current_reservation: read_u64(src, 32),
            available_for_reservation: read_u64(src, 40),
            physical_adapter_index: read_u32(src, 48),
            _pad: 0,
        })
    }

    pub fn to_bytes(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        write_u64(&mut out, 0, self.process);
        write_u32(&mut out, 8, self.adapter.v);
        write_u32(&mut out, 12, self.memory_segment_group);
        write_u64(&mut out, 16, self.budget);
        write_u64(&mut out, 24, self.current_usage);
        write_u64(&mut out, 32, self.current_reservation);
        write_u64(&mut out, 40, self.available_for_reservation);
        write_u32(&mut out, 48, self.physical_adapter_index);
        // Zero trailing padding bytes (`52..56`).
        out
    }
}

/// `LX_DXESCAPE` (`struct d3dkmt_escape`, 32 B, align 8).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct D3dkmtEscape {
    pub adapter: D3dkmtHandle,
    pub device: D3dkmtHandle,
    pub escape_type: u32,
    pub flags: u32,
    pub priv_drv_data: u64,
    pub priv_drv_data_size: u32,
    pub context: D3dkmtHandle,
}

impl D3dkmtEscape {
    pub const WIRE_LEN: usize = 32;
    pub const PRIV_DRV_DATA_OFFSET: usize = offset_of!(Self, priv_drv_data);

    pub fn from_bytes(src: &[u8]) -> Result<Self, DxgError> {
        check_len(src, Self::WIRE_LEN)?;
        Ok(Self {
            adapter: D3dkmtHandle::new(read_u32(src, 0)),
            device: D3dkmtHandle::new(read_u32(src, 4)),
            escape_type: read_u32(src, 8),
            flags: read_u32(src, 12),
            priv_drv_data: read_u64(src, 16),
            priv_drv_data_size: read_u32(src, 24),
            context: D3dkmtHandle::new(read_u32(src, 28)),
        })
    }

    pub fn to_bytes(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        write_u32(&mut out, 0, self.adapter.v);
        write_u32(&mut out, 4, self.device.v);
        write_u32(&mut out, 8, self.escape_type);
        write_u32(&mut out, 12, self.flags);
        write_u64(&mut out, 16, self.priv_drv_data);
        write_u32(&mut out, 24, self.priv_drv_data_size);
        write_u32(&mut out, 28, self.context.v);
        out
    }
}

/// `LX_DXENUMADAPTERS3` (`struct d3dkmt_enumadapters3`, 24 B, align 8).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct D3dkmtEnumAdapters3 {
    pub filter: u64,
    pub adapter_count: u32,
    pub reserved: u32,
    pub adapters: u64,
}

impl D3dkmtEnumAdapters3 {
    pub const WIRE_LEN: usize = 24;
    pub const ADAPTERS_OFFSET: usize = offset_of!(Self, adapters);

    pub fn from_bytes(src: &[u8]) -> Result<Self, DxgError> {
        check_len(src, Self::WIRE_LEN)?;
        Ok(Self {
            filter: read_u64(src, 0),
            adapter_count: read_u32(src, 8),
            reserved: read_u32(src, 12),
            adapters: read_u64(src, 16),
        })
    }

    pub fn to_bytes(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        write_u64(&mut out, 0, self.filter);
        write_u32(&mut out, 8, self.adapter_count);
        write_u32(&mut out, 12, self.reserved);
        write_u64(&mut out, 16, self.adapters);
        out
    }
}

/// `struct dxgk_isfeatureenabled_result` (4 B, align 2).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct DxgkIsFeatureEnabledResult {
    pub version: u16,
    pub flags: u16,
}

impl DxgkIsFeatureEnabledResult {
    pub const fn enabled(self) -> bool {
        (self.flags & (1 << 0)) != 0
    }

    pub const fn known_feature(self) -> bool {
        (self.flags & (1 << 1)) != 0
    }

    pub const fn supported_by_driver(self) -> bool {
        (self.flags & (1 << 2)) != 0
    }

    pub const fn supported_on_config(self) -> bool {
        (self.flags & (1 << 3)) != 0
    }
}

/// `LX_ISFEATUREENABLED` (`struct d3dkmt_isfeatureenabled`, 12 B, align 4).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct D3dkmtIsFeatureEnabled {
    pub adapter: D3dkmtHandle,
    pub feature_id: u32,
    pub result: DxgkIsFeatureEnabledResult,
}

impl D3dkmtIsFeatureEnabled {
    pub const WIRE_LEN: usize = 12;

    pub fn from_bytes(src: &[u8]) -> Result<Self, DxgError> {
        check_len(src, Self::WIRE_LEN)?;
        Ok(Self {
            adapter: D3dkmtHandle::new(read_u32(src, 0)),
            feature_id: read_u32(src, 4),
            result: DxgkIsFeatureEnabledResult {
                version: read_u16(src, 8),
                flags: read_u16(src, 10),
            },
        })
    }

    pub fn to_bytes(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        write_u32(&mut out, 0, self.adapter.v);
        write_u32(&mut out, 4, self.feature_id);
        write_u16(&mut out, 8, self.result.version);
        write_u16(&mut out, 10, self.result.flags);
        out
    }
}

// Compile-time ABI layout assertions verified against `include/misc/d3dkmthk.h`
// from `microsoft/WSL2-Linux-Kernel` (LP64 Linux x86_64 / aarch64).
const _: () = {
    assert!(size_of::<WinLuid>() == 8 && align_of::<WinLuid>() == 4);
    assert!(offset_of!(WinLuid, a) == 0);
    assert!(offset_of!(WinLuid, b) == 4);

    assert!(size_of::<D3dkmtHandle>() == 4 && align_of::<D3dkmtHandle>() == 4);

    assert!(size_of::<D3dkmtAdapterInfo>() == 20 && align_of::<D3dkmtAdapterInfo>() == 4);
    assert!(offset_of!(D3dkmtAdapterInfo, adapter_handle) == 0);
    assert!(offset_of!(D3dkmtAdapterInfo, adapter_luid) == 4);
    assert!(offset_of!(D3dkmtAdapterInfo, num_sources) == 12);
    assert!(offset_of!(D3dkmtAdapterInfo, present_move_regions_preferred) == 16);

    assert!(
        size_of::<D3dkmtOpenAdapterFromLuid>() == 12
            && align_of::<D3dkmtOpenAdapterFromLuid>() == 4
    );
    assert!(offset_of!(D3dkmtOpenAdapterFromLuid, adapter_luid) == 0);
    assert!(offset_of!(D3dkmtOpenAdapterFromLuid, adapter_handle) == 8);

    assert!(size_of::<D3dkmtCloseAdapter>() == 4 && align_of::<D3dkmtCloseAdapter>() == 4);
    assert!(offset_of!(D3dkmtCloseAdapter, adapter_handle) == 0);

    assert!(size_of::<D3dkmtCreateDevice>() == 64 && align_of::<D3dkmtCreateDevice>() == 8);
    assert!(offset_of!(D3dkmtCreateDevice, adapter) == 0);
    assert!(offset_of!(D3dkmtCreateDevice, reserved3) == 4);
    assert!(offset_of!(D3dkmtCreateDevice, flags) == 8);
    assert!(offset_of!(D3dkmtCreateDevice, device) == 12);
    assert!(offset_of!(D3dkmtCreateDevice, command_buffer) == 16);
    assert!(offset_of!(D3dkmtCreateDevice, command_buffer_size) == 24);
    assert!(offset_of!(D3dkmtCreateDevice, allocation_list) == 32);
    assert!(offset_of!(D3dkmtCreateDevice, allocation_list_size) == 40);
    assert!(offset_of!(D3dkmtCreateDevice, patch_location_list) == 48);
    assert!(offset_of!(D3dkmtCreateDevice, patch_location_list_size) == 56);

    assert!(size_of::<D3dkmtDestroyDevice>() == 4 && align_of::<D3dkmtDestroyDevice>() == 4);
    assert!(offset_of!(D3dkmtDestroyDevice, device) == 0);

    assert!(size_of::<D3dkmtAdapterType>() == 4 && align_of::<D3dkmtAdapterType>() == 4);

    assert!(size_of::<D3dkmtQueryAdapterInfo>() == 24 && align_of::<D3dkmtQueryAdapterInfo>() == 8);
    assert!(offset_of!(D3dkmtQueryAdapterInfo, adapter) == 0);
    assert!(offset_of!(D3dkmtQueryAdapterInfo, info_type) == 4);
    assert!(offset_of!(D3dkmtQueryAdapterInfo, private_data) == 8);
    assert!(offset_of!(D3dkmtQueryAdapterInfo, private_data_size) == 16);

    assert!(
        size_of::<D3dkmtQueryVideoMemoryInfo>() == 56
            && align_of::<D3dkmtQueryVideoMemoryInfo>() == 8
    );
    assert!(offset_of!(D3dkmtQueryVideoMemoryInfo, process) == 0);
    assert!(offset_of!(D3dkmtQueryVideoMemoryInfo, adapter) == 8);
    assert!(offset_of!(D3dkmtQueryVideoMemoryInfo, memory_segment_group) == 12);
    assert!(offset_of!(D3dkmtQueryVideoMemoryInfo, budget) == 16);
    assert!(offset_of!(D3dkmtQueryVideoMemoryInfo, current_usage) == 24);
    assert!(offset_of!(D3dkmtQueryVideoMemoryInfo, current_reservation) == 32);
    assert!(offset_of!(D3dkmtQueryVideoMemoryInfo, available_for_reservation) == 40);
    assert!(offset_of!(D3dkmtQueryVideoMemoryInfo, physical_adapter_index) == 48);

    assert!(size_of::<D3dkmtEscape>() == 32 && align_of::<D3dkmtEscape>() == 8);
    assert!(offset_of!(D3dkmtEscape, adapter) == 0);
    assert!(offset_of!(D3dkmtEscape, device) == 4);
    assert!(offset_of!(D3dkmtEscape, escape_type) == 8);
    assert!(offset_of!(D3dkmtEscape, flags) == 12);
    assert!(offset_of!(D3dkmtEscape, priv_drv_data) == 16);
    assert!(offset_of!(D3dkmtEscape, priv_drv_data_size) == 24);
    assert!(offset_of!(D3dkmtEscape, context) == 28);

    assert!(size_of::<D3dkmtEnumAdapters3>() == 24 && align_of::<D3dkmtEnumAdapters3>() == 8);
    assert!(offset_of!(D3dkmtEnumAdapters3, filter) == 0);
    assert!(offset_of!(D3dkmtEnumAdapters3, adapter_count) == 8);
    assert!(offset_of!(D3dkmtEnumAdapters3, reserved) == 12);
    assert!(offset_of!(D3dkmtEnumAdapters3, adapters) == 16);

    assert!(size_of::<D3dkmtIsFeatureEnabled>() == 12 && align_of::<D3dkmtIsFeatureEnabled>() == 4);
    assert!(offset_of!(D3dkmtIsFeatureEnabled, adapter) == 0);
    assert!(offset_of!(D3dkmtIsFeatureEnabled, feature_id) == 4);
    assert!(offset_of!(D3dkmtIsFeatureEnabled, result) == 8);
};

// ---------------------------------------------------------------------------
// Upgrade State Handover & Host Adapter Discovery
// ---------------------------------------------------------------------------

/// Serializable handle-table snapshot handed over from Warden A to Warden B
/// during a zero-downtime `rvisor-warden-gpuio` `AttachStandby` ->
/// `CommitActive` -> `Detach` live upgrade.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DxgUpgradeState {
    /// Live broker-held `/dev/dxg` file descriptor ID, if opened.
    pub broker_fd: Option<BrokerFdId>,
    /// Assigned adapter LUIDs authorized for this sandbox.
    pub assigned_luids: Vec<WinLuid>,
    /// Tracked open adapter handles: `(adapter_handle, luid, refcount)`.
    pub adapters: Vec<(D3dkmtHandle, WinLuid, u32)>,
    /// Tracked open device handles: `(device_handle, parent_adapter_handle)`.
    pub devices: Vec<(D3dkmtHandle, D3dkmtHandle)>,
}

/// Summary of one host `/dev/dxg` adapter returned by [`probe_host_adapters`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct HostDxgAdapterInfo {
    pub luid: WinLuid,
    pub adapter_type: D3dkmtAdapterType,
    pub driver_version: Option<u32>,
    pub local_vram_budget: u64,
    pub num_sources: u32,
}

/// Privileged host-side helper that enumerates all host `/dev/dxg` adapters
/// through `broker`, queries their adapter type and local VRAM budget, and
/// closes every temporary probe handle before returning.
///
/// Intended for worker placement / test setup so a sandbox's [`DxgProxy`] can
/// be configured with a single assigned `WinLuid`. Never exposed to untrusted
/// guests.
pub fn probe_host_adapters<B: BrokerTransport>(
    broker: &B,
    broker_fd: BrokerFdId,
) -> Result<Vec<HostDxgAdapterInfo>, DxgError> {
    let mut primary = D3dkmtEnumAdapters3 {
        filter: D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_COMPUTE_ONLY
            | D3DKMT_ENUMADAPTERS_FILTER_INCLUDE_DISPLAY_ONLY,
        adapter_count: D3DKMT_ADAPTERS_MAX as u32,
        reserved: 0,
        adapters: 0,
    }
    .to_bytes();
    let mut nested = vec![0u8; D3DKMT_ADAPTERS_MAX * D3dkmtAdapterInfo::WIRE_LEN];
    let ret = broker.ioctl_with_nested_arena(
        broker_fd,
        LX_DXENUMADAPTERS3,
        &mut primary,
        D3dkmtEnumAdapters3::ADAPTERS_OFFSET,
        &mut nested,
    )?;
    if ret < 0 {
        return Err(DxgError::Passthrough(PassthroughError::BrokerErrno {
            op: "LX_DXENUMADAPTERS3",
            errno: -ret,
        }));
    }

    let out = D3dkmtEnumAdapters3::from_bytes(&primary)?;
    let count = (out.adapter_count as usize).min(D3DKMT_ADAPTERS_MAX);
    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let off = i * D3dkmtAdapterInfo::WIRE_LEN;
        entries.push(D3dkmtAdapterInfo::from_bytes(
            &nested[off..off + D3dkmtAdapterInfo::WIRE_LEN],
        )?);
    }

    let mut results = Vec::with_capacity(entries.len());
    for entry in &entries {
        if entry.adapter_handle.is_null() {
            continue;
        }
        // Query adapter type (`_KMTQAITYPE_ADAPTERTYPE`).
        let mut qai_primary = D3dkmtQueryAdapterInfo {
            adapter: entry.adapter_handle,
            info_type: KMTQAITYPE_ADAPTERTYPE,
            private_data: 0,
            private_data_size: D3dkmtAdapterType::WIRE_LEN as u32,
            _pad: 0,
        }
        .to_bytes();
        let mut type_buf = [0u8; D3dkmtAdapterType::WIRE_LEN];
        let adapter_type = match broker.ioctl_with_nested_arena(
            broker_fd,
            LX_DXQUERYADAPTERINFO,
            &mut qai_primary,
            D3dkmtQueryAdapterInfo::PRIVATE_DATA_OFFSET,
            &mut type_buf,
        ) {
            Ok(r) if r >= 0 => D3dkmtAdapterType::from_bytes(&type_buf).unwrap_or_default(),
            _ => D3dkmtAdapterType::default(),
        };

        // Query WDDM driver version (`KMTQAITYPE_DRIVERVERSION`).
        let mut drv_primary = D3dkmtQueryAdapterInfo {
            adapter: entry.adapter_handle,
            info_type: KMTQAITYPE_DRIVERVERSION,
            private_data: 0,
            private_data_size: 4,
            _pad: 0,
        }
        .to_bytes();
        let mut drv_buf = [0u8; 4];
        let driver_version = match broker.ioctl_with_nested_arena(
            broker_fd,
            LX_DXQUERYADAPTERINFO,
            &mut drv_primary,
            D3dkmtQueryAdapterInfo::PRIVATE_DATA_OFFSET,
            &mut drv_buf,
        ) {
            Ok(r) if r >= 0 => Some(u32::from_le_bytes(drv_buf)),
            _ => None,
        };

        // Query local VRAM budget (`LX_DXQUERYVIDEOMEMORYINFO`).
        let mut qvmi_buf = D3dkmtQueryVideoMemoryInfo {
            process: 0,
            adapter: entry.adapter_handle,
            memory_segment_group: D3DKMT_MEMORY_SEGMENT_GROUP_LOCAL,
            ..Default::default()
        }
        .to_bytes();
        let local_vram_budget =
            match broker.ioctl(broker_fd, LX_DXQUERYVIDEOMEMORYINFO, 0, &mut qvmi_buf) {
                Ok(r) if r >= 0 => D3dkmtQueryVideoMemoryInfo::from_bytes(&qvmi_buf)
                    .map(|q| q.budget)
                    .unwrap_or(0),
                _ => 0,
            };

        results.push(HostDxgAdapterInfo {
            luid: entry.adapter_luid,
            adapter_type,
            driver_version,
            local_vram_budget,
            num_sources: entry.num_sources,
        });
    }

    // Close every temporary adapter handle opened during probing.
    for entry in &entries {
        if !entry.adapter_handle.is_null() {
            let mut close_buf = D3dkmtCloseAdapter {
                adapter_handle: entry.adapter_handle,
            }
            .to_bytes();
            let _ = broker.ioctl(broker_fd, LX_DXCLOSEADAPTER, 0, &mut close_buf);
        }
    }

    Ok(results)
}

// ---------------------------------------------------------------------------
// DxgProxy
// ---------------------------------------------------------------------------

#[derive(Default)]
struct DxgHandleTable {
    /// `adapter_handle -> (luid, refcount)`
    adapters: BTreeMap<D3dkmtHandle, (WinLuid, u32)>,
    /// `device_handle -> parent_adapter_handle`
    devices: BTreeMap<D3dkmtHandle, D3dkmtHandle>,
}

/// Experimental `#![forbid(unsafe_code)]` WSL2 `/dev/dxg` passthrough driver.
///
/// Enforces:
/// - Strict TOCTOU-immune Copy-In -> Validate -> Relocate into Broker Fixed
///   Arena -> Broker Ioctl -> Copy-Out (restoring guest pointer fields so
///   broker VAs never escape into guest memory, and skipping copy-out on error).
/// - Strict multi-adapter LUID isolation (`assigned_luids`), closing any
///   unassigned host adapter handles returned by `LX_DXENUMADAPTERS3`.
/// - Tracked adapter & device handle ownership (forged/foreign/closed handles
///   are rejected before touching the broker).
/// - Explicit `EOPNOTSUPP` fail-closed rejection of `current->mm`-binding
///   compute/mapping ioctls.
/// - Clean state export/import across zero-downtime warden upgrades.
pub struct DxgProxy<B: BrokerTransport> {
    broker: B,
    assigned_luids: Vec<WinLuid>,
    assigned_luid_set: BTreeSet<WinLuid>,
    broker_fd: RwLock<Option<BrokerFdId>>,
    handles: RwLock<DxgHandleTable>,
    dispatched_ioctls: AtomicU64,
}

impl<B: BrokerTransport> DxgProxy<B> {
    /// Creates a new `/dev/dxg` proxy authorized strictly for `assigned_luids`.
    pub fn new(broker: B, assigned_luids: Vec<WinLuid>) -> Self {
        let mut deduped = Vec::with_capacity(assigned_luids.len());
        let mut set = BTreeSet::new();
        for luid in assigned_luids {
            if set.insert(luid) {
                deduped.push(luid);
            }
        }
        Self {
            broker,
            assigned_luids: deduped,
            assigned_luid_set: set,
            broker_fd: RwLock::new(None),
            handles: RwLock::new(DxgHandleTable::default()),
            dispatched_ioctls: AtomicU64::new(0),
        }
    }

    /// Reconstructs a `DxgProxy` in a newly upgraded warden from state exported
    /// by the outgoing warden via [`Self::export_upgrade_state`].
    ///
    /// Validates that:
    /// - `broker_fd` is present whenever any adapters or devices are tracked,
    /// - every tracked adapter handle is non-null, unique, has non-zero
    ///   refcount, and references an authorized LUID, and
    /// - every tracked device handle is non-null, unique, and references a
    ///   tracked parent adapter.
    pub fn from_upgrade_state(broker: B, state: DxgUpgradeState) -> Result<Self, DxgError> {
        if state.broker_fd.is_none() && (!state.adapters.is_empty() || !state.devices.is_empty()) {
            return Err(DxgError::InvalidArgument(
                "upgrade state contains tracked adapters or devices without an open broker_fd"
                    .into(),
            ));
        }
        let proxy = Self::new(broker, state.assigned_luids);
        let mut table = DxgHandleTable::default();
        for (handle, luid, refcount) in state.adapters {
            if handle.is_null() || refcount == 0 {
                return Err(DxgError::InvalidArgument(
                    "upgrade state contains null adapter handle or zero refcount".into(),
                ));
            }
            if !proxy.assigned_luid_set.contains(&luid) {
                return Err(DxgError::PermissionDenied { luid });
            }
            if table.adapters.insert(handle, (luid, refcount)).is_some() {
                return Err(DxgError::InvalidArgument(format!(
                    "upgrade state contains duplicate adapter handle 0x{:08x}",
                    handle.v
                )));
            }
        }
        for (dev, adapter) in state.devices {
            if dev.is_null() || !table.adapters.contains_key(&adapter) {
                return Err(DxgError::InvalidArgument(format!(
                    "upgrade state device 0x{:08x} references untracked adapter 0x{:08x}",
                    dev.v, adapter.v
                )));
            }
            if table.devices.insert(dev, adapter).is_some() {
                return Err(DxgError::InvalidArgument(format!(
                    "upgrade state contains duplicate device handle 0x{:08x}",
                    dev.v
                )));
            }
        }
        *proxy.broker_fd.write().unwrap_or_else(|e| e.into_inner()) = state.broker_fd;
        *proxy.handles.write().unwrap_or_else(|e| e.into_inner()) = table;
        Ok(proxy)
    }

    /// Snapshots the live broker FD, assigned LUIDs, and tracked adapter/device
    /// handles for handover to a standby warden during a live upgrade.
    pub fn export_upgrade_state(&self) -> DxgUpgradeState {
        let broker_fd = *self.broker_fd.read().unwrap_or_else(|e| e.into_inner());
        let table = self.handles.read().unwrap_or_else(|e| e.into_inner());
        let adapters = table
            .adapters
            .iter()
            .map(|(&h, &(luid, rc))| (h, luid, rc))
            .collect();
        let devices = table.devices.iter().map(|(&d, &a)| (d, a)).collect();
        DxgUpgradeState {
            broker_fd,
            assigned_luids: self.assigned_luids.clone(),
            adapters,
            devices,
        }
    }

    /// Returns a reference to the underlying [`BrokerTransport`].
    pub const fn broker(&self) -> &B {
        &self.broker
    }

    /// Consumes the proxy and returns the underlying [`BrokerTransport`]
    /// (for example, to call `GpuioBrokerTransport::detach`).
    pub fn into_broker(self) -> B {
        self.broker
    }

    /// Returns the list of adapter LUIDs assigned to this sandbox.
    pub fn assigned_luids(&self) -> &[WinLuid] {
        &self.assigned_luids
    }

    /// Returns the currently open broker `/dev/dxg` descriptor, if any.
    pub fn broker_fd(&self) -> Option<BrokerFdId> {
        *self.broker_fd.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Total number of `/dev/dxg` ioctls dispatched to the broker.
    pub fn dispatched_ioctl_count(&self) -> u64 {
        self.dispatched_ioctls.load(Ordering::Relaxed)
    }

    /// Number of currently tracked live adapter handles.
    pub fn tracked_adapter_count(&self) -> usize {
        self.handles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .adapters
            .len()
    }

    /// Number of currently tracked live device handles.
    pub fn tracked_device_count(&self) -> usize {
        self.handles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .devices
            .len()
    }

    /// Returns a snapshot of currently tracked live adapter handles.
    pub fn tracked_adapter_handles(&self) -> Vec<D3dkmtHandle> {
        self.handles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .adapters
            .keys()
            .copied()
            .collect()
    }

    /// Returns a snapshot of currently tracked live device handles.
    pub fn tracked_device_handles(&self) -> Vec<D3dkmtHandle> {
        self.handles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .devices
            .keys()
            .copied()
            .collect()
    }

    /// Opens `/dev/dxg` inside the broker process and associates it with this proxy.
    pub fn open(&self) -> Result<BrokerFdId, DxgError> {
        let mut slot = self.broker_fd.write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = *slot {
            return Ok(existing);
        }
        let bfd = self.broker.open_device(DXG_DEVICE_PATH, DXG_OPEN_RDWR)?;
        *slot = Some(bfd);
        Ok(bfd)
    }

    /// Closes the broker `/dev/dxg` descriptor and clears tracked handles.
    pub fn close(&self) -> Result<(), DxgError> {
        let bfd = self
            .broker_fd
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or(DxgError::DeviceNotOpen)?;
        let res = self.broker.close_fd(bfd);
        if res.is_err() {
            *self.broker_fd.write().unwrap_or_else(|e| e.into_inner()) = Some(bfd);
            res?;
        }
        let mut table = self.handles.write().unwrap_or_else(|e| e.into_inner());
        table.adapters.clear();
        table.devices.clear();
        Ok(())
    }

    /// Maximum nested user buffer length permitted by this proxy & broker.
    fn max_nested_bytes(&self) -> usize {
        MAX_DXG_NESTED_BYTES
            .min(self.broker.arena_capacity())
            .saturating_sub(NESTED_ARENA_HEADER_RESERVE)
    }

    fn require_broker_fd(&self) -> Result<BrokerFdId, DxgError> {
        self.broker_fd().ok_or(DxgError::DeviceNotOpen)
    }

    fn ensure_tracked_adapter(&self, handle: D3dkmtHandle) -> Result<WinLuid, DxgError> {
        if handle.is_null() {
            return Err(DxgError::UnknownAdapterHandle(handle));
        }
        let table = self.handles.read().unwrap_or_else(|e| e.into_inner());
        table
            .adapters
            .get(&handle)
            .map(|&(luid, _)| luid)
            .ok_or(DxgError::UnknownAdapterHandle(handle))
    }

    fn ensure_tracked_device_for_adapter(
        &self,
        device: D3dkmtHandle,
        adapter: D3dkmtHandle,
    ) -> Result<(), DxgError> {
        if device.is_null() {
            return Err(DxgError::UnknownDeviceHandle(device));
        }
        let table = self.handles.read().unwrap_or_else(|e| e.into_inner());
        match table.devices.get(&device) {
            Some(&parent) if parent == adapter => Ok(()),
            _ => Err(DxgError::UnknownDeviceHandle(device)),
        }
    }

    fn register_adapter(&self, handle: D3dkmtHandle, luid: WinLuid) {
        if handle.is_null() {
            return;
        }
        let mut table = self.handles.write().unwrap_or_else(|e| e.into_inner());
        table
            .adapters
            .entry(handle)
            .and_modify(|(_, rc)| *rc = rc.saturating_add(1))
            .or_insert((luid, 1));
    }

    fn close_host_adapter_best_effort(&self, broker_fd: BrokerFdId, handle: D3dkmtHandle) {
        if handle.is_null() {
            return;
        }
        let mut close_buf = D3dkmtCloseAdapter {
            adapter_handle: handle,
        }
        .to_bytes();
        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let _ = self
            .broker
            .ioctl(broker_fd, LX_DXCLOSEADAPTER, 0, &mut close_buf);
    }

    fn destroy_host_device_best_effort(&self, broker_fd: BrokerFdId, device: D3dkmtHandle) {
        if device.is_null() {
            return;
        }
        let mut destroy_buf = D3dkmtDestroyDevice { device }.to_bytes();
        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let _ = self
            .broker
            .ioctl(broker_fd, LX_DXDESTROYDEVICE, 0, &mut destroy_buf);
    }

    /// Dispatches a guest `/dev/dxg` ioctl against untrusted `guest_mem` at
    /// `guest_param_addr`.
    ///
    /// - Enforces strict TOCTOU-immune single copy-in, validation, broker
    ///   fixed-arena staging, and sanitized copy-out (never leaking broker VAs).
    /// - Rejects `current->mm`-binding compute/mapping ioctls fail-closed with
    ///   [`DxgError::UnsupportedMmBoundIoctl`] (`EOPNOTSUPP`).
    pub fn ioctl<M: GuestMemory>(
        &self,
        request: u64,
        guest_param_addr: u64,
        guest_mem: &M,
    ) -> Result<i32, DxgError> {
        // Explicit fail-closed rejection of `current->mm`-binding compute/mapping ioctls
        // BEFORE reading guest memory or touching the broker.
        if let Some(name) = mm_bound_compute_ioctl_name(request) {
            return Err(DxgError::UnsupportedMmBoundIoctl { request, name });
        }

        let broker_fd = self.require_broker_fd()?;

        match request {
            LX_DXENUMADAPTERS3 => {
                self.handle_enum_adapters3(broker_fd, guest_param_addr, guest_mem)
            }
            LX_DXOPENADAPTERFROMLUID => {
                self.handle_open_adapter_from_luid(broker_fd, guest_param_addr, guest_mem)
            }
            LX_DXCLOSEADAPTER => self.handle_close_adapter(broker_fd, guest_param_addr, guest_mem),
            LX_DXCREATEDEVICE => self.handle_create_device(broker_fd, guest_param_addr, guest_mem),
            LX_DXDESTROYDEVICE => {
                self.handle_destroy_device(broker_fd, guest_param_addr, guest_mem)
            }
            LX_DXQUERYADAPTERINFO => {
                self.handle_query_adapter_info(broker_fd, guest_param_addr, guest_mem)
            }
            LX_DXQUERYVIDEOMEMORYINFO => {
                self.handle_query_video_memory_info(broker_fd, guest_param_addr, guest_mem)
            }
            LX_DXESCAPE => self.handle_escape(broker_fd, guest_param_addr, guest_mem),
            LX_ISFEATUREENABLED => {
                self.handle_is_feature_enabled(broker_fd, guest_param_addr, guest_mem)
            }
            _ => Err(DxgError::UnsupportedIoctl { request }),
        }
    }

    fn handle_enum_adapters3<M: GuestMemory>(
        &self,
        broker_fd: BrokerFdId,
        guest_param_addr: u64,
        guest_mem: &M,
    ) -> Result<i32, DxgError> {
        // Stage 1: Copy-In primary struct ONCE from guest memory.
        let mut raw = [0u8; D3dkmtEnumAdapters3::WIRE_LEN];
        guest_mem.read_bytes(guest_param_addr, &mut raw)?;
        let req = D3dkmtEnumAdapters3::from_bytes(&raw)?;

        // Guard against unbounded counts & integer overflow on `adapter_count * 20`.
        let guest_cap = req.adapter_count as usize;
        if req.adapters != 0 {
            if guest_cap > D3DKMT_ADAPTERS_MAX {
                return Err(DxgError::NestedBufferTooLarge {
                    len: guest_cap.saturating_mul(D3dkmtAdapterInfo::WIRE_LEN),
                    max: D3DKMT_ADAPTERS_MAX * D3dkmtAdapterInfo::WIRE_LEN,
                });
            }
            if guest_cap.checked_mul(D3dkmtAdapterInfo::WIRE_LEN).is_none() {
                return Err(DxgError::InvalidArgument(
                    "LX_DXENUMADAPTERS3 adapter_count byte length overflow".into(),
                ));
            }
        }

        // Query host driver with a bounded staging buffer (`D3DKMT_ADAPTERS_MAX`)
        // so we can filter strictly to `assigned_luids` without leaking host
        // adapter counts or failing when `guest_cap < host_total`.
        let mut host_primary = D3dkmtEnumAdapters3 {
            filter: req.filter,
            adapter_count: D3DKMT_ADAPTERS_MAX as u32,
            reserved: 0,
            adapters: 0,
        }
        .to_bytes();
        let mut host_nested = vec![0u8; D3DKMT_ADAPTERS_MAX * D3dkmtAdapterInfo::WIRE_LEN];

        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let ret = self.broker.ioctl_with_nested_arena(
            broker_fd,
            LX_DXENUMADAPTERS3,
            &mut host_primary,
            D3dkmtEnumAdapters3::ADAPTERS_OFFSET,
            &mut host_nested,
        )?;
        if ret < 0 {
            return Ok(ret);
        }

        let host_out = D3dkmtEnumAdapters3::from_bytes(&host_primary)?;
        let returned_count = (host_out.adapter_count as usize).min(D3DKMT_ADAPTERS_MAX);

        let mut allowed = Vec::new();
        for i in 0..returned_count {
            let off = i * D3dkmtAdapterInfo::WIRE_LEN;
            let entry = D3dkmtAdapterInfo::from_bytes(
                &host_nested[off..off + D3dkmtAdapterInfo::WIRE_LEN],
            )?;
            if entry.adapter_handle.is_null() {
                continue;
            }
            if self.assigned_luid_set.contains(&entry.adapter_luid) {
                allowed.push(entry);
            } else {
                // Immediately close every filtered-out host adapter handle so the
                // broker never leaks handles to unassigned host GPUs.
                self.close_host_adapter_best_effort(broker_fd, entry.adapter_handle);
            }
        }

        // Preserve guest's original `adapters` pointer field in every response!
        let guest_out = D3dkmtEnumAdapters3 {
            filter: req.filter,
            adapter_count: allowed.len() as u32,
            reserved: 0,
            adapters: req.adapters,
        };

        // Count-only query (`adapters == 0`): close all opened handles so none
        // leak, report ONLY the assigned adapter count, and return `Ok(0)`.
        if req.adapters == 0 {
            for entry in &allowed {
                self.close_host_adapter_best_effort(broker_fd, entry.adapter_handle);
            }
            guest_mem.write_bytes(guest_param_addr, &guest_out.to_bytes())?;
            return Ok(ret);
        }

        // Non-null guest buffer too small (`guest_cap < allowed.len()`):
        // close all opened handles, write required `adapter_count`, leave guest
        // `adapters` array untouched, and return `-EOVERFLOW` (`-75`), matching
        // WSL2 `dxgkrnl`'s `STATUS_BUFFER_TOO_SMALL -> -EOVERFLOW`.
        if guest_cap < allowed.len() {
            for entry in &allowed {
                self.close_host_adapter_best_effort(broker_fd, entry.adapter_handle);
            }
            guest_mem.write_bytes(guest_param_addr, &guest_out.to_bytes())?;
            return Ok(-ERRNO_EOVERFLOW);
        }

        // Copy allowed adapter entries and primary struct to guest memory;
        // if guest memory faults, close every newly opened handle so none leak.
        let mut guest_entries = vec![0u8; allowed.len() * D3dkmtAdapterInfo::WIRE_LEN];
        for (idx, entry) in allowed.iter().enumerate() {
            let off = idx * D3dkmtAdapterInfo::WIRE_LEN;
            guest_entries[off..off + D3dkmtAdapterInfo::WIRE_LEN]
                .copy_from_slice(&entry.to_bytes());
        }
        let copy_res = (|| -> Result<(), PassthroughError> {
            if !guest_entries.is_empty() {
                guest_mem.write_bytes(req.adapters, &guest_entries)?;
            }
            guest_mem.write_bytes(guest_param_addr, &guest_out.to_bytes())?;
            Ok(())
        })();
        if let Err(err) = copy_res {
            for entry in &allowed {
                self.close_host_adapter_best_effort(broker_fd, entry.adapter_handle);
            }
            return Err(err.into());
        }

        // Register all returned allowed adapter handles in our ownership table.
        for entry in &allowed {
            self.register_adapter(entry.adapter_handle, entry.adapter_luid);
        }
        Ok(ret)
    }

    fn handle_open_adapter_from_luid<M: GuestMemory>(
        &self,
        broker_fd: BrokerFdId,
        guest_param_addr: u64,
        guest_mem: &M,
    ) -> Result<i32, DxgError> {
        let mut raw = [0u8; D3dkmtOpenAdapterFromLuid::WIRE_LEN];
        guest_mem.read_bytes(guest_param_addr, &mut raw)?;
        let mut req = D3dkmtOpenAdapterFromLuid::from_bytes(&raw)?;

        // Enforce LUID allowlist strictly BEFORE touching the broker.
        if !self.assigned_luid_set.contains(&req.adapter_luid) {
            return Err(DxgError::PermissionDenied {
                luid: req.adapter_luid,
            });
        }
        req.adapter_handle = D3dkmtHandle::NULL;
        let mut buf = req.to_bytes();

        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let ret = self
            .broker
            .ioctl(broker_fd, LX_DXOPENADAPTERFROMLUID, 0, &mut buf)?;
        if ret < 0 {
            return Ok(ret);
        }

        let out = D3dkmtOpenAdapterFromLuid::from_bytes(&buf)?;
        if let Err(err) = guest_mem.write_bytes(guest_param_addr, &out.to_bytes()) {
            self.close_host_adapter_best_effort(broker_fd, out.adapter_handle);
            return Err(err.into());
        }
        self.register_adapter(out.adapter_handle, req.adapter_luid);
        Ok(ret)
    }

    fn handle_close_adapter<M: GuestMemory>(
        &self,
        broker_fd: BrokerFdId,
        guest_param_addr: u64,
        guest_mem: &M,
    ) -> Result<i32, DxgError> {
        let mut raw = [0u8; D3dkmtCloseAdapter::WIRE_LEN];
        guest_mem.read_bytes(guest_param_addr, &mut raw)?;
        let req = D3dkmtCloseAdapter::from_bytes(&raw)?;

        // Atomically reserve/remove handle ownership before broker dispatch to
        // prevent concurrent use-after-close, restoring cleanly on broker failure.
        let removed_state = {
            let mut table = self.handles.write().unwrap_or_else(|e| e.into_inner());
            let Some(&(luid, rc)) = table.adapters.get(&req.adapter_handle) else {
                return Err(DxgError::UnknownAdapterHandle(req.adapter_handle));
            };
            if rc > 1 {
                table.adapters.insert(req.adapter_handle, (luid, rc - 1));
                (luid, Vec::new())
            } else {
                table.adapters.remove(&req.adapter_handle);
                let child_devs: Vec<D3dkmtHandle> = table
                    .devices
                    .iter()
                    .filter_map(|(&d, &a)| (a == req.adapter_handle).then_some(d))
                    .collect();
                for d in &child_devs {
                    table.devices.remove(d);
                }
                (luid, child_devs)
            }
        };

        let mut buf = req.to_bytes();
        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let res = self.broker.ioctl(broker_fd, LX_DXCLOSEADAPTER, 0, &mut buf);
        match res {
            Ok(ret) if ret >= 0 => {
                guest_mem.write_bytes(guest_param_addr, &buf)?;
                Ok(ret)
            }
            other => {
                let (luid, child_devs) = removed_state;
                let mut table = self.handles.write().unwrap_or_else(|e| e.into_inner());
                if self.broker_fd() == Some(broker_fd) {
                    // Increment refcount by 1 rather than overwriting with a stale
                    // `orig_rc` so concurrent opens/closes are preserved accurately.
                    table
                        .adapters
                        .entry(req.adapter_handle)
                        .and_modify(|(_, c)| *c = c.saturating_add(1))
                        .or_insert((luid, 1));
                    for d in child_devs {
                        table.devices.insert(d, req.adapter_handle);
                    }
                }
                drop(table);
                Ok(other?)
            }
        }
    }

    fn handle_create_device<M: GuestMemory>(
        &self,
        broker_fd: BrokerFdId,
        guest_param_addr: u64,
        guest_mem: &M,
    ) -> Result<i32, DxgError> {
        let mut raw = [0u8; D3dkmtCreateDevice::WIRE_LEN];
        guest_mem.read_bytes(guest_param_addr, &mut raw)?;
        let mut req = D3dkmtCreateDevice::from_bytes(&raw)?;

        self.ensure_tracked_adapter(req.adapter)?;

        // Reject legacy WDDM 1.0 user-pointer fields so no raw guest pointer can
        // ever reach `dxgkrnl`.
        if req.command_buffer != 0
            || req.command_buffer_size != 0
            || req.allocation_list != 0
            || req.allocation_list_size != 0
            || req.patch_location_list != 0
            || req.patch_location_list_size != 0
        {
            return Err(DxgError::InvalidArgument(
                "LX_DXCREATEDEVICE legacy pointer fields must be zero".into(),
            ));
        }

        req.device = D3dkmtHandle::NULL;
        req.reserved = 0;
        req.reserved1 = 0;
        req.reserved2 = 0;
        req.reserved3 = 0;
        let mut buf = req.to_bytes();

        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let ret = self
            .broker
            .ioctl(broker_fd, LX_DXCREATEDEVICE, 0, &mut buf)?;
        if ret < 0 {
            return Ok(ret);
        }

        let out = D3dkmtCreateDevice::from_bytes(&buf)?;
        if !out.device.is_null() {
            // Re-verify the parent adapter is still tracked before inserting
            // `(out.device, req.adapter)` so a concurrent `LX_DXCLOSEADAPTER`
            // can never leave an orphan device in the handle table.
            let inserted = {
                let mut table = self.handles.write().unwrap_or_else(|e| e.into_inner());
                if table.adapters.contains_key(&req.adapter) {
                    table.devices.insert(out.device, req.adapter);
                    true
                } else {
                    false
                }
            };
            if !inserted {
                self.destroy_host_device_best_effort(broker_fd, out.device);
                return Err(DxgError::UnknownAdapterHandle(req.adapter));
            }
        }
        if let Err(err) = guest_mem.write_bytes(guest_param_addr, &out.to_bytes()) {
            if !out.device.is_null() {
                self.handles
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .devices
                    .remove(&out.device);
                self.destroy_host_device_best_effort(broker_fd, out.device);
            }
            return Err(err.into());
        }
        Ok(ret)
    }

    fn handle_destroy_device<M: GuestMemory>(
        &self,
        broker_fd: BrokerFdId,
        guest_param_addr: u64,
        guest_mem: &M,
    ) -> Result<i32, DxgError> {
        let mut raw = [0u8; D3dkmtDestroyDevice::WIRE_LEN];
        guest_mem.read_bytes(guest_param_addr, &mut raw)?;
        let req = D3dkmtDestroyDevice::from_bytes(&raw)?;

        let parent_adapter = {
            let mut table = self.handles.write().unwrap_or_else(|e| e.into_inner());
            table
                .devices
                .remove(&req.device)
                .ok_or(DxgError::UnknownDeviceHandle(req.device))?
        };

        let mut buf = req.to_bytes();
        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let res = self
            .broker
            .ioctl(broker_fd, LX_DXDESTROYDEVICE, 0, &mut buf);
        match res {
            Ok(ret) if ret >= 0 => {
                guest_mem.write_bytes(guest_param_addr, &buf)?;
                Ok(ret)
            }
            other => {
                // Only restore `(req.device, parent_adapter)` if `parent_adapter`
                // is still tracked; otherwise drop the orphan entry so
                // `export_upgrade_state` -> `from_upgrade_state` never fails.
                let mut table = self.handles.write().unwrap_or_else(|e| e.into_inner());
                if table.adapters.contains_key(&parent_adapter) {
                    table.devices.insert(req.device, parent_adapter);
                }
                Ok(other?)
            }
        }
    }

    fn handle_query_adapter_info<M: GuestMemory>(
        &self,
        broker_fd: BrokerFdId,
        guest_param_addr: u64,
        guest_mem: &M,
    ) -> Result<i32, DxgError> {
        // Stage 1: Copy-In primary struct ONCE from guest memory.
        let mut raw = [0u8; D3dkmtQueryAdapterInfo::WIRE_LEN];
        guest_mem.read_bytes(guest_param_addr, &mut raw)?;
        let req = D3dkmtQueryAdapterInfo::from_bytes(&raw)?;

        // Stage 2: Validate tracked handle & nested buffer cap BEFORE broker dispatch.
        self.ensure_tracked_adapter(req.adapter)?;
        let nested_len = req.private_data_size as usize;
        let max_nested = self.max_nested_bytes();
        if nested_len > max_nested {
            return Err(DxgError::NestedBufferTooLarge {
                len: nested_len,
                max: max_nested,
            });
        }
        if nested_len > 0 && req.private_data == 0 {
            return Err(DxgError::InvalidArgument(
                "LX_DXQUERYADAPTERINFO null private_data with non-zero size".into(),
            ));
        }

        let orig_guest_ptr = req.private_data;
        let mut nested = vec![0u8; nested_len];
        if nested_len > 0 {
            guest_mem.read_bytes(orig_guest_ptr, &mut nested)?;
        }

        // Stage 3: Stage `[primary | aligned_nested]` in fixed broker arena and dispatch.
        let mut primary = req.to_bytes();
        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let ret = self.broker.ioctl_with_nested_arena(
            broker_fd,
            LX_DXQUERYADAPTERINFO,
            &mut primary,
            D3dkmtQueryAdapterInfo::PRIVATE_DATA_OFFSET,
            &mut nested,
        )?;
        if ret < 0 {
            return Ok(ret);
        }

        // Stage 4: Restore guest's original `private_data` pointer (defense-in-depth
        // against broker VA leakage) and copy-out sanitized buffers.
        let mut out = D3dkmtQueryAdapterInfo::from_bytes(&primary)?;
        out.private_data = orig_guest_ptr;
        if nested_len > 0 {
            guest_mem.write_bytes(orig_guest_ptr, &nested)?;
        }
        guest_mem.write_bytes(guest_param_addr, &out.to_bytes())?;
        Ok(ret)
    }

    fn handle_query_video_memory_info<M: GuestMemory>(
        &self,
        broker_fd: BrokerFdId,
        guest_param_addr: u64,
        guest_mem: &M,
    ) -> Result<i32, DxgError> {
        let mut raw = [0u8; D3dkmtQueryVideoMemoryInfo::WIRE_LEN];
        guest_mem.read_bytes(guest_param_addr, &mut raw)?;
        let req = D3dkmtQueryVideoMemoryInfo::from_bytes(&raw)?;

        self.ensure_tracked_adapter(req.adapter)?;
        if req.process != 0 {
            return Err(DxgError::InvalidArgument(
                "LX_DXQUERYVIDEOMEMORYINFO cross-process query (process != 0) is forbidden".into(),
            ));
        }
        if req.memory_segment_group > D3DKMT_MEMORY_SEGMENT_GROUP_NON_LOCAL {
            return Err(DxgError::InvalidArgument(format!(
                "LX_DXQUERYVIDEOMEMORYINFO invalid memory_segment_group {}",
                req.memory_segment_group
            )));
        }

        let mut buf = req.to_bytes();
        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let ret = self
            .broker
            .ioctl(broker_fd, LX_DXQUERYVIDEOMEMORYINFO, 0, &mut buf)?;
        if ret < 0 {
            return Ok(ret);
        }

        let out = D3dkmtQueryVideoMemoryInfo::from_bytes(&buf)?;
        guest_mem.write_bytes(guest_param_addr, &out.to_bytes())?;
        Ok(ret)
    }

    fn handle_escape<M: GuestMemory>(
        &self,
        broker_fd: BrokerFdId,
        guest_param_addr: u64,
        guest_mem: &M,
    ) -> Result<i32, DxgError> {
        let mut raw = [0u8; D3dkmtEscape::WIRE_LEN];
        guest_mem.read_bytes(guest_param_addr, &mut raw)?;
        let req = D3dkmtEscape::from_bytes(&raw)?;

        self.ensure_tracked_adapter(req.adapter)?;
        if !req.device.is_null() {
            self.ensure_tracked_device_for_adapter(req.device, req.adapter)?;
        }
        if !req.context.is_null() {
            return Err(DxgError::InvalidArgument(
                "LX_DXESCAPE with non-null context handle is unsupported".into(),
            ));
        }

        // Allowlist ONLY `_D3DKMT_ESCAPE_DRIVERPRIVATE` (0) and strictly forbid
        // `driver_known_escape` (bit 6, which causes `dxgkrnl` to dereference
        // raw embedded user pointers in `d3dddi_buildtestcommandbuffer` inside
        // the broker's address space) as well as all unknown/reserved flag bits.
        if req.escape_type != D3DKMT_ESCAPE_DRIVERPRIVATE {
            return Err(DxgError::InvalidArgument(format!(
                "LX_DXESCAPE escape_type {} is forbidden (only D3DKMT_ESCAPE_DRIVERPRIVATE is allowed)",
                req.escape_type
            )));
        }
        if (req.flags & D3DDDI_ESCAPE_FLAG_DRIVER_KNOWN_ESCAPE) != 0 {
            return Err(DxgError::InvalidArgument(
                "LX_DXESCAPE driver_known_escape flag (1 << 6) is forbidden".into(),
            ));
        }
        if (req.flags & !ALLOWED_ESCAPE_FLAGS_MASK) != 0 {
            return Err(DxgError::InvalidArgument(format!(
                "LX_DXESCAPE contains disallowed or reserved flags 0x{:08x}",
                req.flags
            )));
        }

        let nested_len = req.priv_drv_data_size as usize;
        let max_nested = self.max_nested_bytes();
        if nested_len > max_nested {
            return Err(DxgError::NestedBufferTooLarge {
                len: nested_len,
                max: max_nested,
            });
        }
        if nested_len > 0 && req.priv_drv_data == 0 {
            return Err(DxgError::InvalidArgument(
                "LX_DXESCAPE null priv_drv_data with non-zero size".into(),
            ));
        }

        let orig_guest_ptr = req.priv_drv_data;
        let mut nested = vec![0u8; nested_len];
        if nested_len > 0 {
            guest_mem.read_bytes(orig_guest_ptr, &mut nested)?;
        }

        let mut primary = req.to_bytes();
        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let ret = self.broker.ioctl_with_nested_arena(
            broker_fd,
            LX_DXESCAPE,
            &mut primary,
            D3dkmtEscape::PRIV_DRV_DATA_OFFSET,
            &mut nested,
        )?;
        if ret < 0 {
            return Ok(ret);
        }

        let mut out = D3dkmtEscape::from_bytes(&primary)?;
        out.priv_drv_data = orig_guest_ptr;
        if nested_len > 0 {
            guest_mem.write_bytes(orig_guest_ptr, &nested)?;
        }
        guest_mem.write_bytes(guest_param_addr, &out.to_bytes())?;
        Ok(ret)
    }

    fn handle_is_feature_enabled<M: GuestMemory>(
        &self,
        broker_fd: BrokerFdId,
        guest_param_addr: u64,
        guest_mem: &M,
    ) -> Result<i32, DxgError> {
        let mut raw = [0u8; D3dkmtIsFeatureEnabled::WIRE_LEN];
        guest_mem.read_bytes(guest_param_addr, &mut raw)?;
        let req = D3dkmtIsFeatureEnabled::from_bytes(&raw)?;

        self.ensure_tracked_adapter(req.adapter)?;

        let mut buf = req.to_bytes();
        self.dispatched_ioctls.fetch_add(1, Ordering::Relaxed);
        let ret = self
            .broker
            .ioctl(broker_fd, LX_ISFEATUREENABLED, 0, &mut buf)?;
        if ret < 0 {
            return Ok(ret);
        }

        let out = D3dkmtIsFeatureEnabled::from_bytes(&buf)?;
        guest_mem.write_bytes(guest_param_addr, &out.to_bytes())?;
        Ok(ret)
    }
}

// ---------------------------------------------------------------------------
// Safe little-endian byte helpers
// ---------------------------------------------------------------------------

#[inline]
fn check_len(src: &[u8], expected: usize) -> Result<(), DxgError> {
    if src.len() < expected {
        return Err(DxgError::BufferTooShort {
            expected,
            actual: src.len(),
        });
    }
    Ok(())
}

#[inline]
fn read_u16(src: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([src[off], src[off + 1]])
}

#[inline]
fn read_u32(src: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([src[off], src[off + 1], src[off + 2], src[off + 3]])
}

#[inline]
fn read_u64(src: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        src[off],
        src[off + 1],
        src[off + 2],
        src[off + 3],
        src[off + 4],
        src[off + 5],
        src[off + 6],
        src[off + 7],
    ])
}

#[inline]
fn write_u16(dst: &mut [u8], off: usize, v: u16) {
    dst[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

#[inline]
fn write_u32(dst: &mut [u8], off: usize, v: u32) {
    dst[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

#[inline]
fn write_u64(dst: &mut [u8], off: usize, v: u64) {
    dst[off..off + 8].copy_from_slice(&v.to_le_bytes());
}
