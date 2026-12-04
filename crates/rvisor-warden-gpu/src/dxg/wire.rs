//! Linux `/dev/dxg` WDDM ABI constants, error type, and safe little-endian wire codecs.

use std::fmt;
use std::mem::{align_of, offset_of, size_of};

use rvisor_kernel_abi::errno::Errno;

use crate::passthrough::{MAX_IOCTL_PARAM_BYTES, PassthroughError};

// ---------------------------------------------------------------------------
// Constants & Linux ABI ioctl command numbers (microsoft/WSL2-Linux-Kernel)
// ---------------------------------------------------------------------------

/// Linux `/dev/dxg` device path opened inside the broker process.
pub const DXG_DEVICE_PATH: &str = "/dev/dxg";

/// Linux `O_RDWR` open flag (architecture-universal Linux ABI value).
pub const DXG_OPEN_RDWR: u32 = 0x2;

/// `dxgkrnl` ioctl magic byte (`'G'`).
pub const DXG_IOCTL_MAGIC: u64 = 0x47;

/// Upper bound on adapters accepted in a single `LX_DXENUMADAPTERS3` call
/// (`D3DKMT_ADAPTERS_MAX` in `d3dkmthk.h`).
pub const D3DKMT_ADAPTERS_MAX: usize = 64;

/// Maximum nested payload length permitted in `/dev/dxg` ioctls (1 MiB).
pub const MAX_DXG_NESTED_BYTES: usize = MAX_IOCTL_PARAM_BYTES;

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
/// allowed by [`super::DxgProxy`].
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
            Self::DeviceNotOpen => Errno::EINVAL.raw(),
            Self::PermissionDenied { .. } => Errno::EACCES.raw(),
            Self::UnknownAdapterHandle(_) | Self::UnknownDeviceHandle(_) => Errno::EINVAL.raw(),
            Self::UnsupportedMmBoundIoctl { .. } => Errno::EOPNOTSUPP.raw(),
            Self::UnsupportedIoctl { .. } => Errno::ENOTTY.raw(),
            Self::NestedBufferTooLarge { .. } => Errno::EINVAL.raw(),
            Self::BufferTooShort { .. } | Self::InvalidArgument(_) => Errno::EINVAL.raw(),
            Self::Passthrough(PassthroughError::BrokerErrno { errno, .. }) => *errno,
            Self::Passthrough(PassthroughError::GuestMemoryFault { .. }) => Errno::EFAULT.raw(),
            Self::Passthrough(PassthroughError::DeviceNotAssigned(_)) => Errno::EACCES.raw(),
            Self::Passthrough(_) => Errno::EINVAL.raw(),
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

#[cfg(test)]
#[path = "wire_test.rs"]
mod tests;
