//! Error type for Vivid guest memory, virtqueue, and virtio device operations.

use core::fmt;

use rvisor_kernel_core::PlatformError;

/// Error returned by guest memory, split virtqueue, and virtio device operations.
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
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Platform(err) => Some(err),
            _ => None,
        }
    }
}
