#![forbid(unsafe_code)]

//! Per-machine data relay and same-worker shared-memory fast path built on `rvisor-ring`.

pub use rvisor_infra_data::DATA_FRAME_MAGIC;
pub use rvisor_lease::FencingToken;
pub use rvisor_ring::RingConfig;

/// Binary IPC magic for worker-local data rings (`"RVDR"`).
pub const WORKER_DATA_MAGIC: [u8; 4] = *b"RVDR";
