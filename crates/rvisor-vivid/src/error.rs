//! Error type for Vivid guest memory, virtqueue, virtio device, loader, and boot operations.

use core::fmt;
use std::io;

use rvisor_kernel_core::{HostError, PlatformError};

/// Error returned by guest memory, split virtqueue, virtio device, kernel loader, and boot data
/// operations.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Error {
    /// A guest memory region had zero length.
    ZeroLengthRegion,
    /// A guest memory region's `base + len` overflowed `u64`.
    RegionOverflow,
    /// Two guest memory regions overlapped in guest physical address space.
    OverlappingRegions,
    /// Guest address arithmetic (`addr + len`) overflowed `u64`.
    AddressOverflow {
        /// Base guest physical address.
        addr: u64,
        /// Access length in bytes.
        len: u64,
    },
    /// Guest physical range does not lie wholly within a single RAM region.
    OutOfRange {
        /// Base guest physical address.
        addr: u64,
        /// Access length in bytes.
        len: u64,
    },
    /// Guest atomic access was not aligned to the required width.
    UnalignedAccess {
        /// Guest physical address.
        addr: u64,
        /// Required byte alignment.
        align: u64,
    },
    /// Atomic memory ordering was invalid for the requested load or store.
    InvalidOrdering,
    /// Underlying platform backing operation failed.
    Platform(PlatformError),
    /// Host backing allocation failed.
    Host(HostError),
    /// Configured or maximum virtqueue size is zero, above 32768, or not a power of two.
    InvalidQueueSize(u32),
    /// Virtqueue area address does not satisfy its required virtio alignment.
    UnalignedQueueArea {
        /// Name of the misaligned area (`"desc"`, `"avail"`, or `"used"`).
        area: &'static str,
        /// Configured guest physical address.
        addr: u64,
        /// Required byte alignment.
        align: u64,
    },
    /// Descriptor, available, and used areas of a virtqueue overlap each other.
    OverlappingQueueAreas,
    /// Virtqueue operation was attempted while the queue is not ready.
    QueueNotReady,
    /// Virtqueue previously encountered a fatal guest error and requires a device reset.
    QueueFaulted,
    /// Driver made more than the queue size buffers outstanding in `avail.idx`.
    AvailIndexOutOfBounds {
        /// Observed `avail.idx` value.
        avail_idx: u16,
        /// Device's next expected available index.
        next_avail: u16,
        /// Configured queue size.
        size: u16,
    },
    /// Device attempted to push a used buffer when no popped buffer is outstanding.
    NoOutstandingBuffers,
    /// Descriptor index is outside `0..size`.
    DescriptorIndexOutOfBounds {
        /// Out-of-bounds descriptor index.
        index: u16,
        /// Configured queue size.
        size: u16,
    },
    /// Descriptor chain length exceeded the configured queue size (or looped).
    ChainTooLong {
        /// Configured queue size (maximum permitted chain length).
        max: u16,
    },
    /// Descriptor set `VIRTQ_DESC_F_INDIRECT`, which is not offered.
    IndirectDescriptorUnsupported,
    /// A readable descriptor followed a writable descriptor in the same chain.
    ReadAfterWriteDescriptor,
    /// A descriptor specified a zero-length buffer.
    ZeroLengthDescriptor,
    /// Total readable or writable byte length of a descriptor chain exceeded the caller's limit.
    ChainLengthLimitExceeded {
        /// Direction (`"readable"` or `"writable"`).
        kind: &'static str,
        /// Accumulated length in bytes.
        total: u64,
        /// Caller-supplied limit in bytes.
        limit: u64,
    },
    /// Device-specific activation or request-handling failure.
    Device(&'static str),
    /// Requested guest RAM size is below the architecture minimum.
    RamTooSmall {
        /// Requested guest RAM size in bytes.
        bytes: u64,
        /// Minimum permitted guest RAM size in bytes.
        min: u64,
    },
    /// Requested guest RAM size is not aligned to the required granularity.
    RamNotAligned {
        /// Requested guest RAM size in bytes.
        bytes: u64,
        /// Required byte alignment.
        align: u64,
    },
    /// Guest RAM layout calculation overflowed `u64`.
    RamSizeOverflow {
        /// Requested guest RAM size in bytes.
        bytes: u64,
    },
    /// ELF kernel image ended before the header or program-header table finished.
    ElfTruncated,
    /// ELF header did not start with the `\x7fELF` magic bytes.
    ElfBadMagic,
    /// ELF class byte was not `ELFCLASS64` (2).
    ElfUnsupportedClass(u8),
    /// ELF data encoding byte was not `ELFDATA2LSB` (1).
    ElfUnsupportedEndianness(u8),
    /// ELF object type was not `ET_EXEC` (2).
    ElfUnsupportedType(u16),
    /// ELF machine field did not match the expected architecture.
    ElfUnsupportedMachine {
        /// Expected `e_machine` value.
        expected: u16,
        /// Actual `e_machine` value found in the ELF header.
        actual: u16,
    },
    /// ELF `e_phentsize` did not equal the 64-bit program header size (56).
    ElfInvalidProgramHeaderSize(u16),
    /// ELF `e_phnum` exceeded the loader's fixed program-header bound.
    ElfTooManyProgramHeaders {
        /// Program header count found in the ELF header.
        count: u16,
        /// Maximum permitted program header count.
        max: u16,
    },
    /// ELF `PT_LOAD` segment had `p_filesz > p_memsz`.
    ElfFileSizeExceedsMemSize {
        /// Segment file size in bytes.
        filesz: u64,
        /// Segment memory size in bytes.
        memsz: u64,
    },
    /// ELF offset or guest address arithmetic overflowed `u64`.
    ElfArithmeticOverflow,
    /// ELF `PT_LOAD` segment file range extended past the end of the image.
    ElfSegmentOutOfFileBounds {
        /// Segment file offset in bytes.
        offset: u64,
        /// Segment file size in bytes.
        size: u64,
        /// Total length of the image in bytes.
        file_len: u64,
    },
    /// ELF `PT_LOAD` segment physical address was below the caller's minimum load address.
    ElfSegmentBelowLowest {
        /// Segment physical address.
        paddr: u64,
        /// Minimum allowed physical load address.
        lowest: u64,
    },
    /// Two ELF `PT_LOAD` segments overlapped in guest physical memory.
    ElfOverlappingSegments,
    /// ELF image contained no `PT_LOAD` segments.
    ElfNoLoadSegments,
    /// ELF entry point did not fall inside any loaded `PT_LOAD` segment.
    ElfEntryOutsideSegments {
        /// Entry point address from `e_entry`.
        entry: u64,
    },
    /// Host I/O error while reading or seeking the kernel image.
    Io(io::ErrorKind),
    /// Requested vCPU count was zero or above the architecture's maximum.
    InvalidVcpuCount,
    /// Kernel command line exceeded the maximum permitted byte length.
    CmdlineTooLong {
        /// Byte length of the supplied command line.
        len: usize,
        /// Maximum permitted length excluding the terminating NUL.
        max: usize,
    },
    /// Kernel command line contained non-ASCII characters.
    CmdlineNotAscii,
    /// Kernel command line contained an interior NUL byte.
    CmdlineContainsNul,
    /// Kernel load bounds were empty or did not contain the entry address.
    InvalidKernelRange {
        /// Kernel start physical address.
        start: u64,
        /// Kernel end physical address.
        end: u64,
        /// Kernel entry physical address.
        entry: u64,
    },
    /// Loaded kernel overlapped a low-memory boot data structure.
    KernelOverlapsBootData {
        /// Kernel start physical address.
        kernel_start: u64,
        /// Kernel end physical address.
        kernel_end: u64,
        /// Name of the overlapped boot data area.
        area: &'static str,
    },
    /// Loaded kernel range did not lie inside any configured RAM region.
    KernelOutsideRam {
        /// Kernel start physical address.
        kernel_start: u64,
        /// Kernel end physical address.
        kernel_end: u64,
    },
    /// Loaded kernel ended above the boot page tables' identity-mapped range.
    KernelAboveIdentityMap {
        /// Kernel exclusive end physical address.
        end: u64,
        /// Exclusive upper limit of the boot identity map in bytes.
        limit: u64,
    },
    /// Failed to spawn a vCPU or device worker thread.
    ThreadSpawn(io::ErrorKind),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroLengthRegion => write!(f, "guest memory region has zero length"),
            Self::RegionOverflow => write!(f, "guest memory region address overflows u64"),
            Self::OverlappingRegions => write!(f, "guest memory regions overlap"),
            Self::AddressOverflow { addr, len } => {
                write!(f, "guest address {addr:#x} + {len:#x} overflows u64")
            }
            Self::OutOfRange { addr, len } => {
                write!(f, "guest range {addr:#x}..+{len:#x} lies outside RAM")
            }
            Self::UnalignedAccess { addr, align } => {
                write!(f, "guest address {addr:#x} is not {align}-byte aligned")
            }
            Self::InvalidOrdering => write!(f, "invalid atomic ordering for load or store"),
            Self::Platform(err) => write!(f, "platform error: {err}"),
            Self::Host(err) => write!(f, "host error: {err}"),
            Self::InvalidQueueSize(size) => write!(f, "invalid virtqueue size {size}"),
            Self::UnalignedQueueArea { area, addr, align } => write!(
                f,
                "virtqueue {area} area {addr:#x} is not {align}-byte aligned"
            ),
            Self::OverlappingQueueAreas => write!(f, "virtqueue areas overlap each other"),
            Self::QueueNotReady => write!(f, "virtqueue is not ready"),
            Self::QueueFaulted => write!(f, "virtqueue faulted and requires device reset"),
            Self::AvailIndexOutOfBounds {
                avail_idx,
                next_avail,
                size,
            } => write!(
                f,
                "avail.idx {avail_idx} (next_avail {next_avail}) exceeds queue size {size} outstanding buffers"
            ),
            Self::NoOutstandingBuffers => write!(f, "no outstanding buffers to mark used"),
            Self::DescriptorIndexOutOfBounds { index, size } => {
                write!(f, "descriptor index {index} outside queue size {size}")
            }
            Self::ChainTooLong { max } => {
                write!(f, "descriptor chain exceeds queue size {max}")
            }
            Self::IndirectDescriptorUnsupported => {
                write!(f, "indirect virtqueue descriptors are not supported")
            }
            Self::ReadAfterWriteDescriptor => {
                write!(f, "readable descriptor followed a writable descriptor")
            }
            Self::ZeroLengthDescriptor => write!(f, "zero-length virtqueue descriptor"),
            Self::ChainLengthLimitExceeded { kind, total, limit } => {
                write!(f, "total {kind} chain length {total} exceeds limit {limit}")
            }
            Self::Device(msg) => write!(f, "virtio device error: {msg}"),
            Self::RamTooSmall { bytes, min } => {
                write!(f, "guest RAM size {bytes:#x} is below minimum {min:#x}")
            }
            Self::RamNotAligned { bytes, align } => {
                write!(f, "guest RAM size {bytes:#x} is not aligned to {align:#x}")
            }
            Self::RamSizeOverflow { bytes } => {
                write!(
                    f,
                    "guest RAM size {bytes:#x} overflows physical address space"
                )
            }
            Self::ElfTruncated => write!(f, "ELF image is truncated"),
            Self::ElfBadMagic => write!(f, "ELF image has invalid magic bytes"),
            Self::ElfUnsupportedClass(class) => {
                write!(f, "unsupported ELF class {class} (expected ELFCLASS64)")
            }
            Self::ElfUnsupportedEndianness(data) => {
                write!(
                    f,
                    "unsupported ELF endianness {data} (expected ELFDATA2LSB)"
                )
            }
            Self::ElfUnsupportedType(ty) => {
                write!(f, "unsupported ELF type {ty} (expected ET_EXEC)")
            }
            Self::ElfUnsupportedMachine { expected, actual } => {
                write!(f, "unexpected ELF machine {actual} (expected {expected})")
            }
            Self::ElfInvalidProgramHeaderSize(size) => {
                write!(f, "invalid ELF program header size {size} (expected 56)")
            }
            Self::ElfTooManyProgramHeaders { count, max } => {
                write!(f, "ELF program header count {count} exceeds maximum {max}")
            }
            Self::ElfFileSizeExceedsMemSize { filesz, memsz } => write!(
                f,
                "ELF segment p_filesz {filesz:#x} exceeds p_memsz {memsz:#x}"
            ),
            Self::ElfArithmeticOverflow => write!(f, "ELF offset or address arithmetic overflowed"),
            Self::ElfSegmentOutOfFileBounds {
                offset,
                size,
                file_len,
            } => write!(
                f,
                "ELF segment file range {offset:#x}..+{size:#x} exceeds file length {file_len:#x}"
            ),
            Self::ElfSegmentBelowLowest { paddr, lowest } => write!(
                f,
                "ELF segment physical address {paddr:#x} is below minimum {lowest:#x}"
            ),
            Self::ElfOverlappingSegments => {
                write!(f, "ELF PT_LOAD segments overlap in guest memory")
            }
            Self::ElfNoLoadSegments => write!(f, "ELF image contains no PT_LOAD segments"),
            Self::ElfEntryOutsideSegments { entry } => {
                write!(
                    f,
                    "ELF entry point {entry:#x} is outside all PT_LOAD segments"
                )
            }
            Self::Io(kind) => write!(f, "kernel image I/O error: {kind:?}"),
            Self::InvalidVcpuCount => write!(f, "vCPU count is zero or above the maximum"),
            Self::CmdlineTooLong { len, max } => {
                write!(f, "kernel command line length {len} exceeds maximum {max}")
            }
            Self::CmdlineNotAscii => write!(f, "kernel command line must be ASCII"),
            Self::CmdlineContainsNul => write!(f, "kernel command line must not contain NUL"),
            Self::InvalidKernelRange { start, end, entry } => write!(
                f,
                "invalid kernel range {start:#x}..{end:#x} with entry {entry:#x}"
            ),
            Self::KernelOverlapsBootData {
                kernel_start,
                kernel_end,
                area,
            } => write!(
                f,
                "kernel range {kernel_start:#x}..{kernel_end:#x} overlaps boot data ({area})"
            ),
            Self::KernelOutsideRam {
                kernel_start,
                kernel_end,
            } => write!(
                f,
                "kernel range {kernel_start:#x}..{kernel_end:#x} lies outside configured RAM"
            ),
            Self::KernelAboveIdentityMap { end, limit } => write!(
                f,
                "kernel end {end:#x} exceeds boot identity-map limit {limit:#x}"
            ),
            Self::ThreadSpawn(kind) => write!(f, "failed to spawn worker thread: {kind:?}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Platform(err) => Some(err),
            Self::Host(err) => Some(err),
            _ => None,
        }
    }
}
