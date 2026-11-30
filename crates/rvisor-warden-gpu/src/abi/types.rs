//! Core NVIDIA ABI primitive types and safe little-endian serialization helpers.
//!
//! All definitions in this module are `#![forbid(unsafe_code)]`-clean and match
//! the LP64 little-endian Linux ABI (`x86_64-unknown-linux-gnu` and
//! `aarch64-unknown-linux-gnu`) verified against real NVIDIA open-gpu-kernel-modules
//! headers via Clang.

use core::fmt;

/// Maximum permitted parameter payload size for any proxied ioctl, RM control,
/// RM allocation, or UVM command (1 MiB).
///
/// Unbounded debug controls (which in NVIDIA RM can request up to multi-MiB or
/// 1 GiB transfers) are explicitly rejected.
pub const MAX_IOCTL_PAYLOAD_SIZE: u32 = 1024 * 1024;

/// Errors returned by ABI resolution, validation, and wire-struct encoding/decoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AbiError {
    /// Failed to parse a driver version string (expected `major.minor[.patch]`).
    InvalidVersionString(String),
    /// Driver version is not present in the supported or unqualified version tree.
    UnsupportedDriver(DriverVersion),
    /// Driver version is in the inheritance tree as unqualified and
    /// `allow_unqualified` was `false`.
    UnqualifiedDriver(DriverVersion),
    /// Command, escape number, or allocation class is not in the allowlist for
    /// the resolved driver version.
    UnknownCommand(u32),
    /// Command is explicitly blocked as an unbounded debug/register control
    /// capable of exceeding safe payload caps (e.g., 1 GiB debug memory access).
    UnboundedControlDenied { cmd: u32, name: &'static str },
    /// Command is known for the resolved driver version, but the sandbox's
    /// enabled `DriverCapabilities` do not satisfy its required capability mask.
    CapabilityDenied {
        name: &'static str,
        required: DriverCapabilities,
        enabled: DriverCapabilities,
    },
    /// Guest-supplied payload length exceeds the command's maximum cap or the
    /// global 1 MiB limit (`MAX_IOCTL_PAYLOAD_SIZE`).
    PayloadTooLarge {
        name: &'static str,
        size: u32,
        max: u32,
    },
    /// Input or output byte slice is smaller than the required ABI struct size.
    BufferTooShort { expected: usize, actual: usize },
    /// Input byte slice length did not exactly match the expected ABI struct size.
    BufferSizeMismatch { expected: usize, actual: usize },
}

impl fmt::Display for AbiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidVersionString(s) => write!(f, "invalid NVIDIA driver version `{s}`"),
            Self::UnsupportedDriver(v) => write!(f, "unsupported NVIDIA driver version {v}"),
            Self::UnqualifiedDriver(v) => {
                write!(
                    f,
                    "unqualified NVIDIA driver version {v} (pass allow_unqualified=true to opt in)"
                )
            }
            Self::UnknownCommand(cmd) => write!(f, "unknown/disallowed NVIDIA command 0x{cmd:x}"),
            Self::UnboundedControlDenied { cmd, name } => {
                write!(
                    f,
                    "unbounded NVIDIA debug control {name} (0x{cmd:x}) is explicitly denied"
                )
            }
            Self::CapabilityDenied {
                name,
                required,
                enabled,
            } => write!(
                f,
                "NVIDIA command {name} denied: requires capabilities [{required}], enabled [{enabled}]"
            ),
            Self::PayloadTooLarge { name, size, max } => {
                write!(
                    f,
                    "NVIDIA command {name} payload size {size} exceeds cap {max} bytes"
                )
            }
            Self::BufferTooShort { expected, actual } => {
                write!(
                    f,
                    "ABI buffer too short: need at least {expected} bytes, got {actual}"
                )
            }
            Self::BufferSizeMismatch { expected, actual } => {
                write!(
                    f,
                    "ABI buffer size mismatch: expected {expected} bytes, got {actual}"
                )
            }
        }
    }
}

impl std::error::Error for AbiError {}

/// An NVIDIA driver release version (`major.minor.patch`, e.g., `580.196.11`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DriverVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl DriverVersion {
    /// Constructs a `DriverVersion` from its numeric components.
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// Parses a version string such as `"550.54.15"` or `"570.133"`.
    pub fn parse(s: &str) -> Result<Self, AbiError> {
        let trimmed = s.trim();
        let mut parts = trimmed.split('.');
        let major_str = parts
            .next()
            .ok_or_else(|| AbiError::InvalidVersionString(s.to_owned()))?;
        let minor_str = parts
            .next()
            .ok_or_else(|| AbiError::InvalidVersionString(s.to_owned()))?;
        let patch_str = parts.next();
        if parts.next().is_some() {
            return Err(AbiError::InvalidVersionString(s.to_owned()));
        }

        let major = major_str
            .parse::<u32>()
            .map_err(|_| AbiError::InvalidVersionString(s.to_owned()))?;
        let minor = minor_str
            .parse::<u32>()
            .map_err(|_| AbiError::InvalidVersionString(s.to_owned()))?;
        let patch = match patch_str {
            Some(p) => p
                .parse::<u32>()
                .map_err(|_| AbiError::InvalidVersionString(s.to_owned()))?,
            None => 0,
        };
        Ok(Self {
            major,
            minor,
            patch,
        })
    }
}

impl fmt::Display for DriverVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{:02}.{:02}", self.major, self.minor, self.patch)
    }
}

/// Qualification status of a driver version in the sparse version inheritance tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DriverSupportStatus {
    /// Explicitly qualified and ABI-verified against real NVIDIA headers.
    Supported,
    /// Known version node in the sparse inheritance tree that inherits an
    /// ancestor ABI without full release qualification; rejected unless opted in.
    Unqualified,
    /// Not present in the version registry; always rejected.
    Unknown,
}

/// Bitflag set of NVIDIA driver capabilities exposed to a sandbox.
///
/// Mirrors `nvidia-container-toolkit` capability segmentation plus privileged
/// capabilities (`PROFILING`, `FABRIC_IMEX`, `MIG`, `RDMA`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct DriverCapabilities(u32);

impl DriverCapabilities {
    /// No capabilities enabled.
    pub const NONE: Self = Self(0);
    /// CUDA / OpenCL compute workloads.
    pub const COMPUTE: Self = Self(1 << 0);
    /// Management and monitoring utilities (`nvidia-smi`, NVML).
    pub const UTILITY: Self = Self(1 << 1);
    /// OpenGL / Vulkan / EGL graphics workloads.
    pub const GRAPHICS: Self = Self(1 << 2);
    /// NVDEC / NVENC / NVJPG / OFA hardware video engines.
    pub const VIDEO: Self = Self(1 << 3);
    /// Hardware performance counters and Nsight profiling.
    pub const PROFILING: Self = Self(1 << 4);
    /// Multi-node NVLink fabric / IMEX memory sharing management.
    pub const FABRIC_IMEX: Self = Self(1 << 5);
    /// Multi-Instance GPU (MIG) GI/CI partition references and controls.
    pub const MIG: Self = Self(1 << 6);
    /// GPUDirect RDMA / dma-buf export.
    pub const RDMA: Self = Self(1 << 7);

    /// Default container capability set (`COMPUTE | UTILITY`).
    pub const DEFAULT: Self = Self(Self::COMPUTE.0 | Self::UTILITY.0);
    /// Standard unprivileged compute + utility + graphics + video set.
    pub const ALL_UNPRIVILEGED: Self =
        Self(Self::COMPUTE.0 | Self::UTILITY.0 | Self::GRAPHICS.0 | Self::VIDEO.0);
    /// All known capabilities.
    pub const ALL: Self = Self(
        Self::COMPUTE.0
            | Self::UTILITY.0
            | Self::GRAPHICS.0
            | Self::VIDEO.0
            | Self::PROFILING.0
            | Self::FABRIC_IMEX.0
            | Self::MIG.0
            | Self::RDMA.0,
    );

    /// Constructs from raw bits, returning `None` if unknown bits are set.
    pub const fn from_bits(bits: u32) -> Option<Self> {
        if bits & !Self::ALL.0 == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    /// Returns the underlying bitmask.
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Returns `true` if no capabilities are set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns `true` if every bit in `other` is set in `self`.
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Returns `true` if `self` and `other` share at least one capability bit.
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    /// Returns the bitwise union of `self` and `other`.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns the bitwise intersection of `self` and `other`.
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

impl core::ops::BitOr for DriverCapabilities {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl core::ops::BitOrAssign for DriverCapabilities {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl core::ops::BitAnd for DriverCapabilities {
    type Output = Self;
    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

impl core::ops::BitAndAssign for DriverCapabilities {
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

impl core::ops::Not for DriverCapabilities {
    type Output = Self;
    fn not(self) -> Self::Output {
        Self(!self.0 & Self::ALL.0)
    }
}

impl fmt::Display for DriverCapabilities {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const NAMES: &[(DriverCapabilities, &str)] = &[
            (DriverCapabilities::COMPUTE, "compute"),
            (DriverCapabilities::UTILITY, "utility"),
            (DriverCapabilities::GRAPHICS, "graphics"),
            (DriverCapabilities::VIDEO, "video"),
            (DriverCapabilities::PROFILING, "profiling"),
            (DriverCapabilities::FABRIC_IMEX, "fabric-imex"),
            (DriverCapabilities::MIG, "mig"),
            (DriverCapabilities::RDMA, "rdma"),
        ];
        let mut first = true;
        for &(flag, name) in NAMES {
            if self.contains(flag) {
                if !first {
                    f.write_str(",")?;
                }
                f.write_str(name)?;
                first = false;
            }
        }
        if first {
            f.write_str("none")?;
        }
        Ok(())
    }
}

impl fmt::Debug for DriverCapabilities {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DriverCapabilities({self})")
    }
}

/// RM object handle (`NvHandle` in NVIDIA headers; 32-bit unsigned integer).
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct NvHandle(pub u32);

impl NvHandle {
    pub const SIZE: usize = 4;
    pub const ALIGN: usize = 4;
    pub const NULL: Self = Self(0);

    pub const fn from_le_bytes(bytes: [u8; 4]) -> Self {
        Self(u32::from_le_bytes(bytes))
    }

    pub const fn to_le_bytes(self) -> [u8; 4] {
        self.0.to_le_bytes()
    }
}

/// 64-bit guest userspace pointer or handle passed through NVIDIA RM structs
/// (`NvP64` in NVIDIA headers; 8-byte aligned `u64`).
///
/// Any struct containing `NvP64` is rejected from `IoctlKind::Simple` by the
/// Clang AST audit and must be handled via `IoctlKind::Custom`.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct NvP64(pub u64);

impl NvP64 {
    pub const SIZE: usize = 8;
    pub const ALIGN: usize = 8;
    pub const NULL: Self = Self(0);

    pub const fn from_le_bytes(bytes: [u8; 8]) -> Self {
        Self(u64::from_le_bytes(bytes))
    }

    pub const fn to_le_bytes(self) -> [u8; 8] {
        self.0.to_le_bytes()
    }
}

/// RM external class ID (`NV01_ROOT_CLIENT`, `NV01_DEVICE_0`, `AMPERE_COMPUTE_B`, etc.).
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct ClassId(pub u32);

impl ClassId {
    pub const SIZE: usize = 4;
    pub const ALIGN: usize = 4;

    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    pub const fn raw(self) -> u32 {
        self.0
    }

    pub const fn from_le_bytes(bytes: [u8; 4]) -> Self {
        Self(u32::from_le_bytes(bytes))
    }

    pub const fn to_le_bytes(self) -> [u8; 4] {
        self.0.to_le_bytes()
    }
}

impl fmt::Display for ClassId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{:08x}", self.0)
    }
}

/// 16-byte GPU/processor UUID (`NvProcessorUuid` in UVM headers).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct NvUuid {
    pub uuid: [u8; 16],
}

impl NvUuid {
    pub const SIZE: usize = 16;
    pub const ALIGN: usize = 1;

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, AbiError> {
        if bytes.len() < Self::SIZE {
            return Err(AbiError::BufferTooShort {
                expected: Self::SIZE,
                actual: bytes.len(),
            });
        }
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&bytes[..16]);
        Ok(Self { uuid })
    }

    pub fn write_bytes(&self, dst: &mut [u8]) -> Result<(), AbiError> {
        if dst.len() < Self::SIZE {
            return Err(AbiError::BufferTooShort {
                expected: Self::SIZE,
                actual: dst.len(),
            });
        }
        dst[..16].copy_from_slice(&self.uuid);
        Ok(())
    }
}

/// Classification of how an ioctl, RM control, RM alloc, or UVM command is proxied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IoctlKind {
    /// Value-only parameter struct audited via Clang AST to contain zero
    /// pointers (`NvP64` or C pointer types) and zero `*fd` fields.
    /// `size` is the exact C `sizeof(T)` in bytes (0 for parameterless commands).
    Simple { size: u32 },
    /// Requires dedicated proxy translation (embedded pointers, FD rewriting,
    /// handle/object-tree tracking, variable-length payloads, or nested ioctl).
    Custom(HandlerKind),
}

/// Dedicated handler identifier for `IoctlKind::Custom` commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HandlerKind {
    // Frontend escape handlers
    FrontendBytes,
    FrontendXfer,
    FrontendRegisterFd,
    FrontendHasFd,
    FrontendExportDmaBuf,
    FrontendNumaInfo,
    RmAlloc,
    RmAllocMemory,
    RmAllocContextDma2,
    RmFree,
    RmControl,
    RmDupObject,
    RmIdleChannels,
    RmVidHeapControl,
    RmMapMemory,
    RmUnmapMemory,
    RmUpdateDeviceMappingInfo,
    RmGetEventData,
    // RM allocation class handlers
    RmAllocRootClient,
    RmAllocDevice,
    RmAllocSubdevice,
    RmAllocMemoryParams,
    RmAllocEventOsEvent,
    RmAllocEventBuffer,
    RmAllocChannelGpfifo,
    RmAllocChannelGroup,
    RmAllocContextShare,
    RmAllocVaspace,
    RmAllocImexSession,
    RmAllocMulticastFabric,
    RmAllocMigPartition,
    RmAllocMigExecPartition,
    // RM control command handlers
    RmControlHasEmbeddedPtr,
    RmControlHasInfoList,
    RmControlHasFrontendFd,
    RmControlGetBuildVersion,
    RmControlGetP2pCaps,
    RmControlFifoDisableChannels,
    RmControlExecRegOps,
    RmControlMemacctGetLimits,
    // UVM ioctl handlers
    UvmInitialize,
    UvmNoParams,
    UvmHasFrontendFd,
    /// No descriptor, but a GPU named by UUID.
    UvmHasUuid,
    UvmMmInitialize,
}

/// A name in the generated tables' string blob: an offset and a length, so the tables hold no
/// pointers and need no load-time relocations. A length of 0 is no name.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct NameRef {
    off: u16,
    len: u16,
}

impl NameRef {
    pub(crate) const NONE: Self = Self { off: 0, len: 0 };

    pub(crate) const fn new(off: u16, len: u16) -> Self {
        Self { off, len }
    }

    fn get(self) -> Option<&'static str> {
        let (off, len) = (self.off as usize, self.len as usize);
        (len != 0).then(|| &super::versions::names()[off..off + len])
    }
}

impl fmt::Debug for NameRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.get().fmt(f)
    }
}

/// Specification for a frontend `/dev/nvidia*` ioctl escape (`IOC_NR(cmd)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IoctlSpec {
    pub nr: u32,
    pub(crate) name_ref: NameRef,
    pub(crate) struct_name_ref: NameRef,
    pub kind: IoctlKind,
    pub required_caps: DriverCapabilities,
    pub max_payload: u32,
}

impl IoctlSpec {
    /// The command's NVIDIA name.
    pub fn name(&self) -> &'static str {
        self.name_ref.get().unwrap_or_default()
    }

    /// The C parameter struct's name, if the command has one.
    pub fn struct_name(&self) -> Option<&'static str> {
        self.struct_name_ref.get()
    }

    /// Returns `true` if `enabled_caps` satisfies this command's capability requirement.
    pub const fn is_allowed(&self, enabled_caps: DriverCapabilities) -> bool {
        self.required_caps.is_empty() || enabled_caps.intersects(self.required_caps)
    }
}

/// Specification for an RM control command dispatched inside `NV_ESC_RM_CONTROL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RmControlSpec {
    pub cmd: u32,
    pub(crate) name_ref: NameRef,
    pub(crate) struct_name_ref: NameRef,
    pub kind: IoctlKind,
    pub required_caps: DriverCapabilities,
    pub max_payload: u32,
}

impl RmControlSpec {
    /// The command's NVIDIA name.
    pub fn name(&self) -> &'static str {
        self.name_ref.get().unwrap_or_default()
    }

    /// The C parameter struct's name, if the command has one.
    pub fn struct_name(&self) -> Option<&'static str> {
        self.struct_name_ref.get()
    }

    /// Returns `true` if `enabled_caps` satisfies this control's capability requirement.
    pub const fn is_allowed(&self, enabled_caps: DriverCapabilities) -> bool {
        self.required_caps.is_empty() || enabled_caps.intersects(self.required_caps)
    }
}

/// Specification for an RM allocation class dispatched inside `NV_ESC_RM_ALLOC`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RmAllocSpec {
    pub class_id: ClassId,
    pub(crate) name_ref: NameRef,
    pub(crate) struct_name_ref: NameRef,
    pub kind: IoctlKind,
    pub required_caps: DriverCapabilities,
    pub max_payload: u32,
}

impl RmAllocSpec {
    /// The command's NVIDIA name.
    pub fn name(&self) -> &'static str {
        self.name_ref.get().unwrap_or_default()
    }

    /// The C parameter struct's name, if the command has one.
    pub fn struct_name(&self) -> Option<&'static str> {
        self.struct_name_ref.get()
    }

    /// Returns `true` if `enabled_caps` satisfies this allocation class's capability requirement.
    pub const fn is_allowed(&self, enabled_caps: DriverCapabilities) -> bool {
        self.required_caps.is_empty() || enabled_caps.intersects(self.required_caps)
    }
}

/// Specification for a `/dev/nvidia-uvm` ioctl command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UvmIoctlSpec {
    pub cmd: u32,
    pub(crate) name_ref: NameRef,
    pub(crate) struct_name_ref: NameRef,
    pub kind: IoctlKind,
    pub required_caps: DriverCapabilities,
    pub max_payload: u32,
}

impl UvmIoctlSpec {
    /// The command's NVIDIA name.
    pub fn name(&self) -> &'static str {
        self.name_ref.get().unwrap_or_default()
    }

    /// The C parameter struct's name, if the command has one.
    pub fn struct_name(&self) -> Option<&'static str> {
        self.struct_name_ref.get()
    }

    /// Returns `true` if `enabled_caps` satisfies this UVM ioctl's capability requirement.
    pub const fn is_allowed(&self, enabled_caps: DriverCapabilities) -> bool {
        self.required_caps.is_empty() || enabled_caps.intersects(self.required_caps)
    }
}

// ---------------------------------------------------------------------------
// Safe little-endian primitive byte-slice helpers (used by generated codecs)
// ---------------------------------------------------------------------------

#[inline]
pub(crate) fn read_u8(buf: &[u8], off: usize) -> u8 {
    buf[off]
}

#[inline]
pub(crate) fn read_i8(buf: &[u8], off: usize) -> i8 {
    buf[off] as i8
}

#[inline]
pub(crate) fn read_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

#[inline]
pub(crate) fn read_i16(buf: &[u8], off: usize) -> i16 {
    i16::from_le_bytes([buf[off], buf[off + 1]])
}

#[inline]
pub(crate) fn read_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
pub(crate) fn read_i32(buf: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
pub(crate) fn read_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

#[inline]
pub(crate) fn read_i64(buf: &[u8], off: usize) -> i64 {
    i64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

#[inline]
pub(crate) fn write_u8(buf: &mut [u8], off: usize, v: u8) {
    buf[off] = v;
}

#[inline]
pub(crate) fn write_i8(buf: &mut [u8], off: usize, v: i8) {
    buf[off] = v as u8;
}

#[inline]
pub(crate) fn write_u16(buf: &mut [u8], off: usize, v: u16) {
    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

#[inline]
pub(crate) fn write_i16(buf: &mut [u8], off: usize, v: i16) {
    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

#[inline]
pub(crate) fn write_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

#[inline]
pub(crate) fn write_i32(buf: &mut [u8], off: usize, v: i32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

#[inline]
pub(crate) fn write_u64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

#[inline]
pub(crate) fn write_i64(buf: &mut [u8], off: usize, v: i64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}
