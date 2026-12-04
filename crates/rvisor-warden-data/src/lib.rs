#![forbid(unsafe_code)]

//! Warden client side of data primitives: `rvisor-ring` shared-memory transport, monotonic
//! lease-expiry guardian, and snapshot/resume/clone hygiene.
//!
//! Provides:
//! - [`client`]: [`WardenDataClient`] speaking compact `"RVDR"` binary frames over
//!   `rvisor_ring::RingPair` with reusable TX/RX scratch buffers (zero allocation per RPC).
//! - [`guardian`]: [`LeaseGuardian`] holding active distributed `Lock`/`RLock`/`RWLock` leases
//!   with monotonic [`std::time::Instant`] expiry enforcement, firing a guest freeze/stop callback
//!   strictly before server TTL expiration (`now + safety_margin >= monotonic_deadline`), and
//!   providing a clean deadline-composition seam for `rvisor-warden-control::LeaseFence`.
//! - [`snapshot`]: [`DataSessionSnapshot`] binary encode/decode with safe `restore_resume`
//!   (marking held leases as requiring server verification) and `restore_clone` (stripping 100% of
//!   held leases and in-flight queue claims while preserving read-only Ring cursor positions).
//! - [`guest_file`]: [`DataFile`], the guest-visible `/run/rvisor/data` file forwarding `RVDT`
//!   frames to `rvisor-infra-data` over a host Unix socket.

pub mod client;
pub mod error;
pub mod guardian;
pub mod guest_file;
pub mod proto;
pub mod relay_file;
pub mod scope;
pub mod snapshot;

pub use client::{
    QueueHandleInfo, QueuePutAck, RingAppendAck, RingFetchBatch, RingFetchMeta, RingHandleInfo,
    RingSeekAck, WardenDataClient,
};
pub use error::WardenDataError;
pub use guardian::{
    BreachCallback, DEFAULT_SAFETY_MARGIN, DeadlineBreachEvent, HeldLeaseRecord, LeaseGuardian,
    LeaseKind, LeaseWatchdogHandle, LocalLeaseStatus,
};
pub use guest_file::{
    DATA_FILE_DIR, DATA_FILE_KIND, DATA_FILE_NAME, DATA_FILE_PATH, DATA_FILE_RDEV, DataFile,
    MAX_CONNS, RX_BUF,
};
pub use proto::{
    DEFAULT_WARDEN_SPIN_BUDGET, DEFAULT_WARDEN_SPIN_ITERS, FrameHeader, MAX_BATCH_ITEMS,
    MAX_NAME_LEN, MIN_WORKER_DATA_PROTO_VERSION, QueueDelivery, RVDR_HEADER_LEN, RingEntry,
    SeekTarget, WORKER_DATA_MAGIC, WORKER_DATA_PROTO_VERSION, is_supported_proto_version,
};
pub use relay_file::WorkerRelayDataFile;
pub use rvisor_protocol::FencingToken;
pub use rvisor_protocol::JobId;
pub use rvisor_ring::RingConfig;
pub use scope::DataScope;
pub use snapshot::{
    DATA_SNAPSHOT_MAGIC, DataSessionSnapshot, HandoverRestoreResult,
    MIN_WARDEN_DATA_SNAPSHOT_VERSION, RestoreMode, RestoredDataSession, SnapshotHeldLease,
    SnapshotQueueClaim, SnapshotRingCursor, WARDEN_DATA_SNAPSHOT_VERSION,
};
