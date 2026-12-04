#![forbid(unsafe_code)]

//! Replicated worker membership, monotonic leases, instant join-to-scheduler push,
//! draining-until-T, region health tracking, and group-to-replica-set directory
//! (`rvisor-infra-membership`).
//!
//! Built on the pure-Rust Raft engine in `rvisor_infra_log::raft::RaftNode`.

pub mod client;
mod codec;
pub mod error;
pub mod events;
pub mod mtls;
pub mod node;
pub mod region_summary;
pub mod server;
pub mod state_machine;
pub mod types;
pub mod wire;

pub use client::{MembershipClient, PingReply, RemoteEventStream};
pub use error::{MembershipError, RpcErrorCode, RpcErrorInfo};
pub use events::{EventHub, EventSubscription, MAX_SUBSCRIBER_QUEUE_LEN, RecvTimeoutError};
pub use mtls::{
    DEFAULT_MEMBERSHIP_MTLS_TIMEOUT, DEFAULT_MEMBERSHIP_TLS_SERVER_NAME, MembershipMtlsConfig,
    MembershipMtlsConnector, MembershipMtlsError, MembershipMtlsListener, MembershipPeerRole,
    VerifiedMembershipPeer,
};
pub use node::MembershipNode;
pub use region_summary::{
    RegionCapacitySnapshot, RegionGpuCapacity, RegionSkipReason, RegionStatusDirectory,
    summarize_region_capacity,
};
pub use server::{
    DEFAULT_FRAME_READ_TIMEOUT, DEFAULT_IDLE_READ_TIMEOUT, DEFAULT_MAX_CONNECTIONS,
    DEFAULT_SUBSCRIBER_PROBE_INTERVAL, MembershipServer, MembershipServerConfig,
};
pub use state_machine::{
    LeaseExpiryCandidate, MembershipCommand, MembershipStateMachine, SNAPSHOT_MAGIC,
    SNAPSHOT_VERSION,
};
pub use types::{
    DEFAULT_FENCE_MARGIN_MS, DEFAULT_LEASE_DURATION_MS, DEFAULT_SWEEP_INTERVAL_MS,
    DEFAULT_TELEMETRY_INTERVAL_MS, DepartureReason, GroupId, GroupKind, JoinOutcome, Locality,
    MAX_GROUP_REPLICAS, MAX_LEASE_DURATION_MS, MAX_REGION_ID_LEN, MAX_REGION_REASON_LEN,
    MembershipConfig, MembershipEvent, RegionState, RegionStatusEvent, RegionStatusRecord,
    RenewLeaseOutcome, ReplicaEndpoint, ReplicaRole, WorkerRecord, WorkerStatus,
    validate_region_id, validate_region_reason, validate_tunnel_addr,
};
pub use wire::{
    MAX_MEMBERSHIP_FRAME_PAYLOAD, MEMBERSHIP_FRAME_HEADER_LEN, MEMBERSHIP_FRAME_MAGIC,
    MEMBERSHIP_PROTOCOL_VERSION, MIN_SUPPORTED_MEMBERSHIP_PROTOCOL_VERSION, MembershipFrameHeader,
    MembershipMessage, is_supported_membership_version, read_membership_frame,
    read_membership_payload, write_membership_frame,
};
