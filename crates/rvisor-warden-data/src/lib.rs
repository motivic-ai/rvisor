#![forbid(unsafe_code)]

//! Warden client side of data primitives: `rvisor-ring` transport and lease-expiry guardian.

pub use rvisor_infra_data::DATA_FRAME_MAGIC;
pub use rvisor_lease::FencingToken;
pub use rvisor_ring::RingConfig;

/// Placeholder version constant for warden-side data session snapshots.
pub const WARDEN_DATA_SNAPSHOT_VERSION: u16 = 1;
