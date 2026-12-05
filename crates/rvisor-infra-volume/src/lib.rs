#![forbid(unsafe_code)]

//! Shared volume metadata service (`rvisor-infra-volume`).
//!
//! Provides the replicated log abstraction, versioned wire protocol, copy-on-write
//! `VolumeTreeNode` index-blob serialization, per-volume state machine (namespace,
//! close-to-open file & directory leases with two-part recall timing, advisory byte-range
//! locks with handover, constant-time & quiesced snapshots, conditional compaction,
//! bucket-backed lazy import & safe export, quotas, and ownership mapping), and wire server.

pub mod bucket;
pub mod clock;
pub mod compactor;
pub mod error;
pub mod log;
pub mod mtls;
pub mod proto;
pub mod raft_sm;
pub mod server;
pub mod service;
pub mod tree;

pub use bucket::{ExternalObjectMeta, ExternalObjectStore, InMemoryBucketStore};
pub use clock::{Clock, ManualClock, SystemClock};
pub use compactor::{
    CompactionConfig, CompactionReport, DEFAULT_COMPACTION_MIN_EXTENTS, DEFAULT_COMPACTOR_JOB_ID,
    VolumeCompactor, compact_volume_extents,
};
pub use error::{QuotaKind, VolumeError};
pub use log::{LocalWalVolumeLog, LogEntry, RaftVolumeLog, VolumeLog, WAL_MAGIC, WAL_VERSION};
#[cfg(unix)]
pub use mtls::SvidSighupReloader;
pub use mtls::{
    DEFAULT_SVID_RELOAD_INTERVAL, DEFAULT_SVID_RELOAD_INTERVAL_MS,
    DEFAULT_VOLUME_MTLS_HANDSHAKE_TIMEOUT, VolumeRaftMtlsConfig, VolumeSvidPemMaterial,
    load_svid_from_pem_files,
};
pub use proto::{
    ByteRangeLock, CompactSwap, DEFAULT_EXTENT_PAGE_BYTES, DEFAULT_MAX_VOLUME_GC_ROOTS, DirBatchOp,
    DirEntry, DirLeaseEpoch, EXTENT_ALIGN, Extent, ExtentBacking, ExtentDelta, ExtentVersion,
    ExternalExtentRef, ExternalPin, FileKind, HeldLease, ImportedBucketObject, InodeAttr, InodeId,
    LeaseEpoch, LeaseMode, LockKind, LockResult, MAX_EXTENT_PAGE_BYTES, MAX_GC_ROOTS_PAGE,
    MAX_LOCK_EXTENT_VERSIONS, MAX_VOLUME_FRAME_LEN, MAX_WAIT_RECALLS_TIMEOUT_MS,
    MIN_VOLUME_PROTO_VERSION, OwnershipMap, ROOT_INODE, RecallNotice, RecallReason, SessionId,
    SnapshotId, VOLUME_FRAME_MAGIC, VOLUME_PROTO_VERSION, VolumeConfig, VolumeFrameHeader,
    VolumeGcRoots, VolumeId, VolumeMessage, VolumeRequest, VolumeRequestEnvelope, VolumeResponse,
    WireVolumeError, extent_wire_len, is_supported_volume_version, negotiate_volume_version,
    pack_extent_page,
};
pub use raft_sm::{VolumeRaftFatalHandle, VolumeRaftStateMachine, validate_raft_state_dir};
pub use server::{
    BoundAddress, ListenEndpoint, VolumeClient, VolumeServer, VolumeServerHandle, write_addr_file,
};
pub use service::{
    SnapshotRecord, VOLUME_RAFT_SNAPSHOT_MAGIC, VOLUME_RAFT_SNAPSHOT_VERSION, VolumeService,
    VolumeServiceConfig,
};
pub use tree::{
    CowVolumeTree, TREE_SHARD_FANOUT, TreeInode, VOLUME_TREE_PAYLOAD_VERSION, VolumeTreeSnapshot,
    shard_for_inode, walk_reachable_blobs,
};
