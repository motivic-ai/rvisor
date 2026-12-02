//! Error type for Vivid guest memory, virtqueue, virtio device, loader, and boot operations.

use core::fmt;
use std::io;

use rvisor_kernel_core::{HostError, PlatformError};
use rvisor_kernel_platform::kvm::machine::{MachineMismatch, MachineRestoreError};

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
    /// Guest RAM does not fit in the guest's physical address space, or its layout overflows `u64`.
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
    /// Host I/O error while reading, seeking, or writing a kernel image or guest RAM stream.
    Io(io::ErrorKind),
    /// Requested vCPU count was zero or above the architecture's maximum.
    InvalidVcpuCount,
    /// Initial RAM disk did not fit in low RAM beside the kernel. One that fits can still leave
    /// the guest kernel too little memory to boot.
    InitrdTooLarge,
    /// Initial RAM disk boot is unsupported on arm64.
    InitrdUnsupported,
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
        /// Kernel end physical address, exclusive; `u64::MAX` when the end would wrap.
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
    /// Attempted an FDT property or `end_node` operation when no node was open.
    FdtNoOpenNode,
    /// Attempted to add an FDT property after a child node of the same parent.
    FdtPropertyAfterChild,
    /// Attempted to finish an FDT while one or more nodes remained open.
    FdtUnclosedNode,
    /// Attempted to finish an FDT with no root node.
    FdtMissingRoot,
    /// Attempted to open a second FDT root node after the root node was closed.
    FdtMultipleRoots,
    /// An FDT node or property name was invalid (empty non-root/property name, non-empty root
    /// name, or contained NUL or `/`).
    FdtInvalidName,
    /// An FDT string property value contained an interior NUL byte.
    FdtStringContainsNul,
    /// FDT blob size exceeded the configured maximum.
    FdtTooLarge {
        /// Required FDT size in bytes.
        size: usize,
        /// Configured maximum FDT size in bytes.
        max: usize,
    },
    /// Guest RAM base address for an arm64 `Image` was not aligned to 2 MiB.
    ImageBaseNotAligned {
        /// Supplied guest RAM base address.
        base: u64,
        /// Required byte alignment.
        align: u64,
    },
    /// arm64 `Image` file ended before its 64-byte header or payload finished.
    ImageTruncated,
    /// arm64 `Image` header did not contain the `ARM\x64` (`0x644d5241`) magic value.
    ImageBadMagic,
    /// arm64 `Image` header declared a big-endian kernel (`flags` bit 0 set).
    ImageBigEndian,
    /// arm64 `Image` header declared `image_size == 0`.
    ImageZeroSize,
    /// arm64 `Image` file length exceeded the header's `image_size`.
    ImageFileExceedsImageSize {
        /// Actual image file length in bytes.
        file_len: u64,
        /// Header `image_size` in bytes.
        image_size: u64,
    },
    /// arm64 `Image` header `text_offset` was not strictly below 2 MiB.
    ImageTextOffsetTooLarge {
        /// Header `text_offset` value.
        text_offset: u64,
        /// Exclusive upper limit in bytes (2 MiB).
        limit: u64,
    },
    /// A vCPU MPIDR had bits set outside the affinity fields (`0xff_00ff_ffff`).
    InvalidMpidr {
        /// Supplied MPIDR value.
        mpidr: u64,
    },
    /// Two vCPUs were given the same MPIDR affinity value.
    DuplicateMpidr {
        /// Repeated MPIDR value.
        mpidr: u64,
    },
    /// A virtio-mmio device base address lay outside the layout's virtio window or was not
    /// slot-aligned.
    InvalidVirtioDeviceAddress {
        /// Supplied guest physical base address.
        addr: u64,
    },
    /// Two virtio-mmio devices were configured at the same base address.
    DuplicateVirtioDeviceAddress {
        /// Repeated guest physical base address.
        addr: u64,
    },
    /// A virtio-mmio device SPI number was out of range (`>= 96`, the vGICv3's SPI count) or
    /// conflicted with the UART SPI.
    InvalidVirtioDeviceSpi {
        /// Supplied SPI number.
        spi: u32,
    },
    /// Two virtio-mmio devices were configured with the same SPI number.
    DuplicateVirtioDeviceSpi {
        /// Repeated SPI number.
        spi: u32,
    },
    /// Operation was refused because the machine has already ended.
    MachineEnded,
    /// Operation requires the machine to be paused.
    NotPaused,
    /// Saved machine state did not start with the expected magic bytes.
    SnapshotBadMagic,
    /// Saved machine state carried an unsupported format version.
    SnapshotUnsupportedVersion(u32),
    /// Saved machine state ended before decoding finished.
    SnapshotTruncated,
    /// Saved machine state failed structural or invariant validation.
    SnapshotMalformed(&'static str),
    /// The target cannot reproduce a saved CPU property.
    SnapshotMachineMismatch(MachineMismatch),
    /// Stored machine configuration differed from the target machine configuration.
    SnapshotConfigMismatch {
        /// Name of the configuration field that differed.
        field: &'static str,
    },
    /// A guest RAM image piece had zero byte length.
    RamPieceEmpty,
    /// A guest RAM image piece offset or length was not aligned to the host page size.
    RamPieceNotAligned {
        /// Field that was misaligned (`"image_offset"`, `"file_offset"`, or `"len"`).
        field: &'static str,
        /// Misaligned byte value.
        value: u64,
        /// Required host page-size alignment in bytes.
        align: u64,
    },
    /// A guest RAM image piece extended past `ram_bytes` or overflowed `u64`.
    RamPieceOutOfBounds {
        /// Piece offset in the raw guest RAM image.
        image_offset: u64,
        /// Piece length in bytes.
        len: u64,
        /// Total configured guest RAM in bytes.
        ram_bytes: u64,
    },
    /// Two guest RAM image pieces overlapped in image offset space.
    RamPieceOverlap,
    /// A guest RAM image piece descriptor did not refer to a regular file.
    RamPieceNotRegularFile,
    /// A guest RAM image piece named a file range past the end of its backing file.
    RamPieceFileTooShort {
        /// Byte offset within the backing file.
        file_offset: u64,
        /// Piece length in bytes.
        len: u64,
        /// Actual byte length of the backing file.
        file_len: u64,
    },
    /// A post-prepare guest RAM placement reached outside the declared missing ranges.
    RamPieceOutsideMissing {
        /// Piece offset in the raw guest RAM image.
        image_offset: u64,
        /// Piece length in bytes.
        len: u64,
    },
    /// The guest RAM image handle no longer places anything: `prepare` failed, the watches are
    /// being set up, or the machine it belonged to is gone.
    RamImageClosed,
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
            Self::Io(kind) => write!(f, "host I/O error: {kind:?}"),
            Self::InvalidVcpuCount => write!(f, "vCPU count is zero or above the maximum"),
            Self::CmdlineTooLong { len, max } => {
                write!(f, "kernel command line length {len} exceeds maximum {max}")
            }
            Self::InitrdTooLarge => write!(f, "initial RAM disk does not fit in low RAM"),
            Self::InitrdUnsupported => write!(f, "initial RAM disk is not supported on arm64 yet"),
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
            Self::FdtNoOpenNode => write!(f, "FDT operation requires an open node"),
            Self::FdtPropertyAfterChild => {
                write!(
                    f,
                    "FDT property cannot follow a child node of the same parent"
                )
            }
            Self::FdtUnclosedNode => write!(f, "FDT finished with unclosed nodes"),
            Self::FdtMissingRoot => write!(f, "FDT finished without a root node"),
            Self::FdtMultipleRoots => write!(f, "FDT cannot contain more than one root node"),
            Self::FdtInvalidName => write!(f, "invalid FDT node or property name"),
            Self::FdtStringContainsNul => {
                write!(f, "FDT string property value must not contain NUL")
            }
            Self::FdtTooLarge { size, max } => {
                write!(f, "FDT size {size} exceeds maximum {max}")
            }
            Self::ImageBaseNotAligned { base, align } => {
                write!(
                    f,
                    "arm64 Image RAM base {base:#x} is not aligned to {align:#x}"
                )
            }
            Self::ImageTruncated => write!(f, "arm64 Image is truncated"),
            Self::ImageBadMagic => write!(f, "arm64 Image has invalid magic"),
            Self::ImageBigEndian => write!(f, "big-endian arm64 Image is not supported"),
            Self::ImageZeroSize => write!(f, "arm64 Image header has image_size == 0"),
            Self::ImageFileExceedsImageSize {
                file_len,
                image_size,
            } => write!(
                f,
                "arm64 Image file length {file_len:#x} exceeds header image_size {image_size:#x}"
            ),
            Self::ImageTextOffsetTooLarge { text_offset, limit } => write!(
                f,
                "arm64 Image text_offset {text_offset:#x} is not below {limit:#x}"
            ),
            Self::InvalidMpidr { mpidr } => {
                write!(
                    f,
                    "MPIDR {mpidr:#x} has bits set outside the affinity fields"
                )
            }
            Self::DuplicateMpidr { mpidr } => {
                write!(f, "duplicate vCPU MPIDR {mpidr:#x}")
            }
            Self::InvalidVirtioDeviceAddress { addr } => write!(
                f,
                "virtio-mmio device address {addr:#x} is outside the layout window or misaligned"
            ),
            Self::DuplicateVirtioDeviceAddress { addr } => {
                write!(f, "duplicate virtio-mmio device address {addr:#x}")
            }
            Self::InvalidVirtioDeviceSpi { spi } => {
                write!(f, "invalid or conflicting virtio-mmio SPI {spi}")
            }
            Self::DuplicateVirtioDeviceSpi { spi } => {
                write!(f, "duplicate virtio-mmio SPI {spi}")
            }
            Self::MachineEnded => write!(f, "machine has already ended"),
            Self::NotPaused => write!(f, "machine is not paused"),
            Self::SnapshotBadMagic => write!(f, "saved machine state has invalid magic"),
            Self::SnapshotUnsupportedVersion(v) => {
                write!(f, "unsupported saved machine state version {v}")
            }
            Self::SnapshotTruncated => write!(f, "saved machine state is truncated"),
            Self::SnapshotMalformed(msg) => write!(f, "malformed saved machine state: {msg}"),
            Self::SnapshotMachineMismatch(mismatch) => {
                write!(f, "snapshot machine mismatch: {mismatch}")
            }
            Self::SnapshotConfigMismatch { field } => {
                write!(f, "saved machine configuration mismatch in {field}")
            }
            Self::RamPieceEmpty => write!(f, "guest RAM image piece has zero length"),
            Self::RamPieceNotAligned {
                field,
                value,
                align,
            } => write!(
                f,
                "guest RAM image piece {field} {value:#x} is not aligned to {align:#x}"
            ),
            Self::RamPieceOutOfBounds {
                image_offset,
                len,
                ram_bytes,
            } => write!(
                f,
                "guest RAM image piece {image_offset:#x}..+{len:#x} exceeds ram_bytes {ram_bytes:#x}"
            ),
            Self::RamPieceOverlap => write!(f, "guest RAM image pieces overlap"),
            Self::RamPieceNotRegularFile => {
                write!(f, "guest RAM image piece descriptor is not a regular file")
            }
            Self::RamPieceFileTooShort {
                file_offset,
                len,
                file_len,
            } => write!(
                f,
                "guest RAM image piece file range {file_offset:#x}..+{len:#x} exceeds file length {file_len:#x}"
            ),
            Self::RamPieceOutsideMissing { image_offset, len } => write!(
                f,
                "guest RAM image range {image_offset:#x}..+{len:#x} extends outside declared missing ranges"
            ),
            Self::RamImageClosed => write!(f, "guest RAM image handle is closed"),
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

impl From<MachineRestoreError> for Error {
    fn from(err: MachineRestoreError) -> Self {
        match err {
            MachineRestoreError::Platform(err) => Self::Platform(err),
            MachineRestoreError::Mismatch(mismatch) => Self::SnapshotMachineMismatch(mismatch),
        }
    }
}
