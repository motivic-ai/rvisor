#![forbid(unsafe_code)]

//! Replicated worker membership, monotonic leases, instant join-to-scheduler push,
//! draining-until-T, and group-to-replica-set directory (`rvisor-infra-membership`,
//! M5 Package C0).
//!
//! Built on C1's pure-Rust Multi-Raft engine (`rvisor_infra_log::raft::RaftNode`).

mod codec;
pub mod error;
pub mod events;
pub mod node;
pub mod state_machine;
pub mod types;

pub use error::{MembershipError, RpcErrorCode, RpcErrorInfo};
pub use events::{EventHub, EventSubscription, MAX_SUBSCRIBER_QUEUE_LEN, RecvTimeoutError};
pub use node::MembershipNode;
pub use state_machine::{
    LeaseExpiryCandidate, MembershipCommand, MembershipStateMachine, SNAPSHOT_MAGIC,
    SNAPSHOT_VERSION,
};
pub use types::{
    DEFAULT_FENCE_MARGIN_MS, DEFAULT_LEASE_DURATION_MS, DEFAULT_SWEEP_INTERVAL_MS,
    DEFAULT_TELEMETRY_INTERVAL_MS, DepartureReason, GroupId, GroupKind, JoinOutcome, Locality,
    MAX_GROUP_REPLICAS, MAX_LEASE_DURATION_MS, MembershipConfig, MembershipEvent,
    RenewLeaseOutcome, ReplicaEndpoint, ReplicaRole, WorkerRecord, WorkerStatus,
};
