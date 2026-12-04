//! T10 Egress Port-Block Allocator State Machine.
//!
//! Provides [`PortBlockAllocator`]: a deterministic, replicated-group-compatible state machine
//! managing both shared public IPv4 pools and tenant-reserved public IPv4 pools using
//! the exact same block/quarantine/lookup mechanism, with zero home-worker dependency.

mod allocator;
mod codec;
mod mtls_transport;
mod ops;
mod replicated;
#[cfg(test)]
mod tests;
mod types;

pub use allocator::{AllocatorPortBlockLookup, PortBlockAllocator};
pub use mtls_transport::BoundMtlsPortBlockNode;
pub use replicated::{
    PortBlockStateMachine, ReplicatedAllocatorError, ReplicatedPortBlockGroup,
    ReplicatedPortBlockLookup,
};
pub use types::{
    AllocatorCommand, AllocatorError, AllocatorEvent, DEFAULT_BLOCK_SIZE, DEFAULT_PORT_END,
    DEFAULT_PORT_START, DEFAULT_QUARANTINE_MS, EgressBlock, IpDrainStatus, PoolConfig, PoolId,
    PoolStats, PortBlockSnapshot, RECENT_REQUEST_BYTES, RECENT_REQUEST_WINDOW, SlotOwner,
};
